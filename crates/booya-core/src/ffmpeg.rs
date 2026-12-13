//! Thin wrappers around the ffmpeg / ffprobe command line tools.
//! The binaries are found by `candidates()`; BOOYA_FFMPEG / BOOYA_FFPROBE override.

use crate::render::Frame;
use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::Path;
use std::process::{Child, ChildStdout, Stdio};

/// AAC output with the fast coder. FFmpeg 9.1's default coder (twoloop) can
/// stop making progress when silence is followed by sound, which froze
/// exports with an intro card or a microphone that opened late. The fast
/// coder has no such hang and sounds the same at these bitrates.
pub const AAC: [&str; 4] = ["-c:a", "aac", "-aac_coder", "fast"];

pub fn ffmpeg_bin() -> String {
    resolve("BOOYA_FFMPEG", "ffmpeg")
}
pub fn ffprobe_bin() -> String {
    resolve("BOOYA_FFPROBE", "ffprobe")
}

/// True when a working ffmpeg was found.
pub fn ffmpeg_found() -> bool {
    runs(Path::new(&ffmpeg_bin()))
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn runs(p: &Path) -> bool {
    let mut c = crate::proc::command(p);
    c.arg("-version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// Every place we look, in order: the env override, the copy bundled next to
/// the app (`booya-ffmpeg`), PATH, then common install folders, because GUI
/// apps on macOS do not inherit the shell PATH.
pub fn candidates(env: &str, name: &str) -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut v = Vec::new();
    if let Ok(p) = std::env::var(env) {
        v.push(PathBuf::from(p));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {
        v.push(dir.join(exe_name(&format!("booya-{name}"))));
        v.push(dir.join(exe_name(name)));
        // macOS bundle: Contents/MacOS/<app>, Linux AppImage/deb: usr/bin
        v.push(dir.join("../Resources").join(exe_name(name)));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            v.push(d.join(exe_name(name)));
        }
    }
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/opt/local/bin", "/snap/bin"] {
        v.push(Path::new(d).join(name));
    }
    if cfg!(windows) {
        for d in [r"C:\ffmpeg\bin", r"C:\Program Files\ffmpeg\bin", r"C:\ProgramData\chocolatey\bin"] {
            v.push(Path::new(d).join(exe_name(name)));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            v.push(Path::new(&local).join(r"Microsoft\WinGet\Links").join(exe_name(name)));
        }
    }
    v
}

fn resolve(env: &'static str, name: &'static str) -> String {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<&'static str, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(p) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(name) {
        return p.clone();
    }
    let found = candidates(env, name).into_iter().find(|p| p.is_file() && runs(p));
    match found {
        Some(p) => {
            let s = p.to_string_lossy().into_owned();
            cache.lock().unwrap_or_else(|p| p.into_inner()).insert(name, s.clone());
            s
        }
        // not cached, so installing ffmpeg while the app runs starts working
        None => name.to_string(),
    }
}

/// One line install command for this OS, shown when ffmpeg is missing.
pub fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew install ffmpeg"
    } else if cfg!(windows) {
        "winget install Gyan.FFmpeg"
    } else {
        "sudo apt install ffmpeg   (Fedora: sudo dnf install ffmpeg)"
    }
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub width: u32,
    pub height: u32,
    pub duration_ms: f64,
    pub fps: f64,
    pub has_audio: bool,
}

/// Parse a duration such as `5.363`, `00:00:05.363000000` (Matroska tags).
fn parse_duration_s(v: &str) -> Option<f64> {
    let v = v.trim();
    if let Ok(d) = v.parse::<f64>() {
        return (d.is_finite() && d > 0.0).then_some(d);
    }
    let mut parts = v.split(':');
    let (h, m, sec) = (parts.next()?, parts.next()?, parts.next()?);
    let d = h.parse::<f64>().ok()? * 3600.0 + m.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?;
    (d.is_finite() && d > 0.0).then_some(d)
}

/// A frame rate string such as `30/1` or `30000/1001`. Garbage such as
/// `30000/1` (a broken old recording) or `0/0` falls back to None.
fn parse_fps(r: &str) -> Option<f64> {
    let (a, b) = r.split_once('/')?;
    let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
    let f = if b > 0.0 { a / b } else { return None };
    (f > 0.0 && f <= 240.0).then_some(f)
}

