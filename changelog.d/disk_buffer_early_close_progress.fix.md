Fixed disk buffers replaying records after a reader stops early. When the reader closes before it reaches the end of the buffer, it now saves its progress for records already handed to the consumer. After a restart, those records are no longer sent again.

authors: bruceg
