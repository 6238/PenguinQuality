# Versions across the whole robot: investigation

Status: findings only, nothing built. Branch `investigate/version-checks`, 2026-12-18.

Today the only version Rule is `check: photon_version` (`CheckKind::PhotonVersion`). It compares the
coprocessor's `Starting PhotonVision version …` log line with `vendordeps/photonlib.json` at the
commit in `/RealMetadata/GitSHA` (`photonlib_version`, `photon_version_verdict` in `src/report.rs`).

## What I looked at

- Robot logs in the Drive Library (Day layout):
  - roboRIO: `2026-Rebuilt/2026-09-20` (`akit_…_cc_q67.wpilog`, `cc_Q67_*.hoot`).
  - SystemCore: `2026-Offseason/2026-12-05` (akit, hoot, `FIRST_DS_*.wpilog`, `photonvision-*.log`)
    and `2026-11-08` (DS logs).
  - Every `photonvision-*.log` in the Library.
- Live Rules File: `Dev/2026RobotSystemcore/src/main/deploy/rules.yaml`.
- Robot projects: `Dev/2026RobotSystemcore` (SystemCore, the one running now) and `2026-Robot`
  (2026 season, roboRIO).
- `owlet --scan` on the hoot files, and `tests/fixtures/phoenix_getdevices_sim.json`.

## What's really in the logs

| Log | Version data found |
|---|---|
| AdvantageKit wpilog, SystemCore | `/SystemStats/OS/Version` = `limelightosr-2027.0.0-beta15`, `/SystemStats/OS/Hash`, `/SystemStats/OS/Slot` = `A`. `/RealMetadata/GitSHA`, `GitDirty`, `BuildDate`, `ProjectName`. **No** WPILib, JDK or vendordep versions. |
| AdvantageKit wpilog, roboRIO | `/SystemStats/FPGAVersion` = 8228, `/SystemStats/SerialNumber`, `/RealMetadata/*`. **No** image version string. |
| Phoenix hoot (`owlet --scan`) | Per device: `VersionMajor/Minor/Bugfix/Build` and `IsProLicensed`. For example, `Phoenix6/TalonFX-11/VersionMajor` = 26, `VersionMinor` = 3. These are the device firmware versions, recorded in the log. No CANivore firmware signal was found. |
| `owlet --compliancy` | Owlet 26.3.0 is compliancy 19. The SystemCore hoots from 2026-12-05 are compliancy **21**, and owlet rejects them: `Input file is an unsupported version: 2`. The roboRIO hoots are 19 and work. |
| DS wpilog (2027 DS) | No DS, radio or image version. It does have Phoenix's own firmware check as alerts, `DS:/Dscomm/Alerts/Phoenix 6/0/<Device> ("can_s0") FirmVersCheck/text`, plus `FirmwareVersChecker.reportIfTooOld` stack traces in the console. Every one I found says "Device firmware could not be retrieved". That's a missing device, not a version problem. I found no "too old" text in any DS log. |
| PhotonVision log | `Starting PhotonVision version <v> on platform <…>`, `PhotonVision image version: <v>`, `Using database version: 202704`, and `NT connected … (NT version 1025)`. |
| Phoenix Diagnostic Server, live on port 1250 (`getdevices`, already used by `src/phoenix.rs`) | Per device: `CurrentVers` (`"26.70.0.0 (Phoenix 6)"`), `Compliancy`, `IsPROLicensed`, `BootloaderRev`, `HardwareRev`, `SoftStatus`. Only the sim fixture shows this. It has not been checked against a real robot. |

### Real findings from these logs

1. **CMP Q67 (2026-09-20) had mixed Phoenix firmware.** 14 Talon FXs were on 26.3.0.0, but
   `TalonFX-54` was on **26.1.1.1**. CANcoders 3/13/23/33 were on 26.1.1.0, but `CANcoder-56` was
   on **26.1.0.0**. Pigeon 2 was 26.1.0.0, and CANdles 26.3.0.0. The code used Phoenix6 26.1.0.
   Nothing failed, but these are exactly the odd devices a "same firmware per model" check would
   flag. They were probably swapped in without being flashed.