pub fn probe(path: &Path) -> Result<MediaInfo> {
    let out = crate::proc::command(ffprobe_bin())
        .args(["-v", "error", "-show_streams", "-show_format", "-of", "json"])
        .arg(file_url(path))
        .output()
        .context("failed to run ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        bail!("ffprobe failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| s["codec_type"] == "video").context("no video stream")?;
    let has_audio = streams.iter().any(|s| s["codec_type"] == "audio");
    let fps = video["avg_frame_rate"]
        .as_str()
        .and_then(parse_fps)
        .or_else(|| video["r_frame_rate"].as_str().and_then(parse_fps))
        .unwrap_or(30.0);
    // Matroska recordings often report duration=N/A on the stream, so look at
    // the container first, then the stream, then the stream tags.
    let mut duration = v["format"]["duration"]
        .as_str()
        .and_then(parse_duration_s)
        .or_else(|| video["duration"].as_str().and_then(parse_duration_s))
        .or_else(|| video["tags"]["DURATION"].as_str().and_then(parse_duration_s))
        .or_else(|| v["format"]["tags"]["DURATION"].as_str().and_then(parse_duration_s))
        .unwrap_or(0.0);
    if duration <= 0.0 {
        duration = scan_duration(path).unwrap_or(0.0);
    }
    Ok(MediaInfo {
        width: video["width"].as_u64().unwrap_or(0) as u32,
        height: video["height"].as_u64().unwrap_or(0) as u32,
        duration_ms: duration * 1000.0,
        fps,
        has_audio,
    })
}

/// Last resort: decode to nowhere and read the final timestamp. Slow for big
/// files, so only used when the container has no duration at all.
fn scan_duration(path: &Path) -> Option<f64> {
    let out = crate::proc::command(ffmpeg_bin())
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(file_url(path))
        .args(["-map", "0:v:0", "-c", "copy", "-f", "null", "-", "-progress", "pipe:1", "-nostats"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|l| l.strip_prefix("out_time_us=").or_else(|| l.strip_prefix("out_time_ms=")))
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
        .map(|us| us / 1e6)
        .filter(|d| *d > 0.0)
}

/// A path as an ffmpeg URL that can only ever mean a local file.
///
/// ffmpeg treats its inputs and outputs as URLs, so a project file whose
/// source is `http://...`, `concat:...` or `subfile,,...` would make it fetch
/// or splice other data, and an output named `-x.mp4` would be read as an
/// option. Making the path absolute and adding the `file:` protocol closes
/// both.
pub fn file_url(path: &Path) -> std::ffi::OsString {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut u = std::ffi::OsString::from("file:");
    u.push(abs.as_os_str());
    u
}

/// Hardware decode arguments. VideoToolbox on macOS (ffmpeg falls back to
/// software by itself when a stream is not supported); nothing elsewhere.
/// `BOOYA_HWACCEL=0` turns it off.
pub fn hwaccel_args() -> Vec<&'static str> {
    if cfg!(target_os = "macos") && std::env::var("BOOYA_HWACCEL").as_deref() != Ok("0") {
        vec!["-hwaccel", "videotoolbox"]
    } else {
        Vec::new()
    }
}

fn frame_once(path: &Path, t_ms: f64, w: u32, h: u32, vf: Option<&str>) -> (Option<Frame>, String) {
    let size = format!("{w}x{h}");
    let mut cmd = crate::proc::command(ffmpeg_bin());
    // One frame from a small proxy decodes faster in software than it takes to
    // start a VideoToolbox session, and every scrub spawns a fresh ffmpeg, so
    // hardware decode is only used for the long running readers below.
    // `BOOYA_HWACCEL_FRAMES=1` brings it back for single frames.
    let hw = if std::env::var("BOOYA_HWACCEL_FRAMES").as_deref() == Ok("1") { hwaccel_args() } else { Vec::new() };
    cmd.args(["-v", "error", "-nostdin"]).args(hw).args(["-ss", &format!("{:.3}", t_ms.max(0.0) / 1000.0), "-i"]).arg(file_url(path)).args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba"]);
    match vf {
        Some(vf) => cmd.args(["-vf", vf]),
        None => cmd.args(["-s", &size]),
    };
    let out = cmd.arg("-").output();
    let Ok(out) = out else { return (None, "ffmpeg did not start".into()) };
    let need = (w * h * 4) as usize;
    if out.stdout.len() < need {
        (None, String::from_utf8_lossy(&out.stderr).trim().to_string())
    } else {
        (Some(Frame { w, h, data: out.stdout[..need].to_vec() }), String::new())
    }
}

