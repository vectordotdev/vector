The `prometheus_remote_write` source now drops labels with an empty value instead of turning them into empty tags, matching the Prometheus data model.

authors: MinhazCodes-R
