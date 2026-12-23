The `socket` and `syslog` sources now report Linux kernel UDP socket drops (`SO_RXQ_OVFL`, such as receive-buffer overflows or checksum errors) via a new `socket_dropped_packets_total` internal counter (`mode="udp"`) and a rate-limited warning log. Because Linux attaches `SO_RXQ_OVFL` to received datagrams, drops from a burst followed by silence are reported when the next datagram arrives.

authors: tessneau