/// Decode a single frame at `t_ms` (used by the editor preview).
///
/// Seeking at or past the last frame decodes nothing, so a failed decode is
/// retried a little earlier. That way the end of a video (and recordings
/// whose duration is rounded up) shows the last frame instead of an error.
pub fn frame_at(path: &Path, t_ms: f64, w: u32, h: u32) -> Result<Frame> {
    frame_at_filtered(path, t_ms, w, h, None)
}

/// Like `frame_at`, with an ffmpeg video filter that produces a `w` x `h` frame.
pub fn frame_at_filtered(path: &Path, t_ms: f64, w: u32, h: u32, vf: Option<&str>) -> Result<Frame> {
    let mut last_err = String::new();
    for back in [0.0, 70.0, 200.0, 500.0, 1200.0] {
        let t = t_ms - back;
        if t < 0.0 && back > 0.0 {
            break;
        }
        let (f, err) = frame_once(path, t, w, h, vf);
        if let Some(f) = f {
            return Ok(f);
        }
        last_err = err;
    }
    bail!("could not decode frame at {t_ms:.0} ms: {last_err}")
}

/// Load an image scaled to cover (w, h), for image backgrounds.
pub fn load_image_cover(path: &Path, w: u32, h: u32) -> Result<Frame> {
    load_image_fit(path, w, h, crate::project::BgFit::Fill)
}

/// Video filter graph that turns a photo into a `w` x `h` background.
pub fn fit_filter(w: u32, h: u32, fit: crate::project::BgFit) -> String {
    use crate::project::BgFit;
    let cover = format!("scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h}");
    match fit {
        BgFit::Fill => cover,
        BgFit::Fit => format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black"),
        BgFit::Blur => format!("split[a][b];[a]{cover},gblur=sigma=40[bg];[b]scale={w}:{h}:force_original_aspect_ratio=decrease[fg];[bg][fg]overlay=(W-w)/2:(H-h)/2"),
    }
}

