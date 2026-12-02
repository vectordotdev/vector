Fixed a bug in the `file` source where `remove_after_secs` could prematurely delete active files that still had buffered partial line bytes or had just discarded an oversized line.

authors: lukesteensen
