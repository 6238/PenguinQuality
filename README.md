# Penguin Quality

A Red/Green Prematch and Postmatch checker for FRC pit crews.

See [CONTEXT.md](CONTEXT.md) for the domain glossary and [docs/adr/](docs/adr/) for architecture decisions.

## What It Does

- **Sync & Day Timeline**: pulls Log Files from SystemCore/rio, the Driver Station, and PhotonVision (`photonvision.local` or multiple coprocessors) into Pacific-Time Day folders (`%LOCALAPPDATA%\PenguinQuality\sessions\<YYYY-MM-DD>\`) with a `timeline.json` index, then mirrors Days to Google Drive when online. Never edits or splits Log Files.
- **Deploy Directory & Robot Cache**: Rules (`rules.yaml`), pit-crew device names (`names.yaml`, wpilog fields + CAN ID/bus for `.hoot` logs), and Match Checklist items (`checklist.yaml`) live in the robot's `src/main/deploy/`. On connect, Sync pulls and caches them from `/home/systemcore/deploy` (or `/home/lvuser/deploy`) into `%LOCALAPPDATA%\PenguinQuality\deploy-cache`. An explicit Deploy Directory override lets you evaluate against a local repo or past ruleset.
- **Prematch & Postmatch**:
  - **Prematch**: detects a robot Utility Mode (`/PenguinQuality/UtilityMode` or configured OpMode) over NT4, syncs immediately when it ends, evaluates Rules over the Utility Mode sample window, shows the Verdict alongside the per-Match human **Checklist**, and publishes retained `/PenguinQuality/Verdict*` topics back to the robot for LEDs.
  - **Postmatch**: runs once after a Match (auto-loaded in the UI if a Match ended less than 15 minutes ago). Missing Sync sources and mid-Match reboots are Timeline Gaps handled by deletable Rules (`reboot`, `source_gap`).
- **Fast Rules & CEL**: named single-pass checks (`min`, `max`, `last`, `delta`, `always_true`, `never_true`, `path_resistance`, `reboot`, `source_gap`, `wiring`) with cached measurements, supporting both `op`/`value` and optional CEL `expr:` predicates.
- **Wiring Map**: the Names File's `buses:` section lists each CAN bus's devices in wire order. The `wiring` Rule reads hoot logs to find dropouts, missing devices, and reboots, and says where to look first: a chain wire, one connector, a whole bus, or power. The **Wiring** tab draws every bus and device, from a Report or live from the robot over NT4. See [docs/wiring.md](docs/wiring.md).
- **Read-Only Backtest**: tests candidate Rules against past Matches in the local Library and Google Drive season folder without rewriting Reports, reporting Red rate, failing Matches, and measured `min`/`p50`/`p90`/`max` distributions.

## Usage

Run the pit-crew UI (starts background Sync automatically):

```powershell
cargo run --release
```

### CLI

```powershell
# One Sync cycle (rio + Driver Station + PhotonVision -> Day Timeline -> Report -> Robot LED)
cargo run --release -- sync --once

# Evaluate a .wpilog or match folder (uses Deploy Directory override or cached robot deploy)
cargo run --release -- report "G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q67" [--deploy DIR]

# Read-only Backtest against Library + Google Drive season folder
cargo run --release -- backtest [--rule-file FILE | --rule-yaml YAML] [--rule-id ID] [--season DIR] [--event NAME] [--json]

# Rebuild every Day timeline.json in the Library
cargo run --release -- rebuild

# Publish a Verdict to robot NT4 (/PenguinQuality/Verdict*) for bench testing
cargo run --release -- publish [--robot HOST] [--verdict green|red]
```

## Templates & Dependencies

- Starter templates live in [rules/default.yaml](rules/default.yaml), [rules/names.yaml](rules/names.yaml), and [rules/checklist.yaml](rules/checklist.yaml) — copy them into your robot repo's `src/main/deploy/` as `rules.yaml`, `names.yaml`, and `checklist.yaml`.
- Motor power-path resistance and the Wiring Map convert sibling `.hoot` logs with [owlet](https://docs.ctr-electronics.com/cli-tools.html) (`%LOCALAPPDATA%\PenguinQuality\owlet.exe`, `PENGUIN_QUALITY_OWLET`, or `PATH`).