/// Load an image as a (w, h) background with the chosen fit.
pub fn load_image_fit(path: &Path, w: u32, h: u32, fit: crate::project::BgFit) -> Result<Frame> {
    let out = crate::proc::command(ffmpeg_bin())
        .args(["-v", "error", "-i"])
        .arg(file_url(path))
        .args([
            "-vf",
            &fit_filter(w, h, fit),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ])
        .output()?;
    let need = (w * h * 4) as usize;
    if out.stdout.len() < need {
        bail!("could not load background image: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(Frame { w, h, data: out.stdout[..need].to_vec() })
}

/// Sequential decoder producing RGBA frames at a fixed rate.
pub struct FrameReader {
    child: Child,
    stdout: ChildStdout,
    pub w: u32,
    pub h: u32,
    pub fps: f64,
    pub index: u64,
}

impl FrameReader {
    pub fn open(path: &Path, start_ms: f64, fps: f64, w: u32, h: u32) -> Result<Self> {
        Self::open_filtered(path, start_ms, fps, &format!("scale={w}:{h}"), w, h)
    }

    /// Like `open` with a custom filter chain that must output `w`x`h`.
    pub fn open_filtered(path: &Path, start_ms: f64, fps: f64, vf: &str, w: u32, h: u32) -> Result<Self> {
        let mut child = crate::proc::command(ffmpeg_bin())
            .args(["-v", "error", "-nostdin"])
            .args(hwaccel_args())
            .args(["-ss", &format!("{:.3}", start_ms.max(0.0) / 1000.0), "-i"])
            .arg(file_url(path))
            .args(["-an", "-vf", &format!("fps={fps},{vf}"), "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to start ffmpeg decoder")?;
        let stdout = child.stdout.take().unwrap();
        Ok(Self { child, stdout, w, h, fps, index: 0 })
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Frame>> {
        let mut f = Frame::new(self.w, self.h);
        match self.stdout.read_exact(&mut f.data) {
            Ok(()) => {
                self.index += 1;
                Ok(Some(f))
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// Editor preview decoder. While playing, requests move forward in small
/// steps, so one ffmpeg process keeps decoding instead of a new process per
/// frame. Seeking backwards or far ahead reopens it. Scrubbing to a random
/// spot falls back to a one shot decode.
pub struct PreviewDecoder {
    path: std::path::PathBuf,
    w: u32,
    h: u32,
    /// Replaces the plain scale. The camera preview crops to its pane with this.
    vf: Option<String>,
    reader: Option<FrameReader>,
    start_ms: f64,
    last: Option<(f64, Frame)>,
}

pub const PREVIEW_FPS: f64 = 30.0;

impl PreviewDecoder {
    pub fn new(path: &Path, w: u32, h: u32) -> Self {
        Self { path: path.to_path_buf(), w, h, vf: None, reader: None, start_ms: 0.0, last: None }
    }

    /// Like [`new`], decoding through `vf` (which must produce `w` x `h`).
    pub fn with_filter(path: &Path, w: u32, h: u32, vf: String) -> Self {
        Self { path: path.to_path_buf(), w, h, vf: Some(vf), reader: None, start_ms: 0.0, last: None }
    }

    pub fn matches(&self, path: &Path, w: u32, h: u32) -> bool {
        self.path == path && self.w == w && self.h == h
    }

    fn next_ms(&self) -> f64 {
        self.reader.as_ref().map(|r| self.start_ms + r.index as f64 * 1000.0 / PREVIEW_FPS).unwrap_or(f64::NAN)
    }

    /// Frame at `t_ms` (source time). `sequential` is true during playback.
    pub fn frame(&mut self, t_ms: f64, sequential: bool) -> Result<Frame> {
        let step = 1000.0 / PREVIEW_FPS;
        if let Some((lt, f)) = &self.last {
            if (t_ms - lt).abs() < step / 2.0 {
                return Ok(f.clone());
            }
        }
        if !sequential {
            self.reader = None;
            return match self.once(t_ms) {
                Ok(f) => {
                    self.last = Some((t_ms, f.clone()));
                    Ok(f)
                }
                // Past the end, or a frame that will not decode: show the last good frame.
                Err(e) => match &self.last {
                    Some((_, f)) => Ok(f.clone()),
                    None => Err(e),
                },
            };
        }
        let next = self.next_ms();
        if self.reader.is_none() || !(t_ms + step / 2.0 >= next && t_ms - next < 2000.0) {
            let vf = self.vf.clone().unwrap_or_else(|| format!("scale={}:{}", self.w, self.h));
            self.reader = Some(FrameReader::open_filtered(&self.path, t_ms, PREVIEW_FPS, &vf, self.w, self.h)?);
            self.start_ms = t_ms;
        }
        let r = self.reader.as_mut().unwrap();
        loop {
            let ft = self.start_ms + r.index as f64 * step;
            match r.next()? {
                Some(f) if ft + step / 2.0 >= t_ms => {
                    self.last = Some((t_ms, f.clone()));
                    return Ok(f);
                }
                Some(_) => continue,
                None => {
                    // End of the video: keep showing the last frame.
                    self.reader = None;
                    return match self.once(t_ms) {
                        Ok(f) => {
                            self.last = Some((t_ms, f.clone()));
                            Ok(f)
                        }
                        Err(e) => match &self.last {
                            Some((_, f)) => Ok(f.clone()),
                            None => Err(e),
                        },
                    };
                }
            }
        }
    }

    fn once(&self, t_ms: f64) -> Result<Frame> {
        match &self.vf {
            Some(vf) => frame_at_filtered(&self.path, t_ms, self.w, self.h, Some(vf)),
            None => frame_at(&self.path, t_ms, self.w, self.h),
        }
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A [`FrameReader`] that decodes on its own thread, a few frames ahead of
/// whoever reads it. Export uses it so decoding, drawing and encoding run at
/// the same time instead of taking turns. Same `index` and `next` as the
/// plain reader. Dropping it stops the thread and the ffmpeg process.
pub struct PrefetchReader {
    rx: Option<std::sync::mpsc::Receiver<Result<Option<Frame>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub fps: f64,
    pub index: u64,
    done: bool,
}

impl PrefetchReader {
    /// How many decoded frames may wait in the queue. A 4K RGBA frame is
    /// 33 MB, so this stays small.
    pub const AHEAD: usize = 3;

    pub fn new(mut reader: FrameReader) -> Self {
        let fps = reader.fps;
        let index = reader.index;
        let (tx, rx) = std::sync::mpsc::sync_channel(Self::AHEAD);
        let thread = std::thread::Builder::new()
            .name("booya-decode".into())
            .spawn(move || loop {
                let r = reader.next();
                let end = !matches!(r, Ok(Some(_)));
                if tx.send(r).is_err() || end {
                    break;
                }
            })
            .expect("failed to start the decode thread");
        Self { rx: Some(rx), thread: Some(thread), fps, index, done: false }
    }

    // Mirrors FrameReader::next.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Frame>> {
        if self.done {
            return Ok(None);
        }
        let got = self.rx.as_ref().and_then(|rx| rx.recv().ok());
        match got {
            Some(Ok(Some(f))) => {
                self.index += 1;
                Ok(Some(f))
            }
            Some(Err(e)) => {
                self.done = true;
                Err(e)
            }
            Some(Ok(None)) | None => {
                self.done = true;
                Ok(None)
            }
        }
    }
}

impl Drop for PrefetchReader {
    fn drop(&mut self) {
        // Closing the queue makes the thread's next send fail, so it ends and
        // drops the reader, which kills ffmpeg.
        drop(self.rx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Which H.264 encoder to use. Hardware encoders (VideoToolbox on macOS,
/// NVENC on NVIDIA) move the work off the CPU, which matters most for
/// battery life on laptops. Software x264 is the fallback everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    VideoToolbox,
    Nvenc,
    X264,
}

impl Encoder {
    pub fn name(self) -> &'static str {
        match self {
            Encoder::VideoToolbox => "h264_videotoolbox",
            Encoder::Nvenc => "h264_nvenc",
            Encoder::X264 => "libx264",
        }
    }
    pub fn is_hardware(self) -> bool {
        self != Encoder::X264
    }

    /// Encoder arguments for a finished export (quality first).
    pub fn export_args(self, w: u32, h: u32, fps: f64) -> Vec<String> {
        let v: Vec<&str> = match self {
            // Bitrate sized to the frame: about 12 Mbit/s at 1080p30.
            Encoder::VideoToolbox => vec!["-c:v", "h264_videotoolbox", "-profile:v", "high", "-allow_sw", "1"],
            Encoder::Nvenc => vec!["-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "19", "-b:v", "0"],
            // veryfast at CRF 18 measured about half the CPU of medium with no
            // visible loss for screen content (see docs/EFFICIENCY.md).
            Encoder::X264 => vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "18"],
        };
        let mut a: Vec<String> = v.into_iter().map(String::from).collect();
        if self == Encoder::VideoToolbox {
            let bits = (w as f64 * h as f64 * fps * 0.19).max(2e6) as u64;
            a.extend(["-b:v".into(), bits.to_string()]);
        }
        a
    }

    /// VP9 for WebM exports (always software).
    pub fn webm_args() -> Vec<String> {
        ["-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "32", "-deadline", "good", "-cpu-used", "4", "-row-mt", "1"].map(String::from).to_vec()
    }

    /// Encoder arguments while recording (speed first, near lossless).
    pub fn capture_args(self) -> Vec<String> {
        let v: Vec<&str> = match self {
            Encoder::VideoToolbox => vec!["-c:v", "h264_videotoolbox", "-realtime", "1", "-allow_sw", "1", "-b:v", "40M"],
            Encoder::Nvenc => vec!["-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ll", "-rc", "constqp", "-qp", "18"],
            Encoder::X264 => vec!["-c:v", "libx264", "-preset", "ultrafast", "-crf", "16"],
        };
        v.into_iter().map(String::from).collect()
    }

    /// Webcam footage is 720p and normally displayed in a small pane. The
    /// screen recorder's 40 Mbit/s capture target made camera sidecars several
    /// times larger than the screen recording without a visible benefit.
    pub fn webcam_capture_args(self) -> Vec<String> {
        let v: Vec<&str> = match self {
            Encoder::VideoToolbox => vec!["-c:v", "h264_videotoolbox", "-realtime", "1", "-allow_sw", "1", "-b:v", "10M"],
            Encoder::Nvenc => vec!["-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ll", "-rc", "vbr", "-cq", "21", "-b:v", "10M", "-maxrate", "12M"],
            Encoder::X264 => vec!["-c:v", "libx264", "-preset", "ultrafast", "-crf", "20"],
        };
        v.into_iter().map(String::from).collect()
    }
}

/// Parse BOOYA_ENCODER: "software"/"x264", "videotoolbox", "nvenc" or auto.
pub fn encoder_override(v: Option<&str>) -> Option<Encoder> {
    match v?.trim().to_ascii_lowercase().as_str() {
        "software" | "x264" | "libx264" | "cpu" => Some(Encoder::X264),
        "videotoolbox" | "h264_videotoolbox" => Some(Encoder::VideoToolbox),
        "nvenc" | "h264_nvenc" => Some(Encoder::Nvenc),
        _ => None,
    }
}

/// True when this ffmpeg can actually open `name` on this machine (being
/// compiled in is not enough: NVENC needs a GPU and driver).
pub fn encoder_works(name: &str) -> bool {
    let mut c = crate::proc::command(ffmpeg_bin());
    c.args(["-v", "error", "-f", "lavfi", "-i", "color=c=black:s=256x256:r=30:d=0.2", "-pix_fmt", "yuv420p", "-c:v", name, "-f", "null", "-"]);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// The best working H.264 encoder, probed once per process.
pub fn best_encoder() -> Encoder {
    static BEST: std::sync::OnceLock<Encoder> = std::sync::OnceLock::new();
    if let Some(e) = encoder_override(std::env::var("BOOYA_ENCODER").ok().as_deref()) {
        return e;
    }
    *BEST.get_or_init(|| {
        let order: &[Encoder] = if cfg!(target_os = "macos") { &[Encoder::VideoToolbox] } else { &[Encoder::Nvenc] };
        order.iter().copied().find(|e| encoder_works(e.name())).unwrap_or(Encoder::X264)
    })
}

#[cfg(test)]
mod encoder_tests {
    use super::*;
    #[test]
    fn override_parsing() {
        assert_eq!(encoder_override(Some("software")), Some(Encoder::X264));
        assert_eq!(encoder_override(Some(" VideoToolbox ")), Some(Encoder::VideoToolbox));
        assert_eq!(encoder_override(Some("auto")), None);
        assert_eq!(encoder_override(None), None);
    }
    #[test]
    fn export_args_are_sane() {
        let a = Encoder::X264.export_args(1920, 1080, 30.0);
        assert!(a.windows(2).any(|w| w[0] == "-preset" && w[1] == "veryfast"));
        let v = Encoder::VideoToolbox.export_args(1920, 1080, 30.0);
        let i = v.iter().position(|s| s == "-b:v").unwrap();
        let bits: u64 = v[i + 1].parse().unwrap();
        assert!((10_000_000..14_000_000).contains(&bits));
    }

    #[test]
    fn webcam_capture_uses_a_smaller_target_than_screen_capture() {
        let screen = Encoder::VideoToolbox.capture_args().join(" ");
        let webcam = Encoder::VideoToolbox.webcam_capture_args().join(" ");
        assert!(screen.contains("40M"), "{screen}");
        assert!(webcam.contains("10M") && !webcam.contains("40M"), "{webcam}");
    }
    #[test]
    fn missing_encoder_is_rejected() {
        if !crate::ffmpeg::ffmpeg_found() {
            return;
        }
        assert!(!encoder_works("definitely_not_an_encoder"));
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration_s("5.363"), Some(5.363));
        assert!((parse_duration_s("00:00:05.363000000").unwrap() - 5.363).abs() < 1e-9);
        assert_eq!(parse_duration_s("N/A"), None);
        assert_eq!(parse_duration_s("0.000000"), None);
    }
    #[test]
    fn broken_frame_rates_are_ignored() {
        assert_eq!(parse_fps("30/1"), Some(30.0));
        assert!((parse_fps("30000/1001").unwrap() - 29.97).abs() < 0.01);
        assert_eq!(parse_fps("30000/1"), None);
        assert_eq!(parse_fps("0/0"), None);
    }
    #[test]
    fn frames_past_the_end_fall_back_to_the_last_frame() {
        if !ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-eof-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c.mkv");
        let ok = crate::proc::command(ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=160x90:r=30:d=1", "-pix_fmt", "yuv420p"])
            .arg(&f)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let info = probe(&f).unwrap();
        assert!((info.duration_ms - 1000.0).abs() < 100.0, "{}", info.duration_ms);
        // Exactly at the end and well past it still give a frame.
        assert!(frame_at(&f, info.duration_ms, 160, 90).is_ok());
        let mut d = PreviewDecoder::new(&f, 160, 90);
        assert!(d.frame(500.0, false).is_ok());
        assert!(d.frame(info.duration_ms + 5000.0, false).is_ok());
        assert!(d.frame(info.duration_ms, true).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_prefetching_reader_gives_the_same_frames_in_order() {
        if !ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("booya-prefetch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("p.mkv");
        let ok = crate::proc::command(ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=96x54:r=10:d=2,hue=h=t*720", "-pix_fmt", "yuv420p"])
            .arg(&f)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let mut plain = FrameReader::open(&f, 0.0, 10.0, 96, 54).unwrap();
        let mut ahead = PrefetchReader::new(FrameReader::open(&f, 0.0, 10.0, 96, 54).unwrap());
        // On macOS both readers decode with VideoToolbox, and two hardware
        // sessions can round the colour conversion a little differently, so
        // the frames are compared closely rather than byte for byte. Frames
        // in this clip turn the hue 72 degrees each, so neighbours differ by
        // about 40 per byte on average and a frame out of order still fails.
        let close = |a: &[u8], b: &[u8]| {
            a.len() == b.len() && a.iter().zip(b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64).sum::<u64>() as f64 / (a.len().max(1) as f64) < 4.0
        };
        let mut n = 0;
        let mut last: Option<Vec<u8>> = None;
        loop {
            let (a, b) = (plain.next().unwrap(), ahead.next().unwrap());
            assert_eq!(plain.index, ahead.index);
            match (a, b) {
                (Some(a), Some(b)) => {
                    assert!(close(&a.data, &b.data), "frame {n} differs");
                    if let Some(prev) = &last {
                        assert!(!close(prev, &b.data), "frame {n} repeats the one before it");
                    }
                    last = Some(b.data);
                }
                (None, None) => break,
                _ => panic!("the readers ended at different frames"),
            }
            n += 1;
        }
        assert!(n >= 19, "{n} frames");
        // Reading past the end stays at the end.
        assert!(ahead.next().unwrap().is_none());
        // Dropping a reader that is still mid file does not hang.
        let mut early = PrefetchReader::new(FrameReader::open(&f, 0.0, 10.0, 96, 54).unwrap());
        assert!(early.next().unwrap().is_some());
        drop(early);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod url_tests {
    use super::file_url;
    use std::path::Path;
    #[test]
    fn paths_become_local_file_urls() {
        let u = file_url(Path::new("-evil.mp4")).into_string().unwrap();
        assert!(u.starts_with("file:") && !u.starts_with("file:-"), "{u}");
        let u = file_url(Path::new("http://example.com/x.mp4")).into_string().unwrap();
        // Always a local absolute path, never a network URL ffmpeg would fetch.
        let rest = &u["file:".len()..];
        assert!(rest.starts_with('/') || rest.as_bytes().get(1) == Some(&b':'), "{u}");
    }
}

#[cfg(test)]
mod aac_tests {
    use super::*;

    /// Silence then sound at 192k is what froze FFmpeg 9.1's default AAC
    /// coder. With `AAC` the encode has to finish and keep its length.
    #[test]
    fn silence_then_sound_encodes_to_aac_and_finishes() {
        if !ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("booya-aac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("a.m4a");
        let ok = crate::proc::command(ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "aevalsrc=if(gt(t\\,1)\\,0.5*sin(2*PI*300*t)\\,0):s=48000:d=3"])
            .args(AAC)
            .args(["-b:a", "192k", "-ar", "48000"])
            .arg(&out)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let x = crate::audio::decode_mono(&out, 8000).unwrap();
        let secs = x.len() as f64 / 8000.0;
        assert!((secs - 3.0).abs() < 0.1, "length {secs} s");
        let peak = |a: usize, b: usize| x[a..b].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak(800, 7200) < 0.01, "the first second stays quiet");
        assert!(peak(9600, 22400) > 0.2, "the sound after it is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
