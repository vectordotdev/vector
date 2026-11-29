use crate::sources::docker_logs::*;

#[tokio::test]
async fn exited_run_rebuilds_same_timestamp_partial_after_repeated_attachments() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers};

    let server = MockServer::start().await;
    let attachments = AtomicUsize::new(0);
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(".*/containers/probe/logs"))
        .respond_with(move |request: &Request| {
            let attachment = attachments.fetch_add(1, Ordering::SeqCst);
            let since: i64 = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "since")
                .unwrap()
                .1
                .parse()
                .unwrap();
            let mut body = Vec::new();
            // Keep the replay history intact. The first three attachments end
            // after the prefix; later attachments also return its terminator.
            let frames = ["done\n", "prefix", "suffix\n"];
            let frame_count = if attachment < 3 { 2 } else { 3 };
            for message in &frames[..frame_count] {
                let frame = format!("2026-11-06T21:03:17Z {message}");
                if DateTime::parse_from_rfc3339("2026-11-06T21:03:17Z")
                    .unwrap()
                    .timestamp()
                    < since
                {
                    continue;
                }
                body.extend_from_slice(&[1, 0, 0, 0]);
                body.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_be_bytes());
                body.extend_from_slice(frame.as_bytes());
            }
            ResponseTemplate::new(200).set_body_bytes(body)
        })
        .expect(5)
        .mount(&server)
        .await;

    let mut info = container_log_info();
    let core = Arc::new(DockerLogsSourceCore {
        config: DockerLogsConfig::default(),
        line_agg_config: None,
        docker: Docker::connect_with_http(&server.uri(), 5, bollard::API_DEFAULT_VERSION).unwrap(),
        now_timestamp: info.created,
    });
    let mut container = ContainerState::new_running();
    for (attachment, expected) in [vec!["done"], vec![], vec![], vec!["prefixsuffix"], vec![]]
        .into_iter()
        .enumerate()
    {
        let (out, receiver) = SourceSender::new_test();
        let (main_send, mut main_receive) = mpsc::unbounded_channel();
        let builder = EventStreamBuilder {
            host_key: OptionalValuePath::default(),
            hostname: None,
            core: Arc::clone(&core),
            out,
            main_send,
            shutdown: ShutdownSignal::noop(),
            log_namespace: LogNamespace::Legacy,
        };
        tokio::time::timeout(Duration::from_secs(5), builder.run_event_stream(info))
            .await
            .unwrap();
        info = match main_receive.recv().await.unwrap() {
            Ok(info) => info,
            Err((id, persistence)) => {
                panic!("log attachment failed for {}: {persistence:?}", id.as_str())
            }
        };
        let events = receiver.collect::<Vec<_>>().await;
        let messages: Vec<_> = events
            .iter()
            .map(|event| event.as_log()["message"].coerce_to_bytes())
            .collect();
        assert_eq!(
            messages,
            expected
                .iter()
                .map(|message| message.as_bytes())
                .collect::<Vec<_>>(),
            "unexpected output from attachment {attachment}",
        );

        if attachment == 0 {
            // Docker has exited and restarted before the first replacement.
            // Subsequent clean reconnects do not change the generation, but
            // last_exit remains available while old-run logs are drained.
            container.exited(
                DateTime::parse_from_rfc3339("2026-11-06T21:03:18Z")
                    .unwrap()
                    .timestamp_nanos_opt(),
            );
            container.running();
        }
        assert!(container.return_info(info));
        info = container.take_info().unwrap();
    }
}

#[test]
fn exit_discard_floor_does_not_skip_unread_records() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z unfinished").is_none());
    let last_read = info.last_read;
    let mut container = ContainerState::new_running();
    container.exited(
        DateTime::parse_from_rfc3339("2026-11-06T21:03:20Z")
            .unwrap()
            .timestamp_nanos_opt(),
    );
    assert!(!container.return_info(info));
    container.running();
    let mut info = container.take_info().unwrap();
    assert_eq!(info.discard_before, last_read);
    let mut state = LogStreamState::new(&info);
    // Even a record before die must be accepted if it is beyond the read floor.
    let log = event(&mut info, &mut state, "2026-11-06T21:03:19Z unread\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"unread"
    );
}

#[rstest::rstest]
#[case("reconnect")]
#[case("pause")]
#[case("exit_without_timestamp")]
fn unconfirmed_exit_preserves_partial_reconstruction(#[case] transition: &str) {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: format!("2026-11-06T21:03:17Z {message}").into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let original_since = info.log_since();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "prefix").is_none());
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    match transition {
        "pause" => {
            container.stopped();
            container.running();
        }
        "exit_without_timestamp" => {
            container.exited(None);
            container.running();
        }
        _ => {}
    }
    let mut info = container.take_info().unwrap();
    assert!(info.discard_before.is_none());
    assert_eq!(info.log_since(), original_since);
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "prefix").is_none());
    let log = event(&mut info, &mut state, "suffix\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"prefixsuffix",
    );
}

