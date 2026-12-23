The `socket` and `syslog` sources now report Linux kernel UDP socket drops (`SO_RXQ_OVFL`, such as receive-buffer overflows or checksum errors) via a new `socket_dropped_packets_total` internal counter (`mode="udp"`) and a rate-limited warning log.

authors: tessneau
