Reduced the initial per-connection memory usage in the `websocket` sink by lowering its initial connection read buffer from 128 KiB to 4 KiB, without changing accepted frame sizes.

authors: loglapa
