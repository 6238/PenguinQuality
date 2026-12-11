# Penguin Quality

Main goal: Penguin Quality is a tool to help pit crews diagnose and fix issues efficiently and give them confidence in their robot going into the next match.

See [CONTEXT.md](CONTEXT.md) for the domain glossary and [docs/adr/](docs/adr/) for architecture decisions.

## What It Does

- **Sync & Day Timeline**: pulls Log Files from SystemCore/rio, the Driver Station, and PhotonVision (`photonvision.local` or multiple coprocessors) into Pacific-Time Day folders (`%LOCALAPPDATA%\PenguinQuality\sessions\<YYYY-MM-DD>\`) with a `timeline.json` index, then mirrors Days to Google Drive when online. Never edits or splits Log Files.
- **Deploy Directory & Robot Cache**: Rules (`rules.yaml`), pit-crew device names (`names.yaml`, wpilog fields + CAN ID/bus for `.hoot` logs), and Match Checklist items (`checklist.yaml`) live in the robot's `src/main/deploy/`. On connect, Sync pulls and caches them from `/home/systemcore/deploy` (or `/home/lvuser/deploy`) into `%LOCALAPPDATA%\PenguinQuality\deploy-cache`. An explicit Deploy Directory override lets you evaluate against a local repo or past ruleset.
- **Prematch & Postmatch**:
  - **Prematch**: detects a robot Utility Mode (`/PenguinQuality/UtilityMode` or configured OpMode) over NT4, syncs immediately when it ends, evaluates Rules over the Utility Mode sample window, shows the Verdict alongside the per-Match human **Checklist**, and publishes retained `/PenguinQuality/Verdict*` topics back to the robot for LEDs.
  - **Game Piece tests**: a Utility Mode that needs a Game Piece publishes what to load on `/PenguinQuality/GamePiecePrompt` (and resets `/PenguinQuality/GamePieceLoaded` to `false`). Prematch shows **Game Piece loaded?** with a button; pressing it publishes `true` and the robot runs. The Match Simulator's **Game Piece** box does the same without a robot.
  - **Postmatch**: runs once after a Match (auto-loaded in the UI if a Match ended less than 15 minutes ago). Missing Sync sources and mid-Match reboots are Timeline Gaps handled by deletable Rules (`reboot`, `source_gap`).
- **Fast Rules & CEL**: named single-pass checks (`min`, `max`, `last`, `delta`, `always_true`, `never_true`, `path_resistance`, `friction`, `reboot`, `source_gap`, `wiring`, `photon_version`, `ds_errors`) with cached measurements, supporting both `op`/`value` and optional CEL `expr:` predicates. `friction` fits stator current against speed over the fixed-voltage levels of a Controlled Actuation test (static friction, speed-dependent friction, ripple at steady speed). `ds_errors` (Postmatch) reads the errors the Driver Station logged during the Match (`FIRST_DS_*.wpilog`, `DS:/Dscomm/Console/ErrorInfo` and crash reports, decoded with the log's own protobuf schema): robot-code `reportError`s, WPILib, and Phoenix CAN errors. Errors and crashes fail, warnings are listed; `ignore_codes:` drops known codes, and CEL gets `errors`, `warnings`, `crashes`, and `codes`. Every Report keeps each Rule's measured numbers (`measurements`) so later Reports can compare against them.
- **PhotonVision logs**: the coprocessor's own logs say what the robot log can't. Add `explain: photon` to a camera Rule and each Postmatch Failure says why vision dropped: the coprocessor lost power (its log stops and a fresh boot follows), PhotonVision crashed (restarted on a machine that stayed up), the network dropped (PhotonVision kept running but lost SystemCore or its Ethernet link), or a USB camera misbehaved. Logs from a coprocessor with no clock battery (filed under the wrong year) are tied to the Match by the event and match number PhotonVision records, and lined up with the robot's clock by its enable/disable changes. `photon_version` compares the coprocessor's PhotonVision version with the PhotonLib in `vendordeps/photonlib.json` at the commit the robot ran (`/RealMetadata/GitSHA`), read from the Deploy Directory's git repo.
- **Wiring Map**: the Names File's `buses:` section lists each CAN bus's devices in wire order. The `wiring` Rule reads hoot logs to find dropouts, missing devices, and reboots, and says where to look first: a chain wire, one connector, a whole bus, or power. The **Wiring** tab draws every bus and device, from a Report or live from the robot over NT4. See [docs/wiring.md](docs/wiring.md).
- **Robot library** (`java/`): a WPILib vendordep for the robot side. `PrematchTest` runs a Prematch test as a list of timed Steps (with the Game Piece handshake and a ready-made friction sweep), and `PenguinQuality.verdict()` gives the Verdict to LED code. See [java/README.md](java/README.md).
- **Phoenix import**: `names import` reads every CTRE device's Tuner X name, CAN ID, model, and bus from the robot's Phoenix Diagnostic Server (port 1250, the server Tuner X uses) and adds new devices to the Names File or renames ones whose Tuner name changed. It edits the file in place, keeping comments, `fields:`, and `buses:` chains, and never removes a device; it lists devices still unnamed in Tuner and Names File devices the robot didn't report. Wire order and wpilog fields still come from you.
- **Silenced Rules**: on any Failure card, **Silence for N Matches** stops that Rule turning the Verdict Red for the next N Matches (each Postmatch Report uses one; Prematch honors it without using one). Silenced Failures still show on the Report, and the robot LED follows the silenced Verdict. Silences live on the laptop (`%LOCALAPPDATA%\PenguinQuality\silences.json`), never in the Rules File, and never rewrite an existing Report.
- **Match Simulator** (`pq-matchsim`): a fake SystemCore for testing without a robot. It serves NT4 on `127.0.0.1:5810`, steps through past Matches from a season folder or the Library (queue → auto → teleop → FMS detach), and at the end of each Match drops that Match's Log Files into a fake robot, renamed so the Match "just ended". Penguin Quality runs in a sandbox (its own Library, settings, and Silences; no Google Drive mirror), so you can watch Sync, Postmatch auto-load, Silences, and the LED Verdict (shown in the simulator) end to end. Auto-advance plays the whole event; unticking **Robot reachable** unplugs the robot. **Run Utility Mode** tests Prematch: the season logs have no Utility Mode in them, so the simulator writes a small test log for the run (passing every Rule it can, or with **healthy** unticked, failing one) before it clears the mode.
- **Read-Only Backtest**: tests candidate Rules against past Matches in the local Library and Google Drive season folder without rewriting Reports, reporting Red rate, failing Matches, and measured `min`/`p50`/`p90`/`max` distributions.

## Usage

Run the pit-crew UI (starts background Sync automatically):

```powershell
cargo run --release
```

### Desktop shortcut

```powershell
cargo build --release
.\target\release\penguin-quality.exe install --sim
```

Copies both apps into `%LOCALAPPDATA%\PenguinQuality\bin` and puts **Penguin Quality** and **PQ Match Simulator** shortcuts on the Desktop and in the Start Menu (so Start search finds them). Re-run after rebuilding to update the installed copy (close the app first). `--no-copy` points the shortcut at the build instead.

### Match Simulator

```powershell
cargo run --release --bin pq-matchsim
```

Pick a folder of past Matches (defaults to the season folder) and a Deploy Directory, click **Launch Penguin Quality**, then **Play next**. Stop the WPILib simulator first; both want port 5810. The sandbox lives in `%LOCALAPPDATA%\PenguinQuality\matchsim` and is cleared each time the simulator starts (**Reset sandbox** clears it mid-run). Back-to-back replays are spaced so logs never overlap; the simulated robot clock can run ahead of the wall clock to do that. The **Wiring** card publishes live CAN status for every device in the Names File, for the Wiring tab's live view: click a device to unplug it, or right-click for a loose connector (flicker), a cut wire, or a reboot; each bus also has a bus-errors switch.

### CLI

```powershell
# One Sync cycle (rio + Driver Station + PhotonVision -> Day Timeline -> Report -> Robot LED)
cargo run --release -- sync --once

# Evaluate a .wpilog or match folder (uses Deploy Directory override or cached robot deploy)
cargo run --release -- report "G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q67" [--deploy DIR]

# Read-only Backtest against Library + Google Drive season folder
cargo run --release -- backtest [--rule-file FILE | --rule-yaml YAML] [--rule-id ID] [--season DIR] [--event NAME] [--json]

# Desktop shortcut (copies into %LOCALAPPDATA%\PenguinQuality\bin)
cargo run --release -- install [--sim] [--no-copy]

# Convert an old event/match folder tree (or flat dump) into Day folders + timeline.json
# (dry run unless --apply; copies unless --move; non-log files kept in _legacy/)
cargo run --release -- migrate <OLD_FOLDER> <NEW_SEASON_FOLDER> [--apply] [--move] [--reports [--deploy DIR]]

# Rebuild every Day timeline.json in the Library, moving robot logs into the Day their
# robot clock says (robot filenames may be UTC, so evening Matches carry tomorrow's date)
cargo run --release -- rebuild

# Add/rename Names File devices from Phoenix Tuner X names (dry run unless --apply;
# --apply needs a repo Deploy Directory, not the robot cache)
cargo run --release -- names import [--robot HOST] [--deploy DIR] [--apply]

# Publish a Verdict to robot NT4 (/PenguinQuality/Verdict*) for bench testing
cargo run --release -- publish [--robot HOST] [--verdict green|red]
```

### Settings

The **Settings** tab sets the Library folder, the Google Drive backup (on/off, folder, Back up now, and which Days are still waiting), the Season folder, robot address, PhotonVision hosts, Driver Station log folder, and the Rules folder. They save to `settings.json` in the app data folder, and Sync uses them on its next pass. The header shows the backup state. The variables below win over Settings.

### Environment

| Variable | Effect |
| --- | --- |
| `PENGUIN_QUALITY_HOME` | App data folder (Library, settings, Silences, deploy cache). The Match Simulator sets it to sandbox the app. |
| `PENGUIN_QUALITY_ROBOT` | Robot host (default `robot.local`). |
| `PENGUIN_QUALITY_ROBOT_LOCAL_LOGS` | Read robot Log Files from a folder instead of SFTP. |
| `PENGUIN_QUALITY_PHOTON_FROM` | Read PhotonVision Log Files from a folder instead of SFTP. |
| `PENGUIN_QUALITY_DS` | Driver Station log folder. |
| `PENGUIN_QUALITY_CLOUD` | Cloud mirror folder, or `off`. |
| `PENGUIN_QUALITY_DEPLOY` | Deploy Directory override. |

## Templates & Dependencies

- Starter templates live in [rules/default.yaml](rules/default.yaml), [rules/names.yaml](rules/names.yaml), and [rules/checklist.yaml](rules/checklist.yaml) — copy them into your robot repo's `src/main/deploy/` as `rules.yaml`, `names.yaml`, and `checklist.yaml`.
- Motor power-path resistance and the Wiring Map convert sibling `.hoot` logs with [owlet](https://docs.ctr-electronics.com/cli-tools.html) (`%LOCALAPPDATA%\PenguinQuality\owlet.exe`, `PENGUIN_QUALITY_OWLET`, or `PATH`).
