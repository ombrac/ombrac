#[cfg(feature = "endpoint-http")]
pub mod http;
#[cfg(feature = "endpoint-socks")]
pub mod socks;
#[cfg(feature = "endpoint-tun")]
pub mod tun;

/// Waits after a failed `accept`.
///
/// Without free file descriptors the next call fails right away as well, and
/// would keep doing so until another connection ends.
#[cfg(any(feature = "endpoint-http", feature = "endpoint-socks"))]
async fn pause_after_accept_error() {
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
}
