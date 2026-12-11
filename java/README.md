# Penguin Quality robot library (Java)

The robot side of Penguin Quality: Prematch test OpModes, the Game Piece handshake, and the
Verdict for LEDs. It needs only WPILib (2027). With AdvantageKit on the classpath it also records
`PenguinQuality/UtilityMode` and `PenguinQuality/Step` there, so the app finds them in AK logs.

## Install

```powershell
cd java
$env:JAVA_HOME = 'C:\Users\Public\wpilib\2027_alpha7\jdk'
.\gradlew.bat publishToMavenLocal
```

Copy `PenguinQuality.json` into the robot project's `vendordeps/`. The robot's `build.gradle`
needs `repositories { mavenLocal() }` (the WPILib template's AdvantageKit setup already has it).

## A Prematch test

```java
@Utility(name = "Hopper friction", group = "Penguin Quality")
public class HopperFriction extends PrematchTest {
  private final Hopper hopper;

  public HopperFriction(Robot robot) {
    super("HopperFriction", Steps.frictionSweep(v -> robot.hopper.setVolts(v)));
    hopper = robot.hopper;
  }

  @Override
  public void safe() {
    hopper.stop();
  }
}
```

Select it on the Driver Station and enable. While it runs, `/PenguinQuality/UtilityMode` names it.
When the last Step ends the topic clears, Penguin Quality syncs, runs the Prematch Rules over
that window, and publishes the Verdict back.

- **Steps**: `Step.hold` (everything safe), `Step.run` (a callback each loop), `Step.volts`
  (open-loop voltage, then 0 V), `Step.of` (start / periodic / end, e.g. schedule and cancel a
  command). `Steps.frictionSweep` builds the ±2/4/6 V levels the `friction` Rule fits.
- **Game Piece**: override `gamePiecePrompt()` to return what the crew should load. The test
  holds `safe()` until they press **Game Piece loaded** in the app, then times its Steps from there.
- **Hooks**: `onStart()` / `onFinish()` run once each, e.g. to raise and restore current limits.
  Disabling early still runs `onFinish()` and clears the mode.

## LEDs

```java
switch (PenguinQuality.verdict()) {
  case GREEN -> leds.solid(Color.kGreen);
  case RED -> leds.blink(Color.kRed);
  case NONE -> leds.off();
}
```

Also `PenguinQuality.failureSummary()`, `failureCount()`, `testRunning()`, and
`waitingForGamePiece()` (e.g. flash the LEDs to tell the crew to load).

The topic names live in `Topics.java` and match `src/nt.rs` in the app; change both together.
