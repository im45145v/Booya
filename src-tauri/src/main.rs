//! Booya desktop app. The web UI is only a control surface: every preview
//! frame is rendered by `booya_core::render::Renderer`, the same code the
//! exporter runs, and shipped to the UI as a PNG.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use base64::Engine;
use booya_ai::providers::{self, CloudConfig, Provider, Task};
use booya_ai::{docs, llm::Llm, models, pipeline};
use booya_core::captions::{self, AutoCutOptions};
use booya_core::capture::{self, CaptureTarget, RecordOptions, RecordingSession};
use booya_core::preset::{self, Preset};
use booya_core::project::Project;
use booya_core::render::Renderer;
use booya_core::shortcuts;
use booya_core::{export, new_project, zoom, EventLog, ZoomSegment};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{Emitter, Manager};

mod keys;
use tauri_plugin_dialog::DialogExt;

// Only one slot exists, for the whole app, so the size difference costs nothing.
#[allow(clippy::large_enum_variant)]
enum RecSlot {
    Starting,
    Running(RecordingSession),
}

/// (project key, width, height, renderer)
type CachedRenderer = (String, u32, u32, std::sync::Arc<Renderer>);

#[derive(Default)]
struct AppState {
    recording: Mutex<Option<RecSlot>>,
    /// The renderer for the last previewed project and size. Building one
    /// loads the event log and background image, so scrubbing reuses it.
    renderer: Mutex<Option<CachedRenderer>>,
    /// One ffmpeg decoder kept open while the preview plays.
    decoder: Mutex<Option<booya_core::ffmpeg::PreviewDecoder>>,
    /// The camera's decoder, kept open for the same reason. Opening it per
    /// frame made the bubble lag the screen and the voice.
    cam_decoder: Mutex<Option<booya_core::ffmpeg::PreviewDecoder>>,
    /// Files the user picked in a native dialog this session. Commands that
    /// write files only write to these paths, so a compromised web view
    /// cannot write anywhere it likes.
    granted: Mutex<HashSet<PathBuf>>,
    /// Microphone level meter (before and during a recording).
    meter: Mutex<Option<booya_core::capture::mics::MicMeter>>,
    /// Sources a proxy is being built for right now.
    proxying: Mutex<HashSet<String>>,
    /// Set to abort the 3-2-1 countdown.
    cancel_countdown: std::sync::atomic::AtomicBool,
    /// Set by the countdown page when it has shown its last number.
    countdown_done: std::sync::atomic::AtomicBool,
    /// Auto edit observes cancellation between steps, transcription windows,
    /// and OCR frames. The Transcribe and Blur secrets tools use the same flag,
    /// since only one AI task runs at a time.
    cancel_auto_edit: std::sync::atomic::AtomicBool,
    /// Set by the Cancel button while a video export runs.
    cancel_export: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Model downloads Cancel was pressed for, by model id ("all" for the
    /// recommended set). Checked after every chunk, so a download stops
    /// within a moment and its half written file is deleted.
    cancel_download: Mutex<HashSet<String>>,
    /// Exports running now. Installing an update restarts the app, which
    /// would kill them halfway.
    exports: std::sync::atomic::AtomicUsize,
    /// Set while an update downloads and installs. The install ends with a
    /// restart, so no take or export may start in that window.
    updating: std::sync::atomic::AtomicBool,
}

fn cache_dir(app: &tauri::AppHandle) -> PathBuf {
    app.path().app_cache_dir().unwrap_or_else(|_| std::env::temp_dir().join("booya-cache"))
}

fn grant(app: &tauri::AppHandle, p: &Path) {
    app.state::<AppState>().granted.lock().unwrap_or_else(|p| p.into_inner()).insert(p.to_path_buf());
}

/// Allow a write only to a path picked in a dialog, with an allowed extension.
fn check_write(app: &tauri::AppHandle, path: &str, exts: &[&str]) -> R<PathBuf> {
    let p = PathBuf::from(path);
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !exts.contains(&ext.as_str()) {
        return Err(format!("Booya only writes {} files here", exts.join(", ")));
    }
    if !app.state::<AppState>().granted.lock().unwrap_or_else(|p| p.into_inner()).contains(&p) {
        return Err("Pick the file with the Save dialog first".into());
    }
    Ok(p)
}

/// Native save dialog run from Rust. The chosen path is remembered so the
/// matching write command accepts it.
#[tauri::command]
async fn pick_save(app: tauri::AppHandle, default_path: Option<String>, name: String, extensions: Vec<String>,
) -> R<Option<String>> {
    let a2 = app.clone();
    blocking(move || {
        let exts: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
        let mut d = a2.dialog().file().add_filter(&name, &exts);
        if let Some(dp) = default_path.filter(|d| !d.is_empty()) {
            let dp = PathBuf::from(dp);
            if let Some(dir) = dp.parent().filter(|d| d.is_dir()) {
                d = d.set_directory(dir);
            }
            if let Some(f) = dp.file_name() {
                d = d.set_file_name(f.to_string_lossy());
            }
        }
        let Some(fp) = d.blocking_save_file() else { return Ok(None);
        };
        let mut p = fp.into_path().map_err(e)?;
        if p.extension().is_none() {
            if let Some(x) = extensions.first() {
                p.set_extension(x);
            }
        }
        grant(&a2, &p);
        Ok(Some(p.to_string_lossy().to_string()))
    })
    .await
}

/// Native open dialog run from Rust.
#[tauri::command]
async fn pick_open(app: tauri::AppHandle, name: String, extensions: Vec<String>,
) -> R<Option<String>> {
    let a2 = app.clone();
    blocking(move || {
        let exts: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
        let Some(fp) = a2.dialog().file().add_filter(&name, &exts).blocking_pick_file() else { return Ok(None);
        };
        let p = fp.into_path().map_err(e)?;
        grant(&a2, &p);
        Ok(Some(p.to_string_lossy().to_string()))
    })
    .await
}

type R<T> = Result<T, String>;
fn e<E: std::fmt::Display>(err: E) -> String {
    format!("{err:#}")
}

#[tauri::command]
fn open_recording(video: String, events: Option<String>) -> R<Project> {
    // A recording folder with an autosaved edit opens that edit.
    let v = PathBuf::from(&video);
    if let Some(dir) = v.parent().filter(|d| booya_core::bundle::is_bundle(d)) {
        if let Ok(o) = booya_core::bundle::open(dir) {
            if o.project.source == v && o.missing.is_empty() {
                return Ok(o.project);
            }
        }
    }
    new_project(&PathBuf::from(video), events.filter(|s| !s.is_empty()).map(PathBuf::from).as_deref(),
    ).map_err(e)
}

#[tauri::command]
fn load_project(app: tauri::AppHandle, path: String) -> R<Project> {
    let p = PathBuf::from(path);
    let pr = Project::load(&p).map_err(e)?;
    // Saving back over the project the user opened is allowed.
    grant(&app, &p);
    Ok(pr)
}

#[tauri::command]
fn save_project(app: tauri::AppHandle, path: String, project: Project) -> R<()> {
    let p = check_write(&app, &path, &["json"])?;
    project.save(&p).map_err(e)
}

// ---------- Project folders, recent projects, autosave ----------

#[derive(serde::Serialize)]
struct OpenedProject {
    project: Project,
    /// The path to save back to: the project folder, or the loose .json file.
    path: String,
    missing: Vec<booya_core::bundle::Missing>,
    /// Edits autosaved after the last Save, when the app closed before saving.
    recovered: Option<Project>,
}

const AUTOSAVE: &str = "project.autosave.json";

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct RecentProject {
    path: String,
    opened: u64,
}

fn recent_projects_path(app: &tauri::AppHandle) -> PathBuf {
    app.path().app_data_dir().unwrap_or_else(|_| PathBuf::from(".")).join("recent-projects.json")
}

fn read_recent(app: &tauri::AppHandle) -> Vec<RecentProject> {
    std::fs::read_to_string(recent_projects_path(app)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn touch_recent(app: &tauri::AppHandle, path: &str) {
    let mut list = read_recent(app);
    list.retain(|r| r.path != path);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    list.insert(0, RecentProject { path: path.to_string(), opened: now,
        },
    );
    list.truncate(12);
    let f = recent_projects_path(app);
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = booya_core::fsutil::write_atomic(&f, serde_json::to_string(&list).unwrap_or_default().as_bytes());
}

/// The recent projects that are still there, newest first.
#[tauri::command]
fn recent_projects(app: tauri::AppHandle) -> Vec<serde_json::Value> {
    read_recent(&app)
        .into_iter()
        .map(|r| {
            let p = PathBuf::from(&r.path);
            let exists = p.exists();
            let name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| r.path.clone());
            let folder = p.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
            serde_json::json!({ "path": r.path, "name": name, "folder": folder, "opened": r.opened, "exists": exists })
        })
        .collect()
}

#[tauri::command]
fn forget_recent(app: tauri::AppHandle, path: String) {
    let mut list = read_recent(&app);
    list.retain(|r| r.path != path);
    let _ = booya_core::fsutil::write_atomic(&recent_projects_path(&app), serde_json::to_string(&list).unwrap_or_default().as_bytes());
}

/// Open a project folder, its project.json, or an older loose project file.
#[tauri::command]
async fn open_project(app: tauri::AppHandle, path: String) -> R<OpenedProject> {
    blocking(move || {
        let p = PathBuf::from(&path);
        let o = booya_core::bundle::open(&p).map_err(e)?;
        let target = booya_core::bundle::bundle_dir_of(&p).unwrap_or(p);
        grant(&app, &target);
        let path = target.to_string_lossy().to_string();
        touch_recent(&app, &path);
        // Unsaved edits left by a crash or a quit are offered back, only if newer than the save.
        let recovered = booya_core::bundle::bundle_dir_of(&target).and_then(|d| {
            let (a, m) = (d.join(AUTOSAVE), d.join(booya_core::bundle::MANIFEST));
            let newer = std::fs::metadata(&a).and_then(|x| x.modified()).ok()? > std::fs::metadata(&m).and_then(|x| x.modified()).ok()?;
            let r = booya_core::bundle::open(&a).ok().filter(|r| newer && r.project != o.project)?;
            Some(r.project)
        });
        Ok(OpenedProject { project: o.project, path, missing: o.missing, recovered,
        })
    })
    .await
}

/// Choose a project folder to open.
#[tauri::command]
async fn pick_folder(app: tauri::AppHandle) -> R<Option<String>> {
    let a2 = app.clone();
    blocking(move || {
        let Some(fp) = a2.dialog().file().blocking_pick_folder() else { return Ok(None);
        };
        let p = fp.into_path().map_err(e)?;
        grant(&a2, &p);
        Ok(Some(p.to_string_lossy().to_string()))
    })
    .await
}

/// Save the project as a folder (media copied in). Returns the project with
/// its paths now inside the folder.
#[tauri::command]
async fn save_project_bundle(app: tauri::AppHandle, path: String, project: Project) -> R<Project> {
    let p = check_write(&app, &path, &["booya"])?;
    let a2 = app.clone();
    blocking(move || {
        let saved = booya_core::bundle::save_bundle(&project, &p).map_err(e)?;
        let _ = std::fs::remove_file(p.join(AUTOSAVE));
        grant(&a2, &p);
        touch_recent(&a2, &p.to_string_lossy());
        Ok(saved)
    })
    .await
}

/// Write a second copy of the project as a new folder and keep editing the first.
#[tauri::command]
async fn duplicate_project(app: tauri::AppHandle, path: String, project: Project) -> R<String> {
    let p = check_write(&app, &path, &["booya"])?;
    let a2 = app.clone();
    blocking(move || {
        booya_core::bundle::save_bundle(&project, &p).map_err(e)?;
        touch_recent(&a2, &p.to_string_lossy());
        Ok(p.to_string_lossy().to_string())
    })
    .await
}

/// Save quietly in the background. A project the user already saved goes
/// back to its own place; a fresh recording is saved in its recording folder,
/// so closing the app never loses the edit. Returns where it saved, if it did.
#[tauri::command]
async fn autosave_project(app: tauri::AppHandle, path: Option<String>, project: Project,
) -> R<Option<String>> {
    blocking(move || {
        if let Some(path) = path {
            let p = PathBuf::from(&path);
            if !app.state::<AppState>().granted.lock().unwrap_or_else(|p| p.into_inner()).contains(&p) {
                return Ok(None);
            }
            // The user's own project is never overwritten in the background:
            // the edits go beside it, and are offered back if the app dies.
            if !booya_core::bundle::is_bundle(&p) {
                return Ok(None);
            }
            project.save(&p.join(AUTOSAVE)).map_err(e)?;
            return Ok(Some(path));
        }
        let root = recordings_dir(&app)?.canonicalize().map_err(e)?;
        let Some(dir) = project.source.parent().and_then(|d| d.canonicalize().ok()) else { return Ok(None);
        };
        if dir.parent() != Some(root.as_path()) || !dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("recording-")) {
            return Ok(None);
        }
        booya_core::bundle::save_bundle(&project, &dir).map_err(e)?;
        Ok(Some(dir.to_string_lossy().to_string()))
    })
    .await
}

/// Throw away the autosaved edits of a project folder (the user chose not to restore them).
#[tauri::command]
fn discard_autosave(app: tauri::AppHandle, path: String) {
    let p = PathBuf::from(path);
    if app.state::<AppState>().granted.lock().unwrap_or_else(|p| p.into_inner()).contains(&p) {
        let _ = std::fs::remove_file(p.join(AUTOSAVE));
    }
}

/// Point a missing file of a project at where it is now. The folder it was
/// found in is searched for the other missing files too.
#[tauri::command]
fn relocate_media(mut project: Project, field: String, path: String) -> R<serde_json::Value> {
    let to = PathBuf::from(path);
    booya_core::bundle::relocate(&mut project, &field, &to).map_err(e)?;
    booya_core::bundle::relocate_siblings(&mut project, &to);
    let missing = booya_core::bundle::missing(&project);
    Ok(serde_json::json!({ "project": project, "missing": missing }))
}

#[tauri::command]
fn regenerate_zoom(project: Project) -> R<Vec<ZoomSegment>> {
    let Some(ev) = &project.events else { return Ok(vec![]);
    };
    let log = EventLog::load(ev).map_err(e)?;
    Ok(zoom::generate_zoom_segments(&log, project.duration_ms, &project.zoom_config.to_config(),
    ))
}

/// What the keystroke overlay shows and when, for the timeline's key lane.
#[tauri::command]
fn key_track(project: Project) -> R<Vec<booya_core::render::KeyLabel>> {
    let Some(ev) = &project.events else { return Ok(vec![]);
    };
    let log = EventLog::load(ev).map_err(e)?;
    Ok(booya_core::render::build_key_labels(&log, &project.keys))
}

/// Render one preview frame at output time `out_ms`. Returns a data URL.
#[tauri::command]
async fn preview(app: tauri::AppHandle, project: Project, out_ms: f64, short_side: u32, playing: Option<bool>,
) -> R<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (w, h) = project.export.aspect.size(short_side);
        let key = serde_json::to_string(&project).map_err(e)?;
        let state = app.state::<AppState>();
        let cached = state.renderer.lock().unwrap_or_else(|p| p.into_inner()).as_ref().filter(|c| c.0 == key && c.1 == w && c.2 == h).map(|c| c.3.clone());
        let r = match cached {
            Some(r) => r,
            None => {
                let r = std::sync::Arc::new(export::make_renderer(&project, w, h).map_err(e)?);
                *state.renderer.lock().unwrap_or_else(|p| p.into_inner()) = Some((key, w, h, r.clone()));
                r
            }
        };
        // Never ask for a frame past the last one; the decoder would fail there.
        let src_t = project.source_time(out_ms).unwrap_or(project.duration_ms).min((project.duration_ms - 40.0).max(0.0));
        let (dw, dh) = r.decode_size();
        // The editor decodes the 720p proxy when it is ready and big enough.
        let decode_path = booya_core::proxy::existing(&cache_dir(&app), &project.source)
            .filter(|_| {
                booya_core::proxy::fits(booya_core::proxy::proxy_size(project.source_width, project.source_height), (dw, dh),
                )
            })
            .unwrap_or_else(|| project.source.clone());
        let src = {
            let mut dec = state.decoder.lock().unwrap_or_else(|p| p.into_inner());
            if !dec.as_ref().is_some_and(|d| d.matches(&decode_path, dw, dh)) {
                *dec = Some(booya_core::ffmpeg::PreviewDecoder::new(&decode_path, dw, dh,
                ));
            }
            dec.as_mut().unwrap().frame(src_t, playing.unwrap_or(false)).map_err(e)?
        };
        let cam = {
            let mut slot = state.cam_decoder.lock().unwrap_or_else(|p| p.into_inner());
            export::preview_cam(&r, &project, src_t, playing.unwrap_or(false), &mut slot)
        };
        let frame = r.render(&src, src_t, cam.as_ref());
        let png = frame.encode_png().map_err(e)?;
        Ok(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)))
    })
    .await
    .map_err(e)?
}

