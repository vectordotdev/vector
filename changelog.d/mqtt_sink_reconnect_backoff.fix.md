The `mqtt` sink now waits between reconnection attempts, backing off exponentially up to 30 seconds, instead of reconnecting in a tight loop when the broker (or proxy) is unreachable or rejects the connection.

authors: frank-hivewatch
