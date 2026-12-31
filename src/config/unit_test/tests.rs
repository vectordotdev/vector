use indoc::indoc;

use super::*;
use crate::config::ConfigBuilder;

#[tokio::test]
async fn parse_no_input() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: ""
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              inputs[0]: unable to locate target transform 'foo'"}
            .to_owned(),
        ]
    );

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            inputs:
              - insert_at: bar
                value: "nah this doesnt matter"
              - insert_at: foo
                value: "nah this doesnt matter"
            outputs:
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: ""
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              inputs[1]: unable to locate target transform 'foo'"}
            .to_owned(),
        ]
    );
}

#[tokio::test]
async fn parse_no_test_input() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            outputs:
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: ""
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              must specify at least one input."}
            .to_owned(),
        ]
    );
}

#[tokio::test]
async fn parse_no_outputs() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              unit test must contain at least one of `outputs` or `no_outputs_from`."}
            .to_owned(),
        ]
    );
}

#[tokio::test]
async fn parse_invalid_output_targets() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            input:
              insert_at: bar
              value: "any value"
            outputs:
              - extract_from: nonexistent
                conditions:
                  - type: vrl
                    source: ""
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              Invalid extract_from target in test 'broken test': 'nonexistent' does not exist"}
            .to_owned(),
        ]
    );

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            no_outputs_from:
              - nonexistent
            inputs:
              - insert_at: bar
                value: "any value"
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              Invalid no_outputs_from target in test 'broken test': 'nonexistent' does not exist"}
            .to_owned(),
        ]
    );
}

#[tokio::test]
async fn parse_broken_topology() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - something
            type: remap
            source: |
              .mfoo_field = "string value"
          nah:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field = "string value"
          baz:
            inputs:
              - bar
            type: remap
            source: |
              .baz_field = "string value"
          quz:
            inputs:
              - bar
            type: remap
            source: |
              .quz_field = "string value"
        tests:
          - name: "broken test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "not this")
              - extract_from: quz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "not this")
          - name: "broken test 2"
            inputs:
              - insert_at: foo
                value: "nah this doesnt matter"
              - insert_at: nah
                value: "nah this doesnt matter"
            outputs:
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "not this")
              - extract_from: quz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "not this")
          - name: "successful test"
            inputs:
              - insert_at: foo
                value: "this does matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "this does matter")
                      assert_eq!(.foo_field, "string value")
    "#})
    .unwrap();

    assert!(build_unit_tests(config).await.is_err());
}

#[tokio::test]
async fn parse_bad_input_event() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "broken test"
            input:
              insert_at: foo
              type: nah
              value: "nah this doesnt matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: ""
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert_eq!(
        errs,
        vec![
            indoc! {r"
            Failed to build test 'broken test':
              unrecognized input type 'nah', expected one of: 'raw', 'log' or 'metric'"}
            .to_owned(),
        ]
    );
}

