# CAN frames investigation: is the code talking to devices that exist?

Status: investigation only, nothing built. 2026-12-18.

**Question.** Can Penguin Quality tell when robot code sends requests to a CAN ID with no
device behind it? The usual causes: the code drives 14 but the motor is flashed 41, the
device is on the rio bus in code but wired to the CANivore, two devices share an ID, or a
swapped device was never re-flashed. Today the Wiring Map only knows which devices are
*heard*.

**Short answer.** We don't need raw frames for this. There are two sources we already
have, and they cover the common failures:

1. **Heard devices vs the Names File.** The hoot logs already list every device that
   answered on each bus. Comparing that list with the Names File finds devices that are
   missing, devices nobody expected, and devices that answer on the wrong bus. A missing
   device paired with an unexpected device of the same type on the same bus is almost
   always a swap that was never re-flashed.
2. **What the code asked for, from the Driver Station log.** When code builds a device
   that never answers, Phoenix 6 reports an error that names the device type, ID, and
   bus, e.g. `talon fx 55 ("rio")`. That's the *code's* side, with no robot change.

A small Java-library addition (the robot publishes the devices it built) would make the
code side exact and live. Raw-frame capture (SystemCore `candump`, a USB sniffer) is
possible but not needed for these failures, and a sniffer can break a CAN FD bus.

## The case that proves it: Houston, intake follower, 2026-04-29 to 05-01

I ran a throwaway expected-vs-heard check over every 2026-Rebuilt hoot in the Library
(owlet `--scan` per file, compared with `rules/names.yaml`). Every Day was clean except
Houston:

```
2026-04-29 rio x1: expected TalonFX-55 (Intake roller follower) never answered;
                   heard TalonFX-39, not in Names File for rio (same key is 'Flywheel' on the other bus);
                   => likely re-flash TalonFX-39 to ID 55 (Intake roller follower)
2026-04-30 rio x4: (same)
2026-05-01 rio x4: (same)
```

Three independent sources agree:

| Source | What it shows |
| ------ | ------------- |
| rio hoot (owlet scan) | Devices heard: `TalonFX-39`, `TalonFX-59`. No `TalonFX-55`. All earlier Days heard `55` and `59`. |
| Robot code at those commits (`7f8ad49` through `a08ba52`) | `INTAKE_FOLLOWER_MOTOR_ID = 55` on `CANBus.roboRIO()`. The code never changed. |
| AdvantageKit (`akit_26-04-30_14-38-14_milstein_q11`) | `/IntakeRoller/IntakeFollowerTalonConnected` false for the whole log. True at CANCMP Q55. |
| Driver Station logs on this laptop | At least 10 `.dsevents` files from 04-29 and 04-30 show `Could not transmit CAN Frame` and `CAN frame not received` at `talon fx 55 ("rio")`. |

A replacement Kraken still carrying ID 39 went onto the intake. For three days the code
sent Follower requests to 55, nothing answered, and the intake ran on one motor. The
current `wiring` Rule would have called this "Intake roller follower missing, check its
pigtail." That's the wrong fix: the device was wired and powered, it just had the wrong
ID. Changing the ID would have fixed it in 30 seconds in Tuner X.

## 1. What each source can see

| Source | Sees frames the code sends? | Sees devices that answer? | Have it today? | Verdict |
| ------ | --------------------------- | ------------------------- | -------------- | ------- |
| Phoenix 6 hoot (owlet) | No | Yes, per bus, with type and ID | Yes, every Match | **Use: heard set** |
| Driver Station log (Phoenix errors) | Indirectly: which devices the code built that never answered | No | Yes (`ds_log.rs`) | **Use: code side** |
| Phoenix Diagnostic Server (port 1250) | No | Yes, live, with model, firmware, and Tuner name | Yes (`phoenix.rs`) | **Use: live heard set** |
| Java library publishes built devices | Yes: exact type, ID, bus for every device the code built | Yes (`isConnected()`) | No, needs code | **Add: exact code side** |
| SystemCore SocketCAN (`candump` over SSH) | Probably yes, see below | Yes | Not tried | Later, if needed |
| roboRIO + CANivore `candump` | Maybe | Yes | Not tried | Not worth it now |
| WPILib CAN API | Only the robot's own ID filter | Only what you filter for | n/a | No |
| Tuner X | No raw capture that I know of | Yes (device list) | n/a | Manual only |
| USB-CAN sniffer on the pit laptop | Yes, but direction needs decoding | Yes | Needs hardware | Not recommended |
| REVLib / REV Hardware Client | No | Yes (REVLib errors, Hardware Client scan) | No REV devices on the robot | Same plan if REV is added |

