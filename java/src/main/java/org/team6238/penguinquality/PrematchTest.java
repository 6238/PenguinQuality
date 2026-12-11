package org.team6238.penguinquality;

import java.util.List;
import org.wpilib.networktables.BooleanPublisher;
import org.wpilib.networktables.BooleanSubscriber;
import org.wpilib.networktables.NetworkTableInstance;
import org.wpilib.networktables.StringPublisher;
import org.wpilib.opmode.PeriodicOpMode;
import org.wpilib.system.Timer;

/**
 * A Penguin Quality Prematch test: an OpMode that runs a fixed list of {@link Step}s while {@code
 * /PenguinQuality/UtilityMode} names it, then clears the topic so Penguin Quality syncs the logs,
 * runs the Prematch Rules over this window, and publishes the Verdict back.
 *
 * <p>Subclass it, annotate it as a Utility OpMode, and give it Steps:
 *
 * <pre>{@code
 * @Utility(name = "Hopper friction", group = "Penguin Quality")
 * public class HopperFriction extends PrematchTest {
 *   private final Hopper hopper;
 *
 *   public HopperFriction(Robot robot) {
 *     super("HopperFriction", Steps.frictionSweep(v -> robot.hopper.setVolts(v)));
 *     hopper = robot.hopper;
 *   }
 *
 *   @Override
 *   public void safe() {
 *     hopper.stop();
 *   }
 * }
 * }</pre>
 *
 * <p>Override {@link #gamePiecePrompt()} to have the crew load a Game Piece first: the test waits,
 * with {@link #safe()} applied, until they press "Game Piece loaded" in Penguin Quality.
 *
 * <p>Disabling early ends the test; Penguin Quality still evaluates what ran. If you override
 * {@link #start()}, {@link #periodic()}, or {@link #end()}, call {@code super}.
 */
public abstract class PrematchTest extends PeriodicOpMode {
  private final String modeName;
  private final List<Step> steps;
  private final StepRunner.Link link;
  private final StepRunner.Hooks hooks;
  /** Made in {@link #start()}, once subclass fields are set and the prompt can be asked for. */
  private StepRunner runner;
  private Verdict lastVerdict = Verdict.NONE;

  /**
   * @param modeName what Penguin Quality shows and logs for this test, e.g. {@code
   *     "ControlledActuation"}; keep it stable, Rules and Reports refer to it
   * @param steps what the test does, in order
   */
  protected PrematchTest(String modeName, List<Step> steps) {
    if (modeName == null || modeName.isBlank()) {
      throw new IllegalArgumentException("a Prematch test needs a name");
    }
    this.modeName = modeName;
    this.steps = List.copyOf(steps);
    this.link = new NtLink();
    this.hooks =
        new StepRunner.Hooks() {
          @Override
          public void safe() {
            PrematchTest.this.safe();
          }

          @Override
          public void onStart() {
            PrematchTest.this.onStart();
          }

          @Override
          public void onFinish() {
            PrematchTest.this.onFinish();
          }
        };
  }

  /** Every mechanism off and the drive stopped. Runs during hold Steps and when the test ends. */
  public abstract void safe();

  /** What the crew should load before the Steps run, or null for a test with no Game Piece. */
  protected String gamePiecePrompt() {
    return null;
  }

  /** Runs once when the test starts, before any Step (e.g. raise test-only current limits). */
  protected void onStart() {}

  /** Runs once when the test ends, finished or disabled early (e.g. restore current limits). */
  protected void onFinish() {}

  /** True from enable until the last Step ends (or the test is disabled). */
  public final boolean isRunning() {
    return runner != null && runner.active();
  }

  /** True while the test waits for the crew to load a Game Piece. */
  public final boolean isWaitingForGamePiece() {
    return runner != null && runner.waitingForGamePiece();
  }

  @Override
  public void start() {
    if (runner != null) {
      runner.finish();
    }
    runner = new StepRunner(modeName, steps, gamePiecePrompt(), link, hooks, Timer::getTimestamp);
    PenguinQuality.setRunning(this, true);
    runner.start();
    System.out.println("[PenguinQuality] " + modeName + " started");
  }

  @Override
  public void periodic() {
    if (runner == null) {
      printVerdict();
      return;
    }
    boolean wasRunning = runner.active();
    runner.periodic();
    if (wasRunning && !runner.active()) {
      System.out.println("[PenguinQuality] " + modeName + " done; waiting for the Verdict");
    }
    printVerdict();
  }

  @Override
  public void disabledPeriodic() {
    printVerdict();
  }

  @Override
  public void end() {
    if (runner != null) {
      runner.finish();
    }
    PenguinQuality.setRunning(this, false);
  }

  private void printVerdict() {
    Verdict verdict = PenguinQuality.verdict();
    if (verdict == lastVerdict) {
      return;
    }
    lastVerdict = verdict;
    String summary = PenguinQuality.failureSummary();
    if (verdict == Verdict.RED && !summary.isEmpty()) {
      System.out.println("[PenguinQuality] Verdict: RED - " + summary);
    } else if (verdict != Verdict.NONE) {
      System.out.println("[PenguinQuality] Verdict: " + verdict);
    }
  }

  /** Publishes to the app over NetworkTables and mirrors into AdvantageKit when present. */
  private static final class NtLink implements StepRunner.Link {
    private final StringPublisher utilityMode;
    private final StringPublisher step;
    private final StringPublisher prompt;
    private final BooleanPublisher loadedPub;
    private final BooleanSubscriber loadedSub;

    NtLink() {
      var nt = NetworkTableInstance.getDefault();
      utilityMode = nt.getStringTopic(Topics.UTILITY_MODE).publish();
      step = nt.getStringTopic(Topics.STEP).publish();
      prompt = nt.getStringTopic(Topics.GAME_PIECE_PROMPT).publish();
      var loaded = nt.getBooleanTopic(Topics.GAME_PIECE_LOADED);
      loadedPub = loaded.publish();
      loadedSub = loaded.subscribe(false);
      prompt.set("");
    }

    @Override
    public void setUtilityMode(String mode) {
      utilityMode.set(mode);
      PenguinQuality.recordOutput(Topics.LOG_UTILITY_MODE, mode);
    }

    @Override
    public void setStep(String name) {
      step.set(name);
      PenguinQuality.recordOutput(Topics.LOG_STEP, name);
    }

    @Override
    public void setGamePiecePrompt(String text) {
      prompt.set(text);
    }

    @Override
    public void resetGamePieceLoaded() {
      loadedPub.set(false);
    }

    @Override
    public boolean gamePieceLoaded() {
      return loadedSub.get();
    }
  }
}
