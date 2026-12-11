package org.team6238.penguinquality;

import java.lang.reflect.Method;
import org.wpilib.networktables.IntegerSubscriber;
import org.wpilib.networktables.NetworkTableInstance;
import org.wpilib.networktables.StringSubscriber;

/**
 * What the Penguin Quality app has told the robot, for LEDs or a dashboard. Nothing here needs
 * setting up: the first call subscribes to the app's topics on the default NetworkTables instance.
 *
 * <pre>{@code
 * switch (PenguinQuality.verdict()) {
 *   case GREEN -> leds.solid(Color.kGreen);
 *   case RED -> leds.blink(Color.kRed);
 *   case NONE -> leds.off();
 * }
 * }</pre>
 */
public final class PenguinQuality {
  private PenguinQuality() {}

  private static StringSubscriber verdictSub;
  private static StringSubscriber summarySub;
  private static IntegerSubscriber countSub;
  private static volatile PrematchTest running;

  private static synchronized void subscribe() {
    if (verdictSub == null) {
      var nt = NetworkTableInstance.getDefault();
      verdictSub = nt.getStringTopic(Topics.VERDICT).subscribe("");
      summarySub = nt.getStringTopic(Topics.FAILURE_SUMMARY).subscribe("");
      countSub = nt.getIntegerTopic(Topics.FAILURE_COUNT).subscribe(0);
    }
  }

  /** The latest Verdict ({@link Verdict#NONE} until the app publishes one). */
  public static Verdict verdict() {
    subscribe();
    return Verdict.parse(verdictSub.get());
  }

  /** A one-line summary of the Failures behind a Red Verdict ("" when there are none). */
  public static String failureSummary() {
    subscribe();
    return summarySub.get();
  }

  /** How many Rules failed in the latest Verdict. */
  public static long failureCount() {
    subscribe();
    return countSub.get();
  }

  /** True while a {@link PrematchTest} is running (including while it waits for a Game Piece). */
  public static boolean testRunning() {
    PrematchTest test = running;
    return test != null && test.isRunning();
  }

  /** True while a running test waits for the crew to load a Game Piece. */
  public static boolean waitingForGamePiece() {
    PrematchTest test = running;
    return test != null && test.isWaitingForGamePiece();
  }

  static void setRunning(PrematchTest test, boolean on) {
    if (on) {
      running = test;
    } else if (running == test) {
      running = null;
    }
  }

  // AdvantageKit mirror -----------------------------------------------------------------------

  private static Method akRecordString;
  private static boolean akChecked;

  /**
   * Record {@code value} under {@code key} with AdvantageKit's {@code Logger.recordOutput} when
   * AdvantageKit is on the classpath. AdvantageKit logs don't hold NetworkTables topics, so the
   * app reads {@code /RealOutputs/<key>} from them instead. No-op without AdvantageKit.
   */
  static synchronized void recordOutput(String key, String value) {
    if (!akChecked) {
      akChecked = true;
      try {
        Class<?> logger = Class.forName("org.littletonrobotics.junction.Logger");
        akRecordString = logger.getMethod("recordOutput", String.class, String.class);
      } catch (ReflectiveOperationException | LinkageError e) {
        akRecordString = null;
      }
    }
    if (akRecordString == null) {
      return;
    }
    try {
      akRecordString.invoke(null, key, value);
    } catch (ReflectiveOperationException e) {
      // Logger not running (replay, tests): the NetworkTables topic still carries it
    }
  }
}
