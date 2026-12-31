use std::process::Command;

#[test]
fn executable_version_information() {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Diagnostics.FileVersionInfo]::GetVersionInfo($env:VECTOR_EXE) | ConvertTo-Json -Compress",
        ])
        .env("VECTOR_EXE", env!("CARGO_BIN_EXE_vector"))
        .output()
        .expect("Failed to read Windows executable version information");
    assert!(
        output.status.success(),
        "PowerShell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["FileVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["ProductVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["ProductName"], "Vector");
    assert_eq!(info["FileDescription"], env!("CARGO_PKG_DESCRIPTION"));
    assert_eq!(info["OriginalFilename"], "vector.exe");

    for (field, expected) in [
        ("MajorPart", env!("CARGO_PKG_VERSION_MAJOR")),
        ("MinorPart", env!("CARGO_PKG_VERSION_MINOR")),
        ("BuildPart", env!("CARGO_PKG_VERSION_PATCH")),
        ("PrivatePart", "0"),
    ] {
        let expected: u16 = expected.parse().unwrap();
        assert_eq!(info[format!("File{field}")], expected);
        assert_eq!(info[format!("Product{field}")], expected);
    }
}

mod service {
    use std::{
        ffi::OsString,
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::atomic::{AtomicU64, Ordering},
        thread,
        time::{Duration, Instant},
    };

    use indoc::formatdoc;
    use windows_service::{
        service::{
            Service, ServiceAccess, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
            ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
        },
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    const ERROR_SERVICE_NEVER_STARTED: u32 = 1077;
    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    const STATE_TIMEOUT: Duration = Duration::from_secs(30);
    const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

    static SERVICE_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestService {
        name: String,
        service: Service,
    }

    impl TestService {
        fn install(test_name: &str, launch_arguments: Vec<OsString>) -> Self {
            let id = SERVICE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let name = format!("vector_it_{test_name}_{pid}_{id}");

            let manager = ServiceManager::local_computer(
                None::<&str>,
                ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
            )
            .expect(
                "Failed to open Windows Service Control Manager (requires Administrator privileges)",
            );

            let info = ServiceInfo {
                name: OsString::from(&name),
                display_name: OsString::from(format!("Vector Integration Test ({name})")),
                service_type: ServiceType::OWN_PROCESS,
                start_type: ServiceStartType::OnDemand,
                error_control: ServiceErrorControl::Normal,
                executable_path: PathBuf::from(env!("CARGO_BIN_EXE_vector")),
                launch_arguments,
                dependencies: vec![],
                account_name: None,
                account_password: None,
            };

            let access = ServiceAccess::QUERY_STATUS
                | ServiceAccess::START
                | ServiceAccess::STOP
                | ServiceAccess::DELETE;
            let service = manager
                .create_service(&info, access)
                .unwrap_or_else(|error| panic!("Failed to create Windows service {name}: {error}"));

            Self { name, service }
        }

        fn start(&self) {
            self.service.start::<OsString>(&[]).unwrap_or_else(|error| {
                panic!("Failed to start Windows service {}: {error}", self.name)
            });
        }

        fn stop(&self) {
            _ = self.service.stop().unwrap_or_else(|error| {
                panic!("Failed to stop Windows service {}: {error}", self.name)
            });
        }

        fn wait_for_status<F>(
            &self,
            timeout: Duration,
            description: &str,
            predicate: F,
        ) -> ServiceStatus
        where
            F: Fn(&ServiceStatus) -> bool,
        {
            let deadline = Instant::now() + timeout;

            loop {
                let status = self.service.query_status().unwrap_or_else(|error| {
                    panic!("Failed to query Windows service {}: {error}", self.name)
                });
                if predicate(&status) {
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "Timed out after {timeout:?} waiting for Windows service {} ({description}); last status: {status:?}",
                    self.name
                );
                thread::sleep(POLL_INTERVAL);
            }
        }
    }

    impl Drop for TestService {
        fn drop(&mut self) {
            if let Ok(mut status) = self.service.query_status() {
                if status.current_state == ServiceState::Running {
                    _ = self.service.stop();
                    let deadline = Instant::now() + CLEANUP_TIMEOUT;
                    while status.current_state != ServiceState::Stopped && Instant::now() < deadline
                    {
                        thread::sleep(POLL_INTERVAL);
                        let Ok(next) = self.service.query_status() else {
                            break;
                        };
                        status = next;
                    }
                }

                // If the service is still stuck (for example in START_PENDING or STOP_PENDING),
                // terminate the process so DeleteService can remove the entry. `windows-service`
                // 0.8.x only populates `process_id` for `ServiceState::Running`, so fall back to
                // filtering by service name for pending states.
                if status.current_state != ServiceState::Stopped {
                    if let Some(pid) = status.process_id
                        && pid != 0
                    {
                        _ = Command::new("taskkill.exe")
                            .args(["/F", "/PID", &pid.to_string()])
                            .status();
                    } else {
                        _ = Command::new("taskkill.exe")
                            .args(["/F", "/FI", &format!("SERVICES eq {}", self.name)])
                            .status();
                    }
                }
            }

            _ = self.service.delete();
        }
    }

    fn write_config(dir: &Path, file_name: &str, content: &str) -> PathBuf {
        let path = dir.join(file_name);
        fs::write(&path, content).expect("Failed to write test config file");
        path
    }

    fn valid_config(data_dir: &Path) -> String {
        let data_dir =
            serde_json::to_string(&data_dir.to_string_lossy()).expect("Failed to serialize path");
        formatdoc! {r#"
            data_dir: {data_dir}
            sources:
              in:
                type: demo_logs
                format: shuffle
                lines: ["hello"]
                interval: 1.0
            sinks:
              out:
                type: blackhole
                inputs: ["in"]
        "#}
    }

    #[test]
    #[ignore = "requires Windows Administrator privileges (Service Control Manager)"]
    fn invalid_config_reports_stopped_with_config_exit_code() {
        let temp_dir = crate::create_directory();
        let config_path = write_config(temp_dir.path(), "invalid.yaml", "broken: [\n");

        let service = TestService::install(
            "invalid_config",
            vec![OsString::from("--config"), config_path.into_os_string()],
        );
        service.start();

        let status = service.wait_for_status(STATE_TIMEOUT, "Stopped after invalid config", |s| {
            s.current_state == ServiceState::Stopped
                && s.exit_code != ServiceExitCode::Win32(ERROR_SERVICE_NEVER_STARTED)
        });

        assert_eq!(status.current_state, ServiceState::Stopped);
        assert_eq!(
            status.exit_code,
            ServiceExitCode::ServiceSpecific(exitcode::CONFIG.unsigned_abs())
        );
    }

    #[test]
    #[ignore = "requires Windows Administrator privileges (Service Control Manager)"]
    fn validate_subcommand_reports_stopped_without_error() {
        let temp_dir = crate::create_directory();
        let data_dir = temp_dir.path().join("data");
        fs::create_dir(&data_dir).expect("Failed to create data directory");
        let config_path = write_config(temp_dir.path(), "valid.yaml", &valid_config(&data_dir));

        let service = TestService::install(
            "validate_ok",
            vec![
                OsString::from("validate"),
                OsString::from("--no-environment"),
                config_path.into_os_string(),
            ],
        );
        service.start();

        let status =
            service.wait_for_status(STATE_TIMEOUT, "Stopped after validate subcommand", |s| {
                s.current_state == ServiceState::Stopped
                    && s.exit_code != ServiceExitCode::Win32(ERROR_SERVICE_NEVER_STARTED)
            });

        assert_eq!(status.current_state, ServiceState::Stopped);
        assert_eq!(status.exit_code, ServiceExitCode::NO_ERROR);
    }

    #[test]
    #[ignore = "requires Windows Administrator privileges (Service Control Manager)"]
    fn valid_config_starts_and_stops_cleanly() {
        let temp_dir = crate::create_directory();
        let data_dir = temp_dir.path().join("data");
        fs::create_dir(&data_dir).expect("Failed to create data directory");
        let config_path = write_config(temp_dir.path(), "valid.yaml", &valid_config(&data_dir));

        let service = TestService::install(
            "valid_run",
            vec![OsString::from("--config"), config_path.into_os_string()],
        );
        service.start();

        let running = service.wait_for_status(STATE_TIMEOUT, "Running", |s| {
            assert!(
                s.current_state != ServiceState::Stopped
                    || s.exit_code == ServiceExitCode::Win32(ERROR_SERVICE_NEVER_STARTED),
                "Windows service stopped unexpectedly before reaching Running: {s:?}"
            );
            s.current_state == ServiceState::Running
        });
        assert_eq!(running.current_state, ServiceState::Running);

        service.stop();

        let stopped = service.wait_for_status(STATE_TIMEOUT, "Stopped after stop request", |s| {
            s.current_state == ServiceState::Stopped
        });
        assert_eq!(stopped.current_state, ServiceState::Stopped);
        assert_eq!(stopped.exit_code, ServiceExitCode::NO_ERROR);
    }

    #[test]
    #[ignore = "requires Windows Administrator privileges (Service Control Manager)"]
    fn stop_reports_stop_pending_with_wait_hint() {
        const GRACEFUL_SHUTDOWN_LIMIT_SECS: u64 = 15;

        let temp_dir = crate::create_directory();
        let data_dir = temp_dir.path().join("data");
        fs::create_dir(&data_dir).expect("Failed to create data directory");

        let data_dir_json =
            serde_json::to_string(&data_dir.to_string_lossy()).expect("Failed to serialize path");
        let slow_shutdown_config = formatdoc! {r#"
            data_dir: {data_dir_json}
            sources:
              in:
                type: demo_logs
                format: shuffle
                lines: ["hello"]
                interval: 0.01
            sinks:
              out:
                type: blackhole
                inputs: ["in"]
                rate: 1
                buffer:
                  max_events: 3
        "#};
        let config_path = write_config(temp_dir.path(), "slow_stop.yaml", &slow_shutdown_config);

        let service = TestService::install(
            "stop_pending",
            vec![
                OsString::from("--graceful-shutdown-limit-secs"),
                OsString::from(GRACEFUL_SHUTDOWN_LIMIT_SECS.to_string()),
                OsString::from("--config"),
                config_path.into_os_string(),
            ],
        );
        service.start();

        let running = service.wait_for_status(STATE_TIMEOUT, "Running", |s| {
            assert!(
                s.current_state != ServiceState::Stopped
                    || s.exit_code == ServiceExitCode::Win32(ERROR_SERVICE_NEVER_STARTED),
                "Windows service stopped unexpectedly before reaching Running: {s:?}"
            );
            s.current_state == ServiceState::Running
        });
        assert_eq!(running.current_state, ServiceState::Running);

        // Give demo_logs a moment to fill the small blackhole buffer so shutdown
        // has buffered events to drain at 1 event/sec.
        thread::sleep(Duration::from_millis(250));

        service.stop();

        let stop_pending = service.wait_for_status(STATE_TIMEOUT, "StopPending", |s| {
            assert!(
                s.current_state != ServiceState::Stopped,
                "Windows service transitioned directly to Stopped without reporting StopPending: {s:?}"
            );
            s.current_state == ServiceState::StopPending
        });
        assert_eq!(stop_pending.current_state, ServiceState::StopPending);
        assert_eq!(
            stop_pending.controls_accepted,
            ServiceControlAccept::empty()
        );
        assert_eq!(stop_pending.checkpoint, 1);
        assert_eq!(
            stop_pending.wait_hint,
            Duration::from_secs(GRACEFUL_SHUTDOWN_LIMIT_SECS)
        );

        let stopped = service.wait_for_status(STATE_TIMEOUT, "Stopped after StopPending", |s| {
            s.current_state == ServiceState::Stopped
        });
        assert_eq!(stopped.current_state, ServiceState::Stopped);
        assert_eq!(stopped.exit_code, ServiceExitCode::NO_ERROR);
    }
}
