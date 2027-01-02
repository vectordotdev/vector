The `kafka` source can now use Kafka's new consumer group protocol (KIP-848), by setting `group.protocol` to `consumer` in `librdkafka_options`. Previously, the source failed to start because Vector always set a session timeout, which only the broker can define in that protocol.

authors: PrakyathPNayak
