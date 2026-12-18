The `character_delimited` and `newline_delimited` framers now enforce `max_length` as data
arrives. Previously the limit was only checked once a delimiter was found, so a peer that never
sent one could make Vector buffer data without bound even with `max_length` set. An oversized
frame is now dropped or truncated as soon as it exceeds the limit, and the rest of it is skipped
up to the next delimiter.

authors: fzylogic