#[tokio::test]
async fn partial_only_restarts_bound_historical_replay() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers};

    let server = MockServer::start().await;
    let requested = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requested);
    let runs = AtomicUsize::new(0);
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(".*/containers/probe/logs"))
        .respond_with(move |request: &Request| {
            let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
            let since: i64 = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "since")
                .unwrap()
                .1
                .parse()
                .unwrap();
            let mut body = Vec::new();
            let mut count = 0;
            // Emulate retained Docker history, honoring the real query floor.
            for previous in 1..=run {
                let timestamp = format!("2026-11-06T21:03:{:02}Z", 15 + previous * 3);
                if DateTime::parse_from_rfc3339(&timestamp)
                    .unwrap()
                    .timestamp()
                    < since
                {
                    continue;
                }
                let frame = format!("{timestamp} run-{previous}-partial");
                body.extend_from_slice(&[1, 0, 0, 0]);
                body.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_be_bytes());
                body.extend_from_slice(frame.as_bytes());
                count += 1;
            }
            captured.lock().unwrap().push((since, count));
            ResponseTemplate::new(200).set_body_bytes(body)
        })
        .expect(8)
        .mount(&server)
        .await;

    let mut info = container_log_info();
    let core = Arc::new(DockerLogsSourceCore {
        config: DockerLogsConfig::default(),
        line_agg_config: None,
        docker: Docker::connect_with_http(&server.uri(), 5, bollard::API_DEFAULT_VERSION).unwrap(),
        now_timestamp: info.created,
    });
    let mut container = ContainerState::new_running();
    for run in 1..=8 {
        let (out, receiver) = SourceSender::new_test();
        let (main_send, mut main_receive) = mpsc::unbounded_channel();
        let builder = EventStreamBuilder {
            host_key: OptionalValuePath::default(),
            hostname: None,
            core: Arc::clone(&core),
            out,
            main_send,
            shutdown: ShutdownSignal::noop(),
            log_namespace: LogNamespace::Legacy,
        };
        tokio::time::timeout(Duration::from_secs(5), builder.run_event_stream(info))
            .await
            .unwrap();
        info = match main_receive.recv().await.unwrap() {
            Ok(info) => info,
            Err((id, persistence)) => {
                panic!("log attachment failed for {}: {persistence:?}", id.as_str())
            }
        };
        assert_eq!(receiver.collect::<Vec<_>>().await.len(), 0);
        let exit = DateTime::parse_from_rfc3339(&format!("2026-11-06T21:03:{:02}Z", 16 + run * 3))
            .unwrap();
        container.exited(exit.timestamp_nanos_opt());
        assert!(!container.return_info(info));
        container.running();
        info = container.take_info().unwrap();
    }
    let requested = requested.lock().unwrap();
    let total: usize = requested.iter().map(|(_, count)| count).sum();
    // Three-second-spaced runs need only the prior lookback plus the new frame.
    assert_eq!(total, 15, "unexpected replay work: {requested:?}");
    assert!(requested.windows(2).all(|pair| pair[1].0 > pair[0].0));
}

#[test]
fn completed_only_attachment_does_not_guard_new_partials() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let completed = "2026-11-06T21:03:17Z done\n";
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, completed).is_some());
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, completed).is_none());
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z new-prefix").is_none());
    let log = event(
        &mut info,
        &mut state,
        "2026-11-06T21:03:17.000000001Z suffix\n",
    )
    .unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"new-prefixsuffix",
    );
}

#[test]
fn delayed_restart_events_preserve_current_run_partial_on_second_reattachment() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z old-prefix").is_none());
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();

    // Docker is already in run 2, while main still considers this generation 0.
    let mut state = LogStreamState::new(&info);
    let prefix = "2026-11-06T21:03:18Z new-prefix";
    assert!(event(&mut info, &mut state, prefix).is_none());
    assert_eq!(info.generation, 0);

    // The delayed events arrive after the replacement task buffers run 2's
    // prefix. They cannot clear it because the task still owns the information.
    let exit = DateTime::parse_from_rfc3339("2026-11-06T21:03:17.5Z").unwrap();
    container.exited(exit.timestamp_nanos_opt());
    container.running();
    assert_eq!(container.generation, 1);
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    assert_eq!(info.discard_before, Some(exit));
    let mut state = LogStreamState::new(&info);

    // The second attachment rebuilds the prefix instead of suppressing it.
    assert!(event(&mut info, &mut state, prefix).is_none());
    let log = event(&mut info, &mut state, "2026-11-06T21:03:18Z suffix\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"new-prefixsuffix",
        "delayed lifecycle events must not discard a current-run partial",
    );
}

fn container_log_info() -> ContainerLogInfo {
    let created = DateTime::parse_from_rfc3339("2026-11-06T21:03:14Z")
        .unwrap()
        .with_timezone(&Utc);
    ContainerLogInfo::new(
        ContainerId::new("probe".to_owned()),
        ContainerMetadata {
            labels: HashMap::new(),
            name: "probe".into(),
            name_str: "probe".to_owned(),
            image: "probe".into(),
            created_at: created,
        },
        created,
    )
}

