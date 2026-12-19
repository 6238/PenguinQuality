# Live Watch is read-only during a Match and never writes a Verdict

The crew wants to know the moment something breaks, not after Sync. Live Watch reads robot NetworkTables (port 5810, open on the field), the robot console that AdvantageKit already logs to NT, and, in the pit only, the Phoenix Diagnostic Server. It latches Failures per Match or Work Session and alerts in the app.

It does not write a Report or a Verdict: a Match still has exactly one Verdict, written by Postmatch from the Log Files after one Sync cycle (ADR 0004). During a Match (FMS attached) it publishes nothing to the robot, does not poll the diagnostic server (no added CAN load), and never uses SSH or SFTP. Outside a Match it may publish a Red Verdict for the LEDs when the team turns that on.

Live Checks are built in, not Rules, so they need no Rules File and work for a build-season prototype. A check whose data isn't present is Skipped, never failed and never warned.

**Considered Options**: evaluate Rules from live NT (needs Rules tuned for partial data, and would blur the one-Verdict-per-Match rule); require a robot-side publisher such as `/PenguinQuality/Wiring` (breaks zero setup); built-in Live Checks on data robots already publish (picked).
