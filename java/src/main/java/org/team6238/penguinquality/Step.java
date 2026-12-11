package org.team6238.penguinquality;

import java.util.Objects;
import java.util.function.DoubleConsumer;

/**
 * One timed part of a {@link PrematchTest}: a name for the log, how long it runs, and what it does.
 *
 * <p>{@code start} runs once when the Step begins, {@code periodic} every loop while it runs, and
 * {@code end} once when it ends (finished, or the test was disabled early). A Step with no {@code
 * periodic} action holds the robot safe ({@link PrematchTest#safe()}) for its whole length.
 *
 * <p>Command-based robots can schedule a command in {@code start} and cancel it in {@code end}.
 */
public record Step(String name, double seconds, Runnable start, Runnable periodic, Runnable end) {
  private static final Runnable NOTHING = () -> {};

  public Step {
    Objects.requireNonNull(name, "name");
    if (!(seconds > 0)) {
      throw new IllegalArgumentException("Step '" + name + "' needs a positive length");
    }
    start = start == null ? NOTHING : start;
    end = end == null ? NOTHING : end;
  }

  /** Everything safe for {@code seconds}: a baseline, a pause, or a settle at the end. */
  public static Step hold(String name, double seconds) {
    return new Step(name, seconds, null, null, null);
  }

  /** Run {@code periodic} every loop for {@code seconds}. */
  public static Step run(String name, double seconds, Runnable periodic) {
    return new Step(name, seconds, null, Objects.requireNonNull(periodic, "periodic"), null);
  }

  /** Full control: {@code start} once, {@code periodic} each loop, {@code end} once. */
  public static Step of(
      String name, double seconds, Runnable start, Runnable periodic, Runnable end) {
    return new Step(name, seconds, start, periodic == null ? NOTHING : periodic, end);
  }

  /**
   * Hold a mechanism at a fixed voltage, open loop, then set it back to 0 V. Penguin Quality's
   * {@code friction} Rule fits stator current against speed over these levels.
   */
  public static Step volts(String name, double seconds, double volts, DoubleConsumer setVolts) {
    Objects.requireNonNull(setVolts, "setVolts");
    return new Step(name, seconds, null, () -> setVolts.accept(volts), () -> setVolts.accept(0.0));
  }

  /** True when this Step only holds the robot safe. */
  public boolean holdsSafe() {
    return periodic == null;
  }
}
