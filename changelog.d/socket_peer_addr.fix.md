TCP source shutdown warnings and fatal framing error logs now include the remote `peer_addr`.
The UDP socket source reports the sender as `peer_addr` in truncation warnings and in codec logs
collected through `internal_logs`.

authors: pront