/// Counts an export as running for as long as it lives.
struct ExportBusy(tauri::AppHandle);
impl ExportBusy {
    /// Fails while an update is installing. The count goes up before the
    /// flag is read, and `install_update` sets the flag before it reads the
    /// count, so one of the two always sees the other.
    fn new(app: &tauri::AppHandle) -> R<Self> {
        let state = app.state::<AppState>();
        state.exports.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let busy = Self(app.clone());
        if state.updating.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(UPDATING_MSG.into());
        }
        Ok(busy)
    }
}
impl Drop for ExportBusy {
    fn drop(&mut self) {
        self.0.state::<AppState>().exports.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tauri::command]
async fn export_video(app: tauri::AppHandle, project: Project, out: String) -> R<String> {
    check_write(&app, &out, &["mp4", "gif", "webm"])?;
    let _busy = ExportBusy::new(&app)?;
    let cancel = app.state::<AppState>().cancel_export.clone();
    cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    tauri::async_runtime::spawn_blocking(move || {
        let st = export::export_cancellable(&project, &PathBuf::from(&out), |p| {
            let _ = app.emit("export-progress", p);
        }, &cancel)
        .map_err(e)?;
        Ok(format!("{out} ({}x{}, {:.1}s)", st.width, st.height, st.seconds))
    })
    .await
    .map_err(e)?
}

/// Project or video passed on the command line, e.g. `booya-app demo.booya.json`.
#[tauri::command]
fn initial_project(app: tauri::AppHandle) -> R<Option<serde_json::Value>> {
    let Some(arg) = std::env::args().nth(1) else { return Ok(None);
    };
    let path = PathBuf::from(arg);
    if path.extension().is_some_and(|e| e == "json") {
        let p = Project::load(&path).map_err(e)?;
        grant(&app, &path);
        Ok(Some(serde_json::json!({ "project": p, "path": path })))
    } else {
        let p = new_project(&path, None).map_err(e)?;
        Ok(Some(serde_json::json!({ "project": p, "path": null })))
    }
}

#[tauri::command]
fn list_presets() -> serde_json::Value {
    let builtin = preset::builtin_presets();
    let user: Vec<preset::Preset> = preset::list_presets().into_iter().filter_map(|n| preset::load_preset(&n).ok()).collect();
    serde_json::json!({ "builtin": builtin, "user": user })
}

#[tauri::command]
fn save_preset(name: String, project: Project) -> R<()> {
    preset::save_preset(&Preset::from_project(&name, &project)).map(|_| ()).map_err(e)
}

#[tauri::command]
fn apply_preset(name: String, mut project: Project) -> R<Project> {
    preset::load_preset(&name).map_err(e)?.apply(&mut project);
    Ok(project)
}

// Recording commands are async and do their work on a blocking thread, so a
// slow or stuck ffmpeg can never freeze the window.
// A Tauri command's arguments are the names the window sends, so they stay flat.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn start_recording(
    app: tauri::AppHandle,
    target: CaptureTarget,
    mic: bool,
    system_audio: bool,
    keys: Option<booya_core::input::KeyLogging>,
    webcam: Option<bool>,
    mic_device: Option<String>,
    max_height: Option<u32>,
    countdown: Option<u32>,
) -> R<Vec<String>> {
    let keys = keys.unwrap_or_default();
    let webcam = webcam.unwrap_or(false);
    {
        let state = app.state::<AppState>();
        let mut slot = state.recording.lock().unwrap_or_else(|p| p.into_inner());
        // Checked under the slot lock. `install_update` sets the flag first
        // and then takes this lock, so it either sees this take or this take
        // sees the flag.
        if state.updating.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(UPDATING_MSG.into());
        }
        match &*slot {
            Some(RecSlot::Starting) => return Err("Recording is already starting".into()),
            Some(RecSlot::Running(_)) => return Err("Already recording".into()),
            None => *slot = Some(RecSlot::Starting),
        }
        state.cancel_countdown.store(false, std::sync::atomic::Ordering::SeqCst);
        state.countdown_done.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    let fail_reset = |app: &tauri::AppHandle| {
        *app.state::<AppState>().recording.lock().unwrap_or_else(|p| p.into_inner()) = None;
    };
    // Recordings go to Videos/Booya/<timestamp>. The folder is only
    // created once capture really starts (see capture::start).
    let base = recordings_dir(&app)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let out_dir = booya_core::storage::new_recording_dir(&base, stamp);
    let mic_device = mic_device.filter(|m| !m.is_empty());
    // Nothing may hold the microphone when the recorder opens it: stop the
    // level meter here, in Rust, rather than trusting the page to have done it.
    if let Some(mut m) = app.state::<AppState>().meter.lock().unwrap_or_else(|p| p.into_inner()).take() {
        m.stop();
    }
    // Open the screen, microphone and camera first. That is the slow part
    // (several seconds). The countdown and the minimize happen only once
    // frames are actually being written, so the take does not start during
    // the warm-up and the window does not sit there after the countdown.
    let _ = app.emit("rec-phase", "preparing");
    let res = blocking(move || {
        capture::start(&RecordOptions { target, fps: 30, mic, system_audio, out_dir, keys, webcam, mic_device, max_height,
        }).map_err(e)
    }).await;
    let mut session = match res {
        Ok(s) => s,
        Err(err) => {
            fail_reset(&app);
            return Err(err);
        }
    };
    // A 3-2-1 countdown on screen, so there is time to switch to the thing
    // being recorded. Clicking the number cancels it. Capture is already running.
    let secs = countdown.unwrap_or(0).min(10);
    if secs > 0 {
        let _ = app.emit("rec-phase", "countdown");
        let a2 = app.clone();
        let cancelled = blocking(move || Ok(run_countdown(&a2, secs))).await.unwrap_or(true);
        if cancelled {
            let _ = session.discard();
            fail_reset(&app);
            return Err("Recording cancelled".into());
        }
    }
    // The editor leaves immediately. The take's clock starts now, and the
    // warm-up that was recorded while it was still on screen is cut out.
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.minimize();
    }
    session.arm();
    let warnings = session.warnings.clone();
    {
        let state = app.state::<AppState>();
        *state.recording.lock().unwrap_or_else(|p| p.into_inner()) = Some(RecSlot::Running(session));
    }
    if mic {
        watch_mic(app.clone());
    }
    show_indicator(&app);
    Ok(warnings)
}

/// About two seconds after the recording starts, check that the microphone is
/// really delivering sound, and tell the editor (event `rec-mic`) when it is
/// not. Checked again a few times because a device can take a moment to wake.
fn watch_mic(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        for wait in [1800u64, 1500, 2500] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            let st = mic_state_now(&app);
            let Some(st) = st else { return };
            let msg = st.message();
            let _ = app.emit("rec-mic", serde_json::json!({ "state": st, "message": msg }),
            );
            if matches!(st, booya_core::capture::mic::MicState::Ok { .. } | booya_core::capture::mic::MicState::Off) {
                return;
            }
        }
    });
}

fn mic_state_now(app: &tauri::AppHandle) -> Option<booya_core::capture::mic::MicState> {
    let state = app.state::<AppState>();
    let mut slot = state.recording.lock().ok()?;
    match slot.as_mut() {
        Some(RecSlot::Running(s)) => Some(s.mic_status()),
        _ => None,
    }
}

/// What the microphone is doing right now (the editor asks about 2 s in).
#[tauri::command]
fn rec_mic_status(app: tauri::AppHandle) -> serde_json::Value {
    match mic_state_now(&app) {
        Some(st) => serde_json::json!({ "state": st, "message": st.message() }),
        None => serde_json::json!({ "state": { "state": "off" }, "message": null }),
    }
}

