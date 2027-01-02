The `redis` source now supports `data_type: slowlog` to poll slow commands without clearing the Redis slow log.
Events include the command name, entry ID, timestamp and duration in microseconds. Command arguments and client details are omitted.

authors: loglapa
