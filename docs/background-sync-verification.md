# Background Sync verification

Verified on Windows on 2026-12-18, using this branch's release binaries.

- PASS for the library suite with 137 tests passing. Three pre-existing tests stay
  ignored, covering real-Day data and a benchmark.
- PASS for the release build of both binaries with the locked dependencies. Existing
  `russh 0.54.5` future-compatibility diagnostics remain.
- PASS for file rotation, ties, missing listings, last-file completion, reconnect,
  state persistence, separate source reachability and numbered bus identities.
- PASS for Cloud copies with internet forced unavailable, retaining open files and
  retrying when the Drive folder returns.
- PASS for a same-size Hoot refresh, failed-transfer holdback across restart, and
  replacing the older Cloud bytes only after a complete final copy.
- PASS for keeping the previous copy on a failed transfer and preserving a longer
  recording when a shorter snapshot appears.
- PASS for Windows singleton rejection and status heartbeat.
- PASS for GUI closure while the separate Sync process survives.
- PASS for the last local Driver Station Log File reaching a local Cloud test folder
  with no robot reachable.
- PASS for updater pause, restart suppression while the guard is held, and restarting
  after release.
- PASS for `penguin-quality install --sim`, matching installed binary hashes, and
  the Windows login registry entry. The registered `conhost.exe --headless` command
  also started a worker that survived console detachment.
- PASS for `git diff --check`.

The final unit command was `cargo test --release --locked --offline --lib -j 2 --quiet`.
The build used `cargo build --release --locked --offline --bins -j 2`. Both used
`--target-dir C:/Users/ryan/Dev/PenguinQuality/target` to reuse dependency artifacts.
The resulting binaries were copied to this worktree's `target/verified` before install.

The process checks used an isolated app data folder and a local Cloud destination.
The install check used a process-local `PENGUIN_QUALITY_CLOUD=off`. All verification
workers were stopped afterward. The login entry remains installed and uses normal
settings at the next login. No code or team data was published during these checks.

Google documents shared drives as streamed and offline edits as cached until upload.
A physical radio/offline/shared-drive/reconnect round trip was not performed. It would
write into the team's Drive. Remote SFTP was not exercised against a physical robot.
The code checks FMS again before opening every robot SFTP session and defers when
FMS is attached or its state is unknown.

Unseen source bytes can still be lost if the robot loses power or deletes a Log File
before Sync fetches them. A prolonged radio outage can finish a captured snapshot
before the writer really stops. Sync can repair it later while the source retains the
file. Non-Hoot same-size rewrites and source-file reuse are outside the supported
append-record behavior. Disk failure and a source disappearing before the next retry
remain possible losses. The Library is retained independently of Drive's upload cache.