#[rstest::rstest]
#[case(LogNamespace::Legacy)]
#[case(LogNamespace::Vector)]
fn completed_cursor_excludes_unfinished_frames_at_same_timestamp(
    #[case] log_namespace: LogNamespace,
) {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: format!("2026-11-06T21:03:17Z {message}").into(),
            },
            None,
            true,
            state,
            &bytes_received,
            log_namespace,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "done\n").is_some());
    let completed = info.last_log;
    assert!(event(&mut info, &mut state, "prefix").is_none());
    assert_eq!(info.last_log, completed);
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "done\n").is_none());
    assert!(event(&mut info, &mut state, "prefix").is_none());
    let actual = event(&mut info, &mut state, "suffix\n").unwrap();

    let mut uninterrupted = container_log_info();
    let mut state = LogStreamState::new(&uninterrupted);
    assert!(event(&mut uninterrupted, &mut state, "prefix").is_none());
    let expected = event(&mut uninterrupted, &mut state, "suffix\n").unwrap();
    assert_eq!(actual.value(), expected.value());

    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    for message in ["done\n", "prefix", "suffix\n"] {
        assert!(event(&mut info, &mut state, message).is_none());
    }
    assert!(event(&mut info, &mut state, "unseen\n").is_some());
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn reattached_stream_does_not_repeat_last_timestamp(#[case] container_restarted: bool) {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, timestamp: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: format!("{timestamp} last\n").into(),
            },
            None,
            false,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let last = "2026-11-06T21:03:17.556996444Z";
    let mut state = LogStreamState::new(&info);
    // Distinct records may legitimately share a timestamp within one stream.
    assert!(event(&mut info, &mut state, last).is_some());
    assert!(event(&mut info, &mut state, last).is_some());

    let mut container = ContainerState::new_running();
    // The follow stream finishes before the main loop receives `die`.
    assert!(container.return_info(info));
    if container_restarted {
        container.stopped();
        container.running();
    }
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:16Z").is_none());
    assert!(event(&mut info, &mut state, last).is_none());
    assert!(event(&mut info, &mut state, last).is_none());
    // An unseen complete record is valid even at the replay boundary, including
    // when the main loop has advanced the container generation.
    assert!(event(&mut info, &mut state, last).is_some());
    let next = "2026-11-06T21:03:17.556996445Z";
    assert!(event(&mut info, &mut state, next).is_some());
    assert!(event(&mut info, &mut state, next).is_some());

    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, next).is_none());
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn attachment_rebuilds_partial_without_inspection(#[case] prefix_rotated_out: bool) {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    let server = MockServer::start().await;
    let prefix = "2026-11-06T21:03:17Z prefix";
    let mut body = Vec::new();
    let frames = std::iter::once("2026-11-06T21:03:16Z already-delivered\n")
        .chain((!prefix_rotated_out).then_some(prefix))
        .chain([
            "2026-11-06T21:03:17Z suffix\n",
            "2026-11-06T21:03:18Z next\n",
        ]);
    for frame in frames {
        body.extend_from_slice(&[1, 0, 0, 0]);
        body.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_be_bytes());
        body.extend_from_slice(frame.as_bytes());
    }
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(".*/containers/probe/logs"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(".*/containers/probe/json"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let mut info = container_log_info();
    let mut state = LogStreamState::new(&info);
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    assert!(
        info.new_event(
            LogOutput::StdOut {
                message: "2026-11-06T21:03:16Z already-delivered\n".into(),
            },
            None,
            true,
            &mut state,
            &bytes_received,
            LogNamespace::Legacy,
        )
        .is_some()
    );
    assert!(
        info.new_event(
            LogOutput::StdOut {
                message: prefix.into()
            },
            None,
            true,
            &mut state,
            &bytes_received,
            LogNamespace::Legacy,
        )
        .is_none()
    );
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    let info = container.take_info().unwrap();
    // The replacement task owns info before lifecycle events reach main.
    container.stopped();
    container.running();
    let (out, receiver) = SourceSender::new_test();
    let (main_send, mut main_receive) = mpsc::unbounded_channel();
    let builder = EventStreamBuilder {
        host_key: OptionalValuePath::default(),
        hostname: None,
        core: Arc::new(DockerLogsSourceCore {
            config: DockerLogsConfig::default(),
            line_agg_config: None,
            docker: Docker::connect_with_http(&server.uri(), 5, bollard::API_DEFAULT_VERSION)
                .unwrap(),
            now_timestamp: info.created,
        }),
        out,
        main_send,
        shutdown: ShutdownSignal::noop(),
        log_namespace: LogNamespace::Legacy,
    };
    tokio::time::timeout(Duration::from_secs(5), builder.run_event_stream(info))
        .await
        .unwrap();
    assert!(main_receive.recv().await.unwrap().is_ok());
    let events = receiver.collect::<Vec<_>>().await;
    let messages = events
        .iter()
        .map(|event| event.as_log().get_message().unwrap().coerce_to_bytes())
        .collect::<Vec<_>>();
    // If rotation removed the prefix, it cannot be rebuilt from Docker.
    let first = if prefix_rotated_out {
        "suffix"
    } else {
        "prefixsuffix"
    };
    assert_eq!(messages, [Bytes::from(first), Bytes::from("next")]);
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].url.path().ends_with("/logs"));
    assert_eq!(requests.len(), 1);
}

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<DockerLogsConfig>();
}

#[test]
fn reattached_stream_rebuilds_partial_across_interrupted_replay() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: format!("2026-11-06T21:03:17Z {message}").into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "prefix").is_none());
    assert!(event(&mut info, &mut state, "middle").is_none());
    let mut container = ContainerState::new_running();

    // Repeated attachments end after replaying only part of the boundary.
    for _ in 0..2 {
        assert!(container.return_info(info));
        info = container.take_info().unwrap();
        let mut state = LogStreamState::new(&info);
        assert!(event(&mut info, &mut state, "prefix").is_none());
    }
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "prefix").is_none());
    assert!(event(&mut info, &mut state, "middle").is_none());
    let log = event(&mut info, &mut state, "suffix\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"prefixmiddlesuffix",
    );

    // All three consumed chunks are skipped on the next attachment; a fourth
    // frame at the same timestamp must still be delivered exactly once.
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    for chunk in ["prefix", "middle", "suffix\n"] {
        assert!(event(&mut info, &mut state, chunk).is_none());
    }
    let log = event(&mut info, &mut state, "next\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"next",
    );
}

