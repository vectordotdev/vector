The `kafka` source now reports an authentication error (`Failed to acquire SASL OAUTHBEARER token`,
counted in `component_errors_total`) when it uses SASL/OAUTHBEARER with no token source, that is with
neither `sasl.oauthbearer.method=oidc` nor `enable.sasl.oauthbearer.unsecure.jwt` in
`librdkafka_options`. Before, it waited for a token without an error. With
`enable.sasl.oauthbearer.unsecure.jwt`, the first token still works, and the token refresh now
reports this error instead of being dropped without one.

authors: ckelner
