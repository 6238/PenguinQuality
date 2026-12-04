# Wiring Map

The Wiring Map shows **where** a CAN or power problem is: a chain wire, one
device's connector, a whole bus, or power. It is drawn from the Names File and
filled in from hoot logs (a Report) or from the robot over NT4 (live).

It shows up in three places:

- **Postmatch / Prematch Failure card.** The `wiring` Rule's Failure says what
  to check first. Its map is collapsed; **Open in Wiring tab →** shows it full size.
- **Wiring tab.** Every bus and every device. **From Report** uses the newest
  loaded Report with a map; **Live** watches the robot.
- **CLI.** `penguin-quality report <match>` prints the `wiring` Rule's findings.

## Names File

Add `type`, and optionally `pdh` and `group`, to devices, and a `buses:`
section that lists each bus's devices **in the order the wire runs**:

```yaml
buses:
  - name: canivore          # any name; live topics use it
    kind: canivore          # systemcore | canivore | rio
    # hoot: 84833E27        # optional: part of this bus's hoot file name (CANivore serial)
    # status: /CANivore     # optional: logged CANBus.getStatus() prefix for bus counters
    # terminated: true      # default true
    chain: [FL drive, FL steer, FL encoder, Gyro, Intake arm]
  - name: rio
    kind: rio
    chain: [Intake roller]

devices:
  - name: FL encoder
    can: 13
    bus: canivore
    type: cancoder
  - name: Intake arm
    can: 54
    bus: canivore
    pdh: 12
    group: intake-arm
    fields: [/IntakePivot/IntakeArmTalonConnected]
```

| Device field | Meaning |
| ------------ | ------- |
| `type`  | `talonfx` (default), `talonfxs`, `cancoder`, `pigeon2`, `candle`, `canrange`, `candi`, `pdh`, `sparkmax`, `sparkflex`, `other`. Names the device in hoot logs (`TalonFX-54`). |
| `pdh`   | PDH channel. Shown on the map and in power findings. |
| `group` | What this device shares with others: a harness through a pivot, a breaker, a pass-through. Named when devices in it fail together. |
| `fields`| Existing field. The first one is used as a "connected" signal when a bus has no hoot log or the device isn't a Phoenix device. |

With no `buses:` section, the map draws one bus per `bus:` value, with the
devices that have `can:` in the order `devices:` lists them. That order isn't
a checked wire order, so the map doesn't name a wire for a dropout there. Add
`buses:` when you know the real order.

**Chain order matters.** "Check this wire" is only right if the chain is in
the order the wires actually run.

**Matching hoot logs to buses.** The rio hoot (`*_rio_*` or banner `roboRIO`)
belongs to `kind: rio`. Any other hoot belongs to `kind: canivore`. With more
than one CANivore, set `hoot:` to part of each hoot's file name. SystemCore's
combined "All networks" hoot counts for every bus.

## How it decides where to look

A device counts as dropped when its hoot signals go quiet for at least
`min_dropout_ms` (default 1000 ms) inside the Rule's sample window (enabled
time in the Match or Prematch). Silences in the first `startup_grace_ms`
(default 5000 ms) of a hoot are boot, not dropouts. A device that never shows
up is missing. A `ResetCount` increase or `Fault_BootDuringEnable` means it
rebooted, so it lost power.

Dropouts that start within 300 ms of each other are one event:

| What happened | Check first |
| ------------- | ----------- |
| Devices on two buses dropped together, or a device rebooted | Power. Names the shared `group` and PDH channels. |
| Every device on one bus dropped | The controller link: CANivore USB and power, or the roboRIO port, plus the terminator. The map shrinks to one line. |
| Everything from one device to the end of the chain dropped | The wire just before the first dropped device (red dashed). |
| One device dropped, its neighbors stayed up | That device's pigtail and connector. |
| A run of devices in the middle dropped | The connectors between them, and their `group`. |

The same devices failing the same way again is one finding, with a count.

## Rule

```yaml
- id: wiring
  title: CAN wiring
  check: wiring
  # min_dropout_ms: 1000
  # startup_grace_ms: 5000
  # expr: "value <= 1"    # optional CEL: value = devices with problems, ok = no findings
```