### Phoenix 6 hoot logs

Checked with owlet 26.3 (`--scan -F`) on `cc_Q12` (CANivore and rio hoots, 2026-09-19).
What's in the file, as owlet exposes it:

- **Robot-wide**: `RobotEnable`, `DS:IsDSAttached`, `DS:IsFMSAttached`, `RobotMode`,
  `AllianceStation`.
- **Per device** (`TalonFX-54/...`, `CANcoder-56/...`): status signals only. Version,
  `SupplyVoltage`, `Position`, `Velocity`, currents, `MotorVoltage`, `DeviceEnable`,
  `ConnectedMotor`, and faults (`Fault_BootDuringEnable`, `Fault_Undervoltage`, ...). The
  CANivore hoot had 22 devices; the rio hoot had 2.
- **Nothing about requests.** No control requests, no configs, no transmit frames. A device
  the code builds but that never answers doesn't appear at all. CTRE's replay docs say
  replay ignores "all transmits from the robot program", including control requests and
  configs, which fits.

So the hoot is a receiver-side view: it is the **heard set**. owlet can't show requests to
IDs with no device. The same TalonFX key (e.g. `TalonFX-39`) appears separately in each
bus's hoot, which is exactly how the Houston swap showed up.

On SystemCore the hoot is one file for every bus, with signals like
`Phoenix6/can_s0/TalonFX-1/VersionMajor` and `Phoenix6/can_s0/CANBusIsUp`. The bus is in
the key, so wrong-bus detection works there too.

> **Side finding: the app can't read SystemCore hoots today.** The Offseason hoots are
> hoot compliancy 21. The app uses `%LOCALAPPDATA%\PenguinQuality\owlet.exe`, which is
> owlet 26.3 (compliancy 19), and it fails with `Input file is an unsupported version`.
> AdvantageScope's `owlet-26.70.0-C21.exe` reads them. The `wiring` Rule skips when owlet
> can't convert, so on SystemCore the Wiring Map is silently empty. Pick the owlet by the
> hoot's compliancy (`owlet --compliancy` prints both numbers) or ship 26.70.

### Driver Station log (Phoenix 6 errors)

Phoenix 6 reports a device that never answers through `DriverStation` errors, and the
message names the device by type, ID, and bus:

| Code | Text (shortened) | Location | When |
| ---- | ---------------- | -------- | ---- |
| -10021 | Device firmware could not be retrieved. Check ... the device ID is correct, the specified CAN bus is correct, and the device is powered. | `talon fx 55 ("rio")` | Construction or config, device never answered |
| -1003 | CAN frame not received/too-stale. | `cancoder 23 ("") Status Signal AbsolutePosition` | A signal refresh timed out |
| -1001 | Could not transmit CAN Frame. | `cancoder 23 ("") Apply Config` | A config or request could not be sent |
| 1000 | CAN message is stale, data is valid but old. | `talon fx 59 ("rio")` | Warning before -1003 |

On SystemCore (2027 DS wpilog, `FIRST_DS_*.wpilog`) the location is formatted
`Talon FX 2 ("can_s0")`. An empty bus name `("")` is the default bus.

This is the only source we have that shows the **code's** intent without a robot change:
the code built `talon fx 55` on `rio` and nothing answered. It's already parsed into
`DsError.location` by `ds_log.rs` for the `ds_errors` Rule.

Limits:

- It says "nothing answered", not *why*. A wrong ID, a dead device, a broken pigtail, and
  a whole bus down all produce the same errors. You need the heard set to tell them apart.
- Phoenix rate-limits repeats. The DS folds repeats into one entry with a count. It shows
  that a device was missing, not exactly when.
- It only fires for devices the code reads or configures. A device the code builds and
  never touches may say nothing.
- In the laptop's 5,956 `.dsevents` files, 395 have at least one `-10021`. Most are a whole
  bus at once (bench, no CANivore plugged in, a different robot config). Group by bus
  before calling it a single wrong ID.
- The 2026-Rebuilt Library has no DS logs (only the Offseason Days do). The Houston DS
  logs exist only in `C:\Users\Public\Documents\FRC\Log Files\DSLogs` on this laptop.

### Phoenix Diagnostic Server (port 1250)

`phoenix.rs` already calls `GET /?action=getdevices` for the Names import. It lists every
CTRE device the robot program can see, with model, ID, bus, firmware, and Tuner name. It's
a **live heard set** and it doesn't need any robot change. It doesn't list devices the code
built that never answered.

