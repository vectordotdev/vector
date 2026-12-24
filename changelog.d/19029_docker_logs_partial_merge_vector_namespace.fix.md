The `docker_logs` source now merges log lines longer than 16KB when `log_namespace` is enabled. Previously only the first 16KB chunk was kept and the rest was dropped.

authors: ayush-that