#[tokio::test]
async fn test_success_multi_inputs() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field = "string value"
          foo_two:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field_two = "second string value"
          bar:
            inputs:
              - foo
              - foo_two
            type: remap
            source: |
              .second_new_field = "also a string value"
          baz:
            inputs:
              - bar
            type: remap
            source: |
              .third_new_field = "also also a string value"
        tests:
          - name: "successful test"
            inputs:
              - insert_at: foo
                value: "nah this doesnt matter"
              - insert_at: foo_two
                value: "nah this also doesnt matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.message, "nah this doesnt matter")
              - extract_from: foo_two
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field_two, "second string value")
                      assert_eq!(.message, "nah this also doesnt matter")
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
                  - type: vrl
                    source: |
                      assert_eq!(.new_field_two, "second string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.message, "nah this also doesnt matter")
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.third_new_field, "also also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
                  - type: vrl
                    source: |
                      assert_eq!(.new_field_two, "second string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.third_new_field, "also also a string value")
                      assert_eq!(.message, "nah this also doesnt matter")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_success() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field = "string value"
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .second_new_field = "also a string value"
          baz:
            inputs:
              - bar
            type: remap
            source: |
              .third_new_field = "also also a string value"
        tests:
          - name: "successful test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.message, "nah this doesnt matter")
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.third_new_field, "also also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_route() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: route
            route:
              first: '.message == "test swimlane 1"'
              second: '.message == "test swimlane 2"'
          bar:
            inputs:
              - foo.first
            type: remap
            source: |
              .new_field = "new field added"
        tests:
          - name: "successful route test 1"
            input:
              insert_at: foo
              value: "test swimlane 1"
            outputs:
              - extract_from: foo.first
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test swimlane 1")
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test swimlane 1")
                      assert_eq!(.new_field, "new field added")
          - name: "successful route test 2"
            input:
              insert_at: foo
              value: "test swimlane 2"
            outputs:
              - extract_from: foo.second
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test swimlane 2")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_fail_no_outputs() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - TODO
            type: filter
            condition:
              type: vrl
              source: |
                .not_exist == "not_value"
        tests:
          - name: check_no_outputs
            input:
              insert_at: foo
              type: raw
              value: "test value"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test value")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_fail_two_output_events() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - TODO
            type: remap
            source: |
              .foo = "new field 1"
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .bar = "new field 2"
          baz:
            inputs:
              - foo
            type: remap
            source: |
              .baz = "new field 3"
          boo:
            inputs:
              - bar
              - baz
            type: remap
            source: |
              .boo = "new field 4"
        tests:
          - name: check_multi_payloads
            input:
              insert_at: foo
              type: raw
              value: first
            outputs:
              - extract_from: boo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.baz, "new field 3")
                  - type: vrl
                    source: |
                      assert_eq!(.bar, "new field 2")
          - name: check_multi_payloads_bad
            input:
              insert_at: foo
              type: raw
              value: first
            outputs:
              - extract_from: boo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.baz, "new field 3")
                      assert_eq!(.bar, "new field 2")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_no_outputs_from() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: filter
            condition:
              type: vrl
              source: |
                .message == "foo"
        tests:
          - name: check_no_outputs_from_succeeds
            no_outputs_from:
              - foo
            input:
              insert_at: foo
              type: raw
              value: "not foo at all"
          - name: check_no_outputs_from_fails
            no_outputs_from:
              - foo
            input:
              insert_at: foo
              type: raw
              value: foo
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_no_outputs_from_chained() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: filter
            condition:
              type: vrl
              source: |
                .message == "foo"
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .bar = "new field"
        tests:
          - name: check_no_outputs_from_succeeds
            no_outputs_from:
              - bar
            input:
              insert_at: foo
              type: raw
              value: "not foo at all"
          - name: check_no_outputs_from_fails
            no_outputs_from:
              - bar
            input:
              insert_at: foo
              type: raw
              value: foo
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_log_input() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field = "string value"
        tests:
          - name: "successful test with log event"
            input:
              insert_at: foo
              type: log
              log_fields:
                message: "this is the message"
                int_val: 5
                bool_val: true
                arr_val:
                  - 1
                  - 2
                  - hi
                  - false
                obj_val:
                  a: true
                  b: b
                  c: 5
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.message, "this is the message")
                      assert_eq!(.message, "this is the message")
                      assert!(.bool_val)
                      assert_eq!(.int_val, 5)
                      assert_eq!(.arr_val, [1, 2, "hi", false])
                      assert!(.obj_val.a)
                      assert_eq!(.obj_val.b, "b")
                      assert_eq!(.obj_val.c, 5)
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_metric_input() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .tags.new_tag = "new value added"
        tests:
          - name: "successful test with metric event"
            input:
              insert_at: foo
              type: metric
              metric:
                kind: incremental
                name: foometric
                tags:
                  tagfoo: valfoo
                counter:
                  value: 100.0
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.tags.tagfoo, "valfoo")
                      assert_eq!(.tags.new_tag, "new value added")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_success_over_gap() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field = "string value"
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .second_new_field = "also a string value"
          baz:
            inputs:
              - bar
            type: remap
            source: |
              .third_new_field = "also also a string value"
        tests:
          - name: "successful test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.third_new_field, "also also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_success_tree() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          ignored:
            inputs:
              - also_ignored
            type: remap
            source: |
              .not_field = "string value"
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              .new_field = "string value"
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .second_new_field = "also a string value"
          baz:
            inputs:
              - foo
            type: remap
            source: |
              .second_new_field = "also also a string value"
        tests:
          - name: "successful test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.new_field, "string value")
                      assert_eq!(.second_new_field, "also also a string value")
                      assert_eq!(.message, "nah this doesnt matter")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_fails() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs:
              - ignored
            type: remap
            source: |
              del(.timestamp)
          bar:
            inputs:
              - foo
            type: remap
            source: |
              .second_new_field = "also a string value"
          baz:
            inputs:
              - bar
            type: remap
            source: |
              .third_new_field = "also also a string value"
        tests:
          - name: "failing test"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "nah this doesnt matter")
              - extract_from: bar
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "not this")
                  - type: vrl
                    source: |
                      assert_eq!(.second_new_field, "and not this")
          - name: "another failing test"
            input:
              insert_at: foo
              value: "also this doesnt matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "also this doesnt matter")
              - extract_from: baz
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.second_new_field, "nope not this")
                      assert_eq!(.third_new_field, "and not this")
                      assert_eq!(.message, "also this doesnt matter")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_dropped_branch() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          droptest:
            type: remap
            inputs:
              - ignored
            drop_on_error: true
            drop_on_abort: true
            reroute_dropped: true
            source: abort
          another:
            type: remap
            inputs:
              - droptest.dropped
            source: |
              .new_field = "a new field"
        tests:
          - name: "dropped branch test"
            no_outputs_from:
              - droptest
            inputs:
              - type: log
                insert_at: droptest
                log_fields:
                  message: test1
              - type: log
                insert_at: droptest
                log_fields:
                  message: test2
            outputs:
              - extract_from: droptest.dropped
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test2", "incorrect message")
          - name: "dropped branch test no_outputs_from on branch (should fail)"
            no_outputs_from:
              - droptest.dropped
            inputs:
              - type: log
                insert_at: droptest
                log_fields:
                  message: test1
          - name: "dropped branch test failure"
            no_outputs_from:
              - droptest
            inputs:
              - type: log
                insert_at: droptest
                log_fields:
                  message: test1
            outputs:
              - extract_from: droptest.dropped
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "bad message", "incorrect message")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_task_transform() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          ingress1:
            type: remap
            inputs:
              - ignored
            source: '.new_field = "value1"'
          ingress2:
            type: remap
            inputs:
              - ignored
            source: '.another_new_field = "value2"'
          task-transform:
            type: reduce
            inputs:
              - ingress1
              - ingress2
            group_by:
              - message
        tests:
          - name: "task transform test"
            inputs:
              - type: log
                insert_at: ingress1
                log_fields:
                  message: test1
              - type: log
                insert_at: ingress2
                log_fields:
                  message: test1
            outputs:
              - extract_from: task-transform
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test1", "incorrect message")
                      assert_eq!(.new_field, "value1", "incorrect value")
                      assert_eq!(.another_new_field, "value2", "incorrect value")
          - name: "task transform test failure"
            inputs:
              - type: log
                insert_at: ingress1
                log_fields:
                  message: test1
              - type: log
                insert_at: ingress2
                log_fields:
                  message: "different message"
            outputs:
              - extract_from: task-transform
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test1", "incorrect message")
                      assert_eq!(.new_field, "value1", "incorrect value")
                      assert_eq!(.another_new_field, "value2", "incorrect value")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
    assert_ne!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn test_glob_input() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          ingress1:
            type: remap
            inputs:
              - ignored
            source: '.new_field = "value1"'
          final:
            type: remap
            inputs:
              - "ingress*"
            source: '.another_new_field = "value2"'
        tests:
          - name: "glob input test"
            inputs:
              - type: log
                insert_at: ingress1
                log_fields:
                  message: test1
            outputs:
              - extract_from: final
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.message, "test1", "incorrect message")
                      assert_eq!(.new_field, "value1", "incorrect value")
                      assert_eq!(.another_new_field, "value2", "incorrect value")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn expected_event_count_correct() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = crate::config::format::deserialize(
        indoc! {r#"
            transforms:
              foo:
                inputs:
                  - ignored
                type: remap
                source: |
                  . = [{"message": "one"}, {"message": "two"}, {"message": "three"}]
            tests:
              - name: event count check
                inputs:
                  - insert_at: foo
                    value: doesnt matter
                outputs:
                  - extract_from: foo
                    expected_event_count: 3
                    conditions:
                      - type: vrl
                        source: |
                          assert!(exists(.message), "message field must exist")
        "#},
        crate::config::Format::Yaml,
    )
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn expected_event_count_wrong() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = crate::config::format::deserialize(
        indoc! {r#"
            transforms:
              foo:
                inputs:
                  - ignored
                type: remap
                source: |
                  . = [{"message": "one"}, {"message": "two"}, {"message": "three"}]
            tests:
              - name: wrong event count
                inputs:
                  - insert_at: foo
                    value: doesnt matter
                outputs:
                  - extract_from: foo
                    expected_event_count: 2
                    conditions:
                      - type: vrl
                        source: |
                          assert!(exists(.message), "message field must exist")
        "#},
        crate::config::Format::Yaml,
    )
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    let errors = tests.remove(0).run().await.errors;
    assert_ne!(errors, [] as [String; 0]);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("expected 2 events") && e.contains("but received 3")),
        "expected event count error, got: {errors:?}"
    );
}