/// Show the countdown window and wait. True when the user cancelled.
fn run_countdown(app: &tauri::AppHandle, secs: u32) -> bool {
    use std::sync::atomic::Ordering;
    // A window from an earlier countdown that is still closing would make the
    // build fail and the recording start with no countdown at all.
    if let Some(old) = app.get_webview_window("countdown") {
        let _ = old.close();
        for _ in 0..40 {
            if app.get_webview_window("countdown").is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    let w = tauri::WebviewWindowBuilder::new(app, "countdown", tauri::WebviewUrl::App(format!("countdown.html?n={secs}").into()),
    )
        .title("Booya countdown")
        .inner_size(200.0, 200.0)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .center()
        .content_protected(true)
        .build();
    let Ok(w) = w else { return false };
    let state = app.state::<AppState>();
    // The page reports when its last number has gone, so a slow page load
    // cannot cut the count short. The deadline is only a safety net.
    let end = std::time::Instant::now() + std::time::Duration::from_millis(secs as u64 * 1000 + 5000);
    let mut cancelled = false;
    while std::time::Instant::now() < end {
        if state.cancel_countdown.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if state.countdown_done.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let _ = w.close();
    // Let the window actually disappear before the first frame is captured.
    std::thread::sleep(std::time::Duration::from_millis(350));
    cancelled
}

#[tauri::command]
fn countdown_done(app: tauri::AppHandle) {
    app.state::<AppState>().countdown_done.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[tauri::command]
fn cancel_countdown(app: tauri::AppHandle) {
    app.state::<AppState>().cancel_countdown.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// State for the recording badge: whether recording, paused, and time.
#[tauri::command]
fn rec_status(app: tauri::AppHandle) -> serde_json::Value {
    let state = app.state::<AppState>();
    let mut slot = state.recording.lock().unwrap_or_else(|p| p.into_inner());
    match &mut *slot {
        Some(RecSlot::Running(s)) => serde_json::json!({
            "recording": true, "paused": s.is_paused(),
            "elapsed_ms": s.elapsed().as_millis() as u64, "paused_ms": s.paused().as_millis() as u64,
            "failed": s.failure(),
        }),
        Some(RecSlot::Starting) => serde_json::json!({ "recording": false, "starting": true }),
        None => serde_json::json!({ "recording": false }),
    }
}

/// The badge's Stop button: bring the editor back and let it run the same
/// stop flow as its own Stop button.
#[tauri::command]
fn request_stop(app: tauri::AppHandle) {
    restore_main(&app);
    let _ = app.emit("rec-stop-request", ());
    // A window that was minimized may not have its page awake yet, so the
    // first event can be missed. Ask again while the recording still runs.
    std::thread::spawn(move || {
        for _ in 0..4 {
            std::thread::sleep(std::time::Duration::from_millis(600));
            let running = matches!(&*app.state::<AppState>().recording.lock().unwrap_or_else(|p| p.into_inner()), Some(RecSlot::Running(_)));
            if !running {
                return;
            }
            restore_main(&app);
            let _ = app.emit("rec-stop-request", ());
        }
    });
}

fn restore_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// Stop and throw the recording away.
#[tauri::command]
async fn discard_recording(app: tauri::AppHandle) -> R<()> {
    let s = {
        let state = app.state::<AppState>();
        let mut slot = state.recording.lock().unwrap_or_else(|p| p.into_inner());
        match slot.take() {
            Some(RecSlot::Running(s)) => s,
            other => {
                *slot = other;
                return Err("Not recording".into());
            }
        }
    };
    hide_indicator(&app);
    restore_main(&app);
    let r = blocking(move || s.discard().map_err(e)).await;
    let _ = app.emit("rec-discarded", ());
    r
}

/// Where a new take goes when it is recorded into an existing project.
#[derive(serde::Deserialize)]
struct InsertAt {
    project: Project,
    at_ms: f64,
    /// Set to record over [at_ms, until_ms) instead of inserting.
    until_ms: Option<f64>,
}

/// Stop the recording. Without `insert` the take opens as a new project; with
/// it, the take is spliced into that project and the result is returned.
#[tauri::command]
async fn stop_recording(app: tauri::AppHandle, insert: Option<InsertAt>) -> R<Project> {
    let s = {
        let state = app.state::<AppState>();
        let mut slot = state.recording.lock().unwrap_or_else(|p| p.into_inner());
        match slot.take() {
            Some(RecSlot::Running(s)) => s,
            other => {
                *slot = other;
                return Err("Not recording".into());
            }
        }
    };
    hide_indicator(&app);
    restore_main(&app);
    let app2 = app.clone();
    blocking(move || {
        let rec = s.stop().map_err(e)?;
        if !rec.warnings.is_empty() {
            let _ = app2.emit("rec-warnings", &rec.warnings);
        }
        // The 720p editing proxy is built in the background while the editor opens.
        let proxy_of = |src: PathBuf| {
            let a3 = app2.clone();
            std::thread::spawn(move || {
                let _ = build_proxy(&a3, &src);
            });
        };
        match insert {
            None => {
                proxy_of(rec.video.clone());
                new_project(&rec.video, Some(&rec.events)).map_err(e)
            }
            Some(ins) => {
                let r = booya_core::splice::splice_take(&ins.project, &rec.video, Some(&rec.events), ins.at_ms, ins.until_ms,
                ).map_err(e)?;
                proxy_of(r.video.clone());
                Ok(r.project)
            }
        }
    })
    .await
}

/// Put a video file from disk into a project at `at_ms` (or over [at_ms, until_ms)).
#[tauri::command]
async fn import_clip(app: tauri::AppHandle, project: Project, path: String, at_ms: f64, until_ms: Option<f64>,
) -> R<Project> {
    blocking(move || {
        let r = booya_core::splice::splice_take(&project, &PathBuf::from(path), None, at_ms, until_ms).map_err(e)?;
        let src = r.video.clone();
        std::thread::spawn(move || {
            let _ = build_proxy(&app, &src);
        });
        Ok(r.project)
    })
    .await
}

/// The untouched source frame at `src_ms`, for drawing blur boxes in
/// source pixels.
#[tauri::command]
async fn raw_frame(project: Project, src_ms: f64) -> R<serde_json::Value> {
    blocking(move || {
        let (sw, sh) = (project.source_width, project.source_height);
        let scale = (1280.0 / sw.max(1) as f64).min(1.0);
        let (w, h) = (((sw as f64 * scale) as u32).max(2) & !1, ((sh as f64 * scale) as u32).max(2) & !1);
        let f = booya_core::ffmpeg::frame_at(&project.source, src_ms, w, h).map_err(e)?;
        let png = f.encode_png().map_err(e)?;
        Ok(serde_json::json!({ "url": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)), "w": sw, "h": sh }))
    })
    .await
}

/// Displays and windows the picker can show (names and sizes only, fast).
#[tauri::command]
async fn capture_sources() -> R<serde_json::Value> {
    blocking(|| serde_json::to_value(capture::sources::list_sources().map_err(e)?).map_err(e)).await
}

/// Preview image and app icon for one source, as data URLs. Fetched one at a
/// time by the picker as items scroll into view.
#[tauri::command]
async fn capture_thumb(kind: String, id: String, bundle: String, x: i32, y: i32, w: u32, h: u32,
) -> R<serde_json::Value> {
    blocking(move || {
        let src = capture::sources::SourceInfo { kind, id, title: String::new(), app: String::new(), bundle, x, y, w, h, z: 0,
        };
        let t = capture::sources::thumbnail(&src).map_err(e)?;
        let url = |b: Option<Vec<u8>>| {
            b.map(|b| {
                format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(b))
            })
        };
        Ok(serde_json::json!({ "image": url(t.image), "icon": url(t.icon) }))
    })
    .await
}

/// Screenshot for the visual area picker (data URL plus capture size).
#[tauri::command]
async fn screen_snapshot() -> R<serde_json::Value> {
    blocking(|| {
        let (png, w, h) = capture::screenshot().map_err(e)?;
        Ok(serde_json::json!({ "url": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)), "w": w, "h": h }))
    })
    .await
}

/// Pause or resume. While paused the key hook process is stopped and the
/// paused stretch is cut from the video automatically.
#[tauri::command]
fn pause_recording(app: tauri::AppHandle, paused: Option<bool>) -> R<bool> {
    let state = app.state::<AppState>();
    let mut slot = state.recording.lock().unwrap_or_else(|p| p.into_inner());
    let Some(RecSlot::Running(s)) = &mut *slot else { return Err("Not recording".into());
    };
    let want = paused.unwrap_or(!s.is_paused());
    s.set_paused(want);
    let _ = app.emit("rec-paused", want);
    Ok(want)
}

/// The recording pill: always on top, draggable, left out of the recording
/// (content protected), frosted on macOS. It sits at the top centre of the
/// screen with the cursor on it.
fn show_indicator(app: &tauri::AppHandle) {
    tray_recording(app, true);
    if app.get_webview_window("indicator").is_some() {
        return;
    }
    let w = tauri::WebviewWindowBuilder::new(app, "indicator", tauri::WebviewUrl::App("indicator.html".into()),
    )
        .title("Booya is recording")
        .inner_size(384.0, 52.0)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .focused(false)
        .accept_first_mouse(true)
        .content_protected(true)
        .build();
    if let Ok(w) = w {
        #[cfg(target_os = "macos")]
        {
            use tauri::window::{Effect, EffectState, EffectsBuilder};
            let _ = w.set_effects(EffectsBuilder::new().effect(Effect::HudWindow).state(EffectState::Active).radius(26.0).build(),
            );
        }
        if let Ok(Some(m)) = w.current_monitor().or_else(|_| w.primary_monitor()) {
            let sz = m.size();
            let sf = m.scale_factor();
            let x = m.position().x + ((sz.width as f64 - 384.0 * sf) / 2.0) as i32;
            let y = m.position().y + (18.0 * sf) as i32;
            let _ = w.set_position(tauri::PhysicalPosition::new(x, y));
        }
    }
}

fn hide_indicator(app: &tauri::AppHandle) {
    tray_recording(app, false);
    if let Some(w) = app.get_webview_window("indicator") {
        let _ = w.close();
    }
}

fn recordings_dir(app: &tauri::AppHandle) -> R<PathBuf> {
    Ok(app.path().video_dir().or_else(|_| app.path().home_dir()).map_err(e)?.join("Booya"))
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
struct Settings {
    /// Delete recordings older than this many days at startup. None keeps them.
    retention_days: Option<u32>,
    /// Frosted glass look for the app itself (macOS vibrancy, or a CSS blur elsewhere).
    glass_ui: bool,
    /// Show Booya in the menu bar (macOS) or the system tray (Windows).
    menu_bar: bool,
    /// Shortcut overrides by action id. Missing means the default.
    shortcuts: booya_core::shortcuts::Bindings,
}

impl Default for Settings {
    fn default() -> Self {
        Self { retention_days: None, glass_ui: false, menu_bar: true, shortcuts: Default::default(),
        }
    }
}

fn settings_path() -> PathBuf {
    booya_core::preset::presets_dir().parent().map(|p| p.join("settings.json")).unwrap_or_else(|| "settings.json".into())
}

fn load_settings() -> Settings {
    let mut st: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    // A hand edited file must not break startup or register bad keys.
    st.shortcuts = booya_core::shortcuts::sanitize(&st.shortcuts);
    st
}

fn save_settings(st: &Settings) -> R<()> {
    let p = settings_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(e)?;
    }
    // A full disk must not wipe every setting: replace the file only once
    // the new one is written.
    booya_core::fsutil::write_atomic(&p, serde_json::to_string_pretty(st).map_err(e)?.as_bytes()).map_err(e)?;
    Ok(())
}

#[tauri::command]
fn get_settings() -> Settings {
    load_settings()
}

#[tauri::command]
fn set_retention(app: tauri::AppHandle, days: Option<u32>) -> R<usize> {
    // Saving a shorter limit deletes old recordings right away.
    not_while_recording(&app)?;
    let mut st = load_settings();
    st.retention_days = days.filter(|d| *d > 0);
    save_settings(&st)?;
    Ok(apply_retention(&app))
}

/// Remember the glass look choice. The native effect is applied separately
/// (`glass_native`), because Reduce Transparency can pause it without
/// changing the choice.
#[tauri::command]
fn set_glass_ui(enabled: bool) -> R<()> {
    let mut st = load_settings();
    st.glass_ui = enabled;
    save_settings(&st)
}

/// Turn the macOS vibrancy behind the editor on or off. Other platforms use
/// the CSS fallback only, so this does nothing there.
#[tauri::command]
fn glass_native(app: tauri::AppHandle, on: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        use tauri::window::{Effect, EffectState, EffectsBuilder};
        if let Some(w) = app.get_webview_window("main") {
            let r = if on {
                w.set_effects(EffectsBuilder::new().effect(Effect::Sidebar).state(EffectState::FollowsWindowActiveState).build(),
                )
            } else {
                w.set_effects(Option::<tauri::utils::config::WindowEffectsConfig>::None)
            };
            return on && r.is_ok();
        }
    }
    let _ = (&app, on);
    false
}

/// Is the system "Reduce transparency" setting on? Only macOS exposes it
/// outside the web view; elsewhere the web view's own media query is used.
#[tauri::command]
fn os_reduce_transparency() -> bool {
    #[cfg(target_os = "macos")]
    {
        return booya_core::proc::command("defaults")
            .args(["read", "com.apple.universalaccess", "reduceTransparency"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
            .unwrap_or(false);
    }
    #[allow(unreachable_code)]
    {
        false
    }
}

/// Show or hide the menu bar / tray item.
#[tauri::command]
fn set_menu_bar(app: tauri::AppHandle, enabled: bool) -> R<()> {
    let mut st = load_settings();
    st.menu_bar = enabled;
    save_settings(&st)?;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        if let Some(t) = app.tray_by_id("main") {
            let _ = t.set_visible(enabled);
        }
    }
    let _ = &app;
    Ok(())
}

/// Remove recording folders older than the retention setting.
fn apply_retention(app: &tauri::AppHandle) -> usize {
    let Some(days) = load_settings().retention_days else { return 0;
    };
    let Ok(dir) = recordings_dir(app) else { return 0;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(days as u64 * 86400);
    let mut n = 0;
    for ent in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let p = ent.path();
        let is_rec = p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("recording-"));
        let old = ent.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff);
        if p.is_dir() && is_rec && old && std::fs::remove_dir_all(&p).is_ok() {
            n += 1;
        }
    }
    n
}

#[derive(serde::Serialize)]
struct RecordingInfo {
    path: PathBuf,
    bytes: u64,
    modified: u64,
}

#[tauri::command]
fn list_recordings(app: tauri::AppHandle) -> R<Vec<RecordingInfo>> {
    let dir = recordings_dir(&app)?;
    let mut out = Vec::new();
    for ent in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let p = ent.path();
        if !p.is_dir() || !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("recording-")) {
            continue;
        }
        let bytes = std::fs::read_dir(&p).into_iter().flatten().flatten().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
        let modified = ent.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        out.push(RecordingInfo { path: p, bytes, modified,
        });
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.modified));
    Ok(out)
}

/// Delete one recording folder (video, audio, event log). Only folders
/// inside the Booya recordings directory can be deleted.
#[tauri::command]
fn delete_recording(app: tauri::AppHandle, path: String) -> R<()> {
    not_while_recording(&app)?;
    let root = recordings_dir(&app)?.canonicalize().map_err(e)?;
    let p = PathBuf::from(&path);
    let p = if p.is_file() { p.parent().map(|x| x.to_path_buf()).unwrap_or(p) } else { p };
    let c = p.canonicalize().map_err(e)?;
    if c.parent() != Some(root.as_path()) || !c.file_name().is_some_and(|n| n.to_string_lossy().starts_with("recording-")) {
        return Err("Only Booya recording folders can be deleted here".into());
    }
    std::fs::remove_dir_all(&c).map_err(e)
}

/// Deleting recordings under a running take removed the folder ffmpeg was
/// writing into, and the take was lost. An export reads its recording until
/// the last frame, so deleting one under it broke the export the same way.
fn not_while_recording(app: &tauri::AppHandle) -> R<()> {
    let state = app.state::<AppState>();
    if state.recording.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
        return Err("Stop the recording first.".into());
    }
    if state.exports.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        return Err("Wait for the export to finish first.".into());
    }
    Ok(())
}

