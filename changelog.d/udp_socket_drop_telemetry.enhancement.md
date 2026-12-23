The `socket` and `syslog` sources now report Linux kernel UDP receive-buffer drops (`SO_RXQ_OVFL`) via a new `socket_dropped_packets_total` internal counter (`mode="udp"`, `reason="receive_buffer_overflow"`) and a rate-limited warning log.

authors: tess-neau_ddog
