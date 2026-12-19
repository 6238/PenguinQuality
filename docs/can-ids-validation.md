# 2026 CAN ID validation

Read-only recording audit on 2026-12-18. All 156 hoots in the 2026 Library were scanned. Rebuilt uses rules/names.yaml. Offseason uses DS communication errors without a Names File, since multiple robots were used. Recordings on different buses starting within two seconds are paired. DS entries are bounded by the next recording or 30 minutes. This audit does not rewrite Reports.

145 unit tests passed, four opt-in data tests ignored. Both Library audit tests passed. Debug binaries built and penguin-quality install --sim completed. PhotonVision patch differences are tested as FAIL.

| Season / Day | PASS | FAIL |
| --- | --- | --- |
| 2026-Offseason/2026-08-08 | 0 | 1 |
| 2026-Offseason/2026-08-09 | 0 | 1 |
| 2026-Offseason/2026-09-22 | 0 | 1 |
| 2026-Offseason/2026-09-23 | 0 | 16 |
| 2026-Offseason/2026-10-06 | 0 | 4 |
| 2026-Offseason/2026-10-21 | 0 | 5 |
| 2026-Offseason/2026-10-25 | 11 | 2 |
| 2026-Offseason/2026-11-01 | 1 | 0 |
| 2026-Offseason/2026-11-05 | 1 | 3 |
| 2026-Offseason/2026-11-08 | 33 | 0 |
| 2026-Offseason/2026-11-26 | 0 | 2 |
| 2026-Offseason/2026-12-05 | 6 | 0 |
| 2026-Rebuilt/2026-04-10 | 4 | 0 |
| 2026-Rebuilt/2026-04-11 | 5 | 0 |
| 2026-Rebuilt/2026-04-12 | 7 | 1 |
| 2026-Rebuilt/2026-04-29 | 0 | 1 |
| 2026-Rebuilt/2026-04-30 | 0 | 4 |
| 2026-Rebuilt/2026-05-01 | 0 | 4 |
| 2026-Rebuilt/2026-09-19 | 8 | 0 |
| 2026-Rebuilt/2026-09-20 | 2 | 0 |

## Every FAIL

### 2026-Offseason/2026-08-08

- 2026-Offseason\2026-08-08 none ds=true hoots=0 Fail No hoot log for this recording

### 2026-Offseason/2026-08-09

- 2026-Offseason\2026-08-09 none ds=true hoots=0 Fail No hoot log for this recording

### 2026-Offseason/2026-09-22

- 2026-Offseason\2026-09-22 none ds=true hoots=0 Fail No hoot log for this recording

### 2026-Offseason/2026-09-23

- 2026-Offseason\2026-09-23 2026-09-23_18-09-06.hoot ds=true hoots=1 Fail 2026-09-23_18-09-06.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-09-35.hoot ds=true hoots=1 Fail 2026-09-23_18-09-35.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-10-04.hoot ds=true hoots=1 Fail 2026-09-23_18-10-04.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-10-33.hoot ds=true hoots=1 Fail 2026-09-23_18-10-33.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-11-02.hoot ds=true hoots=1 Fail 2026-09-23_18-11-02.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-11-31.hoot ds=true hoots=1 Fail 2026-09-23_18-11-31.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-12-00.hoot ds=true hoots=1 Fail 2026-09-23_18-12-00.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-12-29.hoot ds=true hoots=1 Fail 2026-09-23_18-12-29.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-12-58.hoot ds=true hoots=1 Fail 2026-09-23_18-12-58.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-13-27.hoot ds=true hoots=1 Fail 2026-09-23_18-13-27.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-13-56.hoot ds=true hoots=1 Fail 2026-09-23_18-13-56.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-14-25.hoot ds=true hoots=1 Fail 2026-09-23_18-14-25.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-14-55.hoot ds=true hoots=1 Fail 2026-09-23_18-14-55.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-15-24.hoot ds=true hoots=1 Fail 2026-09-23_18-15-24.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_18-15-57.hoot ds=true hoots=1 Fail 2026-09-23_18-15-57.hoot has no Phoenix device signals | The code drives TalonFX 0, TalonFX 1, TalonFX 2, TalonFX 3, TalonFX 4, TalonFX 5, TalonFX 6, TalonFX 7, CANcoder 0, CANcoder 1, CANcoder 2, CANcoder 3, and Pigeon2 1 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-09-23 2026-09-23_19-49-46.hoot ds=false hoots=1 Fail 2026-09-23_19-49-46.hoot has no Phoenix device signals | No Driver Station log or named CAN devices to compare

### 2026-Offseason/2026-10-06

