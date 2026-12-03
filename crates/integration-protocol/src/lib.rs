//! Wire protocol shared by the Spixord integration runtime and host adapters.
//!
//! The initial transport uses JSON text frames. Large geometry and texture payloads
//! will use versioned binary frames in a later protocol revision.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        protocol_version: u16,
        pairing_token: String,
        client_instance_id: String,
    },
    Request {
        request_id: String,
        command: String,
        #[serde(default)]
        payload: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    HelloAck {
        protocol_version: u16,
        runtime_version: String,
        runtime_instance_id: String,
        session_id: String,
        capabilities: Vec<String>,
    },
    Event {
        name: String,
        payload: Value,
    },
    Response {
        request_id: String,
        ok: bool,
        payload: Option<Value>,
        error: Option<ProtocolError>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolError {
    pub code: String,
    pub message: String,
}

/// Binary frame layout: [u32 LE header_len][header JSON][body bytes].
/// The header is a normal `ClientMessage` / `ServerMessage`.
pub fn encode_frame<T: Serialize>(header: &T, body: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
    let header = serde_json::to_vec(header)?;
    let mut out = Vec::with_capacity(4 + header.len() + body.len());
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(body);
    Ok(out)
}

/// Returns `(header, body)` slices.
pub fn decode_frame(frame: &[u8]) -> Option<(&[u8], &[u8])> {
    let len = u32::from_le_bytes(frame.get(0..4)?.try_into().ok()?) as usize;
    let end = 4usize.checked_add(len)?;
    Some((frame.get(4..end)?, frame.get(end..)?))
}