Unknown: how it reports two devices of the same type with the same ID on one bus. I'd
expect it to show one entry. See open questions.

### SystemCore SocketCAN

SystemCore's CAN ports show up as `can_s0` ... in Phoenix (`CANPort.CAN_S0` in
`2026RobotSystemcore`). If they are ordinary Linux SocketCAN interfaces, `candump` over
SSH would see every frame on the bus. Linux echoes a host's own transmitted frames back to
local sockets (local loopback), and `candump -x` marks them as TX, so **frames the robot
sent and frames devices sent could be told apart without decoding**. That's the one raw
source that cleanly answers "frames are going to ID X".

Not verified: whether SystemCore exposes these as SocketCAN, whether `can-utils` is
installed or installable, and whether Phoenix sends through SocketCAN (which would make
the TX echo visible) or its own path. It also only covers SystemCore ports, not a
CANivore.

### roboRIO and CANivore

The roboRIO's own CAN goes through NI's driver, not SocketCAN, so there is no `candump`.
On Linux the CANivore is driven by CTRE's `canivore-usb`; I could not confirm from CTRE's
docs that it shows up as a SocketCAN interface on the roboRIO. Either way the roboRIO is
going away for 2027, so this isn't worth chasing.

### WPILib CAN API

`edu.wpi.first.wpilibj.CAN` reads and writes frames for one manufacturer, device type, and
device ID. It can't sniff the bus, and it doesn't see what Phoenix sends. Not useful here.

### Tuner X

Tuner X lists the devices on each bus and flags them when they don't answer. I don't know
of a raw frame capture in it. It's the manual tool the crew uses to fix the problem, not a
data source for Penguin Quality.

### REV devices

The 2026 robot has no REV devices. If REV is added:

- REVLib reports a SPARK that never answers through `getLastError()` (`kCANTimeout`) and DS
  errors, and a SPARK that's missing reports firmware version 0. The Java library can
  publish its built devices the same way.
- REV says the SPARK MAX uses the FRC CAN ID layout; its periodic status frames are sent
  by the device on their own. REV hasn't published a full frame spec that I could find.
- The REV Hardware Client is manual, like Tuner X.

### A USB-CAN sniffer on the pit laptop

A CANable-class adapter (gs_usb / candleLight firmware) in listen-only mode can record
everything on a bus during Prematch. Not recommended as the first step:

- **CAN FD.** The CANivore bus runs CAN FD when the devices support it (the drive code
  checks `isNetworkFD()`), and SystemCore ports are FD-capable. A classic-CAN adapter on an
  FD bus treats FD frames as errors and can push the bus into error states. The adapter
  must be FD-capable, set to the same nominal and data bit rates, and in listen-only mode.
- **No direction.** A frame carries the device number, not who sent it. Telling "request
  to 14" from "status from 14" needs the vendor's API class meanings (see section 2).
- **Pit only.** It's hardware the crew has to plug in and take out before a Match.

## 2. Decoding the FRC 29-bit CAN ID

From the WPILib "FRC CAN Device Specifications":

| Bits | Field | Size | Notes |
| ---- | ----- | ---- | ----- |
| 28–24 | Device type | 5 | 0 broadcast, 1 robot controller, 2 motor controller, ... |
| 23–16 | Manufacturer | 8 | 1 NI, 4 CTR Electronics, 5 REV, ... |
| 15–10 | API class | 6 | Meaning is per manufacturer + device type |
| 9–6 | API index | 4 | Meaning is per manufacturer + device type |
| 5–0 | Device number | 6 | The "CAN ID" the crew sets, 0–63 |

From a frame alone you can tell **who the frame is about** (manufacturer, device type,
device number), but not **who sent it**. CAN has no source address. A control frame to
TalonFX 14 and a status frame from TalonFX 14 both carry device number 14. Telling them
apart needs the API class, and the meaning of API class and index belongs to each vendor.
One FRC Wireshark dissector's author notes that none of NI, CTRE, or REV publish their
bitfields.

- **CTRE (Phoenix 6):** no public frame spec, and on CAN FD the payloads are proprietary.
  You can't reliably tell control from status by ID alone.
- **REV:** uses the FRC layout; the community has mapped setpoint versus periodic-status API
  classes, but REV hasn't published a full spec, and firmware updates have moved frames.
- **Robot controller:** the heartbeat and enable broadcasts are device type 1, manufacturer
  1, so they're easy to filter out.

