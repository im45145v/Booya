# Booya, notes for Claude

Booya is a free, open source screen recorder for product demos on Windows, macOS and Linux. It records the screen, mic, system audio, camera and an input log, then an editor adds auto zoom on clicks, a smooth cursor, captions, cuts and secret blurring, and exports MP4, WebM or GIF. Everything runs on the user's computer: no account, no telemetry, and the network is only used for model downloads, updates and opt in cloud features. The README says what users see; `docs/ARCHITECTURE.md` is the code map.

## Layout

| Path | What |
|---|---|
| `crates/booya-core` | Engine: capture, input log, zoom, compositor (`render.rs`), export, project model, ffmpeg wrappers. No GUI |
| `crates/booya-ai` | Local models: whisper.cpp captions, OCR blur (`redact.rs`), model downloads (`models.rs`), the auto edit pipeline (`pipeline.rs`), cloud providers |
| `crates/booya-cli` | The `booya` command. Thin: parses args, calls the two crates |
| `src-tauri` | The desktop app (`booya-app`). Tauri 2 commands live in `src/main.rs` and are registered in `generate_handler!` near the end |
| `ui/` | Editor front end. Plain HTML, CSS and JS, no bundler. Calls Rust with `invoke` |
| `tests/js` | Node tests for editor logic, run by `scripts/js-tests.mjs` |
| `tests/e2e` | Python and Playwright tests that drive the real UI against `shim.js`, a stand in for Tauri |
| `docs/` | Architecture, sync measurements, editing rules, releasing, release notes |

## Rules that hold the design together

1. One render path. The preview and the export both call `Renderer::render`. The UI never draws video pixels.
2. One clock per recording. Every capture records wall clock times against the same start, and `finalize.rs` lines them up. Never assume a fixed frame rate or that two processes started together. Read `docs/SYNC.md` before touching capture, finalize, captions timing or export audio.
3. Everything is an inspectable file, and the CLI can do what the editor does. New features should be reachable from `booya-cli` when that makes sense.
4. Long jobs are cancellable. Auto edit, export, the countdown and model downloads all take a cancel flag in `AppState`; follow the same pattern for anything new that can run for more than a few seconds.
5. Child processes are spawned only through `booya_core::proc` so Windows never flashes a console.

## Commands

```sh
just test-core          # quickest Rust loop (booya-core lib tests)
just test-rust          # booya-core and booya-ai tests
just test-js            # editor JS tests
just lint               # clippy, warnings are errors
just ci                 # everything CI runs, in the shared ci profile
```

Set `GGML_NATIVE=OFF` when building whisper.cpp, as CI does. The repo is not rustfmt formatted and CI does not check formatting, so do not reformat files you did not change.

On a headless Linux box without WebKitGTK the `src-tauri` crate does not build. Test the crates you can, and say in the pull request that the app crate was only built in CI.

## Pull requests

- One change per pull request, branched from `main`. Nobody pushes to `main`.
- Fill in `.github/pull_request_template.md`, including what was only tested in CI and still needs a real machine. Capture, sync and touch changes always need real hardware.
- Add or update a test when fixing a bug in `booya-core`, especially `zoom.rs`, `events.rs` and capture timing.
- CI runs on Ubuntu, macOS and Windows and takes about 15 minutes. A package install failure is usually a slow mirror; re-run before digging in.
- Releases are tagged by the maintainer only. See `docs/RELEASING.md`.

## Writing style

UI copy, docs and release notes follow `brand/README.md`: short plain sentences, no exclamation marks, no emoji in the UI, no em dashes, and the name is always "Booya". Orange (`--by-signal`) is only for the record dot, Stop, the click ripple and the focus ring.

## Agents and skills in this repo

- `.claude/agents/sync-auditor.md` checks a change against the sync rules.
- `.claude/agents/rust-change-reviewer.md` reviews Rust changes for correctness and cross platform `cfg` gaps.
- `.claude/agents/brand-voice-reviewer.md` checks copy against the brand voice.
- `.claude/agents/issue-scout.md` turns a GitHub issue into a scoped plan with the files to touch.
- `.claude/skills/booya-ci-local` runs what CI runs, as far as this machine allows.
- `.claude/skills/add-tauri-command` is the checklist for a new backend command the editor calls.
- `.claude/skills/booya-release-notes` writes `docs/release-notes/vX.Y.Z.md` in house style.
