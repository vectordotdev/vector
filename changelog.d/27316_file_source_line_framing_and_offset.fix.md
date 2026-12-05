Fixed `file` source line-framing bugs across EOF boundaries: preserved true `offset_key` start offsets on partial reads, preserved multi-byte delimiter matching (including overlapping prefixes) across EOF, and persisted oversized-line discard state so `FileLineTooLong` is emitted once rather than repeatedly.

authors: lukesteensen
