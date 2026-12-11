package org.team6238.penguinquality;

import java.util.List;
import java.util.Objects;
import java.util.function.DoubleSupplier;

/**
 * The Prematch test state machine, separate from WPILib so it can be tested without a robot.
 * {@link PrematchTest} drives it from its OpMode callbacks.
 */
final class StepRunner {
  /** What the runner tells Penguin Quality and the log. */
  interface Link {
    void setUtilityMode(String mode);

    void setStep(String step);

    void setGamePiecePrompt(String prompt);

    /** Clear the app's "loaded" flag before asking for a Game Piece. */
    void resetGamePieceLoaded();

    boolean gamePieceLoaded();
  }

  /** The hooks a test supplies. */
  interface Hooks {
    /** Every mechanism off and the drive stopped. */
    void safe();

    void onStart();

    void onFinish();
  }

  static final String WAITING_FOR_GAME_PIECE = "waiting_for_game_piece";

  private final String modeName;
  private final List<Step> steps;
  private final String prompt;
  private final Link link;
  private final Hooks hooks;
  private final DoubleSupplier clockSec;

  private boolean active;
  private boolean waitingForPiece;
  private double stepsStartSec;
  private Step current;
  private String loggedStep = "";

  StepRunner(
      String modeName,
      List<Step> steps,
      String prompt,
      Link link,
      Hooks hooks,
      DoubleSupplier clockSec) {
    this.modeName = Objects.requireNonNull(modeName, "modeName");
    if (modeName.isBlank()) {
      throw new IllegalArgumentException("a Prematch test needs a name");
    }
    this.steps = List.copyOf(steps);
    if (this.steps.isEmpty()) {
      throw new IllegalArgumentException("Prematch test '" + modeName + "' has no Steps");
    }
    this.prompt = prompt == null || prompt.isBlank() ? null : prompt;
    this.link = link;
    this.hooks = hooks;
    this.clockSec = clockSec;
  }

  boolean active() {
    return active;
  }

  boolean waitingForGamePiece() {
    return waitingForPiece;
  }

  /** The Step running now, or null. */
  Step current() {
    return current;
  }

  /** The Step running {@code elapsedSec} into {@code steps}, or null once every Step is done. */
  static Step stepAt(List<Step> steps, double elapsedSec) {
    double end = 0.0;
    for (Step step : steps) {
      end += step.seconds();
      if (elapsedSec < end) {
        return step;
      }
    }
    return null;
  }

  void start() {
    if (active) {
      return;
    }
    active = true;
    current = null;
    // Set the mode first: Penguin Quality watches closely while it's set
    link.setUtilityMode(modeName);
    hooks.onStart();
    waitingForPiece = prompt != null;
    if (waitingForPiece) {
      link.resetGamePieceLoaded();
      link.setGamePiecePrompt(prompt);
      logStep(WAITING_FOR_GAME_PIECE);
    }
    stepsStartSec = clockSec.getAsDouble();
  }

  void periodic() {
    if (!active) {
      return;
    }
    if (waitingForPiece) {
      hooks.safe();
      if (!link.gamePieceLoaded()) {
        return;
      }
      waitingForPiece = false;
      link.setGamePiecePrompt("");
      stepsStartSec = clockSec.getAsDouble();
    }
    Step step = stepAt(steps, clockSec.getAsDouble() - stepsStartSec);
    if (step == null) {
      finish();
      return;
    }
    if (step != current) {
      endCurrent();
      current = step;
      logStep(step.name());
      step.start().run();
    }
    if (step.holdsSafe()) {
      hooks.safe();
    } else {
      step.periodic().run();
    }
  }

  /** End the test: finished, disabled early, or the OpMode changed. Safe to call twice. */
  void finish() {
    endCurrent();
    if (!active) {
      return;
    }
    hooks.safe();
    active = false;
    waitingForPiece = false;
    hooks.onFinish();
    link.setGamePiecePrompt("");
    logStep("");
    // Clearing the mode is what tells Penguin Quality the test is over and to Sync now
    link.setUtilityMode("");
  }

  private void endCurrent() {
    if (current != null) {
      Step ending = current;
      current = null;
      ending.end().run();
    }
  }

  private void logStep(String name) {
    if (!name.equals(loggedStep)) {
      loggedStep = name;
      link.setStep(name);
    }
  }
}