2. **The 2026 PhotonVision versions didn't match.** The coprocessor logged `v2026.3.1`. The
   2026-Robot code at `c52d7bf` used PhotonLib `v2026.3.3`. Today's `photon_version` Rule would
   FAIL this, although the two worked together all season.
3. **The 2026-12-05 coprocessor is a self-built PhotonVision.** It logged
   `Starting PhotonVision version dev-unknown` and `image version: unknown`. PhotonLib is
   `dev-v2027.0.0-alpha-2-86-gda55d785`. `normalize_version("dev-unknown")` gives `unknown`, so the
   Rule FAILs and adds "(different seasons; they won't work together)". That reason is wrong. An
   unknown version should be Skip or warn: "can't tell".
4. **Every robot log I checked had `GitDirty` set.** The SystemCore log on 2026-12-05 says
   `Uncommitted changes`, and the roboRIO log at CMP says `Uncomitted changes` (sic). In the
   SystemCore repo right now, `build.gradle` is modified and `vendordeps/PenguinQuality.json` is
   **untracked**: it isn't in the deployed commit `09269b6`. So "vendordeps at the GitSHA" can be
   wrong about what was actually built. That's the main weakness of the current approach.
5. **Owlet can't read SystemCore hoots.** Every hoot-based Rule (`wiring`, firmware) silently loses
   its data on SystemCore until owlet is updated. That's a Penguin Quality tooling version problem
   worth reporting on its own.

## Table: component, source, how to read it, what's correct, severity

The sources are ranked best to worst in each row. **Bold** means it's in logs we already Sync.