#[rstest::rstest]
#[case(LogNamespace::Legacy, false, false)]
#[case(LogNamespace::Vector, false, false)]
#[case(LogNamespace::Legacy, true, false)]
#[case(LogNamespace::Vector, true, false)]
#[case(LogNamespace::Legacy, false, true)]
#[case(LogNamespace::Vector, false, true)]
#[case(LogNamespace::Legacy, true, true)]
#[case(LogNamespace::Vector, true, true)]
fn reattached_stream_preserves_partial_message(
    #[case] log_namespace: LogNamespace,
    #[case] container_restarted: bool,
    #[case] same_timestamp: bool,
) {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            log_namespace,
        )
    };
    let partial = "2026-11-06T21:03:17.556996444Z prefix";
    let final_chunk = if same_timestamp {
        "2026-11-06T21:03:17.556996444Z suffix\n"
    } else {
        "2026-11-06T21:03:17.556996445Z suffix\n"
    };
    // Reattachment must produce the same message as an uninterrupted stream.
    let mut uninterrupted = container_log_info();
    let mut uninterrupted_state = LogStreamState::new(&uninterrupted);
    if same_timestamp {
        assert!(event(&mut uninterrupted, &mut uninterrupted_state, partial).is_none());
    }
    let expected = event(&mut uninterrupted, &mut uninterrupted_state, final_chunk).unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, partial).is_none());
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    if container_restarted {
        container.stopped();
        container.running();
    }
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    // Unfinished chunks are rebuilt, not appended to a retained prefix.
    assert!(event(&mut info, &mut state, partial).is_none());
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, partial).is_none());
    let log = event(&mut info, &mut state, final_chunk).unwrap();
    assert_eq!(log.value(), expected.value());
    if log_namespace == LogNamespace::Legacy {
        let expected: &[u8] = if same_timestamp {
            b"prefixsuffix"
        } else {
            b"suffix"
        };
        assert_eq!(
            log.get(vrl::event_path!("message"))
                .unwrap()
                .coerce_to_bytes()
                .as_ref(),
            expected,
        );
    }
    // Once emitted, neither the merged event nor its final chunk is repeated.
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, partial).is_none());
    assert!(event(&mut info, &mut state, final_chunk).is_none());
    let log = event(&mut info, &mut state, "2026-11-06T21:03:18Z next\n").unwrap();
    let message = match log_namespace {
        LogNamespace::Legacy => log.get(vrl::event_path!("message")),
        LogNamespace::Vector => log.get(vrl::event_path!()),
    }
    .unwrap();
    assert_eq!(message.coerce_to_bytes().as_ref(), b"next");
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn reattached_stream_does_not_merge_partial_from_restarted_container_before_die(
    #[case] replay_old_run_partial: bool,
) {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z old-prefix").is_none());

    let mut container = ContainerState::new_running();
    // Docker has restarted, but Vector processes the clean stream return before
    // the queued `die` and `start` events and immediately reattaches.
    assert!(container.return_info(info));
    let mut reattached = container.take_info().unwrap();
    assert_eq!(reattached.generation, 0);

    // The replacement task has its own empty buffer when these events arrive.
    let mut state = LogStreamState::new(&reattached);
    assert!(container.info.is_none());
    container.stopped();
    container.running();
    assert_eq!(container.generation, 1);

    if replay_old_run_partial {
        // Rebuilding the old prefix must not attach it to the new run's line.
        assert!(
            event(
                &mut reattached,
                &mut state,
                "2026-11-06T21:03:17Z old-prefix"
            )
            .is_none()
        );
    }

    // The old partial has rotated out of Docker's replay. Only a complete line
    // from the new run arrives, with a later timestamp to isolate the run race
    // from the separate equal-timestamp replay issue.
    let log = event(
        &mut reattached,
        &mut state,
        "2026-11-06T21:03:18Z new-run\n",
    )
    .unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"new-run",
        "a new container run must not inherit the previous run's partial message",
    );
}

#[test]
fn uninterrupted_stream_preserves_cross_timestamp_partial_merging() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z prefix").is_none());
    let log = event(&mut info, &mut state, "2026-11-06T21:03:18Z suffix\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"prefixsuffix",
    );
}

#[test]
fn completed_rebuild_restores_normal_cross_timestamp_merging() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z old-prefix").is_none());
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z old-prefix").is_none());
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z old-suffix\n").is_some());
    // This is new work in this attachment, even though its first chunk shares
    // the replay timestamp. The reconstruction guard must no longer apply.
    assert!(event(&mut info, &mut state, "2026-11-06T21:03:17Z new-prefix").is_none());
    let log = event(&mut info, &mut state, "2026-11-06T21:03:18Z new-suffix\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"new-prefixnew-suffix",
    );
}

#[test]
fn interrupted_replay_preserves_read_high_water_mark() {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let event = |info: &mut ContainerLogInfo, state: &mut LogStreamState, message: &str| {
        info.new_event(
            LogOutput::StdOut {
                message: message.to_owned().into(),
            },
            None,
            true,
            state,
            &bytes_received,
            LogNamespace::Legacy,
        )
    };
    let first = "2026-11-06T21:03:17Z old-prefix";
    let second = "2026-11-06T21:03:18Z old-tail";
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, first).is_none());
    assert!(event(&mut info, &mut state, second).is_none());
    let high_water = info.last_read;
    let mut container = ContainerState::new_running();
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, first).is_none());
    assert_eq!(info.last_read, high_water);
    // Replay ends before reaching the previous attachment's final chunk.
    assert!(container.return_info(info));
    let mut info = container.take_info().unwrap();
    let mut state = LogStreamState::new(&info);
    assert!(event(&mut info, &mut state, first).is_none());
    assert!(event(&mut info, &mut state, second).is_none());
    let log = event(&mut info, &mut state, "2026-11-06T21:03:19Z new-run\n").unwrap();
    assert_eq!(
        log.get(vrl::event_path!("message"))
            .unwrap()
            .coerce_to_bytes()
            .as_ref(),
        b"new-run",
    );
}

#[rstest::rstest]
#[case(true)]
#[case(false)]
fn stopped_container_releases_partial_message(#[case] stop_before_return: bool) {
    let mut info = container_log_info();
    let bytes_received = register(BytesReceived::from(Protocol::HTTP));
    let mut state = LogStreamState::new(&info);
    assert!(
        info.new_event(
            LogOutput::StdOut {
                message: "2026-11-06T21:03:17.556996444Z unfinished".into(),
            },
            None,
            true,
            &mut state,
            &bytes_received,
            LogNamespace::Legacy,
        )
        .is_none()
    );
    assert!(state.partial_event_merge_state.is_some());
    drop(state);
    let last_log = info.last_log;
    let mut container = ContainerState::new_running();
    if stop_before_return {
        // `die` arrives while the follow stream is still draining.
        container.stopped();
        assert!(!container.return_info(info));
    } else {
        assert!(container.return_info(info));
        // A new attachment cannot inherit the old payload.
        let info = container.take_info().unwrap();
        assert!(
            LogStreamState::new(&info)
                .partial_event_merge_state
                .is_none()
        );
        container.stopped();
        assert!(!container.return_info(info));
    }
    let parked = container.info.as_ref().unwrap();
    assert!(
        LogStreamState::new(parked)
            .partial_event_merge_state
            .is_none()
    );
    assert_eq!(parked.last_log, last_log);
}

