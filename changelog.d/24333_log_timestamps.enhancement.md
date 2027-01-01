You can now set the timezone and timestamp format for Vector's text and JSON application logs with `--log-timezone` and `--log-time-format` or the `VECTOR_LOG_TIMEZONE` and `VECTOR_LOG_TIME_FORMAT` environment variables. For example, use `--log-timezone Asia/Shanghai --log-time-format "%F %T%.6f %Z"` to show China Standard Time from startup. The default UTC output and `internal_logs` events are unchanged.

authors: loglapa
