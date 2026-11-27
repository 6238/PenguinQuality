# Rules File lives in the robot Deploy Directory

Rules must version with the logging fields in robot code, but evaluation has to stay off-robot so the first Report can be written from the Library without the robot, and Prematch can share those Rules. The Rules File (along with the Names File and Checklist) therefore lives in the robot git tree’s Deploy Directory (`src/main/deploy/`), which GradleRIO deploys onto the robot (`/home/systemcore/deploy` or `/home/lvuser/deploy`).

When Penguin Quality connects to the robot during Sync, it pulls the YAML files from the robot's deployed directory and caches them locally (`%LOCALAPPDATA%\PenguinQuality\deploy-cache`) so pit laptops automatically stay in sync with whatever code is on the robot, even offline. An explicit Deploy Directory override (`--deploy`, `PENGUIN_QUALITY_DEPLOY`, or UI `Override…`) can be selected at any time to evaluate against a local git tree or a past ruleset.
