use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
};

use bincode::Options as _;
use tracing::warn;

use crate::{network::messages::Message, NonBlockingSocket};

const RECV_BUFFER_SIZE: usize = 4096;
/// A packet larger than this may be fragmented, so ideally we wouldn't send packets larger than
/// this.
/// Source: <https://stackoverflow.com/a/35697810/775982>
const IDEAL_MAX_UDP_PACKET_SIZE: usize = 508;

/// A simple non-blocking UDP socket to use with GGRS sessions.
///
/// [`UdpNonBlockingSocket::bind_to_port`] listens on `0.0.0.0`; use
/// [`UdpNonBlockingSocket::bind`] when a specific interface or IPv6 address is
/// required.
#[derive(Debug)]
pub struct UdpNonBlockingSocket {
    socket: UdpSocket,
    buffer: [u8; RECV_BUFFER_SIZE],
}

impl UdpNonBlockingSocket {
    /// Binds an UDP Socket to 0.0.0.0:port and set it to non-blocking mode.
    ///
    /// # Errors
    /// Returns an [`std::io::Error`] if the socket cannot be bound or set to non-blocking mode.
    pub fn bind_to_port(port: u16) -> Result<Self, std::io::Error> {
        Self::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
    }

    /// Binds a non-blocking UDP socket to a specific address.
    ///
    /// This supports IPv4 and IPv6 endpoints and lets a host choose a specific
    /// interface instead of the unspecified IPv4 address used by
    /// [`Self::bind_to_port`].
    ///
    /// # Errors
    /// Returns an [`std::io::Error`] if the socket cannot be bound or set to non-blocking mode.
    pub fn bind(address: SocketAddr) -> Result<Self, std::io::Error> {
        let socket = UdpSocket::bind(address)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            buffer: [0; RECV_BUFFER_SIZE],
        })
    }

    /// Returns the local address the socket is bound to.
    ///
    /// # Errors
    /// Returns an [`std::io::Error`] if the local address cannot be queried.
    pub fn local_addr(&self) -> Result<SocketAddr, std::io::Error> {
        self.socket.local_addr()
    }
}

impl NonBlockingSocket<SocketAddr> for UdpNonBlockingSocket {
    fn send_to(&mut self, msg: &Message, addr: &SocketAddr) {
        let buf = match bincode::serialize(msg) {
            Ok(buf) => buf,
            Err(err) => {
                warn!("Failed to serialize UDP packet to {addr}: {err}");
                return;
            }
        };

        // Overly large packets risk being fragmented, which can increase packet loss (any fragment
        // of a packet getting lost will cause the whole fragment to be lost), or increase latency
        // to be delayed (have to wait for all fragments to arrive).
        //
        // And if there's a large packet that's being sent, it's basically guaranteed that it's
        // because consuming code has submitted an input struct that is too large (and/or too large
        // a prediction window on too poor a connection, and/or the input struct did not delta
        // encode well). So we should let the user of ggrs know about that, so they can fix it by
        // reducing the size of their input struct.
        //
        // On the other hand, the occaisional large packet is kind of harmless - whether it gets
        // fragmented or not, the odds are that it will get through unless the connection is truly
        // horrible. So, we'll just log a warning.
        if buf.len() > IDEAL_MAX_UDP_PACKET_SIZE {
            warn!(
                "Sending UDP packet of size {} bytes, which is \
                larger than ideal ({IDEAL_MAX_UDP_PACKET_SIZE})",
                buf.len()
            );
        }

        if let Err(err) = self.socket.send_to(&buf, addr) {
            warn!("Failed to send UDP packet to {addr}: {err}");
        }
    }

    fn receive_all_messages(&mut self) -> Vec<(SocketAddr, Message)> {
        let mut received_messages = Vec::new();
        loop {
            match self.socket.recv_from(&mut self.buffer) {
                Ok((number_of_bytes, src_addr)) => {
                    assert!(number_of_bytes <= RECV_BUFFER_SIZE);
                    // Bound allocations: a malicious datagram can declare huge
                    // string/vector lengths before the payload is read.
                    let decoder = bincode::DefaultOptions::new()
                        .with_fixint_encoding()
                        .with_limit(RECV_BUFFER_SIZE as u64);
                    if let Ok(msg) = decoder.deserialize(&self.buffer[0..number_of_bytes]) {
                        received_messages.push((src_addr, msg));
                    }
                }
                // there are no more messages
                Err(ref err) if err.kind() == ErrorKind::WouldBlock => return received_messages,
                // datagram socket sometimes get this error as a result of calling the send_to method
                Err(ref err) if err.kind() == ErrorKind::ConnectionReset => {}
                // unexpected errors are logged and treated like WouldBlock — stop receiving
                Err(err) => {
                    warn!("Unexpected error receiving UDP packet: {err}");
                    return received_messages;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_accepts_an_explicit_address_and_reports_it() {
        let socket =
            UdpNonBlockingSocket::bind("127.0.0.1:0".parse().expect("address")).expect("bind");
        let local = socket.local_addr().expect("local address");
        assert_eq!(local.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_ne!(local.port(), 0);
    }
}
