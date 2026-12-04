Added `replay` configuration option to `websocket` source, making it possible to receive missed
messages between connections from supported server (like `websocket_server` sink with
`message_buffering` enabled).

authors: esensar Quad9DNS
