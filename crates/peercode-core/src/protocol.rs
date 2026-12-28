//! PeerCode binary network protocol (spec §5).
//!
//! - Handshake messages [`HandshakeMessage`]: [`Hello`] / [`Welcome`] /
//!   [`Reject`], serialized with postcard (spec §5.2).
//! - Authentication via an HMAC-SHA256 token derived from the `room_secret`,
//!   with a 5-minute expiration (spec §5.2, §10).
//! - Base32 invite codes without I, O, 0, 1 (spec §11.2): the **full** code
//!   encodes the connectable payload [`FullInvitePayload`]
//!   (iroh node_id 32 B + port 2 B + room_id 16 B + room_secret 32 B); the
//!   QR `peercode://join?node=…&ip=…&port=…&room=…&secret=…` carries the
//!   same information; the short display code `PC-XXXX-XXXX` reuses the
//!   first characters (visual identification only).
//! - Data broadcast via [`DataMessage`]: Yjs updates, awareness envelopes
//!   (ephemeral presence signed by the sender NodeId, spec §5.4) and chat
//!   messages (spec §8.3).

use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::{CoreError, Result};
use crate::TOKEN_TTL_SECS;

/// iroh NodeId (32 bytes, Ed25519 public key).
pub type NodeIdBytes = [u8; 32];

/// Base32 alphabet without I, O, 0, 1 (spec §11.2).
pub const BASE32_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

// ---------------------------------------------------------------------------
// Handshake (spec §5.2)
// ---------------------------------------------------------------------------

/// First message sent by the guest to the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    /// room_id (16 bytes).
    pub room_id: [u8; 16],
    /// iroh NodeId of the guest.
    pub guest_node_id: NodeIdBytes,
    /// Public key of the guest.
    pub guest_pub_key: [u8; 32],
    /// HMAC-SHA256 of the room_secret over nonce + timestamp (spec §5.2).
    pub token: [u8; 32],
    /// Guest nonce (16 bytes, anti-replay).
    pub nonce: [u8; 16],
    /// Guest timestamp in ms (for the 5-minute expiration).
    pub timestamp_ms: u64,
    /// Protocol version.
    pub protocol_version: u16,
    /// Display name of the guest.
    pub display_name: String,
}

/// Information about a peer already present in the session (spec §5.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub node_id: NodeIdBytes,
    pub display_name: String,
    /// Cursor color (assigned automatically, spec §8.2).
    pub color: String,
}

/// Host response after verifying the token and the version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Welcome {
    /// Full snapshot of the Y.Doc (Yjs state v1).
    pub room_state: Vec<u8>,
    /// Already connected peers (NodeId + addresses).
    pub peers: Vec<PeerInfo>,
    /// Display name of the host.
    pub host_name: String,
    /// Protocol version.
    pub protocol_version: u16,
}

/// Reason for rejecting the handshake.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum RejectReason {
    InvalidToken,
    ExpiredToken,
    VersionMismatch,
    RoomFull,
}

/// Messages of the binary handshake.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HandshakeMessage {
    Hello(Hello),
    Welcome(Welcome),
    Reject(RejectReason),
}

impl RejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RejectReason::InvalidToken => "invalid_token",
            RejectReason::ExpiredToken => "expired_token",
            RejectReason::VersionMismatch => "version_mismatch",
            RejectReason::RoomFull => "room_full",
        }
    }
}

// ---------------------------------------------------------------------------
// Data broadcast (spec §5.3, §5.4, §8.3)
// ---------------------------------------------------------------------------

/// Envelope of an awareness update: the sender NodeId lets the host refresh
/// its `last_seen_at` (heartbeat, spec §5.4) without decoding the y-protocols
/// payload (opaque on the Rust side).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwarenessEnvelope {
    pub node_id: NodeIdBytes,
    /// y-protocols/awareness payload (encodeAwarenessUpdate), opaque on the Rust side.
    pub payload: Vec<u8>,
}

