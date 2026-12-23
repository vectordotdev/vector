Fixed a 100% CPU livelock and shutdown hang when a live configuration reload fails both apply and rollback. Upstream components waiting for a paused downstream output to be replaced now stop waiting once the topology control channel closes, log a warning, emit dropped-event metrics, and finalize affected batches as errored while allowing remaining active outputs to drain cleanly.

authors: armleth
