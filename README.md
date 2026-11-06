# Penguin Quality

Main goal: Penguin Quality is a tool to help pit crews diagnose and fix issues efficiently and give them confidence in their robot going into the next match.

Core Features:

- Semi-Automatic Log Sync and Storage from Robot -> Laptop -> Cloud
- Post Match Report Card showing actionable detected issues during a match
- Prematch Checklist and automatic robot utility mode to detect issues
- Highly configurable post and prematch rules with good default configs
- USB stick quick debug for simple issues that require no extra logged data

## Post-match report (console prototype)

Single-file Rust executable. Rules live in `rules/default.yaml`. Point it at an AdvantageKit `.wpilog` or a match/event folder of them:

```
cargo run --release -- report "G:\Shared drives\Popcorn Penguins\RobotLogs\2026-Rebuilt\ChezyChamps\cc_Q67"
```

Device names come from `rules/names.yaml` (wpilog fields and CAN ID / bus). Sibling Phoenix `.hoot` logs are converted with [owlet](https://docs.ctr-electronics.com/cli-tools.html) (`%LOCALAPPDATA%\PenguinQuality\owlet.exe` or PATH) for the motor power-path resistance check.
