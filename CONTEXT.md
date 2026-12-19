# Penguin Quality

A Red/Green Prematch and Postmatch checker for FRC pit crews.

## Language

**Penguin Quality**:
The pit-crew tool that produces a Red or Green for Prematch and Postmatch, using configurable Rules and log Sync.
_Avoid_: USB debugger, report card system

### Timeline

**Timeline**:
The day's ordered index of Log Files and Reports, lined up by when they occur. Gaps, reboots, overlapping sources, and Match and Prematch ranges are read from it. Not a folder of Sessions.
_Avoid_: folder tree, session list, log directory

**Day**:
A Pacific-Time calendar day. The Library unit: one folder of that day's Log Files, its Timeline, and its Reports.
_Avoid_: session folder, match folder, UTC day

**Session**:
One robot program start, inferred from the Timeline — a deploy (new code identity) or a reboot (same identity after a Gap). Not a folder and never labeled Prematch, Postmatch, Match, or Work. A Session may contain several Matches; a Match may span several Sessions.
_Avoid_: folder, boot folder, match folder, postmatch session, power-on

**Work Session**:
Enabled time on the Timeline that is not a Match — pit work, programming, Prematch, or any enable where FMS was not attached.
_Avoid_: test, programming session, prematch session

**Log File**:
A single recording on the Timeline, such as an AdvantageKit wpilog, a Phoenix hoot, a Driver Station log, a PhotonVision log, or a later camera feed. It belongs to a Day, not to a Session folder. Penguin Quality never edits, splits, merges, or rewrites a Log File; it copies the original and indexes it. Derived conversions stay off the Timeline.
_Avoid_: log, session, split log, match extract

**Gap**:
A stretch of the Timeline where a source has no Log File. A fact, not a Verdict. A Rule may treat a Gap as a Failure; most such Rules will.
_Avoid_: disconnect, missing file, timeout, yellow

**Sync**:
Penguin Quality collecting Log Files from the robot, PhotonVision, and the Driver Station into the Library, placing them on that Day's Timeline. It runs when those hosts are reachable and FMS is not attached — after a Match, in the pit — and immediately when a Utility Mode ends. One cycle is rio plus Driver Station plus PhotonVision; a source that does not answer is a Gap, not a reason to wait. It does not run during a Match. Penguin Quality performs the copy; the crew does not pick files or fill a folder.
_Avoid_: download, import, USB dump, sync session, cloud upload

**Library**:
The local store of Days on the laptop. Sync writes here first.
_Avoid_: out folder, cache, downloads, session store

**Cloud**:
A Google Drive copy of the Library. Filled after Sync when internet is up. Not Sync.
_Avoid_: upload, sync, cloud upload

**Live Watch**:
Penguin Quality checking the robot while it runs, in a Work Session or a Match, from NetworkTables, the robot console, and the Phoenix Diagnostic Server, and alerting the crew as soon as a Live Check fails. Read-only; publishes nothing during a Match. Needs no Names File or robot code change. It never writes a Report or a Verdict; Postmatch still does.
_Avoid_: live mode, monitor, debug mode, live report, live verdict

**Live Check**:
One check Live Watch runs continuously, such as a device that never answers, a brownout, or a reboot. It passes, fails, or is Skipped when its data isn't there. Never a warning. Not a Rule: it isn't in the Rules File and isn't Silenced.
_Avoid_: live rule, alarm, warning, yellow

**Wear**:
History of Rule measurements on the Timeline. Not a Check and not a Verdict. A Rule may still Red today's Prematch; last week's value does not Red this Match.
_Avoid_: wear verdict, health score, third check

### Checks

**Match**:
A labeled FMS competition play, identified when FMS is attached and by match number. It is the whole FMS-attached window on the Timeline, including disabled queue time, not only enabled time. It has one Verdict. A leftover match number without FMS is not a Match. Several Matches may share one Session; a Match may span several Sessions when the robot reboots during that Match. A Match is a slice of the Timeline, never a split of a Log File.
_Avoid_: play, session, match folder, enabled-only match

**Checklist**:
A customizable list of human checkoff items (bolts, bumpers, and other pit tasks) for a Match. Fresh checkoffs each Match. None on a shop day. Not a Rule, not a Utility Mode, and not a Verdict. An incomplete Checklist does not make Prematch Red. The items live in the Deploy Directory; the ticks belong to the Match.
_Avoid_: Prematch, Check, Rule, Failure

**Prematch**:
A repeatable test a pit-crew member runs from the Driver Station before a Match, by selecting a Utility Mode. It can run longer than a match and include several Steps, including low- and high-current actuations — the controlled place to measure steady current. Penguin Quality sees the logged Utility Mode on Sync, evaluates Rules off the robot, and attaches the Report on the Timeline. The Verdict is shown in Penguin Quality and published back to the robot so LEDs can show it. May require Game Pieces. Happens during a Work Session. Associated with the upcoming Match only by Timeline order. Not a kind of Session. Which measurements run is the team's Rules and Utility Mode, not a product split.
_Avoid_: checklist, postmatch, TestMode

**Utility Mode**:
A Driver Station-selected routine for Prematch. The team builds it: ordered Steps, how hard they load the robot, Game Pieces. A team may have more than one. It is logged so Penguin Quality can see it on Sync.
_Avoid_: TestMode, test command, autonomous

**Controlled Actuation test**:
A Utility Mode with no Game Piece: fixed Steps (drive, mechanisms, spin-ups) whose responses Rules measure, such as steady current and wiring resistance. The kind meant to catch a problem with no one watching.
_Avoid_: pit test (as a product term), friction test