/// "Delete my data": every recording, the transcript cache and the sample.
/// With `include_keys`, also the saved API keys and cloud settings.
/// Downloaded models and projects saved elsewhere are kept.
#[tauri::command]
fn delete_all_data(app: tauri::AppHandle, include_keys: bool) -> R<usize> {
    not_while_recording(&app)?;
    let mut n = 0;
    for r in list_recordings(app.clone())? {
        if std::fs::remove_dir_all(&r.path).is_ok() {
            n += 1;
        }
    }
    booya_ai::transcribe::clear_cache().map_err(e)?;
    let _ = std::fs::remove_dir_all(app.path().app_data_dir().map_err(e)?.join("sample"));
    if include_keys {
        for p in providers::ALL {
            if let Ok(k) = keyring_entry(p.id()) {
                let _ = k.delete_credential();
            }
        }
        if let Ok(k) = keyring_entry("s3-secret") {
            let _ = k.delete_credential();
        }
        let _ = std::fs::remove_file(providers::config_path());
        let _ = std::fs::remove_file(s3_path());
    }
    Ok(n)
}

// ---------- Cloud providers (opt in) ----------

fn keyring_entry(id: &str) -> R<keyring::Entry> {
    keyring::Entry::new("dev.booya.app", id).map_err(e)
}

fn get_key(id: &str) -> Option<String> {
    keyring_entry(id).ok().and_then(|k| k.get_password().ok())
}

fn mask(k: &str) -> String {
    let n = k.chars().count();
    if n <= 8 {
        "*".repeat(n)
    } else {
        format!("{}****{}", k.chars().take(3).collect::<String>(), k.chars().skip(n - 4).collect::<String>())
    }
}

/// Providers, whether a key is stored (masked, never the key itself),
/// consents with dates and the current choice per task.
#[tauri::command]
fn cloud_status() -> serde_json::Value {
    let cfg = CloudConfig::load();
    let list: Vec<serde_json::Value> = providers::ALL
        .iter()
        .map(|p| {
            let key = get_key(p.id());
            let consents: std::collections::BTreeMap<&str, String> = [Task::Stt, Task::Llm, Task::Tts].iter().filter_map(|t| cfg.consent_date(*p, *t).map(|d| (t.id(), d.clone()))).collect();
            serde_json::json!({
                "id": p.id(),
                "info": p.info(),
                "key_set": key.is_some(),
                "key_masked": key.as_deref().map(mask),
                "consents": consents,
            })
        })
        .collect();
    serde_json::json!({ "providers": list, "choice": cfg.choice.iter().map(|(k, v)| (k.clone(), v.id())).collect::<std::collections::BTreeMap<_, _>>(), "custom_base": cfg.custom_base, "models": cfg.models, "voice": cfg.voice })
}

#[tauri::command]
fn cloud_set_key(provider: String, key: String) -> R<String> {
    let p = Provider::parse(&provider).map_err(e)?;
    let key = key.trim();
    if key.is_empty() {
        return Err("Empty key".into());
    }
    keyring_entry(p.id())?.set_password(key).map_err(|err| format!("Could not save the key in the system keychain: {err}"))?;
    Ok(mask(key))
}

#[tauri::command]
fn cloud_remove_key(provider: String) -> R<()> {
    let p = Provider::parse(&provider).map_err(e)?;
    match keyring_entry(p.id())?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(e(err)),
    }
}

fn today() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Turn a provider on (records today's date) or off for one task.
#[tauri::command]
fn cloud_consent(provider: String, task: String, accepted: bool) -> R<()> {
    let p = Provider::parse(&provider).map_err(e)?;
    let t = Task::parse(&task).map_err(e)?;
    let mut cfg = CloudConfig::load();
    if accepted {
        cfg.consent(p, t, &today()).map_err(e)?;
    } else {
        cfg.revoke(p, t);
    }
    cfg.save().map_err(e)
}

#[tauri::command]
fn cloud_configure(custom_base: Option<String>, models: Option<std::collections::BTreeMap<String, String>>, voice: Option<String>,
) -> R<()> {
    let mut cfg = CloudConfig::load();
    cfg.custom_base = custom_base.filter(|s| !s.trim().is_empty());
    if let Some(m) = models {
        cfg.models = m.into_iter().filter(|(_, v)| !v.trim().is_empty()).collect();
    }
    cfg.voice = voice.filter(|s| !s.trim().is_empty());
    if cfg.custom_base.is_some() {
        cfg.base(Provider::Custom).map_err(e)?;
    }
    cfg.save().map_err(e)
}

/// Exactly what a cloud call would send, for the confirm dialog.
#[tauri::command]
fn cloud_preview(task: String, project: Project, text: Option<String>,
) -> R<Option<providers::SendPreview>> {
    let t = Task::parse(&task).map_err(e)?;
    let cfg = CloudConfig::load();
    let Some(p) = cfg.active(t) else { return Ok(None);
    };
    let (data, bytes) = match t {
        Task::Stt => ("The audio track of this recording as 16 kHz mono WAV (no video, no event log)".to_string(), (project.duration_ms / 1000.0 * 32000.0) as u64 + 44,
        ),
        Task::Llm => {
            let words: usize = project.captions.iter().map(|c| c.text.split_whitespace().count()).sum();
            (format!("The transcript text ({words} words), chapter timings and the project file name. No video, audio or key log."), (words as u64) * 7 + 1500)
        }
        Task::Tts => {
            let tx = text.unwrap_or_default();
            (format!("The voiceover text ({} characters)", tx.chars().count()), tx.len() as u64,
            )
        }
    };
    let mut pv = providers::preview(&cfg, p, t, &data, bytes).map_err(e)?;
    if get_key(p.id()).is_none() {
        pv.data = format!("{} (no API key saved for {} yet)", pv.data, pv.provider);
    }
    Ok(Some(pv))
}

fn cloud_key_for(t: Task) -> R<Option<(CloudConfig, Provider, String)>> {
    let cfg = CloudConfig::load();
    let Some(p) = cfg.active(t) else { return Ok(None);
    };
    let key = get_key(p.id()).ok_or_else(|| {
        format!("No API key saved for {}. Add one in Settings > Cloud AI or switch back to local.", p.info().name)
    })?;
    Ok(Some((cfg, p, key)))
}

/// Cloud text to speech of `text` into an MP3 the user picked.
#[tauri::command]
async fn cloud_tts(app: tauri::AppHandle, text: String, path: String) -> R<String> {
    let out = check_write(&app, &path, &["mp3"])?;
    blocking(move || {
        let (cfg, p, key) = cloud_key_for(Task::Tts)?.ok_or("Pick a text to speech provider in Settings > Cloud AI first")?;
        let mp3 = providers::speak(&cfg, p, &key, &text).map_err(e)?;
        std::fs::write(&out, mp3).map_err(e)?;
        Ok(out.to_string_lossy().to_string())
    })
    .await
}

fn s3_path() -> PathBuf {
    booya_core::preset::presets_dir().parent().map(|p| p.join("storage.json")).unwrap_or_else(|| "storage.json".into())
}

#[tauri::command]
fn s3_get() -> serde_json::Value {
    let cfg: booya_ai::s3::S3Config = std::fs::read_to_string(s3_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    serde_json::json!({ "config": cfg, "secret_set": get_key("s3-secret").is_some() })
}

#[tauri::command]
fn s3_set(config: booya_ai::s3::S3Config, secret: Option<String>) -> R<()> {
    config.validate().map_err(e)?;
    booya_core::fsutil::write_atomic(&s3_path(), serde_json::to_string_pretty(&config).map_err(e)?.as_bytes()).map_err(e)?;
    if let Some(sct) = secret.filter(|s| !s.trim().is_empty()) {
        keyring_entry("s3-secret")?.set_password(sct.trim()).map_err(e)?;
    }
    Ok(())
}

/// Upload an exported file (never the event log) and return a link that
/// expires.
#[tauri::command]
async fn s3_upload(app: tauri::AppHandle, path: String) -> R<booya_ai::s3::Uploaded> {
    let p = check_write(&app, &path, &["mp4", "webm", "gif", "html"])?;
    blocking(move || {
        let raw = std::fs::read_to_string(s3_path()).map_err(|_| "Set up storage in Settings first".to_string())?;
        let cfg: booya_ai::s3::S3Config = serde_json::from_str(&raw).map_err(e)?;
        let secret = get_key("s3-secret").ok_or("No storage secret saved")?;
        booya_ai::s3::upload(&cfg, &secret, &p).map_err(e)
    })
    .await
}


// ---------- Local AI ----------

#[derive(Clone, serde::Serialize)]
struct AiProgress {
    task: String,
    progress: f64,
    message: String,
}

fn progress(app: &tauri::AppHandle, task: &str, p: f64, msg: &str) {
    let _ = app.emit("ai-progress", AiProgress { task: task.into(), progress: p, message: msg.into(),
        },
    );
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> R<T> + Send + 'static) -> R<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(e)?
}

#[tauri::command]
fn models_list() -> serde_json::Value {
    serde_json::json!({ "dir": models::models_dir(), "models": models::list() })
}

#[tauri::command]
async fn model_download(app: tauri::AppHandle, id: String) -> R<()> {
    download_starts(&app, &id);
    blocking(move || {
        let task = format!("download:{id}");
        models::download_cancellable(&id, |d, t| {
            progress(&app, &task, if t > 0 { d as f64 / t as f64 } else { 0.0 }, &format!("{} / {}", models::human(d), models::human(t)),
            )
        }, || download_cancelled(&app, &id))
            .map(|_| ())
            .map_err(e)
    })
    .await
}

/// Forget an earlier Cancel for `id`, so a new download of it can run.
fn download_starts(app: &tauri::AppHandle, id: &str) {
    app.state::<AppState>().cancel_download.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
}

/// True once Cancel was pressed for the download of `id`.
fn download_cancelled(app: &tauri::AppHandle, id: &str) -> bool {
    app.state::<AppState>().cancel_download.lock().unwrap_or_else(|p| p.into_inner()).contains(id)
}

/// Stops the running download of one model, or of the recommended set when
/// `id` is "all". The command that started it then fails with "Download
/// cancelled", and nothing of the half downloaded file is kept.
#[tauri::command]
fn cancel_model_download(app: tauri::AppHandle, id: String) {
    app.state::<AppState>().cancel_download.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
}

#[tauri::command]
fn model_delete(id: String) -> R<()> {
    models::delete(&id).map_err(e)
}

#[derive(serde::Serialize)]
struct AiResult<T> {
    project: Project,
    report: T,
}

#[tauri::command]
async fn ai_transcribe(app: tauri::AppHandle, mut project: Project, model: Option<String>, cloud: Option<bool>,
) -> R<AiResult<pipeline::TranscribeReport>> {
    ai_task_starts(&app);
    blocking(move || {
        let report = match cloud_key_for(Task::Stt)?.filter(|_| cloud.unwrap_or(false)) {
            Some((cfg, p, key)) => {
                progress(&app, "transcribe", 0.1, &format!("Sending the audio to {}...", p.info().name),
                );
                // One request: it can't be stopped halfway, but a cancel
                // pressed meanwhile still means nothing is applied.
                let r = pipeline::transcribe_project_cloud(&mut project, &cfg, p, &key, None).map_err(e)?;
                if ai_task_cancelled(&app) {
                    return Err("transcription cancelled".into());
                }
                r
            }
            None => {
                progress(&app, "transcribe", 0.1, "Listening (runs on this computer)...",
                );
                pipeline::transcribe_project_cancellable(&mut project, model.as_deref(), None, || ai_task_cancelled(&app)).map_err(e)?
            }
        };
        progress(&app, "transcribe", 1.0, "Done");
        Ok(AiResult { project, report })
    })
    .await
}

#[tauri::command]
async fn ai_autocut(mut project: Project, fillers: bool, silences: bool, min_silence_ms: f64, apply: Option<bool>,
) -> R<AiResult<pipeline::CutReport>> {
    blocking(move || {
        let o = AutoCutOptions { cut_fillers: fillers, cut_silences: silences, min_silence_ms, ..Default::default() };
        // Without `apply` this only proposes: the editor shows the cuts for review first.
        let report = pipeline::autocut_project(&mut project, &o, !apply.unwrap_or(false)).map_err(e)?;
        Ok(AiResult { project, report })
    })
    .await
}

#[tauri::command]
async fn ai_redact(app: tauri::AppHandle, mut project: Project,
) -> R<AiResult<pipeline::RedactReport>> {
    ai_task_starts(&app);
    blocking(move || {
        let report = pipeline::redact_project_cancellable(&mut project, 500.0, false, |p| {
            progress(&app, "redact", p, "Scanning frames for sensitive text...")
        }, || ai_task_cancelled(&app)).map_err(e)?;
        Ok(AiResult { project, report })
    })
    .await
}

#[tauri::command]
async fn ai_docs(app: tauri::AppHandle, project: Project, use_llm: bool, cloud: Option<bool>, confirm_remote: Option<bool>,
) -> R<serde_json::Value> {
    blocking(move || {
        progress(&app, "docs", 0.1, "Looking for a local LLM...");
        let cloud_llm = match cloud_key_for(Task::Llm)?.filter(|_| use_llm && cloud.unwrap_or(false)) {
            Some((cfg, p, key)) => Some(providers::llm(&cfg, p, &key).map_err(e)?),
            None => None,
        };
        let llm = match cloud_llm {
            Some(l) => Some(l),
            None if use_llm => Llm::detect().map_err(e)?,
            None => None,
        };
        // A BOOYA_LLM_URL that points off this machine needs a yes each time.
        if let Some(l) = &llm {
            if l.is_remote() && cloud != Some(true) && confirm_remote != Some(true) {
                return Err(format!("REMOTE_LLM:{}", l.host()));
            }
        }
        progress(&app, "docs", 0.3, llm.as_ref().map(|l| format!("Writing with {}...", l.label)).as_deref().unwrap_or("Writing with the rule based writer..."));
        let log = project.events.as_ref().and_then(|p| EventLog::load(p).ok());
        let d = docs::generate(&project, log.as_ref(), llm.as_ref()).map_err(e)?;
        progress(&app, "docs", 1.0, "Done");
        Ok(serde_json::json!({ "docs": d, "markdown": docs::markdown(&d), "chapters": docs::chapters_text(&d) }))
    })
    .await
}


/// Build a self-contained click-through demo (one HTML file) from the clicks.
/// Runs fully on this computer; secrets already blurred in the project are
/// blurred in every screenshot.
#[tauri::command]
async fn export_interactive(app: tauri::AppHandle, project: Project, out: String, title: Option<String>, cta_text: Option<String>, cta_url: Option<String>, badge: Option<bool>,
) -> R<String> {
    let outp = check_write(&app, &out, &["html"])?;
    // Counted like a video export, so an update or a delete waits for it.
    let _busy = ExportBusy::new(&app)?;
    blocking(move || {
        let log = project.events.as_ref().and_then(|p| EventLog::load(p).ok());
        let o = booya_ai::interactive::Options {
            title: title.filter(|t| !t.trim().is_empty()),
            cta_text: cta_text.filter(|t| !t.trim().is_empty()),
            cta_url: cta_url.filter(|t| !t.trim().is_empty()),
            badge: badge.unwrap_or(true),
            ..Default::default()
        };
        let (html, n) = booya_ai::interactive::generate(&project, log.as_ref(), None, &o, |i, total| {
            progress(&app, "interactive", if total == 0 { 0.0 } else { i as f64 / total as f64 }, &format!("Capturing step {} of {}", (i + 1).min(total), total),
                );
        })
        .map_err(e)?;
        std::fs::write(&outp, &html).map_err(e)?;
        Ok(format!("{n} steps, {:.1} MB", html.len() as f64 / 1e6))
    })
    .await
}


// ---------- Background photos ----------

fn recents_path(app: &tauri::AppHandle) -> PathBuf {
    app.path().app_data_dir().unwrap_or_else(|_| PathBuf::from(".")).join("recent-backgrounds.json")
}

fn load_recents(app: &tauri::AppHandle) -> Vec<String> {
    std::fs::read_to_string(recents_path(app))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| PathBuf::from(p).is_file())
        .collect()
}

/// Copy a chosen photo (png, jpg, heic, webp, bmp, gif) into the recording's
/// folder as a JPEG or PNG at most 3840 px wide, so the project keeps working
/// if the original moves or is deleted. Returns the copy's path.
#[tauri::command]
async fn background_import(app: tauri::AppHandle, path: String, project_source: String,
) -> R<String> {
    blocking(move || {
        let src = PathBuf::from(&path);
        let ext = src.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        if !["png", "jpg", "jpeg", "webp", "heic", "heif", "bmp", "gif"].contains(&ext.as_str()) {
            return Err("Pick a png, jpg, heic, webp, bmp or gif photo".into());
        }
        let meta = std::fs::metadata(&src).map_err(|_| "Could not read that file".to_string())?;
        if meta.len() > 80_000_000 {
            return Err("That photo is over 80 MB. Pick a smaller one.".into());
        }
        let dir = PathBuf::from(&project_source).parent().map(|p| p.to_path_buf()).filter(|p| p.is_dir()).ok_or("Open a recording first")?;
        let stem: String = src.file_stem().and_then(|x| x.to_str()).unwrap_or("photo").chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).take(40).collect();
        let out_ext = if ext == "png" { "png" } else { "jpg" };
        let dest = dir.join(format!("background-{stem}.{out_ext}"));
        let run = |bin: &str, args: Vec<std::ffi::OsString>| booya_core::proc::command(bin).args(args).output().map(|o| o.status.success() && dest.is_file()).unwrap_or(false);
        let mut ok = run(
            &booya_core::ffmpeg::ffmpeg_bin(),
            vec!["-v".into(), "error".into(), "-y".into(), "-i".into(), src.clone().into_os_string(), "-vf".into(), "scale='min(3840,iw)':-2".into(), "-frames:v".into(), "1".into(), "-q:v".into(), "2".into(), dest.clone().into_os_string()],
        );
        // Not every ffmpeg build reads HEIC. macOS can convert it itself.
        if !ok && cfg!(target_os = "macos") {
            ok = run("/usr/bin/sips", vec!["-s".into(), "format".into(), "jpeg".into(), "-Z".into(), "3840".into(), src.clone().into_os_string(), "--out".into(), dest.clone().into_os_string()]);
        }
        if !ok {
            return Err(if ext == "heic" || ext == "heif" {
                "This computer could not read that HEIC photo. Export it as JPEG from Photos and pick that.".into()
            } else {
                "Could not read that image. It may be damaged.".into()
            });
        }
        let mut rec = load_recents(&app);
        let d = dest.to_string_lossy().to_string();
        rec.retain(|r| r != &d);
        rec.insert(0, d.clone());
        rec.truncate(12);
        let _ = std::fs::create_dir_all(recents_path(&app).parent().unwrap_or(&PathBuf::from(".")));
        let _ = booya_core::fsutil::write_atomic(&recents_path(&app), serde_json::to_string(&rec).unwrap_or_default().as_bytes());
        Ok(d)
    })
    .await
}

