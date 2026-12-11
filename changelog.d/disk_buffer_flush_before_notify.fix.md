Fix a disk buffer (`type: disk`) reader occasionally stalling on a record that had just been
written. The writer woke the reader before the record was fully written to the data file, so the
reader found an incomplete record and waited until the next write or until the buffer closed.
Records are now read as soon as they are written. Each disk buffer flush now waits for its write to
finish, which adds a small amount of latency per write.

authors: bruceg
