# CAN device IDs and buses

The `can_ids` Postmatch Rule is separate from `wiring`, so the pit can Silence ID failures independently. It uses Phoenix communication errors in the Driver Station log as controlled addresses and owlet's status-signal inventory as heard addresses. The Names File adds expectations and pit names when present. No robot changes are required.

`can_ids::compare(controlled, heard, names)` is pure. Inputs use bus, device type, and CAN ID. Live Watch can feed the same function. Bus aliases are resolved before comparison. Wrong-bus findings and likely replacement findings include a concrete fix in Phoenix Tuner X. With no complete inventory of controlled devices, replacement candidates remain explicitly conditional. Repeated DS messages are observations of one device, never evidence of duplicate physical devices. Duplicate Names File assignments and explicit DS duplicate-ID messages fail. Hoot inventory alone cannot distinguish two identical devices sharing one address.

The Rule returns PASS or FAIL. Missing hoots, metadata-only hoots, missing comparison inputs, and unreadable sources fail. A missing Names File is supported when DS coverage exists. The ordinary wiring Rule still handles simply missing named devices. A PASS means no mismatch was found in available evidence. DS errors cannot enumerate every healthy controlled device.

Owlet selection uses each hoot's compliancy. C19 uses the installed 26.3 build and C21 uses 26.70. Builds are discovered in Penguin Quality, AdvantageScope, the environment override, and PATH. Missing compatible owlet produces a visible failure. Wiring conversion failures also fail. Conversion writes a temporary cache file and publishes it only after success. CAN IDs uses `--scan`, which can read the inventory of Houston logs whose full conversion fails. SystemCore bus prefixes stay attached to each device.

The supplied template includes `can_ids` and permits an absent Names File. Existing deployed Rules Files need this Rule added through the normal Rules File workflow.

Houston's legacy `.dsevents` were not copied into the Library. Sync's normal collection accepts `.wpilog` DS logs and excludes `.dsevents`. Historical Houston validation therefore uses the existing season Names File. Library logs and Reports were not edited.

Reproduce the read-only Library audit with `PQ_CAN_SEASON` and optional `PQ_CAN_NAMES`, then run `cargo test --lib can_ids_on_real_days -- --ignored --nocapture`. The audit pairs network recordings within two seconds and limits DS entries to the next recording or 30 minutes. This is a recording-level audit where historical Match windows are unavailable. Production Postmatch uses the Match time range.
