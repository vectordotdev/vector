The `file` and `kubernetes_logs` sources no longer keep a `max_line_bytes`-sized buffer for each checksum fingerprinter, which lowers memory use with large `max_line_bytes` values or many sources. Fingerprints do not change.

authors: V3sr
