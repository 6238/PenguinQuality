# Copy growing Log Files into the Library and send finished copies to Cloud

Previously the GUI ran Sync. Each pass replaced different-size Library copies and could
immediately mirror the same growing file. Closing the window stopped retries. An internet
probe also prevented local Drive writes on the robot radio.

The installed Sync runs at login under the Windows user. The GUI reads its status and can
request a backup. The simulator keeps its own Sync tied to the sandbox window. The updater
can hold a pause guard until the worker exits between cycles, swap binaries, release the
guard and start Sync again. The lock in the app data folder prevents concurrent writers for that installation.

ADR 0005 still applies. Replacing a snapshot with a longer byte-for-byte copy of the same
original is copying. Never splice a tail onto an earlier copy, repair a record or split at
a Match boundary. Stage transfers under temporary names and rename only after success.
Keep an existing longer Log File. A failed transfer leaves the previous copy in place.
If the source advertised more bytes, keep that copy out of Cloud until caught up.

[WPILib](https://docs.wpilib.org/en/latest/docs/software/telemetry/datalog.html) appends
records. [Driver Station](https://docs.wpilib.org/en/latest/docs/software/firstdriverstation/first-driver-station-log-viewer.html)
also writes WPILOG. [PhotonVision](https://github.com/PhotonVision/photonvision/blob/main/photon-core/src/main/java/org/photonvision/common/logging/Logger.java)
writes successive text messages to a stream opened for that run. A cut can leave a
partial record or line. No guarantee covers file reuse or all writer versions. Owlet
26.70 read truncated C21 hoots at several offsets but exited unsuccessfully at one
mid-file cut even though it produced some data. This does not establish append-only
behavior or a reliable end marker. No decision depends on a readable prefix. Refresh
active Hoot files and their final rotation copy even if the size is unchanged. Persist
that requirement through failed transfers and restarts, then replace the Cloud copy
with the refreshed bytes once finished.

Hold the newest Log Files per source and series, including ties. A strictly newer
start in the same series releases a previous copy. A missing listing alone does not.
After 30 seconds without a source answering, release its last successfully captured
snapshots, including the last of the Day. Each source has its own timer, so a surviving
coprocessor does not keep the rio open. Driver Station follows robot reachability. Continue
checking local Driver Station files. A radio outage can look like shutdown and the
last snapshot can lack an unseen tail. Reconnect and rotation or another disconnect
can repair this if the source still has it. Same-size changes to other formats cannot be detected by
size alone. A Gap does not change the write-once Report policy.

[Drive for desktop](https://support.google.com/drive/answer/13470231?hl=en) caches
offline changes to streamed files. [Shared drives use streaming](https://support.google.com/drive/answer/13401938?hl=en),
so the same cache applies. Attempt the copy even offline. A shared drive
may be missing, unwritable or unable to create a new Day offline. The Library remains
the retry source. A successful rename confirms local acceptance only. Drive owns the
subsequent upload. Keep the folder available offline and allow space for its cache.

The GUI distinguishes open Log Files, copies accepted by the Drive folder, and copy
failures. It cannot confirm upload completion from Drive's local filesystem. There is
no new Verdict state.

The normal Sync interval is 12 seconds plus listing, transfer and Report time. FMS
detach requests an immediate cycle. Reachability checks use a 4-second poll while
waiting, with connection timeouts. Release after source loss requires 30 seconds of
observed absence. The next Cloud pass runs within another cycle. These are scheduling
intervals, with no hard upper bound while filesystem or network operations are blocked.

An updater calls `background::pause_for_update(timeout)` and holds its returned file
through replacement or rollback. Once Sync has exited, the updater may replace the
binary. Drop the guard and call `background::start(installed_exe)` to resume. A timed-out
pause must defer the update. The install command uses this guard too. The worker is
the same executable with `sync --background`, so the existing process-path shutdown
logic can also stop it.
