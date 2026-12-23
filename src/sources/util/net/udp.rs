use std::{io, net::SocketAddr};

use listenfd::ListenFd;
use tokio::net::UdpSocket;

use super::SocketListenAddr;

///
/// # Errors
///
/// Returns an error if the address cannot be bound or the inherited socket cannot be configured.
/// Binds a UDP socket to the listen address.
pub async fn try_bind_udp_socket(
    addr: SocketListenAddr,
    mut listenfd: ListenFd,
) -> io::Result<UdpSocket> {
    match addr {
        SocketListenAddr::SocketAddr(addr) => UdpSocket::bind(&addr).await,
        SocketListenAddr::SystemdFd(offset) => match listenfd.take_udp_socket(offset)? {
            Some(socket) => {
                socket.set_nonblocking(true)?;
                UdpSocket::from_std(socket)
            }
            None => Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "systemd fd already consumed",
            )),
        },
    }
}

/// Tracks the kernel's cumulative `SO_RXQ_OVFL` counter (`u32`, wrapping) and yields the
/// incremental number of packets dropped since the previous observation.
#[derive(Debug, Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct RxqOvflTracker {
    last_total: u32,
}

impl RxqOvflTracker {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) const fn update(&mut self, cumulative_drops: u32) -> u32 {
        let delta = cumulative_drops.wrapping_sub(self.last_total);
        self.last_total = cumulative_drops;
        delta
    }
}

/// Wraps a bound [`UdpSocket`] to report kernel receive-buffer packet drops (`SO_RXQ_OVFL`) on
/// Linux while delegating directly to [`UdpSocket::recv_from`] on other platforms.
#[derive(Debug)]
pub struct UdpSocketReceiver {
    socket: UdpSocket,
    #[cfg(target_os = "linux")]
    rxq_ovfl: RxqOvflTracker,
    #[cfg(target_os = "linux")]
    cmsg_buf: Vec<u8>,
}

impl UdpSocketReceiver {
    /// Wraps `socket` and enables `SO_RXQ_OVFL` reporting on Linux.
    ///
    /// Failure to enable `SO_RXQ_OVFL` is logged as a warning and does not prevent receiving
    /// datagrams.
    #[must_use]
    #[cfg_attr(
        not(target_os = "linux"),
        expect(clippy::missing_const_for_fn, reason = "Calls setsockopt on Linux")
    )]
    pub fn new(socket: UdpSocket) -> Self {
        #[cfg(target_os = "linux")]
        if let Err(error) =
            nix::sys::socket::setsockopt(&socket, nix::sys::socket::sockopt::RxqOvfl, &1)
        {
            warn!(
                message = "Failed enabling SO_RXQ_OVFL on UDP socket; kernel packet drops will not be reported.",
                %error,
            );
        }

        Self {
            socket,
            #[cfg(target_os = "linux")]
            rxq_ovfl: RxqOvflTracker::default(),
            #[cfg(target_os = "linux")]
            cmsg_buf: nix::cmsg_space!(u32),
        }
    }

    /// Receives a single datagram into `buf` and returns its byte length and peer address.
    ///
    /// On Linux, any receive-buffer packet drops reported via `SO_RXQ_OVFL` on this datagram are
    /// emitted as a [`crate::internal_events::SocketPacketsDropped`] internal event.
    ///
    /// # Errors
    ///
    /// Returns any I/O error reported by the underlying socket receive call.
    pub async fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        #[cfg(target_os = "linux")]
        {
            use std::{io::IoSliceMut, os::fd::AsRawFd};

            use nix::sys::socket::{ControlMessageOwned, MsgFlags, SockaddrStorage, recvmsg};
            use tokio::io::Interest;
            use vector_lib::internal_event::emit;

            use crate::internal_events::{
                RECEIVE_BUFFER_OVERFLOW, SocketMode, SocketPacketsDropped,
            };

            let fd = self.socket.as_raw_fd();
            let cmsg_buf = &mut self.cmsg_buf;
            let (byte_size, address, rxq_ovfl) = self
                .socket
                .async_io(Interest::READABLE, || {
                    let mut iov = [IoSliceMut::new(buf)];
                    let msg = recvmsg::<SockaddrStorage>(
                        fd,
                        &mut iov,
                        Some(cmsg_buf.as_mut_slice()),
                        MsgFlags::empty(),
                    )
                    .map_err(io::Error::from)?;

                    let address =
                        msg.address
                            .and_then(sockaddr_storage_to_std)
                            .ok_or_else(|| {
                                io::Error::other("Missing peer address on received UDP datagram.")
                            })?;

                    let mut dropped_total = None;
                    if let Ok(cmsgs) = msg.cmsgs() {
                        for cmsg in cmsgs {
                            if let ControlMessageOwned::RxqOvfl(total) = cmsg {
                                dropped_total = Some(total);
                            }
                        }
                    }

                    Ok((msg.bytes, address, dropped_total))
                })
                .await?;

            if let Some(total) = rxq_ovfl {
                let delta = self.rxq_ovfl.update(total);
                if delta > 0 {
                    emit(SocketPacketsDropped {
                        mode: SocketMode::Udp,
                        count: u64::from(delta),
                        reason: RECEIVE_BUFFER_OVERFLOW,
                    });
                }
            }

            Ok((byte_size, address))
        }

        #[cfg(not(target_os = "linux"))]
        {
            self.socket.recv_from(buf).await
        }
    }
}

