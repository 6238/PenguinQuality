# Deploy Code-Diff & Snapshot Workflow

During build season and at events, most quick shop deploys happen with uncommitted working-tree changes (`GitDirty = Uncommitted changes`). Knowing only the base commit SHA isn't enough when the robot behaves differently after a tuning deploy.

PenguinQuality supports an optional, zero-friction **deploy snapshot** (`pq-git-meta.json` + `pq-git-diff.patch`) stored alongside your robot's deploy files. When present, Sync automatically pulls and archives each deploy into the Pacific Day folder (and mirrors it to Google Drive), and the **Deploys** tab lets anyone inspect the diff, filter sessions **"Since last deploy"**, and compare results across deploys.

> **PASS / FAIL verdicts are never affected by deploy diffs or dirty trees.** Deploy metadata is strictly organizational and diagnostic context.

---

## Approach Comparison: Patch-in-Deploy vs. Git Auto-Commit / Shadow Branch

| Criterion | **(A) Gradle writes `pq-git-meta.json` + `pq-git-diff.patch` into robot deploy** *(Recommended)* | **(B) Git auto-commit or shadow-branch (`refs/deploys/*`) on deploy** |
|---|---|---|
| **Works across laptops (dev laptop → pit / DS laptop)** | **Yes.** The snapshot rides onto the robot itself; PenguinQuality pulls it over tether/radio and mirrors it to Google Drive with the logs. | **No (without internet + push).** Local commits or shadow refs stay stranded on whichever laptop ran `./gradlew deploy`. |
| **Works offline at competitions** | **Yes.** Zero internet or GitHub access required. | **Partially.** Local-only unless pushed; other laptops can't see it at the venue. |
| **Captures dirty uncommitted edits** | **Yes.** `git diff HEAD` plus a list (and text diff) of untracked files is archived per deploy. | **Yes.** Captures full tree including binaries. |
| **Risk to student git workflow** | **None.** Writing to `build/pq-deploy` never touches `git status`, branches, or commit history. | **Medium–High.** Auto-committing on the active branch pollutes history and causes merge conflicts; shadow refs (`commit-tree`) are safer but still invisible to teammates unless pushed. |
| **Robot storage / deploy latency** | **Negligible.** Patch is capped (default 512 KiB) and runs in < 150 ms locally. | **Zero on robot**, higher git repo bloat locally over a season. |
| **Graceful degradation** | **Yes.** If absent, PenguinQuality still reads AdvantageKit `/RealMetadata/*` (`GitSHA`, `GitBranch`, `GitDirty`, `BuildDate`). | **N/A** (PenguinQuality can't read another laptop's local git refs). |

**Recommendation:** Use **Option A** as the primary workflow. Every archived deploy travels automatically with the robot and its Day folder, works completely offline, and never touches anyone's git branch. Teams that also want full binary snapshots locally can optionally keep a local `refs/deploys/*` shadow ref alongside Option A.

---

## How PenguinQuality Uses Deploy Snapshots

1. **Robot deploy (`./gradlew deploy`)** writes two files to `/home/systemcore/deploy/` (or `/home/lvuser/deploy/`):
   - `pq-git-meta.json` — commit SHA, branch, dirty flag, UTC deploy timestamp, commit subject, changed/untracked file lists, and patch SHA-256.
   - `pq-git-diff.patch` — unified diff (`git diff HEAD`), or a 0-byte file on a clean deploy so any previous dirty patch on the robot is overwritten even when `deleteOldFiles = false`.
2. **Sync** pulls both files into `deploy-cache/` (alongside `rules.yaml`, `names.yaml`, `checklist.yaml`) and archives every unique deploy once into `<Library>/<YYYY-MM-DD>/`:
   - `deploy-<id>.json`
   - `deploy-<id>.patch` (only when non-empty)
