#[cfg(test)]
mod service;

#[cfg(test)]
mod tcp_edge_cases;

#[cfg(test)]
mod tcp_state_sync;

#[cfg(test)]
mod udp_edge_cases;

#[cfg(test)]
mod endpoint_error_handling;

#[cfg(test)]
mod configuration;

#[cfg(test)]
mod ombrac_service;

#[cfg(test)]
mod tcp_timeout;

#[cfg(test)]
mod auth_version;

#[cfg(test)]
mod udp_stress;

#[cfg(test)]
mod e2e_real_transport;

#[cfg(test)]
mod endpoint_http;

#[cfg(test)]
mod reconnect;

#[cfg(test)]
mod tls_modes;

#[cfg(test)]
mod drain_shutdown;

#[cfg(test)]
mod endpoint_socks;

#[cfg(test)]
mod zero_rtt;

#[cfg(test)]
mod network;

#[cfg(test)]
mod small_mtu;

#[cfg(test)]
mod strangers;

#[cfg(test)]
mod loopback;

/// A server whose clients may reach its loopback addresses, because that is
/// where the destinations of the tests are.
#[cfg(test)]
fn local_acceptor<T, A>(
    transport: T,
    authenticator: A,
) -> ombrac_server::connection::ConnectionAcceptor<T, A>
where
    T: ombrac_transport::Acceptor,
    A: ombrac_server::connection::Authenticator<T::Connection> + 'static,
{
    ombrac_server::connection::ConnectionAcceptor::with_config(
        transport,
        authenticator,
        std::sync::Arc::new(ombrac_server::ConnectionConfig {
            allow_loopback: Some(true),
            ..Default::default()
        }),
    )
}
