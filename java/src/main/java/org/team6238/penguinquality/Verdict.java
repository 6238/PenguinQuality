package org.team6238.penguinquality;

/** The Penguin Quality Verdict for the robot's last Prematch or Match. */
public enum Verdict {
  /** No Verdict yet (app not connected, or nothing evaluated since boot). */
  NONE,
  /** Every Rule passed (or its Failures are silenced). */
  GREEN,
  /** At least one Rule failed: check the app before the next Match. */
  RED;

  /** Parse the value of {@link Topics#VERDICT}. */
  public static Verdict parse(String value) {
    if (value == null) {
      return NONE;
    }
    return switch (value.trim().toLowerCase()) {
      case "green" -> GREEN;
      case "red" -> RED;
      default -> NONE;
    };
  }
}
