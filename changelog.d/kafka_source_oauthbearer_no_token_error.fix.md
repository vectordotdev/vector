The `kafka` source now logs an authentication error when it uses the SASL `OAUTHBEARER` mechanism without `sasl.oauthbearer.method: oidc` in `librdkafka_options`. Previously the source waited for a token without an error. With `enable.sasl.oauthbearer.unsecure.jwt`, the first token still works, but the token refresh, which the source dropped silently before, now fails with the same error.

authors: ckelner
