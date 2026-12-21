Fixed disk buffers (`type: disk`) discarding buffered events when handing a write batch off to
the underlying file fails (for example, when surfacing an error from a previously queued write).
Unwritten events are now retained instead of being dropped or allowing a subsequent flush to
falsely succeed without retrying the write.

authors: armleth