- 2026-Offseason\2026-10-06 2026-10-06_11-08-05.hoot ds=true hoots=1 Fail 2026-10-06_11-08-05.hoot has no Phoenix device signals | The code drives TalonFX 10, TalonFX 11, TalonFX 12, TalonFX 13, TalonFX 14, TalonFX 15, TalonFX 16, TalonFX 17, CANcoder 41, CANcoder 42, CANcoder 43, CANcoder 44, and Pigeon2 20 on bus 'canivore', but no hoot log covers that bus, so nothing says whether they answered. Check the bus name in the code, and that Sync copied that bus's hoot log.
- 2026-Offseason\2026-10-06 2026-10-06_11-14-52.hoot ds=true hoots=1 Fail 2026-10-06_11-14-52.hoot has no Phoenix device signals
- 2026-Offseason\2026-10-06 2026-10-06_11-19-23.hoot ds=true hoots=1 Fail 2026-10-06_11-19-23.hoot has no Phoenix device signals
- 2026-Offseason\2026-10-06 2026-10-06_11-22-35.hoot ds=true hoots=1 Fail 2026-10-06_11-22-35.hoot has no Phoenix device signals | Nothing answered on can_s0, but the code drives TalonFX 10, TalonFX 11, TalonFX 12, TalonFX 13, TalonFX 14, TalonFX 15, TalonFX 16, TalonFX 17, CANcoder 41, CANcoder 42, CANcoder 43, CANcoder 44, and Pigeon2 20 there. Check the bus: its link to the controller, its power, and its terminator.

### 2026-Offseason/2026-10-21

- 2026-Offseason\2026-10-21 2026-10-21_14-12-23.hoot ds=false hoots=1 Fail 2026-10-21_14-12-23.hoot has no Phoenix device signals | No Driver Station log or named CAN devices to compare
- 2026-Offseason\2026-10-21 2026-10-21_14-18-28.hoot ds=false hoots=1 Fail 2026-10-21_14-18-28.hoot has no Phoenix device signals | No Driver Station log or named CAN devices to compare
- 2026-Offseason\2026-10-21 2026-10-21_19-33-57.hoot ds=true hoots=1 Fail 2026-10-21_19-33-57.hoot has no Phoenix device signals
- 2026-Offseason\2026-10-21 2026-10-21_19-35-02.hoot ds=true hoots=1 Fail 2026-10-21_19-35-02.hoot has no Phoenix device signals
- 2026-Offseason\2026-10-21 2026-10-21_19-45-54.hoot ds=false hoots=1 Fail 2026-10-21_19-45-54.hoot has no Phoenix device signals | No Driver Station log or named CAN devices to compare

### 2026-Offseason/2026-10-25

- 2026-Offseason\2026-10-25 2026-10-25_13-22-32.hoot ds=true hoots=1 Fail 2026-10-25_13-22-32.hoot has no Phoenix device signals | Nothing answered on can_s0, but the code drives TalonFX 10, TalonFX 13, TalonFX 14, TalonFX 15, TalonFX 16, TalonFX 17, CANcoder 41, CANcoder 42, CANcoder 43, CANcoder 44, and Pigeon2 20 there. Check the bus: its link to the controller, its power, and its terminator.
- 2026-Offseason\2026-10-25 2026-10-25_13-23-41.hoot ds=true hoots=1 Fail 2026-10-25_13-23-41.hoot has no Phoenix device signals | Nothing answered on can_s0, but the code drives TalonFX 1, TalonFX 2, TalonFX 11, TalonFX 12, TalonFX 21, TalonFX 22, TalonFX 31, TalonFX 32, TalonFX 39, TalonFX 40, TalonFX 41, TalonFX 46, TalonFX 48, TalonFX 54, CANcoder 3, CANcoder 13, CANcoder 23, CANcoder 33, and Pigeon2 0 there. Check the bus: its link to the controller, its power, and its terminator. | Nothing answered on can_s1, but the code drives TalonFX 55 and TalonFX 59 there. Check the bus: its link to the controller, its power, and its terminator.

### 2026-Offseason/2026-11-05