3. **Cloud backup** automatically mirrors `deploy-*.json` and `deploy-*.patch` to Google Drive / Drive for Desktop alongside the Day's logs and reports.
4. **Reports & Timeline** tag every Prematch and Postmatch session with its `DeployInfo` (combining AdvantageKit `/RealMetadata/*` with the archived deploy snapshot). Even robots that don't yet log `BuildConstants` / `gversion` still get tagged from `pq-git-meta.json`.
5. **UI**:
   - **Deploys tab**: view **"Since last deploy"** or browse all deploys, inspect the colorized diff inline, copy to clipboard, open the `.patch` in your editor, and compare rule failures & measurement averages across any two deploys.
   - **Postmatch & Prematch**: verdict cards show SHA, branch, `DIRTY` badge, deploy time, and a direct **"View diff →"** link; the Recent Matches sidebar includes a **"Since last deploy"** filter and deploy group dividers.

When `pq-git-meta.json` / `pq-git-diff.patch` are absent, everything degrades gracefully: PenguinQuality still groups sessions by AdvantageKit `/RealMetadata/GitSHA` + `GitBranch` + `GitDirty` + `BuildDate`, and simply omits the patch viewer.

---

## Drop-In Gradle Snippet (Team 6238 / GradleRIO 2027 SystemCore & roboRIO)

Add the following to your robot project's `build.gradle`. Writing into `build/pq-deploy` keeps your git working tree completely clean (no `.gitignore` changes needed).

### 1. Register the `generatePqDeploySnapshot` task

Paste this near the bottom of `build.gradle`:

```groovy
import groovy.json.JsonOutput
import java.security.MessageDigest
import java.time.Instant

def pqDeployDir = layout.buildDirectory.dir('pq-deploy')

tasks.register('generatePqDeploySnapshot') {
    description = 'Captures git metadata and uncommitted diff for PenguinQuality'
    outputs.upToDateWhen { false }
    outputs.dir(pqDeployDir)

    doLast {
        def outDir = pqDeployDir.get().asFile
        outDir.mkdirs()

        def runGit = { List<String> args ->
            try {
                def pb = new ProcessBuilder(['git'] + args)
                pb.directory(projectDir)
                pb.redirectErrorStream(false)
                def proc = pb.start()
                def stdout = proc.inputStream.getText('UTF-8')
                proc.errorStream.close()
                if (proc.waitFor() == 0) {
                    return stdout
                }
            } catch (Exception ignored) {
                // Never break a robot deploy if git is unavailable.
            }
            return null
        }

        def sha = runGit(['rev-parse', 'HEAD'])?.trim()
        def branch = runGit(['rev-parse', '--abbrev-ref', 'HEAD'])?.trim()
        if (branch == 'HEAD') {
            branch = null // detached HEAD
        }
        def subject = runGit(['log', '-1', '--pretty=%s'])?.trim()
        def statusRaw = runGit(['status', '--porcelain']) ?: ''
        def changedFiles = []
        def untrackedFiles = []
        statusRaw.readLines().each { line ->
            if (line.length() < 4) return
            def code = line.substring(0, 2)
            def path = line.substring(3).trim()
            if (code == '??') {
                untrackedFiles << path
            } else {
                changedFiles << path
            }
        }
        def isDirty = !changedFiles.isEmpty() || !untrackedFiles.isEmpty()

        def diffText = ''
        def truncated = false
        final int maxPatchBytes = 512 * 1024 // 512 KiB cap to keep deploy instant
        if (isDirty) {
            def rawDiff = runGit(['diff', 'HEAD', '--no-color']) ?: ''
            def sb = new StringBuilder(rawDiff)
            if (!untrackedFiles.isEmpty()) {
                if (sb.length() > 0 && sb.charAt(sb.length() - 1) != '\n') {
                    sb.append('\n')
                }
                sb.append("# Untracked files at deploy time:\n")
                untrackedFiles.each { f -> sb.append("#   ").append(f).append('\n') }
            }
            def bytes = sb.toString().getBytes('UTF-8')
            if (bytes.length > maxPatchBytes) {
                diffText = new String(bytes, 0, maxPatchBytes, 'UTF-8')
                truncated = true
            } else {
                diffText = sb.toString()
            }
        }

        // Always write pq-git-diff.patch (0 bytes when clean) so deleteOldFiles=false
        // still clears any stale patch left on the robot from a prior dirty deploy.
        def patchFile = new File(outDir, 'pq-git-diff.patch')
        def patchBytes = diffText.getBytes('UTF-8')
        patchFile.bytes = patchBytes

        String diffSha256 = null
        if (patchBytes.length > 0) {
            def md = MessageDigest.getInstance('SHA-256')
            diffSha256 = md.digest(patchBytes).collect { String.format('%02x', it) }.join('')
        }

        def now = Instant.now()
        def nowUnix = now.epochSecond
        def shortSha = (sha && sha.length() >= 7) ? sha.substring(0, 7) : (sha ?: 'nogit')
        def deployId = "${now.toString().replace(':', '-')}-${shortSha}" +
            (isDirty ? (diffSha256 ? "-dirty-${diffSha256.substring(0, 8)}" : "-dirty") : "-clean")

        def meta = [
            schema         : 1,
            deploy_id      : deployId,
            git_sha        : sha,
            git_branch     : branch,
            git_dirty      : isDirty,
            deployed_at_unix: nowUnix,
            deployed_at    : now.toString(),
            project        : rootProject.name,
            commit_subject : subject,
            diff_sha256    : diffSha256,
            diff_bytes     : patchBytes.length,
            diff_truncated : truncated,
            changed_files  : changedFiles,
            untracked_files: untrackedFiles,
        ]
        new File(outDir, 'pq-git-meta.json').setText(
            JsonOutput.prettyPrint(JsonOutput.toJson(meta)) + '\n',
            'UTF-8'
        )
    }
}
```