**ACK doesn't help either.** On CAN, any other node acknowledges a frame. A frame sent to
an ID with no device still gets ACKed, so the bus shows no error.

What *does* work without a vendor spec, if we ever capture raw frames:

- **Local TX echo** (SocketCAN on the host that sends): direction for free. Best option.
- **Before/after the code starts**: capture with robot code stopped (only devices are
  talking), then with code running. Device numbers that only show up once the code runs,
  and never in the code-stopped capture, are the code talking to IDs with no device. This
  works for any vendor and needs no decoding, but it's a Prematch procedure, not a Match
  log.

## 3. Detection logic

Three lists, all keyed by `(bus, type, id)`:

- **Code**: what the robot program built. From the Java library (exact), or from Phoenix
  DS errors (only the ones that never answered).
- **Names**: what the Names File says.
- **Heard**: what answered. From hoot logs (Postmatch, Prematch) or the Diagnostic Server
  (live).

| Pattern | What it means | Tell the crew |
| ------- | ------------- | ------------- |
| Code has X, nothing heard at X; another device of the same type is heard on that bus and isn't expected | Swapped device never re-flashed | "Change TalonFX 39 on rio to ID 55 (Intake roller follower) in Tuner X." |
| Code has X on bus A, nothing heard at X on A, X heard on bus B | Wrong bus in code, or wired to the wrong bus | "TalonFX 55 answers on canivore, but the code uses rio." Names File decides which one is wrong. |
| Code has X, nothing heard at X, its bus-mates fine, nothing unexpected heard | Dead device, unplugged, or wrong ID with the real device off the bus | Today's `wiring` Rule message: check the pigtail, then power. |
| Code has X, nothing at all heard on that bus | Bus down | Today's `wiring` Rule: controller link, terminator. Don't list each ID. |
| Heard X, nobody expects it, no missing device of the same type | Extra or stray device, often a factory-new device at ID 0 | "TalonFX 0 answers on canivore but nothing uses it." |
| Code has X, Names File doesn't (or the reverse) | Names File drift | "Code builds TalonFX 48 on canivore; the Names File doesn't have it." |
| Two devices with the same type and ID on one bus | Duplicate ID | Not detectable yet, see below. |

The pairing rule (missing X and unexpected Y, same type, same bus) is a guess, so the
finding should say "likely". When there's more than one candidate, list them all.

A `TalonFX` and a `CANdle` can share ID 46 (Hopper top indexer and LEDs 46 do). IDs only
collide within one device type, so key by type as well as ID.

**Duplicate IDs.** Two same-type devices with the same ID on one bus send status frames
with the same arbitration IDs. In the hoot that would look like one device whose signals
arrive about twice as often and alternate between two values (`Position`, `DeviceTemp`,
`SupplyVoltage`). When both send at the same moment with different data, arbitration fails
and the bus's error counters (REC/TEC) rise. I haven't seen this in the Library, and Phoenix
6 may detect it itself. It needs a bench test before we write a check for it.

**Cross-checking against the code without a library change.** Reading IDs out of the robot
code's source at the deployed commit isn't reliable. In `2026-Robot` the drivetrain IDs come
from generated `TunerConstants`, chosen at runtime by `RobotIdentity` (COMP versus
PRACTICE), and buses are `CANBus.roboRIO()`, `new CANBus("canivore")`, or
`CANPort.CAN_S0`. A parser would need to understand constructors, constants, and runtime
choices. Having the robot publish what it built is simpler and exact.

## 4. Where it lives

All three, sharing one comparison:

| Where | Code list | Heard list | Notes |
| ----- | --------- | ---------- | ----- |
| **Postmatch** (`wiring` Rule) | Java library's AK log entry, else Phoenix errors in the DS log | Hoot logs | Add "unexpected device", "likely re-flash", and "wrong bus" findings. Heard-vs-Names already works with no robot change. |
| **Prematch** (same Rule) | Same | Same | This is where it matters most: catch it before the Match. |
| **Wiring view, Live** | Java library's NT topics | Diagnostic Server `getdevices`, or the library's `Connected` topics | Lets the crew re-flash and watch it go green. |

### Steps, smallest first

1. **Heard vs Names File (no robot change).** In `wiring.rs`, keep the devices a hoot heard
   that aren't in the Names File for that bus, and add the unexpected, likely-re-flash, and
   wrong-bus findings. The Houston data is a ready test fixture.
2. **Phoenix DS errors as the code list (no robot change).** Parse `-10021`, `-1003`, and
   `-1001` locations from `DsError.location` into `(type, id, bus)`, drop buses where
   everything failed, and feed the rest into the same comparison. Works only for Days
   whose DS logs were Synced.