**Game Piece test**:
A Utility Mode that runs a loaded Game Piece through the robot and shoots it slowly. The robot asks for the Game Piece; Penguin Quality shows "Game Piece loaded?" and the crew presses a button to start it. It is judged by the normal Rules plus the crew watching it run.
_Avoid_: shot test, cycle test

**Step**:
One actuation in a Utility Mode — apply a stimulus and log the response. Not a Rule and not a Verdict.
_Avoid_: Rule, test, command

**Game Piece**:
An input a Prematch test may require a subsystem to have. Not a year-specific object. The robot asks for one by publishing what to load on `/PenguinQuality/GamePiecePrompt`; Penguin Quality answers `true` on `/PenguinQuality/GamePieceLoaded`.
_Avoid_: load, cargo

**Postmatch**:
A Red/Green run after a Match, after the first Sync cycle in the pit once that Match is complete. It still runs if logs are incomplete. A reboot is a Gap on the Timeline; the template Rule treats it as a Failure, and other Rules still evaluate. Its Verdict is the Match Verdict. Not a kind of Session. Which measurements run is the team's Rules, not a product split.
_Avoid_: recap, postmatch session, wait for complete logs, hardcoded reboot failure

**Rule**:
A configurable test in the Rules File. Penguin Quality evaluates Rules to produce a Verdict. A Rule names a check — how to measure — and may add an expression on that measurement. It declares Prematch, Postmatch, or both; if it does not say, it runs on both. A Rule also declares its sample window; if it does not say, it uses enabled time inside that Prematch or Match. A missing signal the Rule needed is a Failure. A Gap is a Failure only when a Rule says so.
_Avoid_: Step, trigger, threshold, CEL script, match window

**Silence**:
A pit-crew choice that a Rule may not turn the Verdict Red for the next N Matches, for a Failure the pit already knows about and is choosing not to fix yet. Kept on the laptop, not in the Rules File. Applied when a Report is first written; each Postmatch uses one Match, Prematch uses none. A Silenced Failure is still listed on the Report, just not counted.
_Avoid_: mute, ignore, disable rule, snooze, yellow

**Rules File**:
The team's file of Rules, kept in the robot Deploy Directory so it versions with robot code. Prematch and Postmatch both use it. Penguin Quality ships a template — including reboot-during-Match as a deletable Rule, not a product Failure. The live file is the copy in the Deploy Directory. Teams add Rules as they discover Failures, including via Distill Rule. Penguin Quality evaluates it off the robot so the first Report can be written later from the Library with no robot present. It does not rewrite an existing Report.
_Avoid_: TestMode config, on-robot checker, app-repo rules, complete starter pack, built-in rules, hardcoded reboot

**Backtest**:
Evaluating a candidate Rule against past Matches in the Library without rewriting Reports. Default corpus is every Match in the Library; a Day or event range may be chosen. It shows how often the Rule Reds, which Matches, and the measured values so a threshold can be set.
_Avoid_: replay, simulation, dry run, rewrite

**Distill Rule**:
A skill that turns a condition or error into a Rule, Backtests and tunes it, and may edit the Rules File in the robot-code Deploy Directory. Input is either a description of the Failure (the usual case) or a field to watch. It does not write Reports, does not copy the file onto the robot, and is not a pit-crew Check.
_Avoid_: auto rule, generate rules, copilot, pit button, on-robot edit

**Names File**:
The robot's map of pit-crew device names, CAN IDs, and buses. Lives in the Deploy Directory next to the Rules File. Its `buses:` section lists each CAN bus's devices in physical wire order, which is what the Wiring Map draws.
_Avoid_: names.yaml as a Penguin Quality file, wiring file

**Wiring Map**:
The robot's CAN buses drawn from the Names File, each device marked connected, dropped, flaky, rebooted, or missing. From the chain order it says where to look first: a chain wire, one device's connector, a whole bus, or power. It comes from a Report (the `wiring` Rule) or live from the robot. Not a Verdict; the `wiring` Rule is.
_Avoid_: CAN debugger, electrical diagram, debug mode

**Match Simulator**:
A separate test app that stands in for SystemCore: it serves NetworkTables, plays past Matches from the Library or season folder through queue, Match, and FMS detach, and drops each Match's Log Files as if it just ended. Penguin Quality runs against it in a sandbox. A testing tool, not a Backtest and not a Check.
_Avoid_: replay, robot sim, WPILib sim, fake match

**Deploy Directory**:
The robot-code deploy folder Penguin Quality is aimed at. It holds the Rules File and the Names File.
_Avoid_: penguin quality rules folder, config folder

**Verdict**:
One Red or Green for a whole Prematch or a whole Match. Red means the pit must act; Green means it does not. There is no yellow.
_Avoid_: score, warning, per-rule verdict

**Failure**:
A named reason that Verdict is Red. Listed on the Report. Not its own Verdict.
_Avoid_: warning, finding, yellow

**Report**:
A Prematch or Postmatch file written once onto the Timeline after that first Sync cycle, when the Deploy Directory is known and that Report is not already there. It shows the Verdict and, when Red, the Failures. One Postmatch Report per Match; Prematch Reports attach at the Utility Mode. If a Report already exists, Penguin Quality leaves it alone. Delete it to re-run.
_Avoid_: report card, recap, scorecard, folder label, in-app only, rewritten report, pit button, session report