/// Payload of a chat message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatPayload {
    pub id: String,
    pub sender_node_id: NodeIdBytes,
    pub sender_name: String,
    pub content: String,
    /// Timestamp in ms.
    pub sent_at: u64,
}

/// Messages broadcast on the gossip topic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DataMessage {
    /// Incremental Yjs update (SyncStep2 / Update, spec §5.3).
    YjsUpdate(Vec<u8>),
    /// Ephemeral awareness update (never persisted, spec §5.4).
    AwarenessUpdate(AwarenessEnvelope),
    /// Chat message (persisted locally in SQLite, spec §8.3).
    Chat(ChatPayload),
}

// ---------------------------------------------------------------------------
// HMAC-SHA256 token (spec §5.2, §10)
// ---------------------------------------------------------------------------

/// Computes the authentication token:
/// `HMAC-SHA256(room_secret, guest_nonce || timestamp)`.
pub fn make_token(secret: &[u8; 32], nonce: &[u8; 16], timestamp_ms: u64) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(secret).expect("HMAC accepts any key length");
    let mut data = Vec::with_capacity(16 + 8);
    data.extend_from_slice(nonce);
    data.extend_from_slice(&timestamp_ms.to_be_bytes());
    mac.update(&data);
    mac.finalize().into_bytes().into()
}

