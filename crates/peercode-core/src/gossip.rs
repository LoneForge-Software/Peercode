//! iroh network node: QUIC, hole-punching, companion mDNS and gossip of
//! Yjs updates (spec §2, §5, §9).
//!
//! - Application ALPN `peercode/v1`: Hello/Welcome handshake (postcard).
//! - Gossip ALPN (iroh_gossip::ALPN): relayed to the iroh-gossip actor, which
//!   requires calling `handle_connection` on incoming connections.
//! - Gossip topic: `SHA-256("peercode/v1/" + room_id)` (spec §5.3).
//! - Mesh ≤ 15 peers; beyond that, hub-and-spoke (election of the smallest
//!   NodeId, spec §9.2).
//! - iroh preset: `Empty` by default (zero telemetry, spec §10);
//!   `N0` optional for Internet connectivity via n0 relays.
//!
//! iroh API 1.7 / iroh-gossip 0.103 (root re-exports, net feature default).

use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use iroh_gossip::{Event, Gossip, GossipSender, GossipTopic, TopicId};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{CoreError, Result};
use crate::protocol::{DataMessage, HandshakeMessage, Hello, RejectReason, Welcome};
use crate::{ALPN, GOSSIP_TOPIC_PREFIX, PROTOCOL_VERSION};

/// Maximum size of gossip messages: Yjs updates often exceed 4 KiB, so the
/// limit is raised to 4 MiB (all nodes must share the same value, otherwise
/// messages beyond the limit are silently ignored by peers).
pub const GOSSIP_MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// Maximum size of a handshake message.
pub const HANDSHAKE_MAX_FRAME: usize = 32 * 1024 * 1024;

/// Computes the gossip topic of a room: `SHA-256(peercode/v1/<room_id>)`.
pub fn topic_id(room_id: &[u8; 16]) -> TopicId {
    let mut hasher = Sha256::new();
    hasher.update(GOSSIP_TOPIC_PREFIX.as_bytes());
    hasher.update(room_id);
    let hash: [u8; 32] = hasher.finalize().into();
    TopicId::from_bytes(hash)
}

/// PeerCode network node: iroh endpoint + gossip actor.
pub struct PeerNetwork {
    endpoint: Endpoint,
    gossip: Gossip,
    secret_key: SecretKey,
}

