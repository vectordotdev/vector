The `file` sink no longer acknowledges an event when writing it to an uncompressed file fails, for example because the disk is full. Previously the error was reported for the next event written to that file, and the event that was not written was acknowledged as delivered.

authors: ashtonian
