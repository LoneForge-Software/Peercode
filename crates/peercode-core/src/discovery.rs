//! LAN discovery via mDNS (spec §5.1): the host publishes
//! `_peercode._udp.local.` with the TXT records `{room, node, host_name,
//! version}`; the guest resolves the iroh NodeId of the host via mDNS then
//! dials directly (QUIC connectivity + IP address resolved by mDNS).
//! The TXT records do not publish an explicit IP address (spec §10): the IP
//! is obtained by resolving the addresses of the service.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::Serialize;

use crate::error::{CoreError, Result};
use crate::PROTOCOL_VERSION;

/// mDNS service type (spec §5.1).
pub const MDNS_SERVICE_TYPE: &str = "_peercode._udp.local.";

/// A session discovered on the LAN.
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredSession {
    /// room_id in hexadecimal (TXT `room`).
    pub room_id: String,
    /// iroh NodeId of the host in hexadecimal (TXT `node`, 64 characters).
    pub node_id: String,
    /// Host name of the host (TXT `host_name`).
    pub host_name: String,
    /// Listening port of the host.
    pub port: u16,
    /// Resolved IP address.
    pub ip: String,
}

/// Publishes a session on the LAN. Keep the returned daemon alive as long as
/// the session is active; call [`unregister`] to stop.
/// `node_id_hex`: iroh NodeId of the host (64 hex characters), published
/// in the TXT `node` to allow direct dialing by guests on the LAN.
pub fn register(
    room_id_hex: &str,
    host_name: &str,
    port: u16,
    node_id_hex: &str,
) -> Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new().map_err(|e| CoreError::Mdns(e.to_string()))?;
    let instance = instance_name(room_id_hex);
    let host = format!(
        "{}.local.",
        host_name.trim_end_matches('.').trim_end_matches(".local")
    );
    let mut props = HashMap::new();
    props.insert("room".to_string(), room_id_hex.to_string());
    props.insert("node".to_string(), node_id_hex.to_string());
    props.insert("host_name".to_string(), host_name.to_string());
    props.insert("version".to_string(), PROTOCOL_VERSION.to_string());
    let svc = ServiceInfo::new(MDNS_SERVICE_TYPE, &instance, &host, (), port, Some(props))
        .map_err(|e| CoreError::Mdns(e.to_string()))?
        .enable_addr_auto();
    daemon
        .register(svc)
        .map_err(|e| CoreError::Mdns(e.to_string()))?;
    Ok(daemon)
}

/// Stops the publication of a session.
pub fn unregister(daemon: &ServiceDaemon, room_id_hex: &str) {
    let full = format!("{}.{MDNS_SERVICE_TYPE}", instance_name(room_id_hex));
    let _ = daemon.unregister(&full);
}

/// Scans the LAN for `timeout_ms` and returns the PeerCode sessions
/// discovered (resolved: room, node, host_name, port, ip).
pub fn browse(timeout_ms: u64) -> Result<Vec<DiscoveredSession>> {
    let daemon = ServiceDaemon::new().map_err(|e| CoreError::Mdns(e.to_string()))?;
    let receiver = daemon
        .browse(MDNS_SERVICE_TYPE)
        .map_err(|e| CoreError::Mdns(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut out: Vec<DiscoveredSession> = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let room = info
                    .get_property_val_str("room")
                    .unwrap_or_default()
                    .to_string();
                let host_name = info
                    .get_property_val_str("host_name")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| info.host.clone());
                let node_id = info
                    .get_property_val_str("node")
                    .unwrap_or_default()
                    .to_string();
                let port = info.get_port();
                if let Some(ip) = info.get_addresses_v4().into_iter().next() {
                    out.push(DiscoveredSession {
                        room_id: room,
                        node_id,
                        host_name,
                        port,
                        ip: ip.to_string(),
                    });
                }
            }
            Ok(ServiceEvent::SearchStopped(_)) => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(MDNS_SERVICE_TYPE);
    Ok(out)
}

/// Searches the LAN for the session whose NodeId matches `node_hex`
/// (64 characters) and returns `(ip, port)` to build the EndpointAddr.
pub fn resolve_host_by_node(node_hex: &str, timeout_ms: u64) -> Result<Option<(String, u16)>> {
    let target = node_hex.trim().to_lowercase();
    for session in browse(timeout_ms)? {
        if session.node_id.trim().to_lowercase() == target {
            return Ok(Some((session.ip, session.port)));
        }
    }
    Ok(None)
}

/// mDNS instance name: `peercode-<room_hex>`.
fn instance_name(room_id_hex: &str) -> String {
    format!("peercode-{}", room_id_hex.to_lowercase())
}

/// Builds the full invite QR code URL (spec §5.1):
/// `peercode://join?node=…&ip=…&port=…&room=…&secret=…`.
pub fn qr_join_url(
    node_id_hex: &str,
    ip: &str,
    port: u16,
    room_id_hex: &str,
    room_secret_hex: &str,
) -> String {
    format!(
        "peercode://join?node={node_id_hex}&ip={ip}&port={port}&room={room_id_hex}&secret={room_secret_hex}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_url_contains_connectable_payload() {
        let url = qr_join_url(
            &"ab".repeat(32),
            "192.168.1.10",
            7777,
            &"cd".repeat(16),
            &"ef".repeat(32),
        );
        let (payload, ip) = crate::protocol::FullInvitePayload::from_qr_url(&url).expect("parsing");
        assert_eq!(payload.port, 7777);
        assert_eq!(ip.map(|i| i.to_string()).as_deref(), Some("192.168.1.10"));
    }
}