#[cfg(target_os = "linux")]
fn sockaddr_storage_to_std(addr: nix::sys::socket::SockaddrStorage) -> Option<SocketAddr> {
    if let Some(v4) = addr.as_sockaddr_in() {
        return Some(SocketAddr::V4((*v4).into()));
    }
    if let Some(v6) = addr.as_sockaddr_in6() {
        return Some(SocketAddr::V6((*v6).into()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rxq_ovfl_tracker_computes_incremental_deltas() {
        let mut tracker = RxqOvflTracker::default();
        assert_eq!(tracker.update(0), 0);
        assert_eq!(tracker.update(5), 5);
        assert_eq!(tracker.update(5), 0);
        assert_eq!(tracker.update(12), 7);
    }

    #[test]
    fn rxq_ovfl_tracker_handles_u32_wraparound() {
        let mut tracker = RxqOvflTracker::default();
        assert_eq!(tracker.update(u32::MAX - 2), u32::MAX - 2);
        assert_eq!(tracker.update(3), 6);
    }

    fn read_udp_dropped_packets_total(controller: &vector_lib::metrics::Controller) -> f64 {
        use vector_lib::event::metric::MetricValue;

        controller
            .capture_metrics()
            .into_iter()
            .filter(|m| {
                m.name() == "socket_dropped_packets_total"
                    && m.tag_value("mode").as_deref() == Some("udp")
                    && m.tag_value("reason").as_deref() == Some("receive_buffer_overflow")
            })
            .filter_map(|m| match m.value() {
                MetricValue::Counter { value } => Some(*value),
                _ => None,
            })
            .sum()
    }

    #[test]
    fn socket_packets_dropped_emits_counter_with_expected_tags() {
        use vector_lib::{internal_event::emit, metrics::Controller};

        use crate::internal_events::{RECEIVE_BUFFER_OVERFLOW, SocketMode, SocketPacketsDropped};

        crate::metrics::init_test();
        let controller = Controller::get().expect("metrics controller should be initialized");

        let before = read_udp_dropped_packets_total(controller);
        emit(SocketPacketsDropped {
            mode: SocketMode::Udp,
            count: 7,
            reason: RECEIVE_BUFFER_OVERFLOW,
        });
        assert_eq!(read_udp_dropped_packets_total(controller) - before, 7.0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn udp_socket_receiver_emits_dropped_packets_metric_on_overflow() {
        use vector_lib::metrics::Controller;

        crate::metrics::init_test();
        let controller = Controller::get().expect("metrics controller should be initialized");
        let before = read_udp_dropped_packets_total(controller);

        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        // Set a minimal receive buffer so a burst of datagrams reliably overflows the kernel queue.
        crate::net::set_receive_buffer_size(&socket, 4096).unwrap();

        let mut receiver = UdpSocketReceiver::new(socket);
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // Flood the receive buffer before reading so the kernel drops packets.
        let payload = [b'x'; 1024];
        for _ in 0..2000 {
            let _ = sender.send_to(&payload, addr).await;
        }

        // Read datagrams until at least one arrives after the overflow.
        let mut buf = [0u8; 2048];
        let (n, peer) = receiver.recv_from(&mut buf).await.unwrap();
        assert_eq!(n, payload.len());
        assert_eq!(peer, sender.local_addr().unwrap());

        // Drain a few more in case the first queued datagram predated the overflow.
        for _ in 0..32 {
            match tokio::time::timeout(
                std::time::Duration::from_millis(50),
                receiver.recv_from(&mut buf),
            )
            .await
            {
                Ok(Ok(_)) => {}
                _ => break,
            }
        }

        let after = read_udp_dropped_packets_total(controller);
        assert!(
            after > before,
            "expected socket_dropped_packets_total to increase (before={before}, after={after})"
        );
    }
}
