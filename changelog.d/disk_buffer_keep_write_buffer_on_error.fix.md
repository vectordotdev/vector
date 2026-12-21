Fixed a bug in the v2 disk buffer writer where a failed flush cleared its internal write buffer
before checking the write result, which could silently drop already-buffered records after a
transient I/O error or cause subsequent flushes to falsely succeed.

authors: armleth
