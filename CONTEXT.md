# Penguin Quality

A Red/Green Prematch and Postmatch checker for FRC pit crews.

## Language

**Penguin Quality**:
The pit-crew tool that produces a Red or Green for Prematch and Postmatch, using configurable Rules and log Sync.
_Avoid_: USB debugger, report card system

### Timeline

**Timeline**:
The ordered history of Sessions and Reports. A Prematch belongs to a Match only as the latest Prematch before that Match, not by a stored link.
_Avoid_: folder tree

**Session**:
One robot program start — a deploy or the boot that begins logging. Holds Log Files and any attached Reports. Never labeled Prematch, Postmatch, Match, or Work — Reports attach for later analysis and do not retitle it. Inferred kind is only Match or Work Session. Contains at most one Match.
_Avoid_: postmatch session, folder, boot, match folder, power-on

**Work Session**:
A Session that contains no Match — pit work, programming, Prematch, a report-only boot, or any enable where FMS was not attached.
_Avoid_: test, programming session, prematch session

**Log File**:
A single recording that belongs to a Session, such as an AdvantageKit wpilog, a Phoenix hoot, a Driver Station log, or a PhotonVision log.
_Avoid_: log, session

**Sync**:
Penguin Quality collecting Log Files from the robot and the Driver Station into the Library, grouped as Sessions. It runs when the robot is reachable and FMS is not attached. Penguin Quality performs the copy; the crew does not pick files or fill a folder.
_Avoid_: download, import, USB dump, sync session, cloud upload

**Library**:
The local store of Sessions on the laptop. Sync writes here first.
_Avoid_: out folder, cache, downloads

**Cloud**:
A Google Drive copy of the Library. Filled after Sync when internet is up. Not Sync.
_Avoid_: upload, sync, cloud upload

### Checks

**Match**:
A labeled FMS competition play, identified when FMS is attached and by match number. It has one Verdict. A leftover match number without FMS is not a Match. A Session contains at most one Match. A Match may span several Sessions when the robot reboots during that Match.
_Avoid_: play, session

**Prematch**:
A repeatable test run before a Match: actuate each subsystem, measure the response, confirm working order. May require Game Pieces. Shares some Rules with Postmatch but is not the same run. Red/Green. Happens during a Work Session. Associated with the upcoming Match only by Timeline order. Not a kind of Session.
_Avoid_: checklist, postmatch

**Game Piece**:
An input a Prematch test may require a subsystem to have. Not a year-specific object.
_Avoid_: load, cargo

**Postmatch**:
A Red/Green run after a Match, once that Match's Log Files have synced. Its Verdict is the Match Verdict. Not a kind of Session.
_Avoid_: recap, postmatch session

**Verdict**:
One Red or Green for a whole Match. Red means the Match failed; Green means it did not. There is no yellow.
_Avoid_: score, warning, per-rule verdict

**Failure**:
A named reason the Match is Red. Listed on the Report. Not its own Verdict.
_Avoid_: warning, finding, yellow

**Report**:
A Prematch or Postmatch artifact attached to the Session whose Log Files were used. For Postmatch it shows the Match Verdict and, when Red, the Failures. A Session may hold several Reports.
_Avoid_: report card, recap, scorecard, folder label