#[tauri::command]
fn background_recents(app: tauri::AppHandle) -> Vec<String> {
    load_recents(&app)
}

/// Small preview of a photo as a data URL, for the recents strip.
#[tauri::command]
async fn background_thumb(path: String) -> R<String> {
    blocking(move || {
        let f = booya_core::ffmpeg::load_image_fit(&PathBuf::from(path), 160, 90, booya_core::project::BgFit::Fill,
        ).map_err(e)?;
        let png = f.encode_png().map_err(e)?;
        Ok(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)))
    })
    .await
}

/// Build the sample recording in the app's data folder and open it.
#[tauri::command]
async fn make_sample(app: tauri::AppHandle) -> R<serde_json::Value> {
    let dir = app.path().app_data_dir().map_err(e)?.join("sample");
    let app2 = app.clone();
    blocking(move || {
        let speech = booya_core::sample::can_speak();
        let proj = booya_core::sample::make(&dir, speech, true).or_else(|_| booya_core::sample::make(&dir, false, false)).map_err(e)?;
        let project = Project::load(&proj).map_err(e)?;
        grant(&app2, &proj);
        Ok(serde_json::json!({ "project": project, "path": proj }))
    })
    .await
}

// A Tauri command's arguments are the names the window sends, so they stay flat.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn ai_demo_ready(app: tauri::AppHandle, mut project: Project, zoom: bool, captions: bool, cut: bool, blur: bool, denoise: bool, cut_pauses: Option<bool>,
) -> R<AiResult<pipeline::ReadyReport>> {
    ai_task_starts(&app);
    blocking(move || {
        let o = pipeline::ReadyOptions { zoom, captions, cut, cut_silences: cut_pauses.unwrap_or(false), blur, denoise, ..Default::default() };
        let report = pipeline::demo_ready_cancellable(&mut project, &o, |p, m| progress(&app, "ready", p, m),
            || ai_task_cancelled(&app),
        )
        .map_err(e)?;
        Ok(AiResult { project, report })
    })
    .await
}

/// Stops a running export within a frame. The half written file is removed.
#[tauri::command]
fn cancel_export(app: tauri::AppHandle) {
    app.state::<AppState>()
        .cancel_export
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Clears an earlier cancel before auto edit, Transcribe or Blur secrets runs.
fn ai_task_starts(app: &tauri::AppHandle) {
    app.state::<AppState>().cancel_auto_edit.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// True once Cancel was pressed for the running AI task.
fn ai_task_cancelled(app: &tauri::AppHandle) -> bool {
    app.state::<AppState>().cancel_auto_edit.load(std::sync::atomic::Ordering::SeqCst)
}

/// Stops the running auto edit, Transcribe or Blur secrets at its next
/// checkpoint (a step, a Whisper window or an OCR frame). Nothing it did so
/// far is applied.
#[tauri::command]
fn cancel_auto_edit(app: tauri::AppHandle) {
    app.state::<AppState>()
        .cancel_auto_edit
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Show a file in the system file manager.
#[tauri::command]
fn reveal(app: tauri::AppHandle, path: String) -> R<()> {
    let p = std::path::PathBuf::from(&path);
    let in_recordings = recordings_dir(&app).ok().and_then(|r| r.canonicalize().ok()).is_some_and(|r| p.canonicalize().is_ok_and(|c| c.starts_with(r)));
    if !in_recordings && !app.state::<AppState>().granted.lock().unwrap_or_else(|p| p.into_inner()).contains(&p) {
        return Err("Only files you saved or recorded can be shown".into());
    }
    #[cfg(target_os = "macos")]
    let r = booya_core::proc::command("open").arg("-R").arg(&p).spawn();
    #[cfg(target_os = "windows")]
    let r = {
        use std::os::windows::process::CommandExt;
        // Explorer parses its own command line; see explorer_select_arg.
        booya_core::proc::command("explorer").raw_arg(booya_core::proc::explorer_select_arg(&p)).spawn()
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let r = booya_core::proc::command("xdg-open").arg(p.parent().unwrap_or(&p)).spawn();
    r.map(|_| ()).map_err(e)
}

#[tauri::command]
fn export_captions(app: tauri::AppHandle, project: Project, path: String) -> R<()> {
    let p = check_write(&app, &path, &["srt", "vtt"])?;
    let text = if path.to_lowercase().ends_with(".vtt") { captions::to_vtt(&project) } else { captions::to_srt(&project) };
    std::fs::write(p, text).map_err(e)
}

#[tauri::command]
fn write_text(app: tauri::AppHandle, path: String, text: String) -> R<()> {
    let p = check_write(&app, &path, &["md", "txt"])?;
    std::fs::write(p, text).map_err(e)
}

/// Where ffmpeg was found (bundled, PATH or a common folder), its version,
/// and the one line install command for this OS when it is missing.
#[tauri::command]
fn ffmpeg_status() -> serde_json::Value {
    let bin = booya_core::ffmpeg::ffmpeg_bin();
    let found = booya_core::ffmpeg::ffmpeg_found();
    let version = if found {
        booya_core::proc::command(&bin)
            .arg("-version")
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout).lines().next().map(|l| l.to_string())
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|e| {
            e.parent().map(|d| std::path::Path::new(&bin).starts_with(d))
        })
        .unwrap_or(false);
    serde_json::json!({
        "found": found, "path": bin, "version": version, "bundled": bundled,
        "hint": booya_core::ffmpeg::install_hint(),
        "app_version": env!("CARGO_PKG_VERSION"),
    })
}


// ---------- Editing proxy ----------

/// Build (or find) the 720p proxy for `src`, telling the UI how far along it is.
fn build_proxy(app: &tauri::AppHandle, src: &Path) -> R<booya_core::proxy::ProxyStats> {
    let key = src.to_string_lossy().to_string();
    {
        let st = app.state::<AppState>();
        if !st.proxying.lock().unwrap_or_else(|p| p.into_inner()).insert(key.clone()) {
            return Err("A proxy is already being built for this video".into());
        }
    }
    let a2 = app.clone();
    let k2 = key.clone();
    let r = booya_core::proxy::build(&cache_dir(app), src, move |p| {
        let _ = a2.emit("proxy-progress", serde_json::json!({ "source": k2, "progress": p, "done": false }),
        );
    });
    app.state::<AppState>().proxying.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
    match &r {
        Ok(st) => {
            let _ = app.emit("proxy-progress", serde_json::json!({ "source": key, "progress": 1.0, "done": true, "path": st.path, "seconds": st.seconds, "encoder": st.encoder }));
        }
        Err(err) => {
            let _ = app.emit("proxy-progress", serde_json::json!({ "source": key, "progress": 0.0, "done": true, "error": format!("{err:#}") }));
        }
    }
    r.map_err(e)
}

/// Make sure the editing proxy exists for a video (runs in the background).
#[tauri::command]
async fn proxy_ensure(app: tauri::AppHandle, source: String) -> R<serde_json::Value> {
    let src = PathBuf::from(source);
    blocking(move || {
        let st = build_proxy(&app, &src)?;
        Ok(serde_json::json!({ "path": st.path, "seconds": st.seconds, "encoder": st.encoder, "cached": st.cached, "width": st.width, "height": st.height }))
    })
    .await
}

/// Path of the finished proxy, if there is one. The editor plays its audio.
#[tauri::command]
fn proxy_path(app: tauri::AppHandle, source: String) -> Option<String> {
    booya_core::proxy::existing(&cache_dir(&app), &PathBuf::from(source)).map(|p| p.to_string_lossy().to_string())
}

/// The editor's preview sound: a small AAC file with the loudness evened out,
/// plus the waveform the timeline draws. Built in seconds, not minutes.
#[tauri::command]
async fn audio_preview(app: tauri::AppHandle, source: String) -> R<serde_json::Value> {
    let src = PathBuf::from(source);
    blocking(move || {
        let r = booya_core::proxy::build_audio(&cache_dir(&app), &src).map_err(e)?;
        serde_json::to_value(&r).map_err(e)
    })
    .await
}

/// The preview sound again as plain WAV, for web views that cannot decode the
/// AAC file. Returns the path to read with `audio_bytes`.
#[tauri::command]
async fn audio_preview_wav(app: tauri::AppHandle, source: String) -> R<String> {
    let src = PathBuf::from(source);
    blocking(move || {
        let p = booya_core::proxy::build_audio_wav(&cache_dir(&app), &src).map_err(e)?;
        Ok(p.to_string_lossy().to_string())
    })
    .await
}

/// The bytes of a preview sound file this app built. The editor plays them
/// from a blob, which behaves the same in every web view (no asset protocol,
/// no range requests, no scope rules to trip over).
#[tauri::command]
async fn audio_bytes(app: tauri::AppHandle, path: String) -> R<tauri::ipc::Response> {
    let dir = cache_dir(&app).join("proxies");
    blocking(move || {
        let p = PathBuf::from(&path).canonicalize().map_err(e)?;
        let ok_dir = dir.canonicalize().map(|d| p.starts_with(d)).unwrap_or(false);
        if !ok_dir || !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".audio.m4a") || n.ends_with(".audio.wav")) {
            return Err("That is not a preview sound file made by Booya".to_string());
        }
        let bytes = std::fs::read(&p).map_err(e)?;
        Ok(tauri::ipc::Response::new(bytes))
    })
    .await
}

// ---------- Native editor sound ----------
//
// The editor's sound is played from here, not from a web view's audio element
// (which can load a file and play nothing in the macOS app). The page sends
// the playhead; `playback::Mixer` plays the recording's voice and the music.

#[cfg(any(windows, target_os = "macos"))]
static NATIVE_AUDIO: Mutex<Option<booya_core::playback::Player>> = Mutex::new(None);

/// Append a line to the audio diagnostics log (kept small).
fn audio_log(app: &tauri::AppHandle, line: &str) {
    use std::io::Write;
    let p = cache_dir(app).join("audio-diagnostics.log");
    if let Ok(m) = std::fs::metadata(&p) {
        if m.len() > 200_000 {
            let _ = std::fs::remove_file(&p);
        }
    }
    let _ = std::fs::create_dir_all(cache_dir(app));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "[{secs}] {line}");
    }
    eprintln!("audio: {line}");
}