- 2026-Offseason\2026-11-05 2026-11-05_16-08-09.hoot ds=true hoots=1 Fail TalonFX 1, TalonFX 2, TalonFX 21, TalonFX 22, TalonFX 31, TalonFX 32, TalonFX 39, TalonFX 40, TalonFX 41, TalonFX 46, TalonFX 48, and TalonFX 54 never answered on can_s0. TalonFX 10, 11, 12, 13, 14, 15, 16, and 17 answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID 1, 2, 21, 22, 31, 32, 39, 40, 41, 46, 48, and 54. If the code uses them all, check the missing device's wiring and power. | CANcoder 3, CANcoder 13, CANcoder 23, and CANcoder 33 never answered on can_s0. CANcoder 41, 42, 43, and 44 answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID 3, 13, 23, and 33. If the code uses them all, check the missing device's wiring and power. | Pigeon2 0 never answered on can_s0. Pigeon2 20 answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID 0. If the code uses them all, check the missing device's wiring and power. | Nothing answered on can_s1, but the code drives TalonFX 55 and TalonFX 59 there. Check the bus: its link to the controller, its power, and its terminator.
- 2026-Offseason\2026-11-05 2026-11-05_16-15-59.hoot ds=true hoots=1 Fail TalonFX 1, TalonFX 2, TalonFX 21, TalonFX 22, TalonFX 31, TalonFX 32, TalonFX 39, TalonFX 40, TalonFX 41, TalonFX 46, TalonFX 48, and TalonFX 54 never answered on can_s0. TalonFX 10, 11, 12, 13, 14, 15, 16, and 17 answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID 1, 2, 21, 22, 31, 32, 39, 40, 41, 46, 48, and 54. If the code uses them all, check the missing device's wiring and power. | CANcoder 3, CANcoder 13, CANcoder 23, and CANcoder 33 never answered on can_s0. CANcoder 41, 42, 43, and 44 answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID 3, 13, 23, and 33. If the code uses them all, check the missing device's wiring and power. | Pigeon2 0 never answered on can_s0. Pigeon2 20 answer there; one that the code doesn't use is likely a replacement that was never re-flashed: in Phoenix Tuner X, change it to ID 0. If the code uses them all, check the missing device's wiring and power. | Nothing answered on can_s1, but the code drives TalonFX 55 and TalonFX 59 there. Check the bus: its link to the controller, its power, and its terminator.
- 2026-Offseason\2026-11-05 2026-11-05_17-11-39.hoot ds=true hoots=1 Fail 2026-11-05_17-11-39.hoot has no Phoenix device signals

### 2026-Offseason/2026-11-26

- 2026-Offseason\2026-11-26 2026-11-26_18-00-55.hoot ds=false hoots=1 Fail 2026-11-26_18-00-55.hoot has no Phoenix device signals | No Driver Station log or named CAN devices to compare
- 2026-Offseason\2026-11-26 2026-11-26_18-06-29.hoot ds=false hoots=1 Fail 2026-11-26_18-06-29.hoot has no Phoenix device signals | No Driver Station log or named CAN devices to compare

### 2026-Rebuilt/2026-04-12

- 2026-Rebuilt\2026-04-12 CANCMP_E16_84833E27463847532020204B1A400DFF_2026-04-12_23-59-34.hoot ds=false hoots=2 Fail CANCMP_E16_rio_2026-04-12_23-59-34.hoot has no Phoenix device signals

### 2026-Rebuilt/2026-04-29

- 2026-Rebuilt\2026-04-29 MILSTEIN_P1_84833E27463847532020204B1A400DFF_2026-04-29_21-57-38.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.

### 2026-Rebuilt/2026-04-30

- 2026-Rebuilt\2026-04-30 MILSTEIN_Q11_84833E27463847532020204B1A400DFF_2026-04-30_14-38-04.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.
- 2026-Rebuilt\2026-04-30 MILSTEIN_Q23_84833E27463847532020204B1A400DFF_2026-04-30_16-14-59.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.
- 2026-Rebuilt\2026-04-30 MILSTEIN_Q33_84833E27463847532020204B1A400DFF_2026-04-30_17-36-50.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.
- 2026-Rebuilt\2026-04-30 MILSTEIN_Q48_84833E27463847532020204B1A400DFF_2026-04-30_20-59-38.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.

### 2026-Rebuilt/2026-05-01

- 2026-Rebuilt\2026-05-01 MILSTEIN_Q66_84833E27463847532020204B1A400DFF_2026-05-01_13-25-47.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.
- 2026-Rebuilt\2026-05-01 MILSTEIN_Q89_84833E27463847532020204B1A400DFF_2026-05-01_17-59-46.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.
- 2026-Rebuilt\2026-05-01 MILSTEIN_Q106_84833E27463847532020204B1A400DFF_2026-05-01_20-32-28.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.
- 2026-Rebuilt\2026-05-01 MILSTEIN_Q120_84833E27463847532020204B1A400DFF_2026-05-01_22-32-25.hoot ds=false hoots=2 Fail TalonFX 55 (Intake roller follower) never answered on rio, but an unexpected TalonFX 39 did. Likely a replacement that was never re-flashed: in Phoenix Tuner X, change TalonFX 39 on rio to ID 55.

## Limits and follow-up

Houston has nine confirmed replacement failures. Change rio TalonFX 39 to ID 55 in Phoenix Tuner X. April 12 E16 and metadata-only offseason recordings fail because no device status signals are available. Days with no hoots fail for missing data. November 5 records a drivetrain test device set while DS errors address the full robot. Confirm the intended code and robot for those two recordings before changing IDs.

Without Names File expectations, a DS log containing no communication errors cannot prove that every controlled device answered. Identical physical devices with a shared ID are invisible unless the DS reports a duplicate. Healthy startup or recovery later in a recording can mask a transient absence. The Wiring Map retains timing-based dropout checks.

No Houston DS files were copied. Normal Sync accepts DS wpilog files and does not collect legacy dsevents. The audit used the season Names File for Houston. Existing deployed Rules Files were not edited.
