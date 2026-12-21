Fixed the v2 disk buffer writer clearing its internal write buffer when a flush write fails.
Buffered records are now preserved across failed writes instead of being silently dropped or causing
subsequent flushes to falsely succeed.

authors: armleth
