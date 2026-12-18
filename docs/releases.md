# Windows releases

Merge the updater into main first. For the first release, keep Cargo at 0.1.0. From a clean checkout of main containing the workflow, run in PowerShell:

```powershell
git pull --ff-only origin main
cargo test --release --locked
git tag v0.1.0
git push origin v0.1.0
```

Stop on any failure. Check the Release workflow in Actions. The public Release should have both Windows exes and SHA256SUMS.txt. For later releases, bump the package version, run `cargo build --release`, commit the manifest and lockfile, and tag that commit with the matching v-prefixed version. A tag such as `v0.1.1-beta.1` publishes a prerelease.

For first install, download penguin-quality.exe. For the optional Match Simulator, put pq-matchsim.exe beside it. Compare `Get-FileHash .\*.exe -Algorithm SHA256` with the Release checksums. Run `.\penguin-quality.exe install` (add `--sim` for the simulator), then use the shortcut. See [unsigned deployment](code-signing.md) for school laptops.

## Test without publishing

Build two versions into separate folders, retaining both exes from each. On Windows with Python 3, run `python tools/test-update.py path/to/old path/to/new`. The test opens two temporary app installations and waits for the two-minute idle period. Leave their windows alone. It serves a valid release to one and a checksum-matched invalid executable to the other. It checks the backups, installed files, rollback state and running processes, then closes the test copies.

For a manual trial, set `PENGUIN_QUALITY_UPDATE_URL` in the test process to a trusted releases endpoint, such as `https://api.github.com/repos/OWNER/REPO/releases`. Stable appends `/latest`. Beta reads the list at the supplied URL. The override can deliver executable code. Use a disposable install with its own LOCALAPPDATA and PENGUIN_QUALITY_HOME. Clear the override after testing.