/// The page's readout of the sound in the web view (Help > Audio diagnostics)
/// goes to the log too, so a report can include it.
#[tauri::command]
fn audio_diag_log(app: tauri::AppHandle, text: String) -> R<String> {
    audio_log(&app, &text.replace('\n', " | "));
    Ok(cache_dir(&app).join("audio-diagnostics.log").to_string_lossy().to_string())
}

/// Opens the sound output and loads the recording's sound (and the music)
/// into it. Returns what the page needs, or `available: false` with the
/// reason, in which case the page keeps using its audio element.
#[tauri::command]
async fn audio_native_load(app: tauri::AppHandle, source: String, music: Option<serde_json::Value>, total_s: f64,
) -> R<serde_json::Value> {
    let src = PathBuf::from(source);
    blocking(move || {
        #[cfg(any(windows, target_os = "macos"))]
        {
            use booya_core::playback::{decode, MusicCfg};
            let mut guard = NATIVE_AUDIO.lock().unwrap_or_else(|p| p.into_inner());
            if guard.is_none() {
                match booya_core::playback::Player::open() {
                    Ok(pl) => *guard = Some(pl),
                    Err(err) => {
                        audio_log(&app, &format!("native output unavailable: {err:#}"));
                        return Ok(serde_json::json!({ "available": false, "reason": format!("{err:#}") }));
                    }
                }
            }
            let pl = guard.as_ref().unwrap();
            let r = booya_core::proxy::build_audio(&cache_dir(&app), &src).map_err(e)?;
            let voice = match r.path.as_ref().filter(|_| r.has_audio) {
                Some(p) => Some(decode(p, 1, 48_000, 3.0 * 3600.0).map_err(e)?),
                None => None,
            };
            let music_pcm = match music.and_then(|v| serde_json::from_value::<booya_core::project::Music>(v).ok()) {
                Some(m) if m.path.exists() && !m.path.as_os_str().is_empty() => match decode(&m.path, 2, 48_000, 1200.0) {
                    Ok(p) => Some((p, MusicCfg::from_project(&m, total_s))),
                    Err(err) => {
                        audio_log(&app, &format!("music could not be read: {err:#}"));
                        None
                    }
                },
                _ => None,
            };
            let voice_s = voice.as_ref().map(|v| v.seconds()).unwrap_or(0.0);
            let has_music = music_pcm.is_some();
            {
                let mut m = pl.mixer.lock().unwrap_or_else(|p| p.into_inner());
                m.pause();
                m.set_voice(voice);
                m.set_music(music_pcm);
            }
            audio_log(&app, &format!("native audio ready: device '{}' {} Hz x{}, voice {:.1}s, music {}", pl.device, pl.rate, pl.channels, voice_s, has_music));
            Ok(serde_json::json!({ "available": true, "device": pl.device, "rate": pl.rate, "channels": pl.channels, "voice_s": voice_s, "has_music": has_music, "peaks": r.peaks, "bucket_ms": r.bucket_ms, "faint": r.faint, "has_audio": r.has_audio }))
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (&app, &src, &music, total_s);
            Ok(serde_json::json!({ "available": false, "reason": "native playback is used on Windows and macOS" }))
        }
    })
    .await
}

/// Reload only the music track (its file or settings changed).
#[tauri::command]
async fn audio_native_music(app: tauri::AppHandle, music: Option<serde_json::Value>, total_s: f64,
) -> R<()> {
    blocking(move || {
        #[cfg(any(windows, target_os = "macos"))]
        {
            use booya_core::playback::{decode, MusicCfg};
            let pcm = match music.and_then(|v| serde_json::from_value::<booya_core::project::Music>(v).ok()) {
                Some(m) if m.path.exists() && !m.path.as_os_str().is_empty() => {
                    let p = decode(&m.path, 2, 48_000, 1200.0).map_err(e)?;
                    Some((p, MusicCfg::from_project(&m, total_s)))
                }
                _ => None,
            };
            audio_log(&app, &format!("music {}", if pcm.is_some() { "loaded" } else { "removed" }),
            );
            with_mixer(|m| m.set_music(pcm))
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (&app, &music, total_s);
            Ok(())
        }
    })
    .await
}

/// Runs `f` on the mixer if the native player is open.
#[cfg(any(windows, target_os = "macos"))]
fn with_mixer<T>(f: impl FnOnce(&mut booya_core::playback::Mixer) -> T) -> R<T> {
    let guard = NATIVE_AUDIO.lock().unwrap_or_else(|p| p.into_inner());
    let pl = guard.as_ref().ok_or("native playback is not open")?;
    let mut m = pl.mixer.lock().unwrap_or_else(|p| p.into_inner());
    Ok(f(&mut m))
}

#[cfg(any(windows, target_os = "macos"))]
fn state_json(s: booya_core::playback::State) -> serde_json::Value {
    serde_json::json!({ "playing": s.playing, "voice_s": s.voice_s, "music_s": s.music_s, "rate": s.rate, "volume": s.volume, "muted": s.muted, "peak": s.peak, "has_voice": s.has_voice, "has_music": s.has_music })
}

/// The audio clock the editor should use: the user's offset plus any lead of
/// the audio track over the video, so preview sound and captions match export.
#[tauri::command]
fn audio_clock_offset(source: String, offset_ms: f64) -> R<serde_json::Value> {
    let lead_ms = booya_core::export::audio_lead_ms(std::path::Path::new(&source));
    Ok(serde_json::json!({ "lead_ms": lead_ms, "offset_ms": offset_ms, "effective_ms": offset_ms + lead_ms }))
}

/// Start playing from `voice_s` of the recording and `music_s` of the video, at `rate`.
#[tauri::command]
fn audio_play(voice_s: f64, music_s: f64, rate: f64) -> R<serde_json::Value> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        with_mixer(|m| {
            m.seek(voice_s, music_s);
            m.set_rate(rate);
            m.play();
            state_json(m.state())
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (voice_s, music_s, rate);
        Err("native playback is not available here".into())
    }
}

#[tauri::command]
fn audio_pause() -> R<serde_json::Value> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        with_mixer(|m| {
            m.pause();
            state_json(m.state())
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Err("native playback is not available here".into())
    }
}

#[tauri::command]
fn audio_seek(voice_s: f64, music_s: f64) -> R<()> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        with_mixer(|m| m.seek(voice_s, music_s))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (voice_s, music_s);
        Err("native playback is not available here".into())
    }
}

#[tauri::command]
fn audio_set_rate(rate: f64) -> R<()> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        with_mixer(|m| m.set_rate(rate))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = rate;
        Err("native playback is not available here".into())
    }
}

#[tauri::command]
fn audio_set_volume(volume: f32, muted: bool) -> R<()> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        with_mixer(|m| m.set_volume(volume, muted))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (volume, muted);
        Err("native playback is not available here".into())
    }
}

/// Where the native sound is, for drift correction and the diagnostics readout.
#[tauri::command]
fn audio_state() -> R<serde_json::Value> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let guard = NATIVE_AUDIO.lock().unwrap_or_else(|p| p.into_inner());
        let pl = guard.as_ref().ok_or("native playback is not open")?;
        let mut v = state_json(pl.mixer.lock().unwrap_or_else(|p| p.into_inner()).state());
        v["device"] = pl.device.clone().into();
        v["error"] = pl.last_error().into();
        Ok(v)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Err("native playback is not available here".into())
    }
}

// ---------- Microphone ----------

#[tauri::command]
async fn mic_list() -> R<Vec<String>> {
    blocking(|| Ok(booya_core::capture::mics::list_mics())).await
}

/// The permissions screen: what Booya needs on this system and where each stands.
#[tauri::command]
fn permissions_list() -> serde_json::Value {
    let items = booya_core::permissions::list();
    serde_json::json!({
        "platform": if cfg!(target_os = "macos") { "macos" } else if cfg!(windows) { "windows" } else { "linux" },
        "needs_attention": booya_core::permissions::needs_attention(&items),
        "items": items,
    })
}

/// Ask for one permission (the system prompt), or open its exact settings page.
#[tauri::command]
async fn permissions_request(id: String) -> R<()> {
    blocking(move || booya_core::permissions::request(&id).map(|_| ()).map_err(e)).await
}

/// Whether macOS lets Booya read the keyboard state (Input Monitoring).
/// With `prompt` the system dialog is shown the first time. Always true on
/// other systems.
#[tauri::command]
fn input_monitoring_status(prompt: Option<bool>) -> bool {
    !booya_core::input::key_permission_missing(prompt.unwrap_or(false))
}

/// Opens the macOS settings page where Input Monitoring is granted.
#[tauri::command]
fn open_input_monitoring_settings() {
    #[cfg(target_os = "macos")]
    {
        let _ = booya_core::proc::command("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent").spawn();
    }
}

/// Start the level meter on a microphone (None = the default one). Levels
/// arrive as `mic-level` events about ten times a second.
#[tauri::command]
async fn mic_meter_start(app: tauri::AppHandle, device: Option<String>) -> R<()> {
    let a2 = app.clone();
    blocking(move || {
        let state = a2.state::<AppState>();
        if let Some(mut m) = state.meter.lock().unwrap_or_else(|p| p.into_inner()).take() {
            m.stop();
        }
        let a3 = a2.clone();
        let device = device.filter(|d| !d.is_empty());
        let m = booya_core::capture::mics::MicMeter::start(device.as_deref(), move |rms, peak| {
            let _ = a3.emit("mic-level", serde_json::json!({ "rms": rms, "peak": peak }));
        })
        .map_err(e)?;
        *state.meter.lock().unwrap_or_else(|p| p.into_inner()) = Some(m);
        Ok(())
    })
    .await
}

#[tauri::command]
fn mic_meter_stop(app: tauri::AppHandle) {
    if let Some(mut m) = app.state::<AppState>().meter.lock().unwrap_or_else(|p| p.into_inner()).take() {
        m.stop();
    }
}

// ---------- Storage ----------

#[tauri::command]
async fn storage_report(app: tauri::AppHandle) -> R<booya_core::storage::StorageReport> {
    let root = recordings_dir(&app)?;
    let cache = cache_dir(&app);
    blocking(move || Ok(booya_core::storage::scan(&root, Some(&cache)))).await
}

/// Delete the given recording folders (the UI asked the user first). Each one
/// is checked again here: it must be a real `recording-*` folder inside the
/// recordings folder.
#[tauri::command]
async fn storage_delete(app: tauri::AppHandle, paths: Vec<String>) -> R<serde_json::Value> {
    let root = recordings_dir(&app)?;
    blocking(move || {
        let (mut n, mut bytes, mut failed) = (0u32, 0u64, Vec::new());
        for p in paths {
            match booya_core::storage::delete_recording(&root, &PathBuf::from(&p)) {
                Ok(b) => {
                    n += 1;
                    bytes += b;
                }
                Err(err) => failed.push(format!("{}: {err:#}", p)),
            }
        }
        Ok(serde_json::json!({ "deleted": n, "bytes": bytes, "failed": failed }))
    })
    .await
}

/// Remove cached editing proxies (they are rebuilt when needed).
#[tauri::command]
fn storage_clear_proxies(app: tauri::AppHandle) -> u64 {
    booya_core::proxy::prune(&cache_dir(&app), 0)
}

// ---------- AI status ----------

fn cloud_provider_name(t: Task) -> Option<String> {
    cloud_key_for(t).ok().flatten().map(|(_, p, _)| p.info().name.to_string())
}

#[tauri::command]
fn ai_status() -> serde_json::Value {
    serde_json::json!({
        "features": booya_ai::status::features(&cloud_provider_name),
        "recommended_missing": booya_ai::status::missing_recommended(),
        "models_dir": models::models_dir(),
    })
}

#[tauri::command]
async fn ai_self_test(id: String) -> R<booya_ai::status::TestResult> {
    blocking(move || Ok(booya_ai::status::self_test(&id))).await
}

