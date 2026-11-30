Fixed a bug where the `syslog` source ignored `max_length` in UDP mode. The source now drops any
datagram larger than the configured limit and reports a framing error. To preserve the previous
behavior of accepting datagrams up to the transport limit, remove `max_length` from your UDP syslog
configuration.

authors: pront