#[cfg(all(test, feature = "docker-logs-integration-tests"))]
mod integration_tests {
    #[test]
    /// Should only run when docker daemon is up. `DockerLogsSource::new` will fail if docker socket
    /// is not present even though it is not used.
    fn exclude_self() {
        let (tx, _rx) = SourceSender::new_test();
        let mut source = DockerLogsSource::new(
            DockerLogsConfig::default(),
            tx,
            ShutdownSignal::noop(),
            LogNamespace::Legacy,
        )
        .unwrap();
        source.hostname = Some("451062c59603".to_owned());
        assert!(
            source.exclude_self("451062c59603a1cf0c6af3e74a31c0ae63d8275aa16a5fc78ef31b923baaffc3")
        );

        // hostname too short
        source.hostname = Some("a".to_owned());
        assert!(!source.exclude_self("a29d569bd46c"));
    }

    use bollard::{
        models::ContainerCreateBody,
        query_parameters::{
            CreateContainerOptionsBuilder, CreateImageOptionsBuilder, KillContainerOptions,
            ListImagesOptionsBuilder, RemoveContainerOptions, StartContainerOptions,
            WaitContainerOptions,
        },
    };
    use futures::{FutureExt, stream::TryStreamExt};
    use itertools::Itertools as _;
    use similar_asserts::assert_eq;
    use vrl::path::parse_target_path;
    use vrl::{event_path, value};

    use crate::{
        SourceSender,
        event::Event,
        sources::docker_logs::{CONTAINER, CREATED_AT, IMAGE, NAME, *},
        test_util::{
            collect_n, collect_ready,
            components::{SOURCE_TAGS, assert_source_compliance},
            trace_init,
        },
    };

    /// None if docker is not present on the system
    async fn source_with<'a, L: Into<Option<&'a str>>>(
        names: &[&str],
        label: L,
        log_namespace: Option<bool>,
    ) -> impl Stream<Item = Event> + use<L> {
        source_with_config(DockerLogsConfig {
            include_containers: Some(names.iter().map(|&s| s.to_owned()).collect()),
            include_labels: Some(label.into().map(|l| vec![l.to_owned()]).unwrap_or_default()),
            log_namespace,
            ..DockerLogsConfig::default()
        })
        .await
    }

    async fn source_with_config(config: DockerLogsConfig) -> impl Stream<Item = Event> + Unpin {
        let (sender, recv) = SourceSender::new_test();
        let source = config
            .build(SourceContext::new_test(sender, None))
            .await
            .unwrap();

        tokio::spawn(async move { source.await.unwrap() });

        recv
    }

    /// Users should ensure to remove container before exiting.
    async fn log_container(
        name: &str,
        label: Option<&str>,
        log: &str,
        docker: &Docker,
        tty: bool,
    ) -> String {
        cmd_container(name, label, vec!["echo", log], docker, tty).await
    }

    /// Users should ensure to remove container before exiting.
    /// Will resend message every so often.
    async fn eternal_container(
        name: &str,
        label: Option<&str>,
        log: &str,
        docker: &Docker,
    ) -> String {
        cmd_container(
            name,
            label,
            vec![
                "sh",
                "-c",
                format!("echo before; i=0; while [ $i -le 50 ]; do sleep 0.1; echo {log}; i=$((i+1)); done").as_str(),
            ],
            docker,
            false
        ).await
    }

    /// Users should ensure to remove container before exiting.
    async fn cmd_container(
        name: &str,
        label: Option<&str>,
        cmd: Vec<&str>,
        docker: &Docker,
        tty: bool,
    ) -> String {
        if let Some(id) = cmd_container_for_real(name, label, cmd, docker, tty).await {
            id
        } else {
            // Maybe a before created container is present
            info!(
                message = "Assumes that named container remained from previous tests.",
                name = name
            );
            name.to_owned()
        }
    }

    /// Users should ensure to remove container before exiting.
    async fn cmd_container_for_real(
        name: &str,
        label: Option<&str>,
        cmd: Vec<&str>,
        docker: &Docker,
        tty: bool,
    ) -> Option<String> {
        pull_busybox(docker).await;

        trace!("Creating container.");

        let options = Some(CreateContainerOptionsBuilder::new().name(name).build());

        let config = ContainerCreateBody {
            image: Some("busybox".to_string()),
            cmd: Some(cmd.iter().map(ToString::to_string).collect::<Vec<_>>()),
            labels: label.map(|label| {
                vec![(label.to_string(), String::new())]
                    .into_iter()
                    .collect()
            }),
            tty: Some(tty),
            ..Default::default()
        };

        let container = docker.create_container(options, config).await;
        container.ok().map(|c| c.id)
    }

    async fn pull_busybox(docker: &Docker) {
        let mut filters = HashMap::new();
        filters.insert("reference", vec!["busybox:latest"]);

        let options = Some(ListImagesOptionsBuilder::new().filters(&filters).build());

        let images = docker.list_images(options).await.unwrap();
        if images.is_empty() {
            // If `busybox:latest` not found, pull it
            let options = Some(
                CreateImageOptionsBuilder::new()
                    .from_image("busybox")
                    .tag("latest")
                    .build(),
            );

            docker
                .create_image(options, None, None)
                .for_each(|item| async move {
                    let info = item.unwrap();
                    if let Some(error) = info.error_detail {
                        panic!("{error:?}");
                    }
                })
                .await;
        }
    }

    /// Returns once container has started
    async fn container_start(id: &str, docker: &Docker) -> Result<(), bollard::errors::Error> {
        trace!("Starting container.");

        let options = None::<StartContainerOptions>;
        docker.start_container(id, options).await
    }

    /// Returns once container is done running
    async fn container_wait(id: &str, docker: &Docker) -> Result<(), bollard::errors::Error> {
        trace!("Waiting for container.");

        docker
            .wait_container(id, None::<WaitContainerOptions>)
            .try_for_each(|exit| async move {
                info!(message = "Container exited with status code.", status_code = ?exit.status_code);
                Ok(())
            })
            .await
    }

