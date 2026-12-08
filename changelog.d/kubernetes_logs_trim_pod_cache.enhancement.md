The `kubernetes_logs` source now keeps only the Pod fields that it uses for enrichment and log file
discovery in its in-memory pod cache. It drops fields such as `managedFields`, init containers,
volumes, and container commands, arguments, and environment variables. This reduces memory usage on
nodes with many pods or with large pod specs.

authors: vinzee
