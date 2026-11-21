# Write the Report after one Sync cycle, not when coverage is complete

Postmatch and Prematch still write once. Waiting until every source covers the range would stall the pit whenever PhotonVision or a hoot is late, and a later rewrite would contradict the Rules File decision. After FMS drops (or Utility Mode ends), one Sync cycle of rio, Driver Station, and PhotonVision runs, then the Report is written. A source that does not answer is a Gap; Rules decide whether that is a Failure. Delete the Report to evaluate again.
