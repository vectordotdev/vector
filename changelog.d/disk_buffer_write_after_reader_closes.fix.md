Fixed writes to a full disk buffer hanging after its reader closes. The blocked write now drops
its events and counts them in `buffer_discarded_events_total`. Sources that wait for
acknowledgements receive an error for those events and can send them again.

authors: bruceg