#[tokio::test]
async fn expected_event_count_zero_no_conditions() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = crate::config::format::deserialize(
        indoc! {r#"
            transforms:
              foo:
                inputs:
                  - ignored
                type: remap
                source: |
                  if .message == "drop me" {
                    abort
                  }
            tests:
              - name: zero events expected
                inputs:
                  - insert_at: foo
                    value: "drop me"
                outputs:
                  - extract_from: foo
                    expected_event_count: 0
        "#},
        crate::config::Format::Yaml,
    )
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

#[tokio::test]
async fn expected_event_count_zero_with_conditions_rejected() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = crate::config::format::deserialize(
        indoc! {r#"
            transforms:
              foo:
                inputs:
                  - ignored
                type: remap
                source: |
                  if .message == "drop me" {
                    abort
                  }
            tests:
              - name: zero with conditions
                inputs:
                  - insert_at: foo
                    value: "drop me"
                outputs:
                  - extract_from: foo
                    expected_event_count: 0
                    conditions:
                      - type: vrl
                        source: |
                          assert!(exists(.message), "unreachable")
        "#},
        crate::config::Format::Yaml,
    )
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert!(
        errs.iter()
            .any(|e| e.contains("expected_event_count of 0") && e.contains("conditions")),
        "expected config error about zero count with conditions, got: {errs:?}"
    );
}

#[tokio::test]
async fn expected_event_count_conflicting_values() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = crate::config::format::deserialize(
        indoc! {r#"
            transforms:
              foo:
                inputs:
                  - ignored
                type: remap
                source: |
                  . = [{"message": "one"}, {"message": "two"}]
            tests:
              - name: conflicting counts
                inputs:
                  - insert_at: foo
                    value: doesnt matter
                outputs:
                  - extract_from: foo
                    expected_event_count: 2
                    conditions:
                      - type: vrl
                        source: |
                          assert!(exists(.message), "ok")
                  - extract_from: foo
                    expected_event_count: 5
                    conditions:
                      - type: vrl
                        source: |
                          assert!(exists(.message), "ok")
        "#},
        crate::config::Format::Yaml,
    )
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert!(
        errs.iter()
            .any(|e| e.contains("conflicting expected_event_count")),
        "expected conflicting count error, got: {errs:?}"
    );
}

#[tokio::test]
async fn expected_event_count_zero_split_with_conditions_rejected() {
    crate::test_util::trace_init();

    // Splitting expected_event_count: 0 and conditions across two output
    // entries that share the same extract_from must still be rejected after
    // merge, otherwise the conditions would pass vacuously against zero events.
    let config: ConfigBuilder = crate::config::format::deserialize(
        indoc! {r#"
            transforms:
              foo:
                inputs:
                  - ignored
                type: remap
                source: |
                  if .message == "drop me" {
                    abort
                  }
            tests:
              - name: split zero with conditions
                inputs:
                  - insert_at: foo
                    value: "drop me"
                outputs:
                  - extract_from: foo
                    expected_event_count: 0
                  - extract_from: foo
                    conditions:
                      - type: vrl
                        source: |
                          assert!(false, "should never be evaluated")
        "#},
        crate::config::Format::Yaml,
    )
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();
    assert!(
        errs.iter()
            .any(|e| e.contains("expected_event_count of 0") && e.contains("conditions")),
        "expected config error about zero count with conditions after merge, got: {errs:?}"
    );
}
#[tokio::test]
async fn ambiguous_output_names_are_reported_as_build_errors() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          foo:
            inputs: []
            type: route
            route:
              bar: true == true
          foo.bar:
            inputs: []
            type: remap
            source: . = .
        tests:
          - name: "ambiguity panic"
            input:
              insert_at: foo
              value: "test"
            outputs:
              - extract_from: foo.bar
                conditions:
                  - type: vrl
                    source: "true"
    "#})
    .unwrap();

    let errs = build_unit_tests(config).await.err().unwrap();

    assert_eq!(errs.len(), 1);
    assert!(
        errs[0].starts_with("Failed to build test 'ambiguity panic':"),
        "unexpected error prefix: {}",
        errs[0]
    );
    assert!(
        errs[0].contains("Input specifier foo.bar is ambiguous"),
        "unexpected ambiguity error: {}",
        errs[0]
    );
}

/// Regression test for vectordotdev/vector#14853: VRL conditions in unit tests can read metric
/// values, such as the `gauge.value` that the test output shows.
#[cfg(feature = "transforms-log_to_metric")]
#[tokio::test]
async fn metric_value_assertions() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        transforms:
          to_metric:
            inputs: []
            type: log_to_metric
            metrics:
              - type: gauge
                field: pm25
                name: api.pm25
        tests:
          - name: "metric values are readable"
            input:
              insert_at: to_metric
              type: log
              log_fields:
                pm25: 123
            outputs:
              - extract_from: to_metric
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.name, "api.pm25")
                      assert_eq!(.gauge.value, 123.0)
                      assert_eq!(.counter, null)
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    assert_eq!(tests.remove(0).run().await.errors, [] as [String; 0]);
}

