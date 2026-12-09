//! Binding the local listeners so that a restart survives the previous instance.
//!
//! "Restart WristRig" and the core updater start the new process before the old one has finished
//! exiting, so for a moment the old process still owns the ports. A listener that gives up on the first
//! `AddrInUse` leaves the new instance running with no way for its apps to reach it, so binding is
//! retried until the port is free.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::{TcpListener, UdpSocket};
use tracing::{info, warn};

const FIRST_RETRY: Duration = Duration::from_millis(150);
const MAX_RETRY: Duration = Duration::from_secs(2);

fn is_port_busy(err: &io::Error) -> bool {
    // Windows reports a port another process holds exclusively as WSAEACCES (PermissionDenied).
    matches!(err.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied)
}

async fn bind_retrying<T, F, Fut>(addr: SocketAddr, what: &str, mut bind: F) -> io::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut delay = FIRST_RETRY;
    let mut attempts: u32 = 0;
    loop {
        match bind().await {
            Ok(bound) => {
                if attempts > 0 {
                    info!(%addr, listener = what, attempts, "port became free; listener bound");
                }
                return Ok(bound);
            }
            Err(err) if is_port_busy(&err) => {
                // Say so once at the start and then about every ten seconds, not on every attempt.
                if attempts == 0 || delay == MAX_RETRY && attempts % 5 == 0 {
                    warn!(%addr, listener = what, error = %err, "port is still in use; retrying");
                }
                attempts += 1;
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RETRY);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Bind a TCP listener, waiting for the port if another process (usually the previous instance) holds it.
pub async fn bind_tcp(addr: SocketAddr, what: &str) -> io::Result<TcpListener> {
    bind_retrying(addr, what, || TcpListener::bind(addr)).await
}

/// Bind a UDP socket, waiting for the port if another process (usually the previous instance) holds it.
pub async fn bind_udp(addr: SocketAddr, what: &str) -> io::Result<UdpSocket> {
    bind_retrying(addr, what, || UdpSocket::bind(addr)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The restart race: the previous instance still owns the port when the new one starts.
    #[tokio::test]
    async fn listener_binds_once_the_previous_owner_lets_go() {
        let previous = std::net::TcpListener::bind("127.0.0.1:0").expect("previous instance");
        let addr = previous.local_addr().expect("addr");

        // Precondition: a plain bind fails while the old instance is alive.
        assert!(TcpListener::bind(addr).await.is_err());

        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(previous);
        });
        let listener = tokio::time::timeout(Duration::from_secs(10), bind_tcp(addr, "test"))
            .await
            .expect("bind must not hang once the port is free")
            .expect("bind");
        assert_eq!(listener.local_addr().expect("addr"), addr);
        release.await.expect("release task");
    }

    #[tokio::test]
    async fn udp_socket_binds_once_the_previous_owner_lets_go() {
        let previous = std::net::UdpSocket::bind("127.0.0.1:0").expect("previous instance");
        let addr = previous.local_addr().expect("addr");
        assert!(UdpSocket::bind(addr).await.is_err());

        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(previous);
        });
        let socket = tokio::time::timeout(Duration::from_secs(10), bind_udp(addr, "test"))
            .await
            .expect("bind must not hang once the port is free")
            .expect("bind");
        assert_eq!(socket.local_addr().expect("addr"), addr);
        release.await.expect("release task");
    }
}
