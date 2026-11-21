# Library is one folder per Pacific day plus a Timeline index

Session folders (one program start, files clustered by start time) cannot represent a Match that reboots, or a PhotonVision log that keeps running while SystemCore dies. The Library unit is therefore a Pacific-Time Day: one folder of that day's Log Files, a Timeline that indexes them (and Reports) by when they occur, and Match / Prematch ranges derived from that index — not stored as folders.

**Considered Options**: folder per program start (current code); folder per Match; one folder per Day plus a Timeline. Picked the last because overlapping incomplete sources are normal, and Postmatch still has to slice Match start and end out of whatever files landed.
