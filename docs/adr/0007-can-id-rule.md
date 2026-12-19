# CAN ID failures have their own Rule

The `can_ids` Rule compares Phoenix communication-error addresses with devices heard in hoot status signals. An optional Names File supplies expectations and names. The comparison is a pure function reusable by Live Watch.

Keep this Rule separate from `wiring` so ID and bus failures can be Silenced independently. Both checks FAIL when required source data cannot be read. CAN ID findings include the Phoenix Tuner X repair when an unconfigured replacement is plausible.

No warnings are emitted. Replacement suggestions state uncertainty when DS errors cannot distinguish a healthy controlled device from an unused device. Repeated messages and repeated recordings do not establish duplicate physical devices. Explicit duplicate-ID errors and duplicate Names File assignments are evidence the check can report.