/// Download every recommended model that is missing, one after the other.
/// Progress arrives as `ai-progress` events with the task `download:all`.
#[tauri::command]
async fn models_download_recommended(app: tauri::AppHandle) -> R<usize> {
    download_starts(&app, "all");
    blocking(move || {
        let todo = booya_ai::status::missing_recommended();
        let total: u64 = todo.iter().map(|m| m.size).sum::<u64>().max(1);
        let mut done_before = 0u64;
        let mut n = 0;
        for m in &todo {
            let base = done_before;
            let id = m.id;
            let title = m.title;
            models::download_cancellable(id, |d, _t| {
                let all = (base + d) as f64 / total as f64;
                progress(&app, "download:all", all.min(1.0), &format!("{title} ({} of {})", models::human(base + d), models::human(total)),
                );
            }, || download_cancelled(&app, "all"))
            .map_err(|err| if models::is_cancelled(&err) { err.to_string() } else { format!("{title}: {err:#}") })?;
            done_before += m.size;
            n += 1;
        }
        progress(&app, "download:all", 1.0, "Done");
        Ok(n)
    })
    .await
}

// ---------- Menu (macOS) ----------

#[cfg(target_os = "macos")]
fn build_menu(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
    let item = |id: &str, text: &str, acc: Option<&str>| -> tauri::Result<tauri::menu::MenuItem<tauri::Wry>> {
        let mut b = MenuItemBuilder::with_id(id, text);
        if let Some(a) = acc {
            b = b.accelerator(a);
        }
        b.build(app)
    };
    let settings = item("settings", "Settings...", Some("Cmd+,"))?;
    let app_menu = SubmenuBuilder::new(app, "Booya")
        .about(None)
        .separator()
        .item(&settings)
        .separator()
        .services()
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;
    let file = SubmenuBuilder::new(app, "File")
        .item(&item("open", "Open...", Some("Cmd+O"))?)
        .item(&item("open-folder", "Open Project Folder...", None)?)
        .separator()
        .item(&item("save", "Save", Some("Cmd+S"))?)
        .item(&item("save-as", "Save As...", Some("Shift+Cmd+S"))?)
        .item(&item("duplicate", "Duplicate Project...", None)?)
        .separator()
        .item(&item("import-clip", "Import Video Clip at Playhead...", None,
        )?)
        .separator()
        .item(&item("export", "Export...", Some("Cmd+E"))?)
        .separator()
        .close_window()
        .build()?;
    // Undo and Redo are Booya commands (the web view routes them to a text
    // field when one has focus), so the standard Cmd+Z actually works.
    let edit = SubmenuBuilder::new(app, "Edit")
        .item(&item("undo", "Undo", Some("Cmd+Z"))?)
        .item(&item("redo", "Redo", Some("Shift+Cmd+Z"))?)
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    // The Record menu lists every shortcut with the keys currently bound. The
    // keys are text, not menu accelerators: the global shortcut already fires
    // them, and a second registration would run each action twice.
    let ov = load_settings().shortcuts;
    let rec_items = shortcuts::ACTIONS
        .iter()
        .map(|a| {
            item(&format!("sc:{}", a.id), &menu_text(a.label, &shortcuts::effective(&ov, a.id), true), None,
            )
        })
        .collect::<tauri::Result<Vec<_>>>()?;
    let mut rec = SubmenuBuilder::new(app, "Record");
    for it in &rec_items {
        rec = rec.item(it);
    }
    let rec = rec.build()?;
    let window = SubmenuBuilder::new(app, "Window").minimize().maximize().separator().fullscreen().build()?;
    let help = SubmenuBuilder::new(app, "Help").item(&item("shortcuts", "Keyboard Shortcuts", Some("Cmd+/"))?).item(&item("ai-status", "AI Status", None)?).build()?;
    let menu = MenuBuilder::new(app).item(&app_menu).item(&file).item(&edit).item(&rec).item(&window).item(&help).build()?;
    app.set_menu(menu)?;
    Ok(())
}

/// "Pause or Resume  (Shift+Cmd+P)", or just the label when unbound.
#[allow(dead_code)]
fn menu_text(label: &str, combo: &str, mac: bool) -> String {
    let k = shortcuts::label(combo, mac);
    if k.is_empty() {
        label.to_string()
    } else {
        format!("{label}  ({k})")
    }
}

/// Shortcuts the OS refused to register, by action id, with the reason.
static SHORTCUT_FAILURES: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
/// The shortcuts registered right now, so the handler can tell which action fired.
static REGISTERED: Mutex<Vec<(String, tauri_plugin_global_shortcut::Shortcut)>> = Mutex::new(Vec::new());

/// Register every bound shortcut with the OS, replacing whatever was
/// registered before. Failures (another app owns the keys) are remembered
/// per action and shown on the Shortcuts page.
fn apply_shortcuts(app: &tauri::AppHandle) {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let gs = app.global_shortcut();
    let old: Vec<_> = REGISTERED.lock().unwrap_or_else(|p| p.into_inner()).drain(..).collect();
    for (_, sc) in old {
        let _ = gs.unregister(sc);
    }
    let mut failures = BTreeMap::new();
    let overrides = load_settings().shortcuts;
    for (id, combo) in shortcuts::all_effective(&overrides) {
        if combo.is_empty() {
            continue;
        }
        let Some(sc) = keys::to_shortcut(&combo) else {
            failures.insert(id.to_string(), "That key combination is not supported.".to_string(),
            );
            continue;
        };
        match gs.register(sc) {
            Ok(()) => REGISTERED.lock().unwrap_or_else(|p| p.into_inner()).push((id.to_string(), sc)),
            Err(err) => {
                eprintln!("shortcut {id} ({combo}) unavailable: {err}");
                failures.insert(id.to_string(), err.to_string());
            }
        }
    }
    *SHORTCUT_FAILURES.lock().unwrap_or_else(|p| p.into_inner()) = failures;
}

/// Rebuild what shows the keys: the macOS Record menu and the tray menu.
fn refresh_menus(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let _ = build_menu(app);
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        if let Some(t) = app.tray_by_id("main") {
            if let Ok(m) = tray_menu(app) {
                let _ = t.set_menu(Some(m));
            }
        }
    }
    let _ = app;
}

/// Run a shortcut action (from a global shortcut, the menu or the tray).
/// Pause and markers act on the recording directly; everything else goes to
/// the editor, which owns the source, microphone and picker choices.
fn run_action(app: &tauri::AppHandle, id: &str) {
    match id {
        "pause" => {
            let _ = pause_recording(app.clone(), None);
        }
        "marker" => {
            let _ = drop_marker(app.clone());
        }
        "record_toggle" => {
            restore_main_if_idle(app);
            let _ = app.emit("global-record", ());
        }
        "record_area" | "record_window" | "record_screen" => {
            restore_main_if_idle(app);
            let _ = app.emit("shortcut", id);
        }
        other => {
            let _ = app.emit("shortcut", other);
        }
    }
}

/// Drop a marker at the cursor: a deliberate "zoom here" point in the editor.
#[tauri::command]
fn drop_marker(app: tauri::AppHandle) -> R<bool> {
    let state = app.state::<AppState>();
    let slot = state.recording.lock().unwrap_or_else(|p| p.into_inner());
    let Some(RecSlot::Running(s)) = &*slot else { return Err("Not recording".into());
    };
    let ok = s.mark();
    if ok {
        let _ = app.emit("rec-marker", ());
    }
    Ok(ok)
}

fn shortcuts_json() -> serde_json::Value {
    let ov = load_settings().shortcuts;
    let failed = SHORTCUT_FAILURES.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let mac = cfg!(target_os = "macos");
    let rows: Vec<_> = shortcuts::ACTIONS
        .iter()
        .map(|a| {
            let combo = shortcuts::effective(&ov, a.id);
            serde_json::json!({
                "id": a.id, "label": a.label, "hint": a.hint,
                "default": a.default, "combo": combo,
                "text": shortcuts::label(&combo, mac),
                "default_text": shortcuts::label(a.default, mac),
                "custom": ov.contains_key(a.id),
                "error": failed.get(a.id),
            })
        })
        .collect();
    serde_json::json!({ "mac": mac, "actions": rows })
}

/// Every action with its keys, whether they are custom, and any registration error.
#[tauri::command]
fn get_shortcuts() -> serde_json::Value {
    shortcuts_json()
}

/// Rebind one action. An empty combo unbinds it. A combo the OS refuses is
/// rolled back, so the old keys keep working.
#[tauri::command]
fn set_shortcut(app: tauri::AppHandle, action: String, combo: String) -> R<serde_json::Value> {
    let mut st = load_settings();
    let prev = st.shortcuts.clone();
    shortcuts::set_binding(&mut st.shortcuts, &action, &combo)?;
    save_settings(&st)?;
    apply_shortcuts(&app);
    let failed = SHORTCUT_FAILURES.lock().unwrap_or_else(|p| p.into_inner()).get(&action).cloned();
    if let Some(err) = failed {
        st.shortcuts = prev;
        save_settings(&st)?;
        apply_shortcuts(&app);
        refresh_menus(&app);
        let name = shortcuts::info(&action).map(|a| a.label).unwrap_or("this action");
        return Err(format!("{} cannot use those keys: the system refused them, usually because another app has them. Pick different keys. ({err})", name));
    }
    refresh_menus(&app);
    Ok(shortcuts_json())
}

/// Release every global shortcut while the recorder is listening (so the OS
/// does not swallow the combo being captured), and register them again after.
#[tauri::command]
fn shortcuts_pause(app: tauri::AppHandle, paused: bool) {
    if paused {
        use tauri_plugin_global_shortcut::GlobalShortcutExt;
        let old: Vec<_> = REGISTERED.lock().unwrap_or_else(|p| p.into_inner()).drain(..).collect();
        for (_, sc) in old {
            let _ = app.global_shortcut().unregister(sc);
        }
    } else {
        apply_shortcuts(&app);
    }
}

/// Put every shortcut back to its default.
#[tauri::command]
fn reset_shortcuts(app: tauri::AppHandle) -> R<serde_json::Value> {
    let mut st = load_settings();
    st.shortcuts.clear();
    save_settings(&st)?;
    apply_shortcuts(&app);
    refresh_menus(&app);
    Ok(shortcuts_json())
}

/// Global shortcuts that could not be registered (empty when all work).
#[tauri::command]
fn shortcut_status() -> String {
    SHORTCUT_FAILURES.lock().unwrap_or_else(|p| p.into_inner()).keys().cloned().collect::<Vec<_>>().join(",")
}

/// When idle, a record shortcut brings the editor forward so the choices (and
/// the picker) are visible. While recording the editor stays out of the way.
fn restore_main_if_idle(app: &tauri::AppHandle) {
    let recording = matches!(&*app.state::<AppState>().recording.lock().unwrap_or_else(|p| p.into_inner()), Some(RecSlot::Running(_)));
    if !recording {
        restore_main(app);
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn tray_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    let ov = load_settings().shortcuts;
    let mac = cfg!(target_os = "macos");
    let mut m = MenuBuilder::new(app);
    for id in ["record_toggle", "pause", "record_area", "record_window", "record_screen", "marker",
    ] {
        if let Some(a) = shortcuts::info(id) {
            m = m.item(&MenuItemBuilder::with_id(format!("sc:{id}"), menu_text(a.label, &shortcuts::effective(&ov, id), mac),
                ).build(app)?,
            );
        }
    }
    m.separator()
        .item(&MenuItemBuilder::with_id("tray-show", "Show Booya").build(app)?)
        .item(&MenuItemBuilder::with_id("tray-quit", "Quit Booya").build(app)?)
        .build()
}

// Tray glyphs from the brand kit (brand/assets/tray). Idle and recording
// differ only by the ripple arc. macOS gets black template images that the
// menu bar tints itself; Windows gets a 16 px glyph in ink for a light
// taskbar and in paper for a dark one.
#[cfg(target_os = "macos")]
const TRAY_IDLE: &[u8] = include_bytes!("../icons/tray/tray-idleTemplate@2x.png");
#[cfg(target_os = "macos")]
const TRAY_REC: &[u8] = include_bytes!("../icons/tray/tray-recordingTemplate@2x.png");
#[cfg(target_os = "windows")]
const TRAY_IDLE_LIGHT: &[u8] = include_bytes!("../icons/tray/tray-idle-light.ico");
#[cfg(target_os = "windows")]
const TRAY_REC_LIGHT: &[u8] = include_bytes!("../icons/tray/tray-recording-light.ico");
#[cfg(target_os = "windows")]
const TRAY_IDLE_DARK: &[u8] = include_bytes!("../icons/tray/tray-idle-dark.ico");
#[cfg(target_os = "windows")]
const TRAY_REC_DARK: &[u8] = include_bytes!("../icons/tray/tray-recording-dark.ico");

/// Whether the tray currently shows the recording glyph, so a taskbar theme
/// change can redraw the right one.
#[cfg(any(target_os = "macos", target_os = "windows"))]
static TRAY_REC_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True when the Windows taskbar uses the light theme
/// (`SystemUsesLightTheme` is 1). The Windows default is a dark taskbar.
#[cfg(target_os = "windows")]
fn taskbar_is_light() -> bool {
    booya_core::proc::command("reg")
        .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "/v", "SystemUsesLightTheme"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().last().is_some_and(|v| v == "0x1"))
        .unwrap_or(false)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn tray_glyph(on: bool) -> Option<tauri::image::Image<'static>> {
    #[cfg(target_os = "macos")]
    let bytes = if on { TRAY_REC } else { TRAY_IDLE };
    #[cfg(target_os = "windows")]
    let bytes = match (on, taskbar_is_light()) {
        (false, true) => TRAY_IDLE_LIGHT,
        (true, true) => TRAY_REC_LIGHT,
        (false, false) => TRAY_IDLE_DARK,
        (true, false) => TRAY_REC_DARK,
    };
    tauri::image::Image::from_bytes(bytes).ok()
}

