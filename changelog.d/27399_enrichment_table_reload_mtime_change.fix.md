File-backed enrichment tables now reload when the data file's modification time changes in either direction.
Previously a file rewritten with an older modification time, for example after the system clock was stepped backwards, was never reloaded and stale data kept being served.

authors: hz2
