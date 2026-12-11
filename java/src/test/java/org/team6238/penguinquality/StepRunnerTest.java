package org.team6238.penguinquality;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.ArrayList;
import java.util.List;
import org.junit.jupiter.api.Test;

class StepRunnerTest {
  /** Records everything the runner tells the app, plus hook calls, in order. */
  static final class Fake implements StepRunner.Link, StepRunner.Hooks {
    final List<String> events = new ArrayList<>();
    String mode = "";
    String step = "";
    String prompt = "";
    boolean loaded;
    int safeCalls;
    double now;

    @Override
    public void setUtilityMode(String m) {
      mode = m;
      events.add("mode=" + m);
    }

    @Override
    public void setStep(String s) {
      step = s;
      events.add("step=" + s);
    }

    @Override
    public void setGamePiecePrompt(String p) {
      prompt = p;
    }

    @Override
    public void resetGamePieceLoaded() {
      loaded = false;
      events.add("reset_loaded");
    }

    @Override
    public boolean gamePieceLoaded() {
      return loaded;
    }

    @Override
    public void safe() {
      safeCalls++;
    }

    @Override
    public void onStart() {
      events.add("onStart");
    }

    @Override
    public void onFinish() {
      events.add("onFinish");
    }

    StepRunner runner(List<Step> steps, String prompt) {
      return new StepRunner("Test", steps, prompt, this, this, () -> now);
    }
  }

  @Test
  void runsStepsInOrderThenClearsTheMode() {
    var f = new Fake();
    var log = new ArrayList<String>();
    var steps =
        List.of(
            Step.hold("baseline", 1.0),
            Step.of(
                "spin", 2.0, () -> log.add("start"), () -> log.add("run"), () -> log.add("end")),
            Step.hold("settle", 1.0));
    var r = f.runner(steps, null);

    r.start();
    assertEquals("Test", f.mode);
    assertTrue(r.active());

    r.periodic(); // t=0 baseline
    assertEquals("baseline", f.step);
    assertEquals(1, f.safeCalls);

    f.now = 1.5;
    r.periodic();
    f.now = 2.0;
    r.periodic();
    assertEquals("spin", f.step);
    assertEquals(List.of("start", "run", "run"), log);

    f.now = 3.5;
    r.periodic();
    assertEquals("settle", f.step);
    assertEquals(List.of("start", "run", "run", "end"), log);

    f.now = 4.0;
    r.periodic();
    assertFalse(r.active());
    assertEquals("", f.mode);
    assertEquals("", f.step);
    assertEquals(
        List.of(
            "mode=Test",
            "onStart",
            "step=baseline",
            "step=spin",
            "step=settle",
            "onFinish",
            "step=",
            "mode="),
        f.events);
  }

  @Test
  void disablingEarlyEndsTheRunningStep() {
    var f = new Fake();
    var log = new ArrayList<String>();
    var r = f.runner(List.of(Step.volts("v", 5.0, 4.0, v -> log.add("V" + v))), null);
    r.start();
    r.periodic();
    r.finish();
    r.finish(); // twice is harmless
    assertEquals(List.of("V4.0", "V0.0"), log);
    assertEquals("", f.mode);
    assertEquals(1, f.events.stream().filter("onFinish"::equals).count());
  }

  @Test
  void waitsForTheGamePieceBeforeTiming() {
    var f = new Fake();
    var r = f.runner(List.of(Step.run("intake", 2.0, () -> {})), "Load 1 Fuel");
    f.loaded = true; // stale from the last run
    r.start();
    assertFalse(f.loaded, "a stale 'loaded' must be cleared before asking");
    assertEquals("Load 1 Fuel", f.prompt);
    assertEquals(StepRunner.WAITING_FOR_GAME_PIECE, f.step);

    f.now = 30.0; // the crew takes a while
    r.periodic();
    assertTrue(r.waitingForGamePiece());
    assertTrue(f.safeCalls > 0);

    f.loaded = true;
    r.periodic();
    assertFalse(r.waitingForGamePiece());
    assertEquals("", f.prompt);
    assertEquals("intake", f.step);

    f.now = 31.9; // the 2 s Step is timed from loading, not from enable
    r.periodic();
    assertTrue(r.active());
    f.now = 32.0;
    r.periodic();
    assertFalse(r.active());
  }

  @Test
  void stepAtCoversEachStepThenNull() {
    var steps = List.of(Step.hold("a", 1.0), Step.hold("b", 0.5));
    assertEquals("a", StepRunner.stepAt(steps, 0.0).name());
    assertEquals("b", StepRunner.stepAt(steps, 1.0).name());
    assertNull(StepRunner.stepAt(steps, 1.5));
  }

  @Test
  void frictionSweepMatchesTheFrictionRuleLevels() {
    var volts = new ArrayList<Double>();
    var steps = Steps.frictionSweep(volts::add);
    assertEquals("baseline", steps.get(0).name());
    assertEquals("friction_+2V", steps.get(1).name());
    assertEquals("friction_-6V", steps.get(11).name());
    assertEquals("settle", steps.get(steps.size() - 1).name());
    double total = steps.stream().mapToDouble(Step::seconds).sum();
    assertEquals(1.0 + 6 * (1.5 + 1.0) + 1.0, total, 1e-9);
    steps.get(1).periodic().run();
    steps.get(1).end().run();
    assertEquals(List.of(2.0, 0.0), volts);
  }

  @Test
  void rejectsBadSteps() {
    assertThrows(IllegalArgumentException.class, () -> Step.hold("x", 0.0));
    assertThrows(IllegalArgumentException.class, () -> new Fake().runner(List.of(), null).start());
  }

  @Test
  void verdictParsing() {
    assertEquals(Verdict.GREEN, Verdict.parse("green"));
    assertEquals(Verdict.RED, Verdict.parse(" RED "));
    assertEquals(Verdict.NONE, Verdict.parse(""));
    assertEquals(Verdict.NONE, Verdict.parse(null));
  }
}
