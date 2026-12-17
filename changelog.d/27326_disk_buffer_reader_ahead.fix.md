Fixed a disk buffer startup hang when the persisted reader file checkpoint was one file ahead of the writer while unread records remained in the writer's current data file. Vector now validates the durable record checkpoint and rewinds the reader file checkpoint to recover those records. Startup replay no longer acknowledges records that were already acknowledged, so a crash after recovery cannot skip unread records; missing or ambiguous checkpoints still fail startup explicitly without deleting or truncating buffered data.

authors: UVARAJAND