3. **Fix owlet for SystemCore** (side finding above). Without it, none of the hoot-based
   checks work on the 2027 robot.
4. **Java library: `CanInventory`.** The robot registers what it built, and the library
   publishes it once at boot:
   - NT: `/PenguinQuality/CanDevices` as a string array of `bus/Type-id`, and
     `/PenguinQuality/Wiring/<bus>/<Type>-<id>/Connected` like `WiringPublisher` today
     (this replaces the copy-paste class in `docs/wiring.md`).
   - AdvantageKit: the same array under `PenguinQuality/CanDevices`, so Postmatch reads it
     from the akit log.
   - Bus names: the library has to map Phoenix bus names (`""`, `"rio"`, `"canivore"`,
     `can_s0`) to the Names File's bus names. Simplest: the team passes the Names File bus
     name when registering, as `WiringPublisher.add(busName, device)` does today.
   - REV: an overload for `SparkBase` (`getDeviceId()`), if REV is ever used.
5. **Later, only if needed: SystemCore `candump -x`** for raw truth (duplicate IDs, exact
   frame rates).

### Robot-side changes

- Only step 4 needs robot code: one `CanInventory.add(...)` per device, or one call per
  subsystem. The robot already builds `WiringPublisher`-style lists for `Connected` flags,
  so this is close to free.
- No hardware. The sniffer isn't needed.

## Open questions

1. **Ship step 1 alone first?** It's no robot change, and it would have caught Houston. I'd
   start there. Do you want it as part of the `wiring` Rule's findings or as its own Rule
   (e.g. `can_ids`) so it can be Silenced separately?
2. **Who wins when code and the Names File disagree?** For "wrong bus", the fix is either
   re-wire or change the code. I'd have the Names File be the truth for wiring (it's what
   the crew walked) and call the code wrong. Agree?
3. **Should Prematch Red on an unexpected device** with no missing partner (e.g. a spare at
   ID 0 left on the bus)? It's harmless until something drives ID 0.
4. **Duplicate IDs: bench test.** Put two TalonFX at the same ID on a bench CANivore and
   record a hoot, the Diagnostic Server list, and `CANBus.getStatus()`. That tells us
   whether there's anything to detect, and from where. Can someone do this at the shop?
5. **SystemCore `candump`:** can we SSH into SystemCore and run `candump -x can_s0`? If yes,
   it's worth a 10-minute capture to see whether Phoenix's TX frames show up marked TX.
6. **DS logs in the Library:** the 2026-Rebuilt Days don't have DS logs. Should Sync
   backfill the old `.dsevents` files from this laptop for Backtest (Houston is in there)?
7. **owlet:** bundle owlet 26.70 (C21) next to the app, or pick per hoot from
   AdvantageScope's owlet folder when it's there?

## How this was checked

All throwaway, in the scratchpad, not committed:

- `owlet --scan -F` (owlet 26.3) over all 240 hoots in
  `G:\Shared drives\Popcorn Penguins\RobotLogs`, devices per file. The 72 2026-Rebuilt
  hoots were compared with `rules/names.yaml`; the Offseason (SystemCore) hoots came back
  empty because of the owlet version.
- `owlet --compliancy` on an Offseason hoot (hoot 21, owlet 19) and owlet 26.70 `--scan`.
- A small wpilog reader for `/IntakeRoller/*Connected` in two akit logs.
- `grep` of `C:\Users\Public\Documents\FRC\Log Files\DSLogs\*.dsevents` and the Offseason
  `FIRST_DS_*.wpilog` files for Phoenix error codes and locations.
- `git show` of `IntakeConstants.java` in `2026-Robot` at the Houston commits.

Sources: [WPILib FRC CAN Device Specifications](https://docs.wpilib.org/en/2025/docs/software/can-devices/can-addressing.html),
[Phoenix 6 signal logging](https://v6.docs.ctr-electronics.com/en/stable/docs/api-reference/api-usage/signal-logging.html),
[Phoenix 6 HootReplay API](https://api.ctr-electronics.com/phoenix6/stable/python/autoapi/phoenix6/hoot_replay/index.html),
[Linux SocketCAN docs (local loopback)](https://docs.kernel.org/6.7/networking/can.html),
[REV SPARK MAX control interfaces](https://docs.revrobotics.com/brushless/spark-max/control-interfaces),
[FRC CAN Wireshark dissector](https://github.com/carlosgj/FRC-CAN-Wireshark).
