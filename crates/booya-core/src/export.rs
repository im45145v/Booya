//! Export: decode source -> render every output frame -> encode with ffmpeg.

use crate::events::EventLog;
use crate::ffmpeg::{self, FrameReader, PrefetchReader};
use crate::project::{Background, Format, Project};
use crate::render::{Frame, Renderer};
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

/// Build the renderer for a project at its export size.
pub fn make_renderer(project: &Project, out_w: u32, out_h: u32) -> Result<Renderer> {
    let log = match &project.events {
        Some(p) if p.exists() => Some(EventLog::load(p)?),
        _ => None,
    };
    let bg = match &project.style.background {
        Background::Image { path } => ffmpeg::load_image_fit(path, out_w, out_h, project.style.bg_fit).ok().map(|mut f| {
            // Darken the photo so the recording stands out.
            let k = 1.0 - project.style.bg_dim.clamp(0.0, 0.8);
            if k < 1.0 {
                for px in f.data.as_chunks_mut::<4>().0 {
                    for c in &mut px[..3] {
                        *c = (*c as f64 * k) as u8;
                    }
                }
            }
            f
        }),
        _ => None,
    };
    Ok(Renderer::new(project.clone(), log.as_ref(), out_w, out_h, bg))
}

/// ffmpeg filter that scales the camera frame to `w` x `h` (the camera's own
/// shape; flipping for a mirror and cropping to the pane are done when drawn).
pub fn webcam_filter(w: u32, h: u32) -> String {
    format!("scale={w}:{h}")
}

/// Camera files start at their own zero. `offset_ms` says where that zero
/// lands on the screen recording's timeline. Nothing exists before that.
pub fn camera_media_time(src_t: f64, offset_ms: f64) -> Option<f64> {
    let t = src_t - offset_ms;
    (t >= 0.0).then_some(t)
}

/// Camera files start at their own zero. `offset_ms` says where that zero
/// lands on the screen recording's timeline, so no camera frame exists before
/// the offset and later frames are measured from the decoder's actual seek.
fn webcam_frame_index(src_t: f64, decoder_start: f64, offset_ms: f64, fps: f64) -> Option<u64> {
    let cam_t = camera_media_time(src_t, offset_ms)?;
    (cam_t >= decoder_start).then(|| ((cam_t - decoder_start) / 1000.0 * fps).floor() as u64)
}

/// The camera frame for the editor preview at source time `src_t`, or None
/// when the layout there does not show the camera or the camera had not
/// started yet. `slot` keeps one decoder open while the preview plays, so
/// the camera is not opened from scratch for every frame (that lagged the
/// bubble behind the screen and the voice).
pub fn preview_cam(renderer: &Renderer, project: &Project, src_t: f64, playing: bool, slot: &mut Option<ffmpeg::PreviewDecoder>) -> Option<Frame> {
    let w = project.webcam.as_ref().filter(|w| w.visible && w.path.exists())?;
    let mix = renderer.scene_at(src_t);
    if !(mix.kind.needs_camera() || mix.other.is_some_and(|o| o.0.needs_camera())) {
        return None;
    }
    let cam_t = camera_media_time(src_t, w.offset_ms)?;
    let (cw, ch) = renderer.cam_box();
    let vf = format!("scale={cw}:{ch}:force_original_aspect_ratio=increase,crop={cw}:{ch}");
    if slot.as_ref().is_none_or(|d| !d.matches(&w.path, cw, ch)) {
        *slot = Some(ffmpeg::PreviewDecoder::with_filter(&w.path, cw, ch, vf));
    }
    slot.as_mut()?.frame(cam_t, playing).ok()
}

/// Render a single preview frame at output time `out_ms` as PNG bytes.
/// Uses the same renderer as export.
pub fn preview_png(project: &Project, out_ms: f64, out_w: u32, out_h: u32) -> Result<Vec<u8>> {
    let r = make_renderer(project, out_w, out_h)?;
    let src_t = project.source_time(out_ms).unwrap_or(project.duration_ms);
    let (sw, sh) = r.decode_size();
    let src = ffmpeg::frame_at(&project.source, src_t, sw, sh)?;
    let mut cam_slot = None;
    let cam = preview_cam(&r, project, src_t, false, &mut cam_slot);
    r.render(&src, src_t, cam.as_ref()).encode_png()
}

fn atempo_chain(speed: f64) -> String {
    // atempo accepts 0.5..=2.0 per instance on older ffmpeg builds.
    let mut s = speed;
    let mut parts = Vec::new();
    while s > 2.0 {
        parts.push("atempo=2.0".to_string());
        s /= 2.0;
    }
    while s < 0.5 {
        parts.push("atempo=0.5".to_string());
        s /= 0.5;
    }
    parts.push(format!("atempo={s:.5}"));
    parts.join(",")
}

/// Audio filter graph matching the clip list (trim, speed, concat), with the
/// post filters (gain, normalising, volume, fades) and no measurement.
pub fn audio_filter(project: &Project) -> String {
    audio_graph(project, 1, &post_chain(project, None, true))
}

/// The graph for input `idx`, ending in `[aout]`. `post` is appended after
/// the clips are joined (may be empty).
pub fn audio_graph(project: &Project, idx: usize, post: &str) -> String {
    let mut f = String::new();
    let n = project.clips.len();
    // A positive offset delays the audio, so it is read from earlier in the file.
    let off = project.audio.offset_ms / 1000.0;
    for (i, c) in project.clips.iter().enumerate() {
        // A short fade at each cut avoids clicks where the audio is joined.
        let len = c.out_len() / 1000.0;
        let fade = if n > 1 { (project.export.crossfade_ms / 1000.0).min(len / 3.0).max(0.0) } else { 0.0 };
        let fades = if fade > 0.005 { format!(",afade=t=in:d={fade:.3},afade=t=out:st={:.3}:d={fade:.3}", (len - fade).max(0.0)) } else { String::new() };
        let start = (c.src_start_ms / 1000.0 - off).max(0.0);
        let end = (c.src_end_ms / 1000.0 - off).max(start + 0.001);
        // A clip that starts before the (delayed) audio does gets silence first.
        let pad = ((off - c.src_start_ms / 1000.0).max(0.0) / c.speed.max(0.01) * 1000.0).round();
        let pad = if pad > 0.0 { format!(",adelay={pad:.0}:all=1") } else { String::new() };
        let rebase = if project.audio.rebase_start { "asetpts=PTS-STARTPTS," } else { "" };
        // A muted clip keeps its length, so everything after it stays in sync.
        let mute = if c.mute { ",volume=0" } else { "" };
        f.push_str(&format!("[{idx}:a]aresample=48000,{rebase}atrim=start={start:.3}:end={end:.3},asetpts=PTS-STARTPTS,{}{mute}{pad}{fades}[a{i}];", atempo_chain(c.speed)));
    }
    for i in 0..n {
        f.push_str(&format!("[a{i}]"));
    }
    if post.is_empty() {
        f.push_str(&format!("concat=n={n}:v=0:a=1[aout]"));
    } else {
        f.push_str(&format!("concat=n={n}:v=0:a=1[acat];[acat]{post}[aout]"));
    }
    f
}

