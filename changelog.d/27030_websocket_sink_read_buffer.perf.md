Reduced the initial read buffer of the `websocket` sink from 128 KiB to 4 KiB per connection. The `websocket` source and `websocket_server` sink keep their existing buffer sizes.

authors: loglapa
