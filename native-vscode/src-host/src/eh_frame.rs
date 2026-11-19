//! VS Code PersistentProtocol framing (big-endian, 13-byte header).

use std::io::{Error, ErrorKind, Result};

pub const HEADER_LEN: usize = 13;
// A 50 MiB document plus line-array RPC metadata must fit in one EH message.
pub const MAX_PAYLOAD: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub kind: u8,
    pub id: u32,
    pub ack: u32,
    pub payload: &'a [u8],
}

pub fn decode(input: &[u8]) -> Result<Option<(Frame<'_>, &[u8])>> {
    let Some(&[kind, a, b, c, d, e, f, g, h, i, j, k, l]) = input.first_chunk::<HEADER_LEN>()
    else {
        return Ok(None);
    };
    let len = u32::from_be_bytes([i, j, k, l]) as usize;
    if len > MAX_PAYLOAD {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "extension host frame exceeds payload limit",
        ));
    }
    let Some((payload, remaining)) = input[HEADER_LEN..].split_at_checked(len) else {
        return Ok(None);
    };
    Ok(Some((
        Frame {
            kind,
            id: u32::from_be_bytes([a, b, c, d]),
            ack: u32::from_be_bytes([e, f, g, h]),
            payload,
        },
        remaining,
    )))
}

pub fn encode(frame: Frame<'_>) -> Result<Vec<u8>> {
    let len = frame.payload.len();
    if len > MAX_PAYLOAD {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "extension host frame exceeds payload limit",
        ));
    }
    let len_field = u32::try_from(len).map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
    let mut bytes = Vec::with_capacity(HEADER_LEN + len);
    bytes.push(frame.kind);
    bytes.extend(frame.id.to_be_bytes());
    bytes.extend(frame.ack.to_be_bytes());
    bytes.extend(len_field.to_be_bytes());
    bytes.extend(frame.payload);
    Ok(bytes)
}