Skips when no device in the Names File has `can:` and `bus:`, or when owlet can't convert the
hoot logs. A bus with no data (no hoot, no `fields`) is a Failure: the Rule
needed that signal.

The roboRIO bus also shows AdvantageKit's `/SystemStats/CANBus/*` counters
(peak utilization, bus-off, TX-full, RX/TX errors) on the map. To Red on them,
use a normal Rule, for example:

```yaml
- id: can_bus_off
  title: CAN bus-off
  field: /SystemStats/CANBus/OffCount
  check: delta
  op: eq
  value: 0
```

## Live mode

Live mode connects to NT4 (port 5810; `host:port` works for sim) and only
reads. The robot publishes under `/PenguinQuality/Wiring/`:

| Topic | Type |
| ----- | ---- |
| `<bus>/<Type>-<id>/Connected` | boolean |
| `<bus>/<Type>-<id>/Rebooted` | boolean (latched) |
| `<bus>/Status/Utilization` | double (0–1) |
| `<bus>/Status/OffCount` | int |
| `<bus>/Status/TxFullCount` | int |
| `<bus>/Status/ReceiveErrorCount` | int |
| `<bus>/Status/TransmitErrorCount` | int |

`<bus>` is the bus `name` in the Names File. `<Type>-<id>` is the device key,
such as `TalonFX-55` or `CANcoder-56`. A device with no live topic is grey.
Dropout counts start when you press Connect.

### Robot side (Phoenix 6)

```java
import com.ctre.phoenix6.CANBus;
import com.ctre.phoenix6.hardware.ParentDevice;
import edu.wpi.first.networktables.*;
import java.util.ArrayList;
import java.util.List;

/** Publishes device connection for the Penguin Quality Wiring tab. Call periodic() from robotPeriodic. */
public final class WiringPublisher {
  private record Device(ParentDevice device, BooleanPublisher connected, BooleanPublisher rebooted) {}
  private record Bus(CANBus bus, DoublePublisher util, IntegerPublisher off, IntegerPublisher txFull,
      IntegerPublisher rec, IntegerPublisher tec) {}

  private final NetworkTable root =
      NetworkTableInstance.getDefault().getTable("PenguinQuality/Wiring");
  private final List<Device> devices = new ArrayList<>();
  private final List<Bus> buses = new ArrayList<>();
  private final List<Boolean> latched = new ArrayList<>();
  private int tick = 0;

  /** busName must match the bus name in the Names File. */
  public WiringPublisher add(String busName, ParentDevice device) {
    String key = device.getClass().getSimpleName() + "-" + device.getDeviceID();
    NetworkTable t = root.getSubTable(busName).getSubTable(key);
    devices.add(new Device(device,
        t.getBooleanTopic("Connected").publish(),
        t.getBooleanTopic("Rebooted").publish()));
    device.hasResetOccurred(); // clear the boot reset so only later reboots latch
    latched.add(false);
    return this;
  }

  public WiringPublisher addBus(String busName, CANBus bus) {
    NetworkTable t = root.getSubTable(busName).getSubTable("Status");
    buses.add(new Bus(bus,
        t.getDoubleTopic("Utilization").publish(),
        t.getIntegerTopic("OffCount").publish(),
        t.getIntegerTopic("TxFullCount").publish(),
        t.getIntegerTopic("ReceiveErrorCount").publish(),
        t.getIntegerTopic("TransmitErrorCount").publish()));
    return this;
  }

  public void periodic() {
    if (++tick % 5 != 0) return; // 10 Hz is plenty
    for (int i = 0; i < devices.size(); i++) {
      Device d = devices.get(i);
      d.connected().set(d.device().isConnected());
      if (d.device().hasResetOccurred()) latched.set(i, true);
      d.rebooted().set(latched.get(i));
    }
    for (Bus b : buses) {
      var s = b.bus().getStatus();
      b.util().set(s.BusUtilization);
      b.off().set(s.BusOffCount);
      b.txFull().set(s.TxFullCount);
      b.rec().set(s.REC);
      b.tec().set(s.TEC);
    }
  }
}
```
