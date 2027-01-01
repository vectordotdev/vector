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

/// Computes per-datagram deltas from the kernel's wrapping `u32` `SO_RXQ_OVFL` counter.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
pub(crate) struct RxqOvflTracker {
    last_total: Option<u32>,
}

#[cfg(any(target_os = "linux", test))]
impl RxqOvflTracker {
    pub(crate) const fn update(&mut self, cumulative_drops: u32) -> u32 {
        let Some(last) = self.last_total else {
            self.last_total = Some(cumulative_drops);
            return cumulative_drops;
        };
        let delta = cumulative_drops.wrapping_sub(last);
        // Reject stale out-of-order snapshots (more than half the u32 range ahead = behind).
        if delta == 0 || delta > i32::MAX as u32 {
            return 0;
        }
        self.last_total = Some(cumulative_drops);
        delta
    }
}

/// Wraps a [`UdpSocket`] to report Linux `SO_RXQ_OVFL` receive-buffer drops on each read.
///
/// Note: Linux attaches `SO_RXQ_OVFL` to the next received datagram, so drops from a burst
/// followed by silence are not observed until another datagram arrives.
#[derive(Debug)]
pub struct UdpSocketReceiver {
    socket: UdpSocket,
    #[cfg(target_os = "linux")]
    rxq_ovfl: RxqOvflTracker,
    #[cfg(target_os = "linux")]
    cmsg_buf: Vec<u8>,
}

impl UdpSocketReceiver {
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
            // Reserve space for both SO_RXQ_OVFL and a nanosecond timestamp on inherited sockets.
            #[cfg(target_os = "linux")]
            cmsg_buf: nix::cmsg_space!(u32, [i64; 2]),
        }
    }

    /// # Errors
    ///
    /// Returns any I/O error from the underlying socket receive call.
    pub async fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        #[cfg(target_os = "linux")]
        {
            use std::{io::IoSliceMut, os::fd::AsRawFd};

            use nix::sys::socket::{ControlMessageOwned, MsgFlags, SockaddrStorage, recvmsg};
            use tokio::io::Interest;
            use vector_lib::internal_event::emit;

            use crate::internal_events::{SocketMode, SocketPacketsDropped};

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

    fn assert_deltas(cases: &[(u32, u32)]) {
        let mut tracker = RxqOvflTracker::default();
        for &(snapshot, expected_delta) in cases {
            assert_eq!(tracker.update(snapshot), expected_delta);
        }
    }

    #[test]
    fn rxq_ovfl_tracker_computes_incremental_deltas() {
        assert_deltas(&[(0, 0), (5, 5), (5, 0), (12, 7)]);
    }

    #[test]
    fn rxq_ovfl_tracker_handles_u32_wraparound() {
        assert_deltas(&[(u32::MAX - 2, u32::MAX - 2), (3, 6)]);
    }

    #[test]
    fn rxq_ovfl_tracker_ignores_out_of_order_snapshots() {
        assert_deltas(&[(101, 101), (100, 0), (102, 1)]);
    }

    fn read_udp_dropped_packets_total(controller: &vector_lib::metrics::Controller) -> f64 {
        use vector_lib::event::metric::MetricValue;

        controller
            .capture_metrics()
            .into_iter()
            .filter(|m| {
                m.name() == "socket_dropped_packets_total"
                    && m.tag_value("mode").as_deref() == Some("udp")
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

        use crate::internal_events::{SocketMode, SocketPacketsDropped};

        crate::metrics::init_test();
        let controller = Controller::get().expect("metrics controller should be initialized");

        let before = read_udp_dropped_packets_total(controller);
        emit(SocketPacketsDropped {
            mode: SocketMode::Udp,
            count: 7,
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
        crate::net::set_receive_buffer_size(&socket, 4096).unwrap();

        let mut receiver = UdpSocketReceiver::new(socket);
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let payload = [b'x'; 1024];
        for _ in 0..2000 {
            _ = sender.send_to(&payload, addr).await;
        }

        let mut buf = [0u8; 2048];
        let (n, peer) = receiver.recv_from(&mut buf).await.unwrap();
        assert_eq!(n, payload.len());
        assert_eq!(peer, sender.local_addr().unwrap());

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

        // The kernel snapshots SO_RXQ_OVFL when a packet is enqueued, so send one more datagram
        // after draining the pre-overflow queue to receive the updated drop count.
        sender.send_to(&payload, addr).await.unwrap();
        let (n, peer) = receiver.recv_from(&mut buf).await.unwrap();
        assert_eq!(n, payload.len());
        assert_eq!(peer, sender.local_addr().unwrap());

        let after = read_udp_dropped_packets_total(controller);
        assert!(
            after > before,
            "expected socket_dropped_packets_total to increase (before={before}, after={after})"
        );
    }
}