/// "0:42", or "1:02:03" past an hour.
#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
fn clock_label(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// Recorded time so far, with paused stretches left out.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn tray_clock(app: &tauri::AppHandle) -> Option<(String, bool)> {
    let state = app.state::<AppState>();
    let slot = state.recording.lock().ok()?;
    match &*slot {
        Some(RecSlot::Running(s)) => Some((clock_label(s.elapsed().saturating_sub(s.paused()).as_secs()), s.is_paused())),
        _ => None,
    }
}

/// Show the recording time in the tray tooltip ("Booya, recording 0:42")
/// and, on macOS, next to the menu bar glyph.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn tray_show_clock(app: &tauri::AppHandle) {
    let Some(t) = app.tray_by_id("main") else { return };
    let on = TRAY_REC_ON.load(std::sync::atomic::Ordering::Relaxed);
    match tray_clock(app).filter(|_| on) {
        Some((time, paused)) => {
            let _ = t.set_tooltip(Some(format!("Booya, {} {time}", if paused { "paused" } else { "recording" })));
            #[cfg(target_os = "macos")]
            let _ = t.set_title(Some(time));
        }
        None => {
            let _ = t.set_tooltip(Some(if on { "Booya, recording" } else { "Booya" }));
            #[cfg(target_os = "macos")]
            let _ = t.set_title(None::<&str>);
        }
    }
}

/// Swap the tray glyph between idle and recording, and keep the time in the
/// tooltip ticking while recording.
fn tray_recording(app: &tauri::AppHandle, on: bool) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let was_on = TRAY_REC_ON.swap(on, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = app.tray_by_id("main") {
            if let Some(img) = tray_glyph(on) {
                let _ = t.set_icon(Some(img));
            }
            #[cfg(target_os = "macos")]
            let _ = t.set_icon_as_template(true);
        }
        tray_show_clock(app);
        if on && !was_on {
            let app = app.clone();
            std::thread::spawn(move || {
                while TRAY_REC_ON.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    tray_show_clock(&app);
                }
                tray_show_clock(&app);
            });
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (app, on);
}

/// The menu bar (macOS) or tray (Windows) item with quick record.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::tray::TrayIconBuilder;
    let mut b = TrayIconBuilder::with_id("main").menu(&tray_menu(app)?).tooltip("Booya");
    // The idle glyph: a template image on macOS (it follows the light or
    // dark menu bar), the taskbar theme's glyph on Windows.
    if let Some(img) = tray_glyph(false) {
        b = b.icon(img).icon_as_template(cfg!(target_os = "macos"));
    } else if let Some(icon) = app.default_window_icon() {
        b = b.icon(icon.clone());
    }
    let tray = b.build(app)?;
    let _ = tray.set_visible(load_settings().menu_bar);
    Ok(())
}

/// What the updater found, for the banner and Settings > About.
#[derive(serde::Serialize)]
struct UpdateInfo {
    available: bool,
    current: String,
    version: String,
    notes: String,
    date: String,
    /// False when this install cannot replace itself (a .deb or .rpm on Linux).
    can_install: bool,
}

fn can_self_update() -> bool {
    // Linux packages are owned by the package manager. Only an AppImage can replace itself.
    !cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some()
}

/// Ask GitHub Releases whether a newer version exists. Nothing is sent but the
/// request for latest.json, which carries the app version and platform.
#[tauri::command]
async fn check_update(app: tauri::AppHandle) -> R<UpdateInfo> {
    use tauri_plugin_updater::UpdaterExt;
    let current = app.package_info().version.to_string();
    let found = app.updater().map_err(e)?.check().await.map_err(e)?;
    Ok(match found {
        Some(u) => UpdateInfo { available: true, current, version: u.version.clone(), notes: u.body.clone().unwrap_or_default(), date: u.date.map(|d| d.to_string()).unwrap_or_default(), can_install: can_self_update(),
        },
        None => UpdateInfo { available: false, version: current.clone(), current, notes: String::new(), date: String::new(), can_install: can_self_update(),
        },
    })
}

const UPDATING_MSG: &str = "Booya is installing an update and will restart. Wait for it to finish.";

/// Clears `AppState::updating` when an install stops early (an error, or
/// the command being dropped). A successful install restarts the app.
struct UpdatingFlag(tauri::AppHandle);
impl Drop for UpdatingFlag {
    fn drop(&mut self) {
        self.0.state::<AppState>().updating.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Refuses while a take or an export is running, since installing restarts Booya.
fn busy_for_update(state: &AppState) -> R<()> {
    if state.recording.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
        return Err("Stop the recording first. Installing the update restarts Booya.".into());
    }
    if state.exports.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        return Err("Wait for the export to finish. Installing the update restarts Booya.".into());
    }
    Ok(())
}

/// Download the update, verify its signature against the key in the app, install it and restart.
#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> R<()> {
    use tauri::Emitter;
    use tauri_plugin_updater::UpdaterExt;
    if !can_self_update() {
        return Err("This copy was installed from a .deb or .rpm package. Update it with your package manager or download the new release.".into());
    }
    // The install ends with a restart. Doing that in the middle of a take
    // killed ffmpeg before it could finish the file, and the take was lost.
    // The download can take a while, so the `updating` flag keeps a new take
    // or export from starting until the install is done or has failed.
    let state = app.state::<AppState>();
    if state.updating.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("An update is already being installed.".into());
    }
    let _updating = UpdatingFlag(app.clone());
    busy_for_update(&state)?;
    let Some(update) = app.updater().map_err(e)?.check().await.map_err(e)? else { return Err("Booya is already up to date.".into());
    };
    let mut got: u64 = 0;
    let handle = app.clone();
    let bytes = update
        .download(
            move |chunk, total| {
                got += chunk as u64;
                let _ = handle.emit("update-progress", serde_json::json!({ "got": got, "total": total }),
                );
            },
            || {},
        )
        .await
        .map_err(e)?;
    // The flag should have kept everything out, but look again right before
    // the step that restarts: losing a take is much worse than asking the
    // user to click Install again.
    busy_for_update(&state)?;
    update.install(bytes).map_err(e)?;
    app.restart()
}

/// The size the user left the window at last time, in logical pixels.
fn window_size_file(app: &tauri::AppHandle) -> PathBuf {
    app.path().app_data_dir().unwrap_or_else(|_| PathBuf::from(".")).join("window-size.json")
}

/// Put the main window inside the monitor's work area: at most 90% of it,
/// at least 1024x640 when there is room, centred. A size saved on a bigger
/// screen is clamped the same way. Without this the window of an M-series
/// MacBook Air ran off the right and bottom edge.
fn fit_main_window(app: &tauri::AppHandle) {
    use booya_core::windowfit::{fit_window, min_size, Rect};
    let Some(w) = app.get_webview_window("main") else { return;
    };
    let monitor = w.current_monitor().ok().flatten().or_else(|| w.primary_monitor().ok().flatten());
    let Some(m) = monitor else { return };
    let sf = m.scale_factor();
    let wa = m.work_area();
    let work = Rect {
        x: wa.position.x as f64 / sf,
        y: wa.position.y as f64 / sf,
        w: wa.size.width as f64 / sf,
        h: wa.size.height as f64 / sf,
    };
    // The saved size, else the size from tauri.conf.json.
    let saved = std::fs::read(window_size_file(app))
        .ok()
        .and_then(|b| serde_json::from_slice::<(f64, f64)>(&b).ok())
        .filter(|(sw, sh)| *sw > 100.0 && *sh > 100.0);
    let wanted = saved.unwrap_or_else(|| match w.inner_size() {
        Ok(s) => (s.width as f64 / sf, s.height as f64 / sf),
        Err(_) => (1360.0, 860.0),
    });
    let r = fit_window(wanted, work);
    let (mw, mh) = min_size(work.w, work.h);
    let _ = w.set_min_size(Some(tauri::LogicalSize::new(mw, mh)));
    let _ = w.set_size(tauri::LogicalSize::new(r.w, r.h));
    let _ = w.set_position(tauri::PhysicalPosition::new((r.x * sf).round() as i32, (r.y * sf).round() as i32,
    ));
}

/// Remember the window size for the next start (not when maximised).
fn remember_main_window(window: &tauri::Window) {
    if window.label() != "main" || window.is_maximized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
        return;
    }
    let (Ok(size), Ok(sf)) = (window.inner_size(), window.scale_factor()) else { return;
    };
    let app = window.app_handle();
    let path = window_size_file(app);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, serde_json::to_vec(&(size.width as f64 / sf, size.height as f64 / sf)).unwrap_or_default(),
    );
}

fn main() {
    booya_core::input::run_keyhook_if_requested();
    use tauri_plugin_global_shortcut::ShortcutState;
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, sc, ev| {
                    if ev.state() != ShortcutState::Pressed {
                        return;
                    }
                    let id = REGISTERED.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(_, s)| s == sc).map(|(a, _)| a.clone());
                    if let Some(id) = id {
                        run_action(app, &id);
                    }
                })
                .build(),
        )
        .on_menu_event(|app, event| {
            let id = event.id().0.clone();
            if let Some(action) = id.strip_prefix("sc:") {
                run_action(app, action);
                return;
            }
            match id.as_str() {
                "tray-show" => restore_main(app),
                "tray-quit" => {
                    // Never quit under a running recording: bring the editor up so it can be stopped.
                    let recording = matches!(&*app.state::<AppState>().recording.lock().unwrap_or_else(|p| p.into_inner()), Some(RecSlot::Running(_)));
                    if recording {
                        restore_main(app);
                    } else {
                        app.exit(0);
                    }
                }
                "pause" => {
                    let _ = pause_recording(app.clone(), None);
                }
                "record" => {
                    let _ = app.emit("global-record", ());
                }
                _ => {
                    let _ = app.emit("menu", id);
                }
            }
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                remember_main_window(window);
            }
            // The taskbar may have switched between light and dark.
            #[cfg(target_os = "windows")]
            if matches!(event, tauri::WindowEvent::ThemeChanged(_)) {
                tray_recording(window.app_handle(), TRAY_REC_ON.load(std::sync::atomic::Ordering::Relaxed));
            }
        })
        .setup(move |app| {
            fit_main_window(app.handle());
            // Bound shortcuts work from any app. A failure (another app owns the
            // keys) is shown on Settings > Shortcuts.
            apply_shortcuts(app.handle());
            #[cfg(target_os = "macos")]
            build_menu(app.handle())?;
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                if let Err(err) = build_tray(app.handle()) {
                    eprintln!("tray unavailable: {err}");
                }
            }
            let removed = apply_retention(app.handle());
            if removed > 0 {
                eprintln!("retention: removed {removed} old recordings");
            }
            Ok(())
        })
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            open_recording,
            initial_project,
            load_project,
            save_project, open_project, pick_folder, save_project_bundle, duplicate_project, autosave_project, relocate_media, discard_autosave, recent_projects, forget_recent, import_clip,
            regenerate_zoom, key_track, check_update, install_update, input_monitoring_status, open_input_monitoring_settings,
            preview,
            export_interactive,
            background_import,
            background_recents,
            background_thumb,
            export_video,
            list_presets,
            save_preset,
            apply_preset,
            start_recording,
            stop_recording,
            cancel_countdown,
            countdown_done,
            rec_status,
            request_stop,
            discard_recording,
            proxy_ensure,
            proxy_path,
            audio_preview,
            audio_bytes,
            audio_preview_wav, permissions_list, permissions_request, audio_native_load, audio_native_music, audio_clock_offset, audio_play, audio_pause, audio_seek, audio_set_rate, audio_set_volume, audio_state, audio_diag_log,
            mic_list,
            mic_meter_start,
            mic_meter_stop,
            rec_mic_status,
            storage_report,
            storage_delete,
            storage_clear_proxies,
            ai_status,
            ai_self_test,
            models_download_recommended,
            shortcut_status, get_shortcuts, set_shortcut, reset_shortcuts, shortcuts_pause, drop_marker,
            set_glass_ui, glass_native, os_reduce_transparency, set_menu_bar,
            models_list,
            model_download,
            model_delete,
            ai_transcribe,
            ai_autocut,
            ai_redact,
            ai_docs,
            export_captions,
            write_text,
            make_sample,
            ai_demo_ready,
            cancel_auto_edit,
            cancel_export,
            cancel_model_download,
            reveal,
            ffmpeg_status,
            pick_save,
            pick_open,
            pause_recording,
            screen_snapshot, capture_sources, capture_thumb,
            raw_frame,
            get_settings,
            set_retention,
            list_recordings,
            delete_recording,
            delete_all_data,
            cloud_status,
            cloud_set_key,
            cloud_remove_key,
            cloud_consent,
            cloud_configure,
            cloud_preview,
            cloud_tts,
            s3_get,
            s3_set,
            s3_upload
        ])
        .build(tauri::generate_context!())
        .expect("error while building Booya")
        .run(|app, event| {
            // Quitting must not leave ffmpeg recording or a mic meter running:
            // drop the live sessions, whose Drop stops their child processes.
            if let tauri::RunEvent::Exit = event {
                let st = app.state::<AppState>();
                let rec = st.recording.lock().ok().and_then(|mut g| g.take());
                drop(rec);
                let meter = st.meter.lock().ok().and_then(|mut g| g.take());
                drop(meter);
                let dec = st.decoder.lock().ok().and_then(|mut g| g.take());
                drop(dec);
            }
        });
}
