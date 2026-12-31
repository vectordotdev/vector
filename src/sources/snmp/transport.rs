//! The UDP transport used by SNMP sessions.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use snmp2::DatagramTransport;
use tokio::net::UdpSocket;

/// A connected UDP socket that counts the bytes it receives.
pub(super) struct CountingSocket {
    socket: UdpSocket,
    received_bytes: Arc<AtomicUsize>,
}

impl CountingSocket {
    /// Connects to `address`, and adds the size of every received datagram to `received_bytes`.
    pub(super) async fn connect(
        address: SocketAddr,
        received_bytes: Arc<AtomicUsize>,
    ) -> io::Result<Self> {
        let local: IpAddr = match address {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let socket = UdpSocket::bind((local, 0)).await?;
        socket.connect(address).await?;
        Ok(Self {
            socket,
            received_bytes,
        })
    }
}

impl DatagramTransport for CountingSocket {
    async fn send(&self, data: &[u8]) -> io::Result<usize> {
        self.socket.send(data).await
    }

    async fn recv(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let received = self.socket.recv(buffer).await?;
        self.received_bytes.fetch_add(received, Ordering::Relaxed);
        Ok(received)
    }
}
