This directory contains a set of end-to-end test frameworks for vector which are executed by the
`vdev` tool.

Each directory contains:

1. A `config/` subdirectory with:
   - A `compose.yaml` file containing the instructions to `docker compose` or `podman compose` for how
     to set up the containers in which to run the tests
   - A `test.yaml` file that describes how to run the end-to-end tests, including a matrix of
     software versions or other parameters over which the tests will be run
2. A `data/` subdirectory (optional) containing test data files, configuration files, and other
   resources needed by the test

You can list these tests with `cargo vdev e2e show`, which provides a list of all the
end-to-end test names followed by the extrapolated matrix of environments.

Each test can be run using one of the following:

1. Run a single test environment from the above list with `cargo vdev e2e test NAME ENV`
2. Run all the environments for one test with `cargo vdev e2e test NAME`
3. Run all the steps individually using the `start`, `test`, and then `stop` subcommands with the
   same parameters as above (see below). This allows developers to start the environment once and
   then repeat the testing step while working on a component.

```shell
cargo vdev e2e start NAME ENVIRONMENT
cargo vdev e2e test NAME [ENVIRONMENT]
cargo vdev e2e stop NAME [ENVIRONMENT]
```

If no environment is named for the `test` and `stop` subcommands, all active environments are used.

## Lifecycle steps

A test whose validation needs complete captures can declare `lifecycle.before_validation` in its
`test.yaml`. vdev runs the steps in order once per `start`, after `compose up`, and `test` refuses
to run against an environment whose lifecycle did not complete. Each step is a single-key map:

- `wait_for_success: {service, timeout_secs}`: wait for a one-shot service to exit 0.
- `sleep_secs: N`: pause, for consumers with no observable completion signal.
- `stop: {services | labels, timeout_secs, require_success, reject_log_messages}`: stop a group
  of containers together, then fail on a non-zero exit, an OOM kill (unless
  `require_success: false`), or any of the rejected log messages.
- `run: {service, timeout_secs}`: run a compose service, usually kept out of `up` with
  `profiles`, to a successful exit.
- `wait_for_otlp_drain: {service, directory, timeout_secs}`: read OTLP JSONL captures from an
  existing service using Docker's copy command. After `workload-complete` exists and the input
  is frozen, wait until `output.jsonl` has at least as many spans as `input.jsonl`. On timeout,
  write `drain-timeout` in the container directory and continue so validation can report the
  incomplete captures. The directory supports environment placeholders such as
  `${CONFIG_INGRESS_EXPORTER}`. Stop producers and flush Vector before this step, and stop the
  output Collector afterward.

See [datadog-traces](datadog-traces/config/test.yaml) and
[opentelemetry-traces-multiservice](opentelemetry-traces-multiservice/config/test.yaml).

## E2E vs Integration Tests

The end-to-end (E2E) tests are black box tests that spin up a full Vector instance as one of the
Docker Compose services, running alongside external systems (e.g., Datadog Agent, Splunk, OTEL
collectors). This differs from integration tests, which compile and run Vector within a test runner
container to test individual components or integrations in isolation.