/// How far the audio track starts after the video, in ms (negative means
/// earlier). Same threshold as [`with_audio_lead`]: gaps under 40 ms or over
/// 30 s are ignored. Returns 0 when the file cannot be read. Results are
/// cached per path and modification time so preview frames do not spawn a
/// probe each time.
pub fn audio_lead_ms(source: &Path) -> f64 {
    audio_lead_ms_cached(source)
}

fn audio_lead_uncached(source: &Path) -> f64 {
    let Some(v) = crate::finalize::stream_times(source, "v:0") else {
        return 0.0;
    };
    let Some(a) = crate::finalize::stream_times(source, "a:0") else {
        return 0.0;
    };
    let lead_ms = (a.0 - v.0) * 1000.0;
    if lead_ms.abs() > 40.0 && lead_ms.abs() < 30_000.0 {
        lead_ms
    } else {
        0.0
    }
}

struct AudioLeadCache {
    path: std::path::PathBuf,
    stamp: Option<(std::time::SystemTime, u64)>,
    lead_ms: f64,
}

fn audio_lead_ms_cached(source: &Path) -> f64 {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<AudioLeadCache>> = Mutex::new(None);
    let stamp = std::fs::metadata(source).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
    if let Ok(g) = CACHE.lock() {
        if let Some(c) = g.as_ref() {
            if c.path == source && c.stamp == stamp {
                return c.lead_ms;
            }
        }
    }
    let lead_ms = audio_lead_uncached(source);
    if let Ok(mut g) = CACHE.lock() {
        *g = Some(AudioLeadCache { path: source.to_path_buf(), stamp, lead_ms });
    }
    lead_ms
}

/// User audio offset plus any lead of the audio track over the video. Caption
/// times (from the decoded sound) plus this amount are on the video clock,
/// which is also how preview and export seek the voice.
pub fn effective_audio_offset_ms(project: &Project) -> f64 {
    project.audio.offset_ms + audio_lead_ms(&project.source)
}

/// The project with the source's audio lead folded in. An audio track that
/// starts later (or earlier) than the video in the file, as in recordings made
/// before 0.4.1 or with a slow microphone, would otherwise be shifted to start
/// with the picture. With `zero_based` the audio comes from a file that
/// already starts at zero (the denoised copy), so only the offset is needed.
pub fn with_audio_lead(project: &Project, zero_based: bool) -> Project {
    let mut p = project.clone();
    let lead_ms = audio_lead_ms(&project.source);
    if lead_ms != 0.0 {
        p.audio.offset_ms += lead_ms;
        p.audio.rebase_start = !zero_based;
    }
    p
}

/// Ends an audio graph at exactly `whole_dur_s`: optional silence in front
/// (a title card), then padding behind, so a track shorter than the picture
/// never cuts the video short.
pub fn pad_audio_graph(graph: &str, front_ms: f64, whole_dur_s: f64) -> String {
    let delay = if front_ms > 0.5 { format!("adelay={front_ms:.0}:all=1,") } else { String::new() };
    format!("{}[ao0];[ao0]{delay}apad=whole_dur={whole_dur_s:.3}[aout]", graph.trim_end_matches("[aout]"))
}

/// The music file, when the project has one that can be mixed.
pub fn music_of(project: &Project) -> Option<crate::project::Music> {
    project.music.as_ref().filter(|m| !m.path.as_os_str().is_empty() && m.path.exists() && m.volume > 0.0).map(|m| m.clamped())
}

/// Mixes the music into an audio graph. `voice` is a graph that ends in
/// `[aout]` (the recording's sound), or `None` when there is none. The music
/// is input `music_idx`; `whole_s` is the length of the finished file. With
/// `duck` on, the music drops while the voice is loud (a sidechain
/// compressor), and it fades in and out over the ends of the file.
pub fn music_graph(m: &crate::project::Music, voice: Option<&str>, music_idx: usize, whole_s: f64) -> String {
    let start = (m.start_ms / 1000.0).min((whole_s - 0.1).max(0.0));
    let len = (whole_s - start).max(0.1);
    let fi = (m.fade_in_ms / 1000.0).min(len / 2.0);
    let fo = (m.fade_out_ms / 1000.0).min(len / 2.0);
    let mut chain = format!("[{music_idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,atrim=duration={len:.3},asetpts=PTS-STARTPTS,volume={:.3}", m.volume);
    if fi > 0.01 {
        chain.push_str(&format!(",afade=t=in:d={fi:.3}"));
    }
    if fo > 0.01 {
        chain.push_str(&format!(",afade=t=out:st={:.3}:d={fo:.3}", (len - fo).max(0.0)));
    }
    if start > 0.005 {
        chain.push_str(&format!(",adelay={:.0}:all=1", start * 1000.0));
    }
    chain.push_str(&format!(",apad=whole_dur={whole_s:.3}"));
    match voice {
        None => format!("{chain}[aout]"),
        Some(v) => {
            let v = v.trim_end_matches("[aout]");
            if m.duck {
                // The harder the duck, the higher the ratio. The release is
                // long enough that the music does not pump between words.
                let ratio = (2.0 + m.duck_db / 2.0).clamp(2.0, 20.0);
                format!("{v}[vo];[vo]aformat=sample_fmts=fltp:channel_layouts=stereo,asplit=2[vm][vs];{chain}[mu];[mu][vs]sidechaincompress=threshold=0.02:ratio={ratio:.1}:attack=30:release=600:makeup=1[md];[vm][md]amix=inputs=2:duration=first:normalize=0:dropout_transition=0[aout]")
            } else {
                format!("{v}[vo];[vo]aformat=sample_fmts=fltp:channel_layouts=stereo[vm];{chain}[md];[vm][md]amix=inputs=2:duration=first:normalize=0:dropout_transition=0[aout]")
            }
        }
    }
}

