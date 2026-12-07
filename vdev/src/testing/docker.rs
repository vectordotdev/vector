use std::{
    env,
    ffi::{OsStr, OsString},
    path::PathBuf,
    process::{Command, Stdio},
    sync::LazyLock,
};

/// Environment variable that overrides the detected socket path.
const SOCKET_ENV_VAR: &str = "DOCKER_SOCKET";

/// The conventional Docker socket location.
const DEFAULT_SOCKET: &str = "/var/run/docker.sock";

pub static CONTAINER_TOOL: LazyLock<OsString> =
    LazyLock::new(|| env::var_os("CONTAINER_TOOL").unwrap_or_else(detect_container_tool));

/// Path to the container runtime socket used as a bind-mount source.
///
/// The daemon resolves bind-mount sources in its own filesystem. On non-Linux hosts,
/// `DOCKER_HOST` commonly points at a local socket forwarding to a VM, so use the
/// conventional daemon-side path instead. On Linux, preserve Unix `DOCKER_HOST` paths
/// for local and rootless daemons. Set `DOCKER_SOCKET` for other socket locations,
/// including VM-backed Linux runtimes.
pub(super) static DOCKER_SOCKET: LazyLock<PathBuf> = LazyLock::new(|| {
    let socket_override = env::var_os(SOCKET_ENV_VAR);
    let docker_host = env::var("DOCKER_HOST").ok();
    docker_socket(socket_override.as_deref(), docker_host.as_deref())
});

pub fn docker_command<I: AsRef<OsStr>>(args: impl IntoIterator<Item = I>) -> Command {
    let mut command = Command::new(&*CONTAINER_TOOL);
    command.args(args);
    command
}

fn detect_container_tool() -> OsString {
    for tool in ["docker", "podman"] {
        if Command::new(tool)
            .arg("version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .and_then(|mut child| child.wait())
            .is_ok_and(|status| status.success())
        {
            return OsString::from(String::from(tool));
        }
    }
    fatal!("No container tool could be detected.");
}

fn docker_socket(socket_override: Option<&OsStr>, docker_host: Option<&str>) -> PathBuf {
    if let Some(socket) = socket_override {
        return socket.into();
    }
    if cfg!(target_os = "linux")
        && let Some(socket) = docker_host.and_then(|host| host.strip_prefix("unix://"))
    {
        return socket.into();
    }
    DEFAULT_SOCKET.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_the_conventional_socket() {
        assert_eq!(docker_socket(None, None), PathBuf::from(DEFAULT_SOCKET));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uses_unix_docker_host_on_linux() {
        assert_eq!(
            docker_socket(None, Some("unix:///run/user/1000/docker.sock")),
            PathBuf::from("/run/user/1000/docker.sock")
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn ignores_unix_docker_host_on_non_linux() {
        assert_eq!(
            docker_socket(
                None,
                Some("unix:///Users/vector/.colima/default/docker.sock")
            ),
            PathBuf::from(DEFAULT_SOCKET)
        );
    }

    #[test]
    fn ignores_non_unix_docker_host() {
        for host in ["tcp://127.0.0.1:2375", "ssh://vector@example.com", ""] {
            assert_eq!(
                docker_socket(None, Some(host)),
                PathBuf::from(DEFAULT_SOCKET)
            );
        }
    }

    #[test]
    fn prefers_the_socket_override() {
        assert_eq!(
            docker_socket(
                Some(OsStr::new("/custom/docker.sock")),
                Some("unix:///run/docker.sock"),
            ),
            PathBuf::from("/custom/docker.sock")
        );
    }
}
