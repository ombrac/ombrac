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