    /// Returns once container is killed
    async fn container_kill(id: &str, docker: &Docker) -> Result<(), bollard::errors::Error> {
        trace!("Waiting for container to be killed.");

        docker
            .kill_container(id, None::<KillContainerOptions>)
            .await
    }

    /// Returns once container is done running
    async fn container_run(id: &str, docker: &Docker) -> Result<(), bollard::errors::Error> {
        container_start(id, docker).await?;
        container_wait(id, docker).await
    }

    async fn container_remove(id: &str, docker: &Docker) {
        trace!("Removing container.");

        // Don't panic, as this is unrelated to the test, and there are possibly other containers that need to be removed
        _ = docker
            .remove_container(id, None::<RemoveContainerOptions>)
            .await
            .map_err(|e| error!(%e));
    }

    /// Returns once it's certain that log has been made
    /// Expects that this is the only one with a container
    async fn container_log_n(
        n: usize,
        name: &str,
        label: Option<&str>,
        log: &str,
        docker: &Docker,
    ) -> String {
        container_with_optional_tty_log_n(n, name, label, log, docker, false).await
    }
    async fn container_with_optional_tty_log_n(
        n: usize,
        name: &str,
        label: Option<&str>,
        log: &str,
        docker: &Docker,
        tty: bool,
    ) -> String {
        let id = log_container(name, label, log, docker, tty).await;
        for _ in 0..n {
            if let Err(error) = container_run(&id, docker).await {
                container_remove(&id, docker).await;
                panic!("Container failed to start with error: {error:?}");
            }
        }
        id
    }

    /// Once function returns, the container has entered into running state.
    /// Container must be killed before removed.
    async fn running_container(
        name: &'static str,
        label: Option<&'static str>,
        log: &'static str,
        docker: &Docker,
    ) -> String {
        let out = source_with(&[name], None, None).await;
        let docker = docker.clone();

        let id = eternal_container(name, label, log, &docker).await;
        if let Err(error) = container_start(&id, &docker).await {
            container_remove(&id, &docker).await;
            panic!("Container start failed with error: {error:?}");
        }

        // Wait for before message
        let events = collect_n(out, 1).await;
        assert_eq!(
            events[0].as_log()[log_schema().message_key().unwrap().to_string()],
            "before".into()
        );

        id
    }

    fn is_empty<T>(mut rx: impl Stream<Item = T> + Unpin) -> bool {
        rx.next().now_or_never().is_none()
    }

