---
name: booya-ci-local
description: Run what Booya's CI runs on this machine before pushing, and say which parts could not run here. Use before opening or updating a pull request in this repo.
---

# Run Booya's checks locally

CI (`.github/workflows/ci.yml`) runs on Ubuntu, macOS and Windows in the `ci` profile. Run the same steps here, in this order, and stop at the first failure.

```sh
export GGML_NATIVE=OFF          # as CI does, so whisper.cpp builds portably
node scripts/js-tests.mjs       # editor JS tests, seconds
python3 scripts/test_make_latest_json.py
cargo test --profile ci -p booya-core -p booya-ai
cargo build --profile ci --workspace
cargo clippy --profile ci --workspace --all-targets -- -D warnings
target/ci/booya syncprobe       # needs ffmpeg on PATH
```

`just ci` runs the same list.

## When a step cannot run here

- `src-tauri` needs WebKitGTK and GTK dev packages on Linux (see the apt line in `ci.yml`). Without them, build and lint only the crates that compile:

  ```sh
  cargo test -p booya-core -p booya-ai
  cargo clippy -p booya-core -p booya-ai -p booya-cli --all-targets -- -D warnings
  ```

  and run `node --check ui/main.js` on any changed UI file. Say in the pull request that the app crate was only built in CI. Don't install system packages to get around this without the user's go ahead.
- The first build compiles whisper.cpp and takes a few minutes. Later runs reuse it.
- `syncprobe` needs ffmpeg. Skip it if ffmpeg is missing and say so.
- Real capture, mic, camera and touch can't be tested headless. List them as "needs a real machine".

## Report

Give one line per step: passed, failed (with the first error), or not run (with why). Don't call the change ready if any step failed.
