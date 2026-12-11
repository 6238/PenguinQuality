package org.team6238.penguinquality;

import java.util.ArrayList;
import java.util.List;
import java.util.function.DoubleConsumer;

/** Ready-made Step lists. */
public final class Steps {
  private Steps() {}

  /** Low to high, alternating direction, so each reversal starts from the smallest speed. */
  public static final double[] DEFAULT_FRICTION_VOLTS = {2.0, -2.0, 4.0, -4.0, 6.0, -6.0};

  public static final double DEFAULT_LEVEL_SECONDS = 1.5;

  /** Long enough for most belts and rollers to coast to a stop before the next level. */
  public static final double DEFAULT_GAP_SECONDS = 1.0;

  /**
   * A friction sweep at {@link #DEFAULT_FRICTION_VOLTS}: a 1 s baseline, each level for 1.5 s with
   * a 1 s stop between, then a 1 s settle. Pair it with a {@code friction} Rule.
   *
   * @param setVolts sets the mechanism's motor(s) to a voltage, open loop
   */
  public static List<Step> frictionSweep(DoubleConsumer setVolts) {
    return frictionSweep(
        setVolts, DEFAULT_FRICTION_VOLTS, DEFAULT_LEVEL_SECONDS, DEFAULT_GAP_SECONDS);
  }

  /**
   * A friction sweep at your own levels. A flywheel that takes longer to reach steady speed wants
   * longer levels (and a matching {@code settle_ms} in the Rule).
   */
  public static List<Step> frictionSweep(
      DoubleConsumer setVolts, double[] volts, double levelSeconds, double gapSeconds) {
    List<Step> steps = new ArrayList<>();
    // Everything off: battery resting voltage and idle current baseline
    steps.add(Step.hold("baseline", 1.0));
    for (double v : volts) {
      steps.add(Step.volts(String.format("friction_%+.0fV", v), levelSeconds, v, setVolts));
      steps.add(Step.hold("friction_gap", gapSeconds));
    }
    // Everything off again: did the battery recover, did anything stay on?
    steps.add(Step.hold("settle", 1.0));
    return List.copyOf(steps);
  }
}
