# Live Watch

Live Watch checks the robot **while it runs** and alerts the crew the moment a Live Check
fails, in a Work Session or in a Match. It needs no setup: no Names File, no device list,
no robot code changes. A Live Check whose data isn't there is **Skipped**, never failed and
never "warned". Postmatch still writes the Match Verdict from the Synced Log Files; Live
Watch never writes a Report.

## Sources (all read-only)

| Source | What it gives | Where it works |
| ------ | ------------- | -------------- |
| Robot NT4 (port 5810), where AdvantageKit's `NT4Publisher` is enabled (`/AdvantageKit/...`) | `SystemStats` (roboRIO: `BrownedOut`, `CANBus/OffCount`, `CommsDisableCount`; SystemCore: `FaultCounts/Brownout`, `FaultCounts/CANBusDown`), every `*Connected` boolean the code logs, `Timestamp`, and **the console** (`RealOutputs/Console`, captured by AdvantageKit on both roboRIO and SystemCore) | Work Session and Match. 5810 is inside the field's open 5800-5810 range. |
| roboRIO RioLog (TCP 1741) | Print frames and structured error frames, decoded per [WPILib RioLog](https://github.com/wpilibsuite/vscode-wpilib/blob/main/vscode-wpilib/src/riolog/shared/message.ts) | Pit only, unverified on hardware |
| SystemCore system server NT4 (port 6810)  `/Netcomm/Console/ConsoleLine` and `ErrorInfo` | The robot program's console without AdvantageKit | Wired in, but **unverified on a real SystemCore**, and 6810 is not in the field port list, so it is treated as pit-only. |
| Phoenix Diagnostic Server (port 1250, `getdevices`) | Reported CTRE devices with bus and firmware when supplied. The simulator fixture has `CurrentVers` but blank `CANbus`. No robot was reachable at the available addresses. Real roboRIO and SystemCore responses remain unverified. | Work Session only. Port 1250 is open on the field, but Live Watch doesn't poll it during a Match so it adds no CAN load. |

The [FMS whitepaper](https://fms-manual.readthedocs.io/en/latest/fms-whitepaper/fms-whitepaper.html)
lists 1250 and 5800-5810. It does not list TCP 1741, UDP 6666 or 6810. This is a
network policy check, not a field test. While FMS is attached or unknown, only the
robot NT connection is used. The console then depends on the team publishing it.
No SSH or SFTP. A previously dispatched diagnostic GET can finish after attach.
Its result is ignored.

Live Watch discovers topic names under `/` without requesting their values, then
subscribes to matching names with `all: true`. SystemStats and console match suffixes.
No stream means no result. A crash that kills the publisher before it sends the
exception can be missed. A lost connection alone does not prove a crash or restart.

## Live Checks (first set)

| Id | Fails when | Data |
| -- | ---------- | ---- |
| `never_answered` | Code talks to a device that never answers: a Phoenix `Device firmware could not be retrieved` / `Could not transmit CAN Frame` console error naming `talon fx 55 ("rio")`, or a `*Connected` topic that has been false since it first appeared, for 5 s | console, `*Connected` |
| `dropout` | A device that was answering stops: a `*Connected` topic goes true → false for 1 s, a Phoenix `CAN frame not received/too-stale` error for a device observed in the diagnostic inventory, a device is absent from two consecutive nonempty diagnostic scans, or Phoenix reports `CAN bus Disconnected` | `*Connected`, console, diag server |
| `brownout` | `BrownedOut` goes true, or `FaultCounts/Brownout` rises | SystemStats |
| `can_bus_off` | `CANBus/OffCount` or `FaultCounts/CANBusDown` rises | SystemStats |
| `comms_disable` | `CommsDisableCount` rises (roboRIO; SystemCore has no such field yet, so Skipped there) | SystemStats |
| `crash` | Console shows an unhandled exception or "robot program quit unexpectedly" | console |
| `reboot` | The robot program starts again while watched: a repeated `Robot program starting` banner on one source, or `/AdvantageKit/Timestamp` goes backwards | console, Timestamp |
| `mixed_firmware` | Devices of one model run different firmware (any difference, including patch) | diag server |

Each Failure is latched once per subject for the current **run**: a Match (FMS attached
until it detaches) or a Work Session (anything else). Starting a Match starts a fresh run.

Loop overruns are **not** a first-set Live Check: the 2026 roboRIO code overran dozens of
times every enable, so it would fail every run. Fix the check (e.g. count overruns per
minute against a Rule) before adding it.

## "Device never answers" is shared

`src/can_presence.rs` parses Phoenix error locations (`talon fx 55 ("rio")`,
`Talon FX 2 ("can_s0") Status Signal Position`) into a `DeviceRef` and classifies each
error as `NeverAnswered`, `Stale`, or `TransmitFailed`. Live Watch feeds it console lines;
Postmatch can feed it `DsError`s from the Driver Station log. The heard-vs-controlled
comparison (hoot / diag server heard set) plugs in as the "heard" side of the same types;
Live Watch does not build it.

## Alerts

- In the app: a red toast per new Failure and a Windows alert sound. The Live Watch card
  shows PASS or FAIL for evaluated checks. "No data" indicates a skipped check.
- Robot LEDs (off by default, `live_watch_led` in settings): a Red Verdict is published
  on the existing `/PenguinQuality/Verdict*` topics, **only when FMS is not attached**.
  During a Match Live Watch publishes nothing.

## Where it runs

`src/live_watch/` has no UI code. The app starts it on a thread and reads a snapshot; the
background-Sync process can host the same `live_watch::watch` callback later.

### Driver Station laptop vs a second laptop

| | On the DS laptop | On a second (pit) laptop |
| - | ---------------- | ------------------------ |
| Work Session (pit, tethered or on the pit radio) | Available sources | Same, if on the robot network |
| Match | NT4 (5810) is permitted. Checks depend on the topics available | Without a field route there is **no robot connection**. Live Watch shows "not connected" and Skips everything; Postmatch catches up after Sync |
| Diagnostic server | Pit only (by choice) | Pit only |
| Extra later | It could tail the live `FIRST_DS_*.wpilog` the DS is writing: Phoenix Alerts (`FirmVersCheck`, `Could not transmit CAN Frame`) and `ErrorInfo` with codes, during a Match | Not available |
| CPU / bandwidth | Shares the DS laptop's CPU with the DS during a Match; Live Watch's NT traffic is a few topics | No concern |

## Sim

`pq-matchsim` has a Live Watch panel (`src/matchsim/live_sim.rs`) that publishes
AdvantageKit-style topics and serves a fake diagnostic server on `127.0.0.1:1250`. Each
Live Check has a scenario button, and `cargo test live_sim` plays every scenario end to
end through NT and HTTP into the detector. It checks snapshots, not audio playback or panel rendering.

## Verification on 2026-12-18

- Full library suite passed, with 130 passing and 3 ignored. Two additional tests
  then passed for direct SystemCore HAL protobuf decoding and headless app toast
  rendering, including clearing the toast at a new Match.
- The transport test exercised all eight scenarios through the simulator NT server
  and HTTP diagnostic fixture. A patch-only firmware mismatch failed. Diagnostic
  requests stopped while FMS was attached and did not start while it was unknown.
- Release build passed. `penguin-quality install --sim` installed both executables
  and Desktop / Start Menu shortcuts. Installed executable hashes matched the build.
- TCP 1250 probes to `robot.local`, `10.62.38.2` and `172.22.11.2` were unavailable.
  No real controller response or field console access was verified.
- The Windows alert sound call was exercised by the toast test. Audible playback,
  robot LEDs, device coverage across real CAN buses, and real diagnostic firmware
  field availability remain unverified. LEDs default off.
- Console chunks are joined across frames. Initial counters establish baselines.
  Missing diagnostic scans and startup stale-signal errors do not prove a device
  dropout. Those cases remain skipped until there is sufficient evidence.
- Local builds report the pre-existing `russh` future Rust compatibility notice.

The remaining deployment question is whether Penguin Quality will run on the
Driver Station laptop at competition. Both laptops work in the pit. During a Match,
the second laptop needs its own permitted route to the robot to receive live data.
