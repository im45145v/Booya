---
name: booya-release-notes
description: Write docs/release-notes/vX.Y.Z.md for a Booya release from the pull requests merged since the last tag, in house style. Use when the maintainer prepares a release pull request.
---

# Write Booya release notes

The release workflow publishes `docs/release-notes/vX.Y.Z.md` as the GitHub Release body and the updater's notes, so the file name must match the tag exactly. Only the maintainer tags; this skill only writes the file and the version bump described in `docs/RELEASING.md`.

1. Find the last release: the newest file in `docs/release-notes/` and its tag.
2. List what merged since: `gh api 'repos/im45145v/booya/pulls?state=closed&per_page=50'` and keep the ones with `merged_at` after the last release. Read each description, not only the title.
3. Read the previous notes file and copy its shape: one opening paragraph that says what the release brings, then sections such as "New", "Sync and recording", "Safety", "Behind the scenes".
4. Write each item from the user's side, in plain sentences, with the pull request number in brackets, like "(#56)". Link fixed issues.
5. Add what people need to do (grant a permission again, a setting that moved) and what was not tested on real hardware. Never claim a real machine test that the pull requests don't report.
6. House style: short sentences, no exclamation marks, no em dashes, the name is always Booya.
7. Bump the version in `Cargo.toml` (`[workspace.package] version`) and `src-tauri/tauri.conf.json`, run `cargo check` so `Cargo.lock` updates, and put all of it in one pull request.

Hand it back to the maintainer for review and the tag.