/// Verifies the guest token: correct HMAC + timestamp within the 5-minute
/// window. Constant-time comparison.
pub fn verify_token(secret: &[u8; 32], hello: &Hello, now_ms: u64) -> Result<()> {
    let expected = make_token(secret, &hello.nonce, hello.timestamp_ms);
    if expected.ct_eq(&hello.token).unwrap_u8() != 1 {
        return Err(CoreError::InvalidToken);
    }
    let drift = now_ms.abs_diff(hello.timestamp_ms);
    if drift > TOKEN_TTL_SECS.saturating_mul(1000) {
        return Err(CoreError::ExpiredToken);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Invite codes (spec §5.1, §11.2)
// ---------------------------------------------------------------------------

/// Base32 encoder with the PeerCode alphabet (without I, O, 0, 1).
fn invite_base32() -> data_encoding::Encoding {
    let mut spec = data_encoding::Specification::new();
    spec.symbols = BASE32_ALPHABET.iter().map(|b| *b as char).collect();
    spec.padding = None;
    spec.encoding().expect("valid base32 alphabet")
}

/// **Connectable** payload of an invitation: the guest receives everything
/// needed to dial the host and authenticate (full iroh node_id, port,
/// room_id and room_secret). 82 bytes → ~132 base32 characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullInvitePayload {
    /// Full iroh NodeId of the host (32 bytes, = public key).
    pub node_id: NodeIdBytes,
    /// QUIC listening port of the host.
    pub port: u16,
    /// room_id of the session (16 bytes).
    pub room_id: [u8; 16],
    /// Full room_secret, basis of the HMAC auth (32 bytes).
    pub room_secret: [u8; 32],
}

impl FullInvitePayload {
    pub const BYTES: usize = 32 + 2 + 16 + 32; // 82

    pub fn to_bytes(self) -> [u8; Self::BYTES] {
        let mut out = [0u8; Self::BYTES];
        out[..32].copy_from_slice(&self.node_id);
        out[32..34].copy_from_slice(&self.port.to_le_bytes());
        out[34..50].copy_from_slice(&self.room_id);
        out[50..].copy_from_slice(&self.room_secret);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::BYTES {
            return Err(CoreError::InvalidInviteCode(format!(
                "expected the full invite code payload ({} bytes; short display codes cannot be used to join), got {}",
                Self::BYTES,
                bytes.len()
            )));
        }
        Ok(Self {
            node_id: bytes[..32].try_into().unwrap(),
            port: u16::from_le_bytes(bytes[32..34].try_into().unwrap()),
            room_id: bytes[34..50].try_into().unwrap(),
            room_secret: bytes[50..].try_into().unwrap(),
        })
    }

    /// Full invite code: `PC-XXXX-XXXX-…` (base32 without I, O, 0, 1).
    pub fn to_invite_code(self) -> String {
        let encoded = invite_base32().encode(&self.to_bytes());
        format!("PC-{}", group4(&encoded))
    }

    /// Short display (spec §11.2): `PC-XXXX-XXXX` — visual
    /// identification only; joining requires the full code, the QR
    /// or the LAN scan.
    pub fn to_display_code(self) -> String {
        let encoded = invite_base32().encode(&self.to_bytes());
        format!("PC-{}-{}", &encoded[0..4], &encoded[4..8])
    }

    /// Parses a full invite code (tolerates spaces and group punctuation).
    pub fn from_invite_code(code: &str) -> Result<Self> {
        let code = code.trim().to_uppercase();
        if !code.starts_with("PC-") {
            return Err(CoreError::InvalidInviteCode(
                "must start with PC- (use the full code, not the short code)".into(),
            ));
        }
        let alnum: String = code.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let body = alnum
            .strip_prefix("PC")
            .ok_or_else(|| CoreError::InvalidInviteCode(code.clone()))?
            .to_string();
        let compact: String = body.chars().filter(|c| *c != '-').collect();
        let bytes = invite_base32()
            .decode(compact.as_bytes())
            .map_err(|e| CoreError::InvalidInviteCode(format!("base32: {e}")))?;
        Self::from_bytes(&bytes)
    }

    /// Parses the content of a QR `peercode://join?node=…&ip=…&port=…&room=…&secret=…`
    /// (spec §5.1). The `ip` field is optional (resolved later via mDNS).
    pub fn from_qr_url(url: &str) -> Result<(Self, Option<std::net::IpAddr>)> {
        let rest = url
            .trim()
            .strip_prefix("peercode://join?")
            .ok_or_else(|| CoreError::InvalidInviteCode("invalid peercode:// URL".into()))?;
        let mut node_hex = None;
        let mut room_hex = None;
        let mut secret_hex = None;
        let mut port = None;
        let mut ip = None;
        for pair in rest.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            match key.trim() {
                "node" => node_hex = Some(value.trim().to_string()),
                "room" => room_hex = Some(value.trim().to_string()),
                "secret" | "token" => secret_hex = Some(value.trim().to_string()),
                "port" => port = value.trim().parse::<u16>().ok(),
                "ip" => ip = value.trim().parse::<std::net::IpAddr>().ok(),
                _ => {}
            }
        }
        let node_id = parse_hex_32(
            node_hex
                .ok_or_else(|| CoreError::InvalidInviteCode("QR: missing field node".into()))?,
        )?;
        let room_id = parse_hex_16(
            room_hex
                .ok_or_else(|| CoreError::InvalidInviteCode("QR: missing field room".into()))?,
        )?;
        let secret = parse_hex_32(
            secret_hex
                .ok_or_else(|| CoreError::InvalidInviteCode("QR: missing field secret".into()))?,
        )?;
        Ok((
            Self {
                node_id,
                port: port.unwrap_or(0),
                room_id,
                room_secret: secret,
            },
            ip,
        ))
    }

    /// Builds the matching QR URL (`ip` optional when resolved via mDNS).
    pub fn to_qr_url(self, ip: Option<std::net::IpAddr>) -> String {
        let mut url = format!(
            "peercode://join?node={}&port={}&room={}&secret={}",
            hex(&self.node_id),
            self.port,
            hex(&self.room_id),
            hex(&self.room_secret),
        );
        if let Some(ip) = ip {
            url.push_str(&format!("&ip={ip}"));
        }
        url
    }
}

/// Groups a string into chunks of 4 separated by `-`.
fn group4(s: &str) -> String {
    s.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("-")
}

/// Generates a random room_id (16 bytes).
pub fn new_room_id() -> [u8; 16] {
    let mut buf = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf
}

/// Generates a random room_secret (32 bytes).
pub fn new_room_secret() -> [u8; 32] {
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf
}

