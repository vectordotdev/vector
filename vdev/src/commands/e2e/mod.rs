mod ci_paths;
mod drain_otlp_captures;
mod kubernetes;
mod run;
mod show;
mod start;
mod stop;
mod test;

crate::cli_subcommands! {
    r"Manage end-to-end test environments...

These test setups are organized into a set of integrations, located in subdirectories
`tests/e2e`.  For each integration, there is a matrix of environments, described in the
`matrix` setting in the `test.yaml` file contained therein."

    show,
    start,
    stop,
    test,
    run,
    ci_paths,
    drain_otlp_captures,
    kubernetes,
}
