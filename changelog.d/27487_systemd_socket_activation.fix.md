Fixed an issue where TCP and UDP socket-based sources (such as `socket`, `statsd`, `syslog`, and `dnstap`) could fail at startup with `systemd fd already consumed` when combining `systemd` socket activation with fixed IP/port listeners or multiple inherited `systemd` sockets.

authors: papa-piton-2256