### 2. Deploy the generated folder alongside `src/main/deploy`

Inside your `deploy { targets { systemcore(...) { artifacts { ... } } } }` block (or `roborio` on 2026 and earlier), add a second `FileTreeArtifact` next to `wpilibStaticFileDeploy`:

```groovy
pqDeploySnapshot(getArtifactTypeClass('FileTreeArtifact')) {
    files = project.fileTree(layout.buildDirectory.dir('pq-deploy'))
    directory = '/home/systemcore/deploy' // use '/home/lvuser/deploy' on roboRIO
    deleteOldFiles = false
}
```

And wire the task to run before every deploy (and before `run` / `simulateJava` if you also want it in local sim):

```groovy
tasks.matching { it.name == 'deploy' || it.name.startsWith('deployPqDeploySnapshot') }.configureEach {
    dependsOn 'generatePqDeploySnapshot'
}
```

> **Tip for AdvantageKit projects:** Keep logging `BuildConstants` (`GitSHA`, `GitBranch`, `GitDirty`, `BuildDate`) via `Logger.recordMetadata(...)` if you already use `gversion`. PenguinQuality correlates both sources automatically, and `pq-git-meta.json` also works on its own in repos like `ChillOutRobot` that don't configure `gversion`.

---

## Metadata Schema Reference (`pq-git-meta.json`)

All fields are optional; PenguinQuality fills in sensible defaults when any field is omitted:

```json
{
  "schema": 1,
  "deploy_id": "2026-03-14T21-42-05Z-a1b2c3d-dirty-8f9e0a1b",
  "git_sha": "a1b2c3d4e5f6789012345678901234567890abcd",
  "git_branch": "feat/shooter-tuning",
  "git_dirty": true,
  "deployed_at_unix": 1773524525,
  "deployed_at": "2026-03-14T21:42:05Z",
  "project": "ChillOutRobot",
  "commit_subject": "Tune shooter hood PID",
  "diff_sha256": "8f9e0a1b...",
  "diff_bytes": 2418,
  "diff_truncated": false,
  "changed_files": ["src/main/java/frc/robot/subsystems/Shooter.java"],
  "untracked_files": ["src/main/deploy/rules.yaml"]
}
```
