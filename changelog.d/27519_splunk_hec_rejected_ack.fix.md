The `splunk_hec` source now releases acknowledgement capacity when an event request is rejected without returning an ACK ID, including malformed batches with a valid prefix.
Admission refreshes channel activity, and concurrent rejected requests no longer cause unnecessary ACK eviction.

authors: luiseterc