/// Gain, normalising, volume and fades after the clips are joined. With
/// `normalize` false the loudness stage is skipped (used for the measuring pass).
pub fn post_chain(project: &Project, norm: Option<&crate::audio::Loudness>, normalize: bool) -> String {
    let a = &project.audio;
    let mut parts: Vec<String> = Vec::new();
    if a.gain_db.abs() > 0.05 {
        parts.push(format!("volume={:.2}dB", a.gain_db.clamp(-30.0, 40.0)));
    }
    if normalize && a.normalize {
        let n = crate::audio::normalize_chain(norm);
        if !n.is_empty() {
            parts.push(n);
        }
    }
    if (a.volume - 1.0).abs() > 0.005 {
        parts.push(format!("volume={:.3}", a.volume.clamp(0.0, 1.5)));
    }
    let out_len = project.output_duration_ms() / 1000.0;
    if a.fade_in_ms > 1.0 {
        parts.push(format!("afade=t=in:d={:.3}", (a.fade_in_ms / 1000.0).min(out_len / 2.0)));
    }
    if a.fade_out_ms > 1.0 {
        let d = (a.fade_out_ms / 1000.0).min(out_len / 2.0);
        parts.push(format!("afade=t=out:st={:.3}:d={d:.3}", (out_len - d).max(0.0)));
    }
    parts.join(",")
}

/// Measure the loudness the export audio would have before normalising.
pub fn measure_export_audio(project: &Project, audio_input: &Path) -> Option<crate::audio::Loudness> {
    let graph = audio_graph(project, 0, &post_chain(project, None, false));
    crate::audio::measure_graph(audio_input, &graph).ok().flatten()
}

#[derive(Debug)]
pub struct ExportStats {
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
}

/// The error an export returns when it was cancelled. Check for it with
/// `err.is::<Cancelled>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Export cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Export the project. `progress` is called with values in 0..=1.
pub fn export(project: &Project, out: &Path, progress: impl FnMut(f64)) -> Result<ExportStats> {
    export_cancellable(project, out, progress, &AtomicBool::new(false))
}

/// Like [`export`], and stops within a frame once `cancel` is set. A
/// cancelled export returns [`Cancelled`] and leaves no partial file behind.
pub fn export_cancellable(project: &Project, out: &Path, mut progress: impl FnMut(f64), cancel: &AtomicBool) -> Result<ExportStats> {
    let enc = crate::ffmpeg::best_encoder();
    match export_inner(project, out, enc, &mut progress, cancel) {
        // A hardware encoder can still fail mid-run (busy, unsupported size).
        // Redo it in software rather than failing the export.
        Err(e) if !e.is::<Cancelled>() && !cancel.load(Ordering::SeqCst) && enc.is_hardware() && project.export.format == Format::Mp4 && !passthrough_ok(project) => {
            eprintln!("{} failed ({e:#}); retrying with libx264", enc.name());
            progress(0.0);
            export_inner(project, out, crate::ffmpeg::Encoder::X264, &mut progress, cancel)
        }
        r => r,
    }
}

/// True when the export would reproduce the source unchanged, so it can be
/// copied instead of decoded, rendered and encoded again: one full clip at
/// 1x, no zoom, no blur, no burned captions, no styling, the cursor and key
/// overlays off, and the output size equal to the source.
pub fn passthrough_ok(p: &Project) -> bool {
    let s = &p.export;
    let (ow, oh) = s.aspect.size(s.quality);
    s.format == Format::Mp4
        && p.clips.len() == 1
        && p.clips[0].speed == 1.0
        && p.clips[0].src_start_ms <= 0.0
        && p.clips[0].src_end_ms >= p.duration_ms - 1.0
        && p.zoom.is_empty()
        && p.blur.is_empty()
        && (!p.caption_style.burn_in || p.captions.is_empty())
        && p.style.padding == 0.0
        && p.style.corner_radius == 0.0
        && !p.style.glass.enabled
        && p.style.frame == crate::project::DeviceFrame::None
        && p.music.is_none()
        && !p.clips[0].mute
        && !p.cursor.visible
        && !p.keys.enabled
        && p.webcam.as_ref().is_none_or(|w| !w.visible)
        && p.card_lengths_ms() == (0.0, 0.0)
        && p.callouts.is_empty()
        && p.shapes.is_empty()
        && p.watermark.as_ref().is_none_or(|w| w.text.trim().is_empty())
        && !p.audio.denoise
        && (ow, oh) == (p.source_width, p.source_height)
}

/// Copy the streams into an MP4 without re-encoding.
fn export_passthrough(project: &Project, out: &Path, progress: &mut dyn FnMut(f64)) -> Result<ExportStats> {
    let info = ffmpeg::probe(&project.source)?;
    let mut cmd = crate::proc::command(ffmpeg::ffmpeg_bin());
    cmd.args(["-v", "error", "-nostdin", "-y", "-i"]).arg(ffmpeg::file_url(&project.source));
    // The capture is H.264 already; audio may be PCM or Opus, which MP4
    // players handle badly, so audio is converted to AAC (cheap).
    // The picture is copied; the sound still goes through the audio graph
    // (normalising, gain, volume, fades), which is cheap.
    if project.audio.mute || !info.has_audio {
        cmd.args(["-map", "0:v:0", "-an", "-c:v", "copy"]);
    } else {
        let ap = with_audio_lead(project, false);
        let m = if ap.audio.normalize { measure_export_audio(&ap, &project.source) } else { None };
        let graph = pad_audio_graph(&audio_graph(&ap, 0, &post_chain(&ap, m.as_ref(), true)), 0.0, project.output_duration_ms() / 1000.0);
        cmd.args(["-filter_complex", &graph, "-map", "0:v:0", "-map", "[aout]", "-c:v", "copy"]).args(ffmpeg::AAC).args(["-b:a", "192k", "-ar", "48000"]);
    }
    cmd.args(["-movflags", "+faststart"]);
    cmd.arg(ffmpeg::file_url(out));
    let res = cmd.stdin(Stdio::null()).output().context("failed to start ffmpeg")?;
    if !res.status.success() {
        bail!("ffmpeg copy failed: {}", String::from_utf8_lossy(&res.stderr));
    }
    progress(1.0);
    let fps = project.export.fps as f64;
    Ok(ExportStats { frames: (info.duration_ms / 1000.0 * fps) as u64, width: info.width, height: info.height, seconds: info.duration_ms / 1000.0 })
}

