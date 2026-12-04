The `file` and `kubernetes_logs` sources no longer skip a file's lines when the file reuses the inode of a deleted file. Vector now expires a deleted file's checkpoint 60 seconds after the file goes away, as intended. When a stored checkpoint points past the end of a file, or (with `fingerprint.strategy: device_and_inode`) was saved before the file was created, Vector logs a warning and reads the file as new.

authors: zaugust4891