/// Regression test for vectordotdev/vector#24542: a memory table that is also a source must not
/// keep the test running forever.
#[cfg(feature = "enrichment-tables-memory")]
#[tokio::test]
async fn memory_table_source_does_not_hang() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        enrichment_tables:
          memory_table:
            type: memory
            inputs: ["foo"]
            source_config:
              source_key: table_export
              export_interval: 3
        transforms:
          foo:
            inputs: []
            type: remap
            source: |
              .my_string_field = "string value"
        tests:
          - name: "memory table source"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: foo
                conditions:
                  - type: vrl
                    source: |
                      assert_eq!(.my_string_field, "string value")
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), tests.remove(0).run())
        .await
        .expect("unit test did not finish");
    assert_eq!(result.errors, [] as [String; 0]);
}

/// A table that can't be a source must still be rejected, as it is when Vector starts.
#[cfg(feature = "enrichment-tables-memory")]
#[tokio::test]
async fn memory_table_filter_with_source_is_rejected() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        enrichment_tables:
          memory_table:
            type: memory
            inputs: ["foo"]
            filter:
              type: bloom
              max_entries: 100
            source_config:
              source_key: table_export
        transforms:
          foo:
            inputs: []
            type: remap
            source: ""
        tests:
          - name: "filtered table with a source"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: foo
    "#})
    .unwrap();

    let errors = build_unit_tests(config).await.err().unwrap();
    assert!(
        errors[0].contains("Source functionality is not supported for bloom filter"),
        "{errors:?}"
    );
}

