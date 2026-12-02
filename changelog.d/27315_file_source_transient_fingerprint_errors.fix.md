Fixed a bug in the `file` source where transient fingerprinting I/O errors (such as `EACCES` or `EIO`) caused watched files to be treated as deleted, flushing torn partial lines and prematurely reaping watchers.

authors: lukesteensen