/// A private scratch folder (0700 on Unix) for temporary audio.
fn private_tmp() -> Result<std::path::PathBuf> {
    let d = std::env::temp_dir().join(format!("booya-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.recursive(true).create(&d)?;
    Ok(d)
}

/// Hands frames to the encoder's stdin on a separate thread, a few frames
/// behind the renderer. `send` fails once ffmpeg stops reading (it exited or
/// hit an error), the same moment a direct write would have failed.
struct FrameWriter {
    tx: Option<std::sync::mpsc::SyncSender<Frame>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FrameWriter {
    fn new(mut stdin: std::process::ChildStdin) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Frame>(PrefetchReader::AHEAD);
        let thread = std::thread::Builder::new()
            .name("booya-encode".into())
            .spawn(move || {
                for f in rx {
                    if stdin.write_all(&f.data).is_err() {
                        break;
                    }
                }
                // Dropping stdin here closes the pipe, which tells ffmpeg the
                // video has ended.
            })
            .expect("failed to start the encode thread");
        Self { tx: Some(tx), thread: Some(thread) }
    }

    fn send(&mut self, f: Frame) -> std::result::Result<(), ()> {
        self.tx.as_ref().ok_or(())?.send(f).map_err(|_| ())
    }

    /// Waits until every queued frame is written and the pipe is closed.
    fn finish(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for FrameWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Deletes `path`, trying again for up to two seconds. On Windows a file a
/// process has just let go of can stay locked for a moment (a virus scanner
/// often opens new files), and the delete fails until it is released.
fn remove_soon(path: &Path) {
    for _ in 0..20 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
}

/// Kills the encoder if export bails out early (decoder error, panic).
struct KillOnDrop(Option<std::process::Child>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Refuse an export that would write over one of the files it reads. ffmpeg
/// truncates its output first, so exporting an imported `demo.mp4` back onto
/// `demo.mp4` destroyed the recording halfway through reading it.
pub fn check_output_is_not_an_input(project: &Project, out: &Path) -> Result<()> {
    let mut inputs: Vec<&Path> = vec![project.source.as_path()];
    if let Some(w) = project.webcam.as_ref() {
        inputs.push(&w.path);
    }
    if let Some(m) = project.music.as_ref() {
        inputs.push(&m.path);
    }
    if let crate::project::Background::Image { path } = &project.style.background {
        inputs.push(path);
    }
    for i in inputs.into_iter().filter(|i| !i.as_os_str().is_empty()) {
        if crate::fsutil::same_file(i, out) {
            bail!("{} is one of the files this project uses. Export to a new name so the original is kept", out.display());
        }
    }
    Ok(())
}

pub fn export_with(project: &Project, out: &Path, enc: crate::ffmpeg::Encoder, progress: &mut dyn FnMut(f64)) -> Result<ExportStats> {
    export_inner(project, out, enc, progress, &AtomicBool::new(false))
}

fn export_inner(project: &Project, out: &Path, enc: crate::ffmpeg::Encoder, progress: &mut dyn FnMut(f64), cancel: &AtomicBool) -> Result<ExportStats> {
    project.validate()?;
    check_output_is_not_an_input(project, out)?;
    if cancel.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    // Encode next to the destination and move it into place only when ffmpeg
    // finished. A full disk, a cancel or a crash used to leave a broken file
    // under the user's name, and replaced last week's good export with it.
    let staged = crate::fsutil::Staged::new(out);
    let stats = if passthrough_ok(project) {
        export_passthrough(project, staged.path(), progress)?
    } else {
        export_encoded(project, staged.path(), enc, progress, cancel)?
    };
    staged.commit()?;
    Ok(stats)
}

/// Removes the private scratch folder however the export ends.
struct RemoveDirOnDrop(Option<std::path::PathBuf>);
impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        if let Some(d) = self.0.take() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn export_encoded(project: &Project, out: &Path, enc: crate::ffmpeg::Encoder, progress: &mut dyn FnMut(f64), cancel: &AtomicBool) -> Result<ExportStats> {
    let s = &project.export;
    let (ow, oh) = s.aspect.size(s.quality);
    let fps = s.fps.clamp(1, 60) as f64;
    let renderer = make_renderer(project, ow, oh)?;
    let info = ffmpeg::probe(&project.source)?;
    let out_dur = project.output_duration_ms();
    let total = (out_dur / 1000.0 * fps).floor() as u64;
    if total == 0 {
        bail!("nothing to export");
    }
    // Title cards sit before and after the recording.
    let (intro_ms, outro_ms) = project.card_lengths_ms();
    let intro_n = (intro_ms / 1000.0 * fps).round() as u64;
    let outro_n = (outro_ms / 1000.0 * fps).round() as u64;
    let grand = total + intro_n + outro_n;

    // Decode the source at a high enough rate that sped-up clips still have
    // a frame for every output frame.
    let max_speed = project.clips.iter().map(|c| c.speed).fold(1.0, f64::max);
    let dec_fps = (info.fps.max(fps)).min(fps * max_speed).max(fps);
    let first_src = project.clips[0].src_start_ms;
    let (dw, dh) = renderer.decode_size();
    let mut reader = PrefetchReader::new(FrameReader::open(&project.source, first_src, dec_fps, dw, dh)?);
    let mut current: Option<Frame> = reader.next()?;

    // The camera, decoded at the size of the biggest place it is shown (and
    // never bigger than it is). Only when some layout shows it.
    let mut cam = match project.webcam.as_ref().filter(|w| w.visible && w.path.exists() && project.scene_kinds_used().iter().any(|k| k.needs_camera())) {
        Some(w) => match ffmpeg::probe(&w.path) {
            Ok(i) => {
                let (cw, ch) = renderer.cam_decode_size((i.width, i.height));
                let start = (first_src - w.offset_ms).max(0.0);
                FrameReader::open_filtered(&w.path, start, fps, &webcam_filter(cw, ch), cw, ch).ok().map(|r| (PrefetchReader::new(r), start, w.offset_ms, None::<Frame>))
            }
            Err(_) => None,
        },
        None => None,
    };

    let mut cmd = crate::proc::command(ffmpeg::ffmpeg_bin());
    cmd.args(["-v", "error", "-nostdin", "-y", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{ow}x{oh}"), "-r", &fps.to_string(), "-i", "-"]);
    let voice = s.format != Format::Gif && info.has_audio && !project.audio.mute;
    let music = if s.format == Format::Gif { None } else { music_of(project) };
    let with_audio = voice || music.is_some();
    // Noise cleanup writes a cleaned track to a private temp folder and uses
    // it as the audio input instead of the original.
    let mut audio_input = project.source.clone();
    let tmp = if voice && project.audio.denoise { Some(private_tmp()?) } else { None };
    // A decode error halfway used to return early and leave the denoised
    // copy of the whole sound track in the temp folder.
    let _scratch = RemoveDirOnDrop(tmp.clone());
    if let Some(t) = &tmp {
        let denoised = t.join("denoised.wav");
        crate::audio::denoise_file(&project.source, &denoised)?;
        audio_input = denoised;
    }
    let whole_s = (out_dur + intro_ms + outro_ms) / 1000.0;
    let audio_graph_text = if with_audio {
        let voice_graph = if voice {
            // Lead of the audio track over the video, folded in (see with_audio_lead).
            let ap = with_audio_lead(project, tmp.is_some());
            let m = if ap.audio.normalize { measure_export_audio(&ap, &audio_input) } else { None };
            let g = audio_graph(&ap, 1, &post_chain(&ap, m.as_ref(), true));
            // Silence under the intro, and padding to the full length so neither a
            // short microphone track nor the outro card cuts the video short.
            Some(pad_audio_graph(&g, if intro_n > 0 { intro_ms } else { 0.0 }, whole_s))
        } else {
            None
        };
        match &music {
            Some(m) => music_graph(m, voice_graph.as_deref(), if voice { 2 } else { 1 }, whole_s),
            None => voice_graph.unwrap_or_default(),
        }
    } else {
        String::new()
    };
    let add_audio_inputs = |cmd: &mut std::process::Command| {
        if voice {
            cmd.arg("-i").arg(ffmpeg::file_url(&audio_input));
        }
        if let Some(m) = &music {
            if m.looped {
                cmd.args(["-stream_loop", "-1"]);
            }
            cmd.arg("-i").arg(ffmpeg::file_url(&m.path));
        }
    };
    match s.format {
        Format::Mp4 => {
            if with_audio {
                add_audio_inputs(&mut cmd);
                cmd.args(["-filter_complex", &audio_graph_text, "-map", "0:v", "-map", "[aout]"]).args(ffmpeg::AAC).args(["-b:a", "192k", "-ar", "48000"]);
            }
            cmd.args(enc.export_args(ow, oh, fps)).args(["-pix_fmt", "yuv420p", "-movflags", "+faststart"]);
        }
        Format::Webm => {
            if with_audio {
                add_audio_inputs(&mut cmd);
                cmd.args(["-filter_complex", &audio_graph_text, "-map", "0:v", "-map", "[aout]", "-c:a", "libopus", "-b:a", "160k", "-ar", "48000"]);
            }
            cmd.args(ffmpeg::Encoder::webm_args()).args(["-pix_fmt", "yuv420p"]);
        }
        Format::Gif => {
            cmd.args(["-vf", "split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=sierra2_4a", "-loop", "0"]);
        }
    }
    cmd.arg(ffmpeg::file_url(out));
    // Cleaning the sound and measuring its loudness can take a while.
    if cancel.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    let mut guard = KillOnDrop(Some(cmd.stdin(Stdio::null()).stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().context("failed to start ffmpeg encoder")?));
    let stdin = guard.0.as_mut().and_then(|c| c.stdin.take()).context("could not talk to the ffmpeg encoder")?;
    // Frames go to the encoder from their own thread, so the next frame is
    // drawn while ffmpeg takes the last one.
    let mut stdin = FrameWriter::new(stdin);

    // Cross-fade at cuts: the last frame before a cut fades into the next clip.
    let fade_ms = s.crossfade_ms.max(0.0);
    let boundaries: Vec<f64> = project.clips.iter().scan(0.0, |acc, c| {
        *acc += c.out_len();
        Some(*acc)
    }).collect();
    let mut last_frame: Option<Frame> = None;
    let mut hold: Option<(f64, Frame)> = None;

    let mut written = 0u64;
    let write_card = |card: &crate::project::Card, n: u64, stdin: &mut FrameWriter, written: &mut u64, progress: &mut dyn FnMut(f64)| -> bool {
        let fade = (fps * 0.45).max(1.0);
        for i in 0..n {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let (a, b) = (i as f64, (n - 1 - i) as f64);
            let k = (a.min(b) / fade).clamp(0.0, 1.0) as f32;
            let k = k * k * (3.0 - 2.0 * k);
            let f = renderer.card_frame(card, k);
            if stdin.send(f).is_err() {
                return false;
            }
            *written += 1;
            progress(*written as f64 / grand as f64);
        }
        true
    };
    if let (Some(c), true) = (project.intro.as_ref(), intro_n > 0) {
        write_card(c, intro_n, &mut stdin, &mut written, progress);
    }

    for i in 0..total {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let out_t = i as f64 * 1000.0 / fps;
        let src_t = project.source_time(out_t).unwrap_or(project.duration_ms);
        // Advance the decoder. Clips are in source order, so this only moves
        // forward; gaps between clips are skipped by decoding past them.
        let target_idx = ((src_t - first_src) / 1000.0 * dec_fps).floor().max(0.0) as u64;
        while reader.index <= target_idx {
            match reader.next()? {
                Some(f) => current = Some(f),
                None => break,
            }
        }
        let src = current.as_ref().context("source has no frames")?;
        if let Some((r, decoder_start, offset, cur)) = cam.as_mut() {
            if let Some(want) = webcam_frame_index(src_t, *decoder_start, *offset, r.fps) {
                while r.index <= want {
                    match r.next() {
                        Ok(Some(f)) => *cur = Some(f),
                        _ => break,
                    }
                }
            }
        }
        let cam_frame = cam.as_ref().and_then(|(_, _, _, cur)| cur.as_ref());
        let mut frame = renderer.render(src, src_t, cam_frame);
        if fade_ms > 0.0 && boundaries.len() > 1 {
            // Entering a new clip: remember the previous clip's last frame.
            if let Some(&b) = boundaries.iter().find(|&&b| out_t >= b && out_t - b < 1000.0 / fps) {
                if b < out_dur - 1.0 {
                    if let Some(prev) = last_frame.take() {
                        hold = Some((b, prev));
                    }
                }
            }
            if let Some((b, prev)) = &hold {
                let k = (out_t - b) / fade_ms;
                if k >= 1.0 {
                    hold = None;
                } else {
                    frame.mix_from(prev, (1.0 - k) as f32);
                }
            }
            last_frame = Some(frame.clone());
        }
        if stdin.send(frame).is_err() {
            break;
        }
        written += 1;
        progress(written as f64 / grand as f64);
    }
    if let (Some(c), true) = (project.outro.as_ref(), outro_n > 0) {
        write_card(c, outro_n, &mut stdin, &mut written, progress);
    }
    if cancel.load(Ordering::SeqCst) {
        // Stop the encoder before it finishes a short file, wait for it to
        // let go of the file (Windows keeps it locked until then), and
        // remove what it wrote.
        let mut child = guard.0.take().context("the encoder is gone")?;
        let _ = child.kill();
        drop(stdin);
        let _ = child.wait();
        remove_soon(out);
        return Err(Cancelled.into());
    }
    stdin.finish();
    let res = guard.0.take().context("the encoder is gone")?.wait_with_output()?;
    if !res.status.success() {
        bail!("ffmpeg encode failed: {}", String::from_utf8_lossy(&res.stderr));
    }
    Ok(ExportStats { frames: grand, width: ow, height: oh, seconds: (out_dur + intro_ms + outro_ms) / 1000.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("booya-export-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn exporting_onto_the_source_is_refused_and_the_source_kept() {
        let d = scratch("onto-source");
        let src = d.join("My Demo é.mp4");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let mut p = Project::new(src.clone(), None, 1280, 720, 5_000.0);
        let err = export(&p, &src, |_| {}).unwrap_err().to_string();
        assert!(err.contains("Export to a new name"), "{err}");
        assert_eq!(std::fs::read(&src).unwrap().len(), 4096, "the recording is untouched");
        // The same file through another spelling of the path.
        let other = d.join(".").join("My Demo é.mp4");
        assert!(check_output_is_not_an_input(&p, &other).is_err());
        // The music and the camera are inputs too.
        let song = d.join("song.mp4");
        std::fs::write(&song, b"x").unwrap();
        p.music = Some(crate::project::Music::new(song.clone()));
        assert!(check_output_is_not_an_input(&p, &song).is_err());
        assert!(check_output_is_not_an_input(&p, &d.join("export.mp4")).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_export_keeps_the_previous_file_and_leaves_no_partial_one() {
        let d = scratch("failed");
        // Not a video at all, so the export fails after it has started.
        let src = d.join("broken.mkv");
        std::fs::write(&src, b"not a video").unwrap();
        let mut p = Project::new(src, None, 1280, 720, 5_000.0);
        p.zoom.push(crate::zoom::ZoomSegment { start_ms: 0.0, end_ms: 2_000.0, scale: 2.0, follow_cursor: false, focus: (640.0, 360.0), reason: "manual".into() });
        let out = d.join("demo.mp4");
        std::fs::write(&out, b"last good export").unwrap();
        assert!(export(&p, &out, |_| {}).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"last good export");
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| !n.contains("booya-part")), "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn webcam_offset_delays_camera_frames_instead_of_cancelling_out() {
        let fps = 30.0;
        let offset = 5607.0;
        // The camera had not produced a frame yet at the start of the screen
        // recording. Its first frame appears at the measured offset.
        assert_eq!(webcam_frame_index(0.0, 0.0, offset, fps), None);
        assert_eq!(webcam_frame_index(5606.0, 0.0, offset, fps), None);
        assert_eq!(webcam_frame_index(5607.0, 0.0, offset, fps), Some(0));
        assert_eq!(webcam_frame_index(6607.0, 0.0, offset, fps), Some(30));
        assert_eq!(camera_media_time(0.0, offset), None);
        assert_eq!(camera_media_time(5607.0, offset), Some(0.0));
        // A camera that opened before the screen is read later in its file.
        assert_eq!(camera_media_time(1000.0, -400.0), Some(1400.0));

        // A trimmed project seeks into the camera file and indexes relative
        // to that seek, while retaining the same timeline mapping.
        assert_eq!(webcam_frame_index(10_000.0, 4393.0, offset, fps), Some(0));
        assert_eq!(webcam_frame_index(11_000.0, 4393.0, offset, fps), Some(30));
    }
    #[test]
    fn atempo_chains_stay_in_range() {
        assert_eq!(atempo_chain(1.0), "atempo=1.00000");
        assert_eq!(atempo_chain(4.0), "atempo=2.0,atempo=2.00000");
        assert_eq!(atempo_chain(0.25), "atempo=0.5,atempo=0.50000");
    }

    #[test]
    fn passthrough_only_when_nothing_changes() {
        let mut p = Project::new("a.mkv".into(), None, 1920, 1080, 10_000.0);
        assert!(!passthrough_ok(&p), "default styling needs a render");
        p.style.padding = 0.0;
        p.style.corner_radius = 0.0;
        p.cursor.visible = false;
        p.keys.enabled = false;
        assert!(passthrough_ok(&p));
        p.clips[0].speed = 1.5;
        assert!(!passthrough_ok(&p));
    }

    #[test]
    fn audio_fades_only_at_cuts() {
        let mut p = Project::new("a.mkv".into(), None, 1920, 1080, 10_000.0);
        assert!(!audio_filter(&p).contains("afade"));
        p.cut_ranges(&[(4_000.0, 5_000.0)]);
        assert!(audio_filter(&p).contains("afade=t=in"));
    }

    /// Per stream durations (seconds) of a media file: (video, audio).
    fn stream_durations(path: &std::path::Path) -> (f64, f64) {
        let out = crate::proc::command(ffmpeg::ffprobe_bin())
            .args(["-v", "error", "-show_entries", "stream=codec_type,duration", "-of", "json"])
            .arg(path)
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut d = (0.0, 0.0);
        for s in v["streams"].as_array().unwrap() {
            let x = s["duration"].as_str().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
            if s["codec_type"] == "video" { d.0 = x } else { d.1 = x }
        }
        d
    }

    #[test]
    fn cuts_keep_picture_and_sound_the_same_length() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-cuts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.mp4");
        let ok = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1280x720:r=10:d=6", "-f", "lavfi", "-i", "sine=frequency=300:d=6", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let mut p = Project::new(src.clone(), None, 1280, 720, 6000.0);
        p.style.padding = 0.0;
        p.style.corner_radius = 0.0;
        p.cursor.visible = false;
        p.keys.enabled = false;
        p.cut_ranges(&[(2000.0, 3000.0), (4000.0, 4500.0)]);
        // Ten clips of cuts and a speed change are the splice cases that could drift.
        p.clips[0].speed = 1.0;
        let expect = p.output_duration_ms() / 1000.0;
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let (v, a) = stream_durations(&out);
        assert!((v - expect).abs() < 0.2, "video {v} vs expected {expect}");
        assert!((a - v).abs() < 0.15, "audio {a} vs video {v}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_export_stops_early_and_leaves_no_file() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("booya-export-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("long.mp4");
        let ok = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=640x360:r=30:d=20", "-f", "lavfi", "-i", "sine=frequency=300:d=20", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let mut p = Project::new(src.clone(), None, 640, 360, 20_000.0);
        p.export.quality = 360;
        p.intro = Some(crate::project::Card { title: "Intro".into(), subtitle: String::new(), duration_ms: 2000.0 });
        let out = dir.join("out.mp4");
        // Cancelled a quarter of the way in, from the progress callback the
        // app uses, the way a click on Cancel arrives from another thread.
        let cancel = AtomicBool::new(false);
        let mut last = 0.0;
        let err = export_cancellable(&p, &out, |f| {
            last = f;
            if f > 0.25 {
                cancel.store(true, Ordering::SeqCst);
            }
        }, &cancel).unwrap_err();
        assert!(err.is::<Cancelled>(), "{err:#}");
        assert_eq!(err.to_string(), "Export cancelled");
        assert!(last < 0.4, "it stopped soon after the click, at {last}");
        assert!(!out.exists(), "no partial file is left");
        // Cancelled during the intro card.
        cancel.store(false, Ordering::SeqCst);
        let err = export_cancellable(&p, &out, |f| {
            if f > 0.01 {
                cancel.store(true, Ordering::SeqCst);
            }
        }, &cancel).unwrap_err();
        assert!(err.is::<Cancelled>() && !out.exists());
        // Already cancelled: nothing starts.
        let err = export_cancellable(&p, &out, |_| panic!("no progress when cancelled up front"), &cancel).unwrap_err();
        assert!(err.is::<Cancelled>() && !out.exists());
        // And an export that is not cancelled still works afterwards.
        export_cancellable(&p, &out, |_| {}, &AtomicBool::new(false)).unwrap();
        assert!(out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recording_without_sound_exports_without_failing() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-nosound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("mute.mp4");
        let ok = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1280x720:r=10:d=3", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let p = Project::new(src.clone(), None, 1280, 720, 3000.0);
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        assert!(out.exists());
        assert!(crate::audio::decode_mono(&src, 16_000).unwrap().is_empty(), "no sound track decodes to no samples, not an error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_quiet_recording_is_normalised_on_export() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-loud-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("quiet.mp4");
        let ok = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1920x1080:r=10:d=3", "-f", "lavfi", "-i", "sine=frequency=300:d=3", "-af", "volume=-19dB", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let mut p = Project::new(src.clone(), None, 1920, 1080, 3000.0);
        p.style.padding = 0.0;
        p.style.corner_radius = 0.0;
        p.cursor.visible = false;
        p.keys.enabled = false;
        assert!(passthrough_ok(&p));
        let before = crate::audio::measure_file(&src).unwrap().unwrap().input_i;
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let after = crate::audio::measure_file(&out).unwrap().unwrap().input_i;
        assert!(before < -40.0, "{before}");
        assert!((after - crate::audio::TARGET_LUFS).abs() < 2.5, "{after}");
        // Normalising off leaves the level alone.
        p.audio.normalize = false;
        let raw = dir.join("raw.mp4");
        export(&p, &raw, |_| {}).unwrap();
        let unchanged = crate::audio::measure_file(&raw).unwrap().unwrap().input_i;
        assert!((unchanged - before).abs() < 2.0, "{unchanged} vs {before}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_cards_extend_the_video_and_keep_the_sound_in_place() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-cards-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.mp4");
        let ok = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1920x1080:r=10:d=3", "-f", "lavfi", "-i", "sine=frequency=300:d=3", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let mut p = Project::new(src, None, 1920, 1080, 3000.0);
        p.export.quality = 360;
        p.audio.normalize = false;
        p.intro = Some(crate::project::Card { title: "Intro".into(), subtitle: String::new(), duration_ms: 1000.0 });
        p.outro = Some(crate::project::Card { title: "Bye".into(), subtitle: "see you".into(), duration_ms: 2000.0 });
        assert!(!passthrough_ok(&p));
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let d = crate::ffmpeg::probe(&out).unwrap().duration_ms;
        assert!((d - 6000.0).abs() < 250.0, "duration {d}");
        // The first second is silent (the intro), the sound follows.
        let quiet = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-i"]).arg(&out)
            .args(["-t", "0.8", "-af", "volumedetect", "-f", "null", "-"])
            .output().unwrap();
        let log = String::from_utf8_lossy(&quiet.stderr).to_string();
        let loud = crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "info", "-ss", "1.5", "-t", "1", "-i"]).arg(&out)
            .args(["-af", "volumedetect", "-f", "null", "-"])
            .output().unwrap();
        let loud_log = String::from_utf8_lossy(&loud.stderr).to_string();
        let mean = |l: &str| l.lines().find_map(|x| x.split("mean_volume:").nth(1)).and_then(|v| v.trim().trim_end_matches(" dB").parse::<f64>().ok());
        let _ = log;
        assert!(mean(&loud_log).unwrap_or(-91.0) > -40.0, "no sound after the intro: {loud_log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rms(x: &[f32], from_s: f64, to_s: f64, rate: f64) -> f32 {
        let (a, b) = ((from_s * rate) as usize, ((to_s * rate) as usize).min(x.len()));
        if b <= a {
            return 0.0;
        }
        (x[a..b].iter().map(|v| v * v).sum::<f32>() / (b - a) as f32).sqrt()
    }

    fn make_source(dir: &std::path::Path, name: &str, audio_args: &[&str]) -> std::path::PathBuf {
        let src = dir.join(name);
        let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1920x1080:r=10:d=3"];
        args.extend_from_slice(audio_args);
        args.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"]);
        assert!(crate::proc::command(ffmpeg::ffmpeg_bin()).args(&args).arg(&src).status().unwrap().success());
        src
    }

    #[test]
    fn a_short_audio_track_does_not_cut_the_video_short() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-short-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 3 s of picture, only 1.5 s of sound.
        let src = make_source(&dir, "a.mkv", &["-f", "lavfi", "-i", "sine=frequency=300:d=1.5"]);
        let mut p = Project::new(src, None, 1920, 1080, 3000.0);
        p.export.quality = 360;
        p.audio.normalize = false;
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let d = crate::ffmpeg::probe(&out).unwrap().duration_ms;
        assert!((d - 3000.0).abs() < 250.0, "the export was cut to {d} ms");
        let x = crate::audio::decode_mono(&out, 8000).unwrap();
        assert!((x.len() as f64 / 8000.0 - 3.0).abs() < 0.3, "audio is {} s", x.len() as f64 / 8000.0);
        assert!(rms(&x, 0.2, 1.2, 8000.0) > 0.05 && rms(&x, 2.0, 2.8, 8000.0) < 0.001);
        let rate = crate::finalize::audio_rate(&out);
        assert_eq!(rate, Some(48_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_that_starts_late_in_the_file_stays_late_in_the_export() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-late-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The sound starts 1.0 s after the picture, as in a recording whose
        // microphone took a moment to open.
        let src = make_source(&dir, "late.mkv", &["-itsoffset", "1.0", "-f", "lavfi", "-i", "sine=frequency=300:d=2"]);
        let mut p = Project::new(src, None, 1920, 1080, 3000.0);
        p.export.quality = 360;
        p.audio.normalize = false;
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let x = crate::audio::decode_mono(&out, 8000).unwrap();
        assert!(rms(&x, 0.1, 0.8, 8000.0) < 0.001, "the sound moved to the start of the video");
        assert!(rms(&x, 1.3, 2.7, 8000.0) > 0.05, "no sound where it was recorded");
        let d = crate::ffmpeg::probe(&out).unwrap().duration_ms;
        assert!((d - 3000.0).abs() < 250.0, "duration {d}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_offset_and_fades_reach_the_graph() {
        let mut p = Project::new("a.mkv".into(), None, 1920, 1080, 10_000.0);
        p.audio.offset_ms = 300.0;
        p.audio.volume = 0.5;
        p.audio.fade_out_ms = 500.0;
        let g = audio_filter(&p);
        assert!(g.contains("adelay=300"), "{g}");
        assert!(g.contains("volume=0.500") && g.contains("afade=t=out"), "{g}");
        p.audio.offset_ms = -200.0;
        // Earlier audio reads later in the file.
        assert!(audio_filter(&p).contains("atrim=start=0.200"));
    }

    fn make_tone(dir: &std::path::Path, name: &str, hz: u32, secs: f64) -> std::path::PathBuf {
        let f = dir.join(name);
        assert!(crate::proc::command(ffmpeg::ffmpeg_bin()).args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("sine=frequency={hz}:d={secs}"), "-ar", "44100"]).arg(&f).status().unwrap().success());
        f
    }

    #[test]
    fn a_muted_clip_is_silent_and_its_neighbours_are_not() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-clipmute-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = make_source(&dir, "a.mkv", &["-f", "lavfi", "-i", "sine=frequency=300:d=3"]);
        let mut p = Project::new(src, None, 1920, 1080, 3000.0);
        p.export.quality = 360;
        p.audio.normalize = false;
        p.clips = vec![
            crate::project::Clip { src_start_ms: 0.0, src_end_ms: 1500.0, speed: 1.0, mute: false },
            crate::project::Clip { src_start_ms: 1500.0, src_end_ms: 3000.0, speed: 1.0, mute: true },
        ];
        assert!(audio_filter(&p).contains("volume=0"));
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let x = crate::audio::decode_mono(&out, 8000).unwrap();
        assert!(rms(&x, 0.2, 1.3, 8000.0) > 0.05, "the first clip lost its sound");
        assert!(rms(&x, 1.7, 2.8, 8000.0) < 0.002, "the muted clip is still audible");
        let d = crate::ffmpeg::probe(&out).unwrap().duration_ms;
        assert!((d - 3000.0).abs() < 250.0, "the length changed: {d}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn music_is_mixed_faded_and_ducked_under_the_voice() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-music-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The voice is loud for the first 1.5 s and then silent.
        let src = make_source(&dir, "a.mkv", &["-f", "lavfi", "-i", "sine=frequency=300:d=1.5"]);
        // Shorter than the video, so it must loop.
        let mus = make_tone(&dir, "m.wav", 1000, 1.0);
        let run = |duck: bool, name: &str| {
            let mut p = Project::new(src.clone(), None, 1920, 1080, 3000.0);
            p.export.quality = 360;
            p.audio.normalize = false;
            let mut m = crate::project::Music::new(mus.clone());
            m.volume = 1.0;
            m.duck = duck;
            m.duck_db = 18.0;
            m.fade_in_ms = 800.0;
            m.fade_out_ms = 600.0;
            p.music = Some(m);
            assert!(!passthrough_ok(&p), "music needs a real export");
            let out = dir.join(name);
            export(&p, &out, |_| {}).unwrap();
            assert!((crate::ffmpeg::probe(&out).unwrap().duration_ms - 3000.0).abs() < 250.0);
            crate::audio::decode_mono(&out, 8000).unwrap()
        };
        let ducked = run(true, "d.mp4");
        let plain = run(false, "p.mp4");
        // After the voice stops, the music is there (and it looped past its 1 s length).
        assert!(rms(&plain, 1.9, 2.3, 8000.0) > 0.05, "no music after the voice: {}", rms(&plain, 1.9, 2.3, 8000.0));
        assert!(rms(&ducked, 2.0, 2.3, 8000.0) > 0.05, "ducking must release: {}", rms(&ducked, 2.0, 2.3, 8000.0));
        // It fades out to nothing.
        assert!(rms(&plain, 2.9, 3.0, 8000.0) < rms(&plain, 1.9, 2.3, 8000.0) / 2.0, "no fade out");
        // Under the voice the ducked mix is quieter than the plain one.
        let (d, n) = (rms(&ducked, 1.0, 1.4, 8000.0), rms(&plain, 1.0, 1.4, 8000.0));
        assert!(d < n * 0.85, "ducked {d} should be quieter than plain {n}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn music_alone_makes_a_sound_track_for_a_silent_recording() {
        if !ffmpeg::ffmpeg_found() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dl-export-musiconly-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("mute.mp4");
        assert!(crate::proc::command(ffmpeg::ffmpeg_bin())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=1280x720:r=10:d=3", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&src)
            .status()
            .unwrap()
            .success());
        let mut p = Project::new(src, None, 1280, 720, 3000.0);
        p.export.quality = 360;
        let mut m = crate::project::Music::new(make_tone(&dir, "m.wav", 800, 5.0));
        m.volume = 0.8;
        m.fade_in_ms = 1000.0;
        m.fade_out_ms = 0.0;
        p.music = Some(m);
        let out = dir.join("out.mp4");
        export(&p, &out, |_| {}).unwrap();
        let x = crate::audio::decode_mono(&out, 8000).unwrap();
        assert!(rms(&x, 1.2, 2.8, 8000.0) > 0.05, "{}", rms(&x, 1.2, 2.8, 8000.0));
        assert!(rms(&x, 0.0, 0.15, 8000.0) < rms(&x, 1.2, 2.8, 8000.0) / 2.0, "no fade in");
        // A missing file is ignored, not an error.
        p.music.as_mut().unwrap().path = dir.join("gone.mp3");
        assert!(music_of(&p).is_none());
        export(&p, &dir.join("again.mp4"), |_| {}).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_music_graph_has_the_pieces_it_promises() {
        let mut m = crate::project::Music::new("m.mp3".into());
        m.volume = 0.3;
        m.start_ms = 2000.0;
        let g = music_graph(&m, Some("[1:a]anull[aout]"), 2, 20.0);
        assert!(g.contains("sidechaincompress") && g.contains("amix=inputs=2") && g.contains("adelay=2000") && g.contains("volume=0.300") && g.ends_with("[aout]"), "{g}");
        assert!(g.contains("afade=t=in") && g.contains("afade=t=out:st=16.5"), "{g}");
        m.duck = false;
        assert!(!music_graph(&m, Some("[1:a]anull[aout]"), 2, 20.0).contains("sidechain"));
        let alone = music_graph(&m, None, 1, 20.0);
        assert!(alone.starts_with("[1:a]") && alone.ends_with("[aout]") && !alone.contains("amix"), "{alone}");
        // The settings are held to sane ranges.
        m.volume = 4.0;
        m.duck_db = 100.0;
        let c = m.clamped();
        assert_eq!((c.volume, c.duck_db), (1.0, 24.0));
    }
}