/// A table may read the export of another table.
#[cfg(feature = "enrichment-tables-memory")]
#[tokio::test]
async fn memory_table_fed_by_another_table_export() {
    crate::test_util::trace_init();

    let config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        enrichment_tables:
          first_table:
            type: memory
            inputs: ["foo"]
            source_config:
              source_key: first_export
              export_interval: 3
          second_table:
            type: memory
            inputs: ["foo", "first_export"]
          third_table:
            type: memory
            inputs: ["first_export"]
        transforms:
          foo:
            inputs: []
            type: remap
            source: ""
        tests:
          - name: "table fed by an export"
            input:
              insert_at: foo
              value: "nah this doesnt matter"
            outputs:
              - extract_from: foo
    "#})
    .unwrap();

    let mut tests = build_unit_tests(config).await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), tests.remove(0).run())
        .await
        .expect("unit test did not finish");
    assert_eq!(result.errors, [] as [String; 0]);
}

/// Only the outputs a disabled export really has are removed from table inputs. `router.cache.hit`
/// is an output of another component, even though it starts with the export's name.
#[cfg(feature = "enrichment-tables-memory")]
#[test]
fn memory_table_keeps_inputs_that_are_not_export_outputs() {
    let mut config: ConfigBuilder = serde_yaml::from_str(indoc! {r#"
        enrichment_tables:
          first_table:
            type: memory
            inputs: ["foo"]
            source_config:
              source_key: router.cache
              export_expired_items: true
          second_table:
            type: memory
            inputs: ["router.cache", "router.cache.expired", "router.cache.hit"]
    "#})
    .unwrap();

    disable_table_sources(&mut config);

    let inputs = &config.enrichment_tables[&ComponentKey::from("second_table")].inputs;
    assert_eq!(
        inputs.iter().map(String::as_str).collect::<Vec<_>>(),
        ["router.cache.hit"]
    );
}