impl PeerNetwork {
    /// Creates and binds an iroh endpoint. With `use_n0_relay = false`
    /// (default), no outgoing requests outside the P2P network (spec §10
    /// "Zero telemetry"): `Minimal` preset (mandatory TLS provider, no
    /// relay nor DNS resolution), LAN / direct connectivity only.
    pub async fn new(secret_key: Option<SecretKey>, use_n0_relay: bool) -> Result<Self> {
        let secret_key = secret_key.unwrap_or_else(SecretKey::generate);
        let builder = if use_n0_relay {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal)
        };
        let endpoint = builder
            .alpns(vec![ALPN.to_vec(), iroh_gossip::ALPN.to_vec()])
            .secret_key(secret_key.clone())
            .bind()
            .await
            .map_err(|e| CoreError::Network(format!("bind: {e}")))?;
        let gossip = Gossip::builder()
            .max_message_size(GOSSIP_MAX_MESSAGE_SIZE)
            .spawn(endpoint.clone());
        Ok(Self {
            endpoint,
            gossip,
            secret_key,
        })
    }

    /// Public identifier of this node (iroh EndpointId, = public key).
    pub fn node_id(&self) -> iroh::EndpointId {
        self.endpoint.id()
    }

    /// Raw NodeId (32 bytes).
    pub fn node_id_bytes(&self) -> [u8; 32] {
        *self.endpoint.id().as_bytes()
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn secret_key(&self) -> &SecretKey {
        &self.secret_key
    }

    /// Full dialable address (relay + direct addresses).
    pub fn own_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Subscribes to the gossip topic of the room and returns the topic
    /// handle. `bootstrap`: EndpointIds of the already known peers (host,
    /// hub…).
    pub async fn subscribe_topic(
        &self,
        room_id: &[u8; 16],
        bootstrap: Vec<iroh::EndpointId>,
    ) -> Result<GossipTopic> {
        self.gossip
            .subscribe(topic_id(room_id), bootstrap)
            .await
            .map_err(|e| CoreError::Network(format!("subscribe: {e}")))
    }

    /// QUIC port actually bound (for the invite payload).
    pub fn bound_port(&self) -> u16 {
        self.endpoint
            .bound_sockets()
            .first()
            .map(|s| s.port())
            .unwrap_or(0)
    }

    /// Properly closes the endpoint (QUIC connections, sockets, tasks).
    pub async fn shutdown(&self) {
        self.endpoint.close().await;
    }

    /// Builds a dialable EndpointAddr for a known NodeId: direct IP address
    /// if known (mDNS / QR, spec §5.1), otherwise NodeId only
    /// (resolution via relay / lookup if enabled).
    pub fn host_addr(
        node_id: [u8; 32],
        direct: Option<(std::net::IpAddr, u16)>,
    ) -> Result<EndpointAddr> {
        let id = iroh::EndpointId::from_bytes(&node_id)
            .map_err(|e| CoreError::Network(format!("invalid NodeId: {e}")))?;
        match direct {
            Some((ip, port)) => {
                let socket = std::net::SocketAddr::new(ip, port);
                Ok(EndpointAddr::from_parts(
                    id,
                    [iroh::TransportAddr::Ip(socket)],
                ))
            }
            None => Ok(EndpointAddr::new(id)),
        }
    }

    /// Broadcasts a data message via a `GossipSender` (obtained through
    /// `GossipTopic::split`).
    pub async fn broadcast(&self, sender: &GossipSender, msg: &DataMessage) -> Result<()> {
        let bytes =
            postcard::to_allocvec(msg).map_err(|e| CoreError::Network(format!("encode: {e}")))?;
        sender
            .broadcast(Bytes::from(bytes))
            .await
            .map_err(|e| CoreError::Network(format!("broadcast: {e}")))
    }

    /// Extracts the data of a gossip event (payload).
    pub fn event_data(event: &Event) -> Option<Vec<u8>> {
        match event {
            Event::Received(msg) => Some(msg.content.to_vec()),
            _ => None,
        }
    }

    /// Accept loop for incoming connections: routes the gossip ALPN to the
    /// gossip actor and the application ALPN to the handshake.
    pub async fn run_accept_loop(
        &self,
        on_hello: std::sync::Arc<
            dyn Fn(Hello) -> std::result::Result<Welcome, RejectReason> + Send + Sync,
        >,
    ) {
        let gossip = self.gossip.clone();
        loop {
            let Some(incoming) = self.endpoint.accept().await else {
                break;
            };
            let gossip = gossip.clone();
            let on_hello = on_hello.clone();
            tokio::spawn(async move {
                if let Ok(conn) = incoming.await {
                    match conn.alpn() {
                        alpn if alpn == iroh_gossip::ALPN => {
                            let _ = gossip.handle_connection(conn).await;
                        }
                        alpn if alpn == ALPN => {
                            if let Err(error) = serve_handshake(conn, on_hello.as_ref()).await {
                                tracing::warn!("incoming PeerCode handshake failed: {error}");
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
    }

    /// Guest side: dials the host by `EndpointAddr`, opens a bidirectional
    /// stream, sends the signed `Hello` and waits for the `Welcome` (or the
    /// rejection).
    pub async fn guest_handshake(&self, host_addr: EndpointAddr, hello: Hello) -> Result<Welcome> {
        let conn = self
            .endpoint
            .connect(host_addr, ALPN)
            .await
            .map_err(|e| CoreError::Network(format!("connect: {e}")))?;
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| CoreError::Network(format!("open_bi: {e}")))?;
        let hello_bytes = postcard::to_allocvec(&HandshakeMessage::Hello(hello))
            .map_err(|e| CoreError::Network(format!("encode: {e}")))?;
        write_frame(&mut send, &hello_bytes).await?;
        let reply = read_frame(&mut recv).await?;
        conn.close(0u32.into(), b"handshake complete");
        match postcard::from_bytes::<HandshakeMessage>(&reply)
            .map_err(|e| CoreError::Network(format!("decode: {e}")))?
        {
            HandshakeMessage::Welcome(w) => Ok(w),
            HandshakeMessage::Reject(reason) => Err(match reason {
                RejectReason::InvalidToken => CoreError::InvalidToken,
                RejectReason::ExpiredToken => CoreError::ExpiredToken,
                RejectReason::VersionMismatch => CoreError::VersionMismatch,
                RejectReason::RoomFull => CoreError::RoomFull,
            }),
            HandshakeMessage::Hello(_) => {
                Err(CoreError::Network("unexpected Hello on guest side".into()))
            }
        }
    }

    /// Builds an authenticated `Hello`: HMAC-SHA256(room_secret,
    /// nonce || timestamp), 5-minute expiration (spec §5.2, §10).
    pub fn make_hello(
        &self,
        room_id: [u8; 16],
        room_secret: &[u8; 32],
        display_name: &str,
    ) -> Hello {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let nonce = rand_bytes();
        let token = crate::protocol::make_token(room_secret, &nonce, now);
        Hello {
            room_id,
            guest_node_id: self.node_id_bytes(),
            guest_pub_key: *self.secret_key.public().as_bytes(),
            token,
            nonce,
            timestamp_ms: now,
            protocol_version: PROTOCOL_VERSION,
            display_name: display_name.to_string(),
        }
    }
}

/// Host: reads a `Hello`, calls the validator (token + version) and answers
/// `Welcome` (full snapshot + peers) or `Reject` (spec §5.2).
async fn serve_handshake(
    conn: iroh::endpoint::Connection,
    on_hello: &(dyn Fn(Hello) -> std::result::Result<Welcome, RejectReason> + Send + Sync),
) -> Result<()> {
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| CoreError::Network(format!("accept_bi: {e}")))?;
    let frame = read_frame(&mut recv).await?;
    let hello = match postcard::from_bytes::<HandshakeMessage>(&frame)
        .map_err(|e| CoreError::Network(format!("decode: {e}")))?
    {
        HandshakeMessage::Hello(h) => h,
        _ => return Err(CoreError::Network("expected Hello on host side".into())),
    };
    let reply = match on_hello(hello.clone()) {
        Ok(welcome) => HandshakeMessage::Welcome(welcome),
        Err(reason) => HandshakeMessage::Reject(reason),
    };
    let bytes =
        postcard::to_allocvec(&reply).map_err(|e| CoreError::Network(format!("encode: {e}")))?;
    write_frame(&mut send, &bytes).await?;
    let _ = send.finish();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), conn.closed()).await;
    Ok(())
}

/// Writes a message prefixed with its length (u32 LE).
async fn write_frame<S>(send: &mut S, data: &[u8]) -> Result<()>
where
    S: AsyncWriteExt + Unpin,
{
    if data.len() > HANDSHAKE_MAX_FRAME {
        return Err(CoreError::Network("frame too large".into()));
    }
    send.write_all(&(data.len() as u32).to_le_bytes())
        .await
        .map_err(|e| CoreError::Network(format!("write: {e}")))?;
    send.write_all(data)
        .await
        .map_err(|e| CoreError::Network(format!("write: {e}")))?;
    send.flush()
        .await
        .map_err(|e| CoreError::Network(format!("flush: {e}")))?;
    Ok(())
}

/// Reads a message prefixed with its length (u32 LE).
async fn read_frame<S>(recv: &mut S) -> Result<Vec<u8>>
where
    S: AsyncReadExt + Unpin,
{
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| CoreError::Network(format!("read: {e}")))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > HANDSHAKE_MAX_FRAME {
        return Err(CoreError::Network("frame too large".into()));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| CoreError::Network(format!("read: {e}")))?;
    Ok(buf)
}

/// Cryptographically random 16-byte nonce.
fn rand_bytes() -> [u8; 16] {
    use rand::RngCore;
    let mut buf = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf
}

/// Convenience re-export: Yjs sync protocol accessible from this module.
pub use crate::protocol::sync as yjs_sync;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peers_negotiate_the_application_alpn() {
        let host = PeerNetwork::new(None, false).await.expect("host endpoint");
        let guest = PeerNetwork::new(None, false).await.expect("guest endpoint");
        let host_endpoint = host.endpoint().clone();
        let accepting = tokio::spawn(async move {
            host_endpoint
                .accept()
                .await
                .expect("incoming connection")
                .await
                .expect("ALPN handshake")
        });

        let connection = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            guest.endpoint().connect(host.own_addr(), ALPN),
        )
        .await
        .expect("connection timed out")
        .expect("application ALPN should be accepted");

        assert_eq!(connection.alpn(), ALPN);
        connection.close(0u32.into(), b"test complete");
        accepting.await.expect("accept task");
    }

    #[tokio::test]
    async fn peers_complete_the_application_handshake() {
        let host = std::sync::Arc::new(PeerNetwork::new(None, false).await.expect("host"));
        let guest = PeerNetwork::new(None, false).await.expect("guest");
        let accepting_host = host.clone();
        let accept_task = tokio::spawn(async move {
            accepting_host
                .run_accept_loop(std::sync::Arc::new(|_| {
                    Ok(Welcome {
                        room_state: vec![1, 2, 3],
                        peers: Vec::new(),
                        host_name: "host".into(),
                        protocol_version: PROTOCOL_VERSION,
                    })
                }))
                .await;
        });

        let room_id = [7u8; 16];
        let secret = [9u8; 32];
        let hello = guest.make_hello(room_id, &secret, "guest");
        let welcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            guest.guest_handshake(host.own_addr(), hello),
        )
        .await
        .expect("handshake timed out")
        .expect("host should return Welcome");

        assert_eq!(welcome.room_state, vec![1, 2, 3]);
        assert_eq!(welcome.host_name, "host");
        host.shutdown().await;
        accept_task.await.expect("accept task");
    }
}