/// Decodes 16 bytes from 32 hexadecimal characters.
pub fn parse_hex_16(hex_str: String) -> Result<[u8; 16]> {
    let s = hex_str.to_lowercase();
    if s.len() != 32 {
        return Err(CoreError::InvalidInviteCode(
            "expected 32 hex characters".into(),
        ));
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| CoreError::InvalidInviteCode("invalid hexadecimal".into()))?;
    }
    Ok(out)
}

/// Decodes 32 bytes from 64 hexadecimal characters.
pub fn parse_hex_32(hex_str: String) -> Result<[u8; 32]> {
    let s = hex_str.to_lowercase();
    if s.len() != 64 {
        return Err(CoreError::InvalidInviteCode(
            "expected 64 hex characters".into(),
        ));
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| CoreError::InvalidInviteCode("invalid hexadecimal".into()))?;
    }
    Ok(out)
}

/// Encodes to lowercase hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Yjs sync helpers (spec §5.3)
// ---------------------------------------------------------------------------

/// Message types of the Yjs sync protocol.
pub mod sync {
    use crate::error::{CoreError, Result};

    /// `SyncStep1`: local state vector (spec §5.3).
    pub const SYNC_STEP1: u8 = 0;
    /// `SyncStep2`: missing delta (spec §5.3).
    pub const SYNC_STEP2: u8 = 1;
    /// `Update`: broadcast incremental update (spec §5.3).
    pub const UPDATE: u8 = 2;

    /// `varUint(0) • varBuffer(stateVector)` (spec §5.3).
    pub fn encode_sync_step1(state_vector: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(state_vector.len() + 8);
        write_var_uint(&mut out, SYNC_STEP1 as u64);
        write_var_uint(&mut out, state_vector.len() as u64);
        out.extend_from_slice(state_vector);
        out
    }

    /// `varUint(1) • varBuffer(update)` (spec §5.3).
    pub fn encode_sync_step2(update: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(update.len() + 8);
        write_var_uint(&mut out, SYNC_STEP2 as u64);
        write_var_uint(&mut out, update.len() as u64);
        out.extend_from_slice(update);
        out
    }

    /// `varUint(2) • varBuffer(update)` (spec §5.3).
    pub fn encode_update(update: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(update.len() + 8);
        write_var_uint(&mut out, UPDATE as u64);
        write_var_uint(&mut out, update.len() as u64);
        out.extend_from_slice(update);
        out
    }

