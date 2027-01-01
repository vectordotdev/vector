Fixed a disk buffer startup hang when the persisted reader file checkpoint was one file ahead of the writer while unread records remained in the writer's current data file. Vector now validates the durable record checkpoint and rewinds the reader file checkpoint to recover those records. If the record checkpoint cannot be matched to a record boundary, or the required data is missing, startup fails with an explicit error instead of hanging or skipping unread records.

authors: UVARAJAND
