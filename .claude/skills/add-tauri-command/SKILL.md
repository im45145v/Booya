---
name: add-tauri-command
description: Checklist for adding a backend command that Booya's editor calls with invoke, from the crate function to the UI and tests. Use when a feature needs new Rust behind a button.
---

# Add a Tauri command to Booya

Work outside in: the logic goes in a crate, the command is a thin wrapper, the UI only calls it.

1. **Put the logic in a crate.** `booya-core` for media, capture and project work; `booya-ai` for models and the auto edit pipeline. Give it a unit test there. If it can run long, take a `cancelled: impl Fn() -> bool` and check it often (see `models::download_cancellable` or `pipeline::demo_ready_cancellable`), and clean up partial files on cancel.
2. **Expose it in the CLI when it makes sense** (`crates/booya-cli`), so it can be scripted and tested without a window.
3. **Write the command** in `src-tauri/src/main.rs`:
   - `#[tauri::command]`, return `R<T>` (a `Result<T, String>`), map errors with `.map_err(e)`.
   - Run slow work inside `blocking(move || { ... }).await`.
   - Report progress with `progress(&app, "task-name", fraction, message)`; the UI listens to `ai-progress`.
   - Keep cancel flags and other shared state in `AppState`. Recover from a poisoned lock with `.lock().unwrap_or_else(|p| p.into_inner())`, and never hold a lock across a long job.
   - Only write files to paths the user picked (`granted`), and spawn processes through `booya_core::proc`.
4. **Register it** in the `generate_handler![...]` list near the end of `main.rs`. A command that isn't listed fails at runtime with "command not found", not at compile time.
5. **Call it from the UI** with `await invoke('command_name', { camelCaseArg })`. Tauri turns `snake_case` Rust arguments into `camelCase` on the JS side. Show errors with `fail(e)` and state with `status(text, kind)`. Copy follows the brand voice (`brand/README.md`).
6. **Tests.** Pure UI logic goes in a module with a `tests/js/*.test.js` file. A flow through the real UI goes in `tests/e2e`, where `shim.js` stands in for Tauri and the Python harness answers each command.
7. **Check** with the `booya-ci-local` skill. Say in the pull request if the app crate was only built in CI.