    /// Writes an integer as varuint (unsigned LEB128, Yjs format).
    pub fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            if value < 0x80 {
                out.push(value as u8);
                return;
            }
            out.push(((value & 0x7f) as u8) | 0x80);
            value >>= 7;
        }
    }

    /// Reads a varuint; returns `(value, bytes consumed)`.
    pub fn read_var_uint(buf: &[u8]) -> Result<(u64, usize)> {
        let mut result: u64 = 0;
        let mut shift = 0u32;
        for (i, &b) in buf.iter().enumerate() {
            result |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok((result, i + 1));
            }
            shift += 7;
            if shift >= 64 {
                return Err(CoreError::Network("varuint too long".into()));
            }
        }
        Err(CoreError::Network("truncated varuint".into()))
    }

    /// Splits a stream of Yjs messages into (type, payload).
    pub fn parse_message(buf: &[u8]) -> Result<(u8, Vec<u8>)> {
        let (msg_type, n) = read_var_uint(buf)?;
        let (len, m) = read_var_uint(&buf[n..])?;
        let start = n + m;
        let end = start + len as usize;
        if end > buf.len() {
            return Err(CoreError::Network("truncated Yjs message".into()));
        }
        Ok((msg_type as u8, buf[start..end].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alphabet_excludes_io01() {
        for c in BASE32_ALPHABET {
            assert!(
                !matches!(c, b'I' | b'O' | b'0' | b'1'),
                "forbidden character: {c}"
            );
        }
        assert_eq!(BASE32_ALPHABET.len(), 32);
    }

    #[test]
    fn full_invite_roundtrip() {
        let payload = FullInvitePayload {
            node_id: [7u8; 32],
            port: 4242,
            room_id: [3u8; 16],
            room_secret: [9u8; 32],
        };
        let code = payload.to_invite_code();
        assert!(code.starts_with("PC-"));
        assert!(
            !code.contains('I')
                && !code.contains('O')
                && !code.contains('0')
                && !code.contains('1')
        );
        let parsed = FullInvitePayload::from_invite_code(&code).expect("decoding");
        assert_eq!(parsed, payload);
    }

    #[test]
    fn short_code_rejected() {
        let payload = FullInvitePayload {
            node_id: [7u8; 32],
            port: 4242,
            room_id: [3u8; 16],
            room_secret: [9u8; 32],
        };
        let short = payload.to_display_code();
        let error = FullInvitePayload::from_invite_code(&short).unwrap_err();
        assert!(error
            .to_string()
            .contains("short display codes cannot be used to join"));
    }

    #[test]
    fn qr_url_roundtrip() {
        let payload = FullInvitePayload {
            node_id: [1u8; 32],
            port: 5555,
            room_id: [2u8; 16],
            room_secret: [4u8; 32],
        };
        let ip: std::net::IpAddr = "192.168.1.42".parse().unwrap();
        let url = payload.to_qr_url(Some(ip));
        assert!(url.starts_with("peercode://join?"));
        let (parsed, parsed_ip) = FullInvitePayload::from_qr_url(&url).expect("QR parsing");
        assert_eq!(parsed, payload);
        assert_eq!(parsed_ip, Some(ip));
    }

    #[test]
    fn token_valid_and_expired() {
        let secret = [5u8; 32];
        let nonce = [6u8; 16];
        let hello = Hello {
            room_id: [0u8; 16],
            guest_node_id: [0u8; 32],
            guest_pub_key: [0u8; 32],
            token: make_token(&secret, &nonce, 1_000),
            nonce,
            timestamp_ms: 1_000,
            protocol_version: 1,
            display_name: "test".into(),
        };
        // OK: drift < 5 min
        verify_token(&secret, &hello, 1_000 + 60_000).expect("valid token");
        // Expired: drift > 5 min
        assert!(matches!(
            verify_token(&secret, &hello, 1_000 + 301_000),
            Err(crate::error::CoreError::ExpiredToken)
        ));
        // Wrong secret
        assert!(matches!(
            verify_token(&[7u8; 32], &hello, 1_000),
            Err(crate::error::CoreError::InvalidToken)
        ));
    }

    #[test]
    fn varuint_roundtrip() {
        for value in [
            0u64,
            1,
            127,
            128,
            300,
            16383,
            16384,
            u32::MAX as u64,
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            sync::write_var_uint(&mut buf, value);
            let (parsed, n) = sync::read_var_uint(&buf).expect("read");
            assert_eq!(parsed, value);
            assert_eq!(n, buf.len());
        }
    }

    #[test]
    fn sync_messages_roundtrip() {
        let payload = vec![1u8, 2, 3, 4];
        for (encoded, expected_type) in [
            (sync::encode_sync_step1(&payload), sync::SYNC_STEP1),
            (sync::encode_sync_step2(&payload), sync::SYNC_STEP2),
            (sync::encode_update(&payload), sync::UPDATE),
        ] {
            let (t, decoded) = sync::parse_message(&encoded).expect("parsing");
            assert_eq!(t, expected_type);
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn envelope_awareness_roundtrip() {
        let env = AwarenessEnvelope {
            node_id: [8u8; 32],
            payload: vec![1, 2, 3],
        };
        let msg = DataMessage::AwarenessUpdate(env.clone());
        let bytes = postcard::to_allocvec(&msg).expect("encoding");
        let decoded: DataMessage = postcard::from_bytes(&bytes).expect("decoding");
        match decoded {
            DataMessage::AwarenessUpdate(env2) => assert_eq!(env.node_id, env2.node_id),
            _ => panic!("wrong variant"),
        }
    }
}