| Component | Sources (best first) | How to read it | "Correct" | Severity |
|---|---|---|---|---|
| SystemCore OS image | **akit `/SystemStats/OS/Version`** (+ `Hash`, `Slot`); SSH | Last string value in the window | Equals a version pinned in the Rules File, and its year equals the WPILib year | FAIL on year mismatch (code won't run reliably). Warn when it isn't the pinned version, or the Slot changed since the last Match |
| roboRIO image (2026 and older) | SSH, read the image metadata on the rio (path not verified); **akit `/SystemStats/FPGAVersion`** (a number, gives only a rough idea of the image) | SSH during Sync, saved next to the Day | Same as SystemCore | Same as SystemCore |
| WPILib (GradleRIO) | Robot library records it at startup; `build.gradle` plugin version at GitSHA | Metadata key / regex on `org.wpilib.GradleRIO" version "…"` | Same year as the OS image. Optionally pinned | FAIL on year mismatch, warn when it differs from the pinned version |
| JDK (runtime) | Robot library records `java.version`; `build.gradle` `sourceCompatibility` at GitSHA (only gives the target) | Metadata key | Major version ≥ the build target | Warn (a lower major version would just crash at start, which the `reboot` Rule already catches) |
| Phoenix 6 API (vendordep) | Library records it from a build-time manifest; `vendordeps/Phoenix6*.json` at GitSHA | JSON `version` | Reference value for the firmware check | Info. It's the anchor for other checks, not a Rule by itself |
| Phoenix device firmware (Talon FX, CANcoder, Pigeon 2, CANdle, CANrange…) | **hoot `Phoenix6/<Dev>/Version{Major,Minor,Bugfix,Build}`**; live diag server `CurrentVers`; DS `FirmVersCheck` alerts (only when it's too old) | Owlet export of the `Version*` signals, last value per device | (a) firmware major = Phoenix 6 API major (26 ↔ 26.x); (b) all devices of one model on one version; (c) optional `min:` per model | FAIL on (a). Warn on (b), naming the odd device(s) (for example "TalonFX-54 on 26.1.1.1, the other 14 on 26.3.0.0"). Warn on (c) |
| Phoenix Pro license | **hoot `IsProLicensed`**; diag server `IsPROLicensed` | Last value per device | Matches what the Rules File says (Pro or not) | Warn. The live Rules File already ignores `-10024` (unlicensed Pro) at every boot |
| CANivore firmware | Live diag server (`getdevices`, should list the CANivore; not verified); SSH `canivore-usb` tooling | `CurrentVers` | Same major version as Phoenix 6 API | Warn |
| PhotonVision (each coprocessor) | **PV log `Starting PhotonVision version`**; live NT version topic from the coprocessor (topic not verified); SSH | Already parsed (`PvSession.version`) | Same as PhotonLib. All coprocessors the same | FAIL on a different year/major or an unparseable PhotonLib. Warn on a same-season patch difference (2026.3.1 vs 2026.3.3). Skip+warn on `dev-unknown` |
| PhotonLib (vendordep) | Library records `PhotonVersion`; `vendordeps/photonlib.json` at GitSHA (today) | JSON `version` | Reference value for PhotonVision | Info |
| AdvantageKit (vendordep) | Library build-time manifest; `vendordeps/AdvantageKit.json` at GitSHA | JSON `version` | Year matches WPILib (27.x ↔ 2027) | FAIL on year mismatch |
| REVLib + REV firmware | Not in either project today | — | Same pattern as Phoenix if it comes back | — |
| PenguinQuality.json (our lib) | Library records its own version; vendordep at GitSHA (**untracked at 09269b6**) | Constant in the jar | Lib version ≥ the minimum this app supports (Topics change together) | FAIL when it's below the app's minimum (topics may not match). Warn when it's missing |
| Driver Station | **None of the synced logs.** The 2027 DS wpilog has no version. If Penguin Quality runs on the DS laptop, read the installed DS locally | Read the installed DS locally | Pinned / latest for the season | Warn |
| Radio (VH-109) firmware | Nothing logged. Live: the radio's status page over HTTP (endpoint not verified) | HTTP GET in the pit | The event controls it (FTA reflashes) | Info only; not worth a v1 Rule |
| Owlet (our tooling) vs hoot compliancy | `owlet --compliancy <hoot>` | Compare the numbers | owlet ≥ hoot | Warn on the Report ("hoot logs unreadable: update owlet") so hoot Rules don't Skip silently |
| Git state | **akit `/RealMetadata/GitDirty`, `GitSHA`, `GitBranch`** | Last string value | Committed, and on the expected branch at events | Warn. It's also why the vendordep lookup should prefer the library's manifest |

## Proposed Rule shape

There should be one generic `check: versions`, with **one Rule per component** in the YAML. One
Rule per component means each one gets its own severity, title, note, and Silence. That matters
here: a Silence on "TalonFX-54 is on old firmware" must not hide a PhotonVision mismatch. The
evaluator gathers a single `versions` map per Report from every source (akit metadata, hoot,
PhotonVision logs, the library's manifest, then git as a fallback). Each Rule picks a `component`
from that map and an `expect` mode. `photon_version` stays as an alias for
`check: versions, component: photonvision, expect: {match: photonlib}`, so existing Rules Files
keep working.

```yaml
  - id: os_image
    title: SystemCore image
    check: versions
    component: os_image            # /SystemStats/OS/Version (or the roboRIO image via SSH)
    expect:
      year_of: wpilib              # FAIL when the seasons differ
      pinned: "limelightosr-2027.0.0-beta15"
    pinned_severity: warn          # off the pinned version is only a warning
    when: both

  - id: phoenix_firmware
    title: Phoenix firmware
    check: versions
    component: phoenix_firmware    # hoot Version* signals, one value per device
    expect:
      year_of: phoenix6            # firmware 26.x needs Phoenix 6 26.x
      same_per_model: true         # names the odd device out
      # min: { TalonFX: "26.3", CANcoder: "26.1.1" }
    # CEL alternative: devices, models, odd (list of "TalonFX-54 26.1.1.1"), year_ok
    # expr: "year_ok && size(odd) == 0"
    severity: fail
    odd_severity: warn
    when: both

  - id: photon_version
    title: PhotonVision Version
    check: versions
    component: photonvision        # every coprocessor's PV log
    expect:
      match: photonlib             # different year = FAIL, same-season patch = warn
      same_across: true            # all coprocessors on one version
    unknown: warn                  # "dev-unknown": can't compare, say so
    when: both

  - id: robot_libraries
    title: Robot libraries
    check: versions
    components: [wpilib, advantagekit, penguinquality]
    expect:
      year_of: wpilib
      min: { penguinquality: "2027.0.0-alpha.1" }
    when: both

  - id: git_clean
    title: Deployed code committed
    check: versions
    component: git
    expect: { clean: true }
    severity: warn
    when: prematch
```

Each Rule has one `severity`, so a two-level result needs either the `*_severity` keys shown above
or a CEL expression. The other choice is to split those into two Rules (for example
`phoenix_firmware_year` and `phoenix_firmware_uniform`). That needs no new keys, at the cost of a
longer file.

**When to run them: both, with Prematch as the main one.** Every source above except the
PhotonVision log is already in the Prematch akit and hoot logs. Prematch is the last chance to fix
firmware before a Match. Postmatch catches a mid-event swap, such as a replacement Talon added
between Prematch and the Match, like TalonFX-54. To run `photon_version` at Prematch, the
PhotonVision session has to be found by time window instead of by Match. Today it Skips with "needs
a Match and its PhotonVision log".

## What the Java library would need to publish

These are versions no synced log has, plus the vendordep versions, which are unreliable from git
while `GitDirty` is set.

1. **`PenguinQuality.recordVersions()`**, called once in `robotInit`. It records the following
   values both as AdvantageKit metadata (`/RealMetadata/PQ/Version/<component>`, using the existing
   reflection mirror) and as retained NT topics (`/PenguinQuality/Versions/<component>`, for live
   Prematch):
   - `wpilib`: WPILib's runtime version constant (check the class name in the 2027 package).
   - `java`: `System.getProperty("java.version")` and `java.vm.name`.
   - `penguinquality`: the library's own version. Add a constant that Gradle generates from
     `version = "2027.0.0-alpha.1"`.
   - `photonlib`: PhotonLib's version constant, when it's on the classpath (reflection, like
     AdvantageKit).
2. **A build-time vendordep manifest.** At runtime the robot can't see `vendordeps/*.json`. Add a
   short `build.gradle` snippet, documented in `java/README`, that writes
   `src/main/deploy/pq-versions.json` on every build:
   `{ "gradlerio": …, "java_target": …, "vendordeps": { "<name>": "<version>", … } }`.
   `recordVersions()` reads it from the deploy directory and records each entry. That ties the
   versions to the log of the code that actually ran, even with uncommitted changes. Sync already
   copies the robot deploy folder into `deploy-cache`, so it also works without a log.
3. **No device firmware.** The hoot logs already have it. A Prematch Step that reads the diag server
   adds nothing that hoot doesn't already record, as long as owlet is current.

The topic names have to be added to `Topics.java` and `src/nt.rs` at the same time, per the comment
in `Topics.java`.

## Open questions for Ryan

1. **PhotonVision patch differences:** should 2026.3.1 vs 2026.3.3 be warn or FAIL? It ran all
   season without trouble. PhotonVision's docs say "match exactly". I haven't checked what
   PhotonLib itself enforces at runtime.
2. **Pinned versions:** should the OS image, DS, and firmware minimums be pinned in `rules.yaml`
   (versioned with the code), or should Penguin Quality ship a "latest for the season" table it has
   to keep updated? I lean towards pinning in the Rules File: there's no network at events, and the
   Rules File is already the team's source of truth.
3. **Two severities per Rule:** use `*_severity` keys / CEL, or split into two Rules?
4. **Where does Penguin Quality run** at events, on the DS laptop or a separate pit laptop? That
   decides whether the DS version is free (read locally) or not available at all.
5. **Radio firmware:** drop it? The FTA controls it at events, and nothing logs it.
6. **The Phoenix 6 `26.70.0-alpha-2` year rule:** the SystemCore code uses a 26.70 alpha API and the
   sim reports firmware `26.70.0.0`. Does "same major" (26) still hold for the 2027 SystemCore
   alphas, or is 26.70 its own line that needs 26.70 firmware? I have no real SystemCore hoot
   firmware values, because owlet can't read those files yet.
7. **Updating owlet:** should Penguin Quality ship or check its own owlet version (compliancy 21 for
   SystemCore hoots)? Until then, every hoot-based Rule is blind on SystemCore.
8. **`GitDirty`:** at events, should a dirty build be a warning, or nothing? Every log I checked was
   dirty.
9. **Committing `PenguinQuality.json` in the robot repo:** it's untracked there right now, so the
   vendordep is missing from every deployed commit.
