Add an optional `level` setting to the `internal_logs` source that controls the maximum verbosity of
log events delivered to the source, independently of the log filter Vector was started with
(`VECTOR_LOG`, `--verbose`, and `--quiet`). When `level` is omitted, the source keeps receiving the
log events selected by the full startup log filter, so existing deployments are unaffected.

authors: dekelpilli
