package org.team6238.penguinquality;

/**
 * NetworkTables topics shared by robot code and the Penguin Quality app. They match {@code
 * src/nt.rs} and {@code src/report.rs} in the app; change both together.
 */
public final class Topics {
  private Topics() {}

  /** Set to the test's name while a Prematch test runs; cleared to "" when it ends. */
  public static final String UTILITY_MODE = "/PenguinQuality/UtilityMode";

  /** The Step a Prematch test is on, for the log ("" when none). */
  public static final String STEP = "/PenguinQuality/Step";

  /** What the crew should load before the test runs ("" when nothing is asked). */
  public static final String GAME_PIECE_PROMPT = "/PenguinQuality/GamePiecePrompt";

  /** The app sets this true when the crew presses "Game Piece loaded". */
  public static final String GAME_PIECE_LOADED = "/PenguinQuality/GamePieceLoaded";

  /** Published by the app: "green", "red", or "" before any Verdict. */
  public static final String VERDICT = "/PenguinQuality/Verdict";

  /** Published by the app: how many Rules failed. */
  public static final String FAILURE_COUNT = "/PenguinQuality/FailureCount";

  /** Published by the app: a one-line summary of the Failures. */
  public static final String FAILURE_SUMMARY = "/PenguinQuality/FailureSummary";

  /** AdvantageKit output key for {@link #UTILITY_MODE}; the app reads either one from a log. */
  static final String LOG_UTILITY_MODE = "PenguinQuality/UtilityMode";

  /** AdvantageKit output key for {@link #STEP}. */
  static final String LOG_STEP = "PenguinQuality/Step";
}
