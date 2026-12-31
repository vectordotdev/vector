use std::io;

use listenfd::ListenFd;
use tokio::net::UdpSocket;

use super::{SocketListenAddr, shared_listenfd};

fn take_systemd_udp_socket(offset: usize, listenfd: &mut ListenFd) -> io::Result<UdpSocket> {
    match listenfd.take_udp_socket(offset)? {
        Some(socket) => {
            socket.set_nonblocking(true)?;
            UdpSocket::from_std(socket)
        }
        None => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "systemd fd already consumed",
        )),
    }
}

/// Binds a UDP socket to the listen address.
///
/// # Errors
///
/// Returns an error if the address cannot be bound or the inherited socket cannot be configured.
pub async fn try_bind_udp_socket(addr: SocketListenAddr) -> io::Result<UdpSocket> {
    match addr {
        SocketListenAddr::SocketAddr(addr) => UdpSocket::bind(&addr).await,
        SocketListenAddr::SystemdFd(offset) => {
            let mut listenfd = shared_listenfd()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            take_systemd_udp_socket(offset, &mut listenfd)
        }
    }
}