    #[tokio::test]
    async fn container_with_tty_vector_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Vector)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "log container_with_tty";
            let name = "container_with_tty_namespaced";

            let out = source_with(&[name], None, Some(true)).await;

            let docker = docker(None, None).unwrap();

            let id = container_with_optional_tty_log_n(1, name, None, message, &docker, true).await;
            let events = collect_n(out, 1).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            assert_eq!(
                events[0].as_log().get(event_path!()).unwrap(),
                &value!(message)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn container_with_tty_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "log container_with_tty";
            let name = "container_with_tty";

            let out = source_with(&[name], None, None).await;

            let docker = docker(None, None).unwrap();

            let id = container_with_optional_tty_log_n(1, name, None, message, &docker, true).await;
            let events = collect_n(out, 1).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                message.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn newly_started_vector_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Vector)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "9";
            let name = "vector_test_newly_started_namespaced";
            let label = "vector_test_label_newly_started";

            let out = source_with(&[name], None, Some(true)).await;

            let docker = docker(None, None).unwrap();

            let id = container_log_n(1, name, Some(label), message, &docker).await;
            let events = collect_n(out, 1).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);

            let log = events[0].as_log();
            let meta = log.metadata().value();
            assert_eq!(log.get(event_path!()).unwrap(), &value!(message));
            assert_eq!(
                meta.get(path!(DockerLogsConfig::NAME, CONTAINER)).unwrap(),
                &value!(id)
            );
            assert!(
                meta.get(path!(DockerLogsConfig::NAME, CREATED_AT))
                    .is_some()
            );
            assert_eq!(
                meta.get(path!(DockerLogsConfig::NAME, IMAGE)).unwrap(),
                &value!("busybox")
            );
            assert!(
                meta.get(path!(DockerLogsConfig::NAME, "labels", label))
                    .is_some()
            );
            assert_eq!(
                meta.get(path!(DockerLogsConfig::NAME, NAME)).unwrap(),
                &value!(name)
            );
            assert_eq!(
                meta.get(path!("vector", "source_type")).unwrap(),
                &value!(DockerLogsConfig::NAME)
            );
            assert!(
                meta.get(path!("vector", "ingest_timestamp"))
                    .unwrap()
                    .is_timestamp()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn newly_started_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "9";
            let name = "vector_test_newly_started";
            let label = "vector_test_label_newly_started";

            let out = source_with(&[name], None, None).await;

            let docker = docker(None, None).unwrap();

            let id = container_log_n(1, name, Some(label), message, &docker).await;
            let events = collect_n(out, 1).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            let log = events[0].as_log();
            assert_eq!(*log.get_message().unwrap(), message.into());
            assert_eq!(log[CONTAINER], id.into());
            assert!(log.get(vrl::event_path!(CREATED_AT)).is_some());
            assert_eq!(log[IMAGE], "busybox".into());
            assert!(
                log.get(&parse_target_path(&format!("label.{label}")).unwrap())
                    .is_some()
            );
            assert_eq!(events[0].as_log()[&NAME], name.into());
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                DockerLogsConfig::NAME.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn restart_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "10";
            let name = "vector_test_restart";

            let out = source_with(&[name], None, None).await;

            let docker = docker(None, None).unwrap();

            let id = container_log_n(2, name, None, message, &docker).await;
            let events = collect_n(out, 2).await;
            container_remove(&id, &docker).await;

            let definition = schema_definitions.unwrap();

            definition.assert_valid_for_event(&events[0]);
            let message_key = log_schema().message_key().unwrap().to_string();
            assert_eq!(events[0].as_log()[&message_key], message.into());
            definition.assert_valid_for_event(&events[1]);
            assert_eq!(events[1].as_log()[message_key], message.into());
        })
        .await;
    }

    #[tokio::test]
    async fn include_containers_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "11";
            let name0 = "vector_test_include_container_0";
            let name1 = "vector_test_include_container_1";

            let out = source_with(&[name1], None, None).await;

            let docker = docker(None, None).unwrap();

            let id0 = container_log_n(1, name0, None, "11", &docker).await;
            let id1 = container_log_n(1, name1, None, message, &docker).await;
            let events = collect_n(out, 1).await;
            container_remove(&id0, &docker).await;
            container_remove(&id1, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                message.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn exclude_containers_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let included0_message = "included 0";
            let included1_message = "included 1";

            let prefix = format!("vector_test_exclude_containers_{}", uuid::Uuid::new_v4());
            let included0 = format!("{prefix}_{}", "include0");
            let included1 = format!("{prefix}_{}", "include1");
            let excluded0 = format!("{prefix}_{}", "excluded0");

            let docker = docker(None, None).unwrap();

            let out = source_with_config(DockerLogsConfig {
                include_containers: Some(vec![prefix]),
                exclude_containers: Some(vec![excluded0.clone()]),
                ..DockerLogsConfig::default()
            })
            .await;

            let id0 = container_log_n(1, &excluded0, None, "excluded", &docker).await;
            let id1 = container_log_n(1, &included0, None, included0_message, &docker).await;
            let id2 = container_log_n(1, &included1, None, included1_message, &docker).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            let events = collect_ready(out);
            container_remove(&id0, &docker).await;
            container_remove(&id1, &docker).await;
            container_remove(&id2, &docker).await;

            let definition = schema_definitions.unwrap();
            let message_key = log_schema().message_key().unwrap().to_string();
            // Docker can replay logs around container discovery and reconnects. This test verifies
            // include/exclude filtering rather than exactly-once delivery.
            let messages = events
                .iter()
                .map(|event| {
                    definition.assert_valid_for_event(event);
                    event.as_log()[&message_key].to_str_lossy().unwrap()
                })
                .unique()
                .sorted()
                .collect_vec();

            assert_eq!(messages, vec![included0_message, included1_message]);
        })
        .await;
    }

    #[tokio::test]
    async fn include_labels_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "13";
            let name0 = "vector_test_include_labels_0";
            let name1 = "vector_test_include_labels_1";
            let label = "vector_test_include_label";

            let out = source_with(&[name0, name1], label, None).await;

            let docker = docker(None, None).unwrap();

            let id0 = container_log_n(1, name0, None, "13", &docker).await;
            let id1 = container_log_n(1, name1, Some(label), message, &docker).await;
            let events = collect_n(out, 1).await;
            container_remove(&id0, &docker).await;
            container_remove(&id1, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                message.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn currently_running_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "14";
            let name = "vector_test_currently_running";
            let label = "vector_test_label_currently_running";

            let docker = docker(None, None).unwrap();
            let id = running_container(name, Some(label), message, &docker).await;
            let out = source_with(&[name], None, None).await;

            let events = collect_n(out, 1).await;
            _ = container_kill(&id, &docker).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            let log = events[0].as_log();
            assert_eq!(*log.get_message().unwrap(), message.into());
            assert_eq!(log[CONTAINER], id.into());
            assert!(log.get(vrl::event_path!(CREATED_AT)).is_some());
            assert_eq!(log[IMAGE], "busybox".into());
            assert!(
                log.get(&parse_target_path(&format!("label.{label}")).unwrap())
                    .is_some()
            );
            assert_eq!(events[0].as_log()[&NAME], name.into());
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                DockerLogsConfig::NAME.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn include_image_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "15";
            let name = "vector_test_include_image";
            let config = DockerLogsConfig {
                include_containers: Some(vec![name.to_owned()]),
                include_images: Some(vec!["busybox".to_owned()]),
                ..DockerLogsConfig::default()
            };

            let out = source_with_config(config).await;

            let docker = docker(None, None).unwrap();

            let id = container_log_n(1, name, None, message, &docker).await;
            let events = collect_n(out, 1).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                message.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn not_include_image_legacy_namespace() {
        trace_init();

        // No assert_source_compliance here since we aren't including the image
        // no events are collected.

        let message = "16";
        let name = "vector_test_not_include_image";
        let config_ex = DockerLogsConfig {
            include_images: Some(vec!["some_image".to_owned()]),
            ..DockerLogsConfig::default()
        };

        let exclude_out = source_with_config(config_ex).await;

        let docker = docker(None, None).unwrap();

        let id = container_log_n(1, name, None, message, &docker).await;
        container_remove(&id, &docker).await;

        assert!(is_empty(exclude_out));
    }

    #[tokio::test]
    async fn not_include_running_image_legacy_namespace() {
        trace_init();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "17";
            let name = "vector_test_not_include_running_image";
            let config_ex = DockerLogsConfig {
                include_images: Some(vec!["some_image".to_owned()]),
                ..DockerLogsConfig::default()
            };
            let config_in = DockerLogsConfig {
                include_containers: Some(vec![name.to_owned()]),
                include_images: Some(vec!["busybox".to_owned()]),
                ..DockerLogsConfig::default()
            };

            let docker = docker(None, None).unwrap();

            let id = running_container(name, None, message, &docker).await;
            let exclude_out = source_with_config(config_ex).await;
            let include_out = source_with_config(config_in).await;

            _ = collect_n(include_out, 1).await;
            _ = container_kill(&id, &docker).await;
            container_remove(&id, &docker).await;

            assert!(is_empty(exclude_out));
        })
        .await;
    }

    #[tokio::test]
    async fn flat_labels_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let message = "18";
            let name = "vector_test_flat_labels";
            let label = "vector.test.label.flat.labels";

            let docker = docker(None, None).unwrap();
            let id = running_container(name, Some(label), message, &docker).await;
            let out = source_with(&[name], None, None).await;

            let events = collect_n(out, 1).await;
            _ = container_kill(&id, &docker).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            let log = events[0].as_log();
            assert_eq!(*log.get_message().unwrap(), message.into());
            assert_eq!(log[CONTAINER], id.into());
            assert!(log.get(vrl::event_path!(CREATED_AT)).is_some());
            assert_eq!(log[IMAGE], "busybox".into());
            assert!(
                log.get(event_path!("label"))
                    .unwrap()
                    .as_object()
                    .unwrap()
                    .get(label)
                    .is_some()
            );
            assert_eq!(events[0].as_log()[&NAME], name.into());
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                DockerLogsConfig::NAME.into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn log_longer_than_16kb_legacy_namespace() {
        trace_init();
        let schema_definitions = DockerLogsConfig::default()
            .outputs(LogNamespace::Legacy)
            .first()
            .unwrap()
            .schema_definition
            .clone();

        assert_source_compliance(&SOURCE_TAGS, async {
            let mut message = String::with_capacity(20 * 1024);
            for _ in 0..message.capacity() {
                message.push('0');
            }
            let name = "vector_test_log_longer_than_16kb";

            let out = source_with(&[name], None, None).await;

            let docker = docker(None, None).unwrap();

            let id = container_log_n(1, name, None, message.as_str(), &docker).await;
            let events = collect_n(out, 1).await;
            container_remove(&id, &docker).await;

            schema_definitions
                .unwrap()
                .assert_valid_for_event(&events[0]);
            let log = events[0].as_log();
            assert_eq!(*log.get_message().unwrap(), message.into());
        })
        .await;
    }

    #[tokio::test]
    async fn merge_multiline_vector_namespace() {
        assert_source_compliance(&SOURCE_TAGS, async {
            trace_init();
            let schema_definitions = DockerLogsConfig::default()
                .outputs(LogNamespace::Vector)
                .first()
                .unwrap()
                .schema_definition
                .clone()
                .unwrap();

            let emitted_messages = vec![
                "java.lang.Exception",
                "    at com.foo.bar(bar.java:123)",
                "    at com.foo.baz(baz.java:456)",
            ];
            let expected_messages = vec![concat!(
                "java.lang.Exception\n",
                "    at com.foo.bar(bar.java:123)\n",
                "    at com.foo.baz(baz.java:456)",
            )];
            let name = "vector_test_merge_multiline_namespaced";
            let config = DockerLogsConfig {
                include_containers: Some(vec![name.to_owned()]),
                include_images: Some(vec!["busybox".to_owned()]),
                multiline: Some(MultilineConfig {
                    start_pattern: "^[^\\s]".to_owned(),
                    condition_pattern: "^[\\s]+at".to_owned(),
                    mode: line_agg::Mode::ContinueThrough,
                    timeout_ms: Duration::from_millis(10),
                }),
                log_namespace: Some(true),
                ..DockerLogsConfig::default()
            };

            let out = source_with_config(config).await;

            let docker = docker(None, None).unwrap();

            let command = emitted_messages
                .into_iter()
                .map(|message| format!("echo {message:?}"))
                .join(" && ");

            let id = cmd_container(name, None, vec!["sh", "-c", &command], &docker, false).await;
            if let Err(error) = container_run(&id, &docker).await {
                container_remove(&id, &docker).await;
                panic!("Container failed to start with error: {error:?}");
            }
            let events = collect_n(out, expected_messages.len()).await;
            container_remove(&id, &docker).await;

            let actual_messages = events
                .into_iter()
                .map(|event| {
                    schema_definitions.assert_valid_for_event(&event);

                    event
                        .into_log()
                        .remove(vrl::event_path!())
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>();
            assert_eq!(actual_messages, expected_messages);
        })
        .await;
    }

    #[tokio::test]
    async fn merge_multiline_legacy_namespace() {
        assert_source_compliance(&SOURCE_TAGS, async {
            trace_init();
            let schema_definitions = DockerLogsConfig::default()
                .outputs(LogNamespace::Legacy)
                .first()
                .unwrap()
                .schema_definition
                .clone()
                .unwrap();

            let emitted_messages = vec![
                "java.lang.Exception",
                "    at com.foo.bar(bar.java:123)",
                "    at com.foo.baz(baz.java:456)",
            ];
            let expected_messages = vec![concat!(
                "java.lang.Exception\n",
                "    at com.foo.bar(bar.java:123)\n",
                "    at com.foo.baz(baz.java:456)",
            )];
            let name = "vector_test_merge_multiline";
            let config = DockerLogsConfig {
                include_containers: Some(vec![name.to_owned()]),
                include_images: Some(vec!["busybox".to_owned()]),
                multiline: Some(MultilineConfig {
                    start_pattern: "^[^\\s]".to_owned(),
                    condition_pattern: "^[\\s]+at".to_owned(),
                    mode: line_agg::Mode::ContinueThrough,
                    timeout_ms: Duration::from_millis(10),
                }),
                ..DockerLogsConfig::default()
            };

            let out = source_with_config(config).await;

            let docker = docker(None, None).unwrap();

            let command = emitted_messages
                .into_iter()
                .map(|message| format!("echo {message:?}"))
                .join(" && ");

            let id = cmd_container(name, None, vec!["sh", "-c", &command], &docker, false).await;
            if let Err(error) = container_run(&id, &docker).await {
                container_remove(&id, &docker).await;
                panic!("Container failed to start with error: {error:?}");
            }
            let events = collect_n(out, expected_messages.len()).await;
            container_remove(&id, &docker).await;

            let actual_messages = events
                .into_iter()
                .map(|event| {
                    schema_definitions.assert_valid_for_event(&event);

                    event
                        .into_log()
                        .remove(log_schema().message_key_target_path().unwrap())
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>();
            assert_eq!(actual_messages, expected_messages);
        })
        .await;
    }
}
