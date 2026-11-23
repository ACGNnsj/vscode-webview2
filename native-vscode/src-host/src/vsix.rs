//! Minimal VSIX reader: locate one zip entry and return its bytes.
//! ponytail: no CRC verification and no zip64; add either when a real VSIX needs it.
use flate2::read::DeflateDecoder;
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Error, ErrorKind, Read},
    path::Path,
};

const MAX_VSIX: u64 = 64 * 1024 * 1024;
const MAX_ENTRY: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CENTRAL: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const LOCAL: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

/// Read extension/package.json out of a VSIX archive.
pub fn manifest(path: &Path) -> io::Result<Value> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length > MAX_VSIX {
        return Err(invalid("VSIX exceeds the 64 MiB limit"));
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.read_to_end(&mut bytes)?;
    let entry = entry(&bytes, "extension/package.json")?
        .ok_or_else(|| invalid("VSIX has no extension/package.json"))?;
    let manifest: Value = serde_json::from_slice(&entry)
        .map_err(|error| invalid(format!("invalid VSIX manifest: {error}")))?;
    if !manifest.is_object() {
        return Err(invalid("VSIX manifest must be an object"));
    }
    Ok(manifest)
}

fn entry(bytes: &[u8], name: &str) -> io::Result<Option<Vec<u8>>> {
    let eocd = (0..=bytes.len().saturating_sub(22))
        .rev()
        .take(66_000)
        .find(|start| bytes[*start..].starts_with(&EOCD))
        .ok_or_else(|| invalid("VSIX is not a zip archive"))?;
    let count = u16_at(bytes, eocd + 10)? as usize;
    let mut cursor = u32_at(bytes, eocd + 16)? as usize;
    if count > MAX_ENTRIES {
        return Err(invalid("VSIX has too many entries"));
    }
    for _ in 0..count {
        if bytes.get(cursor..cursor + 4) != Some(&CENTRAL[..]) {
            return Err(invalid("VSIX central directory is corrupt"));
        }
        let method = u16_at(bytes, cursor + 10)?;
        let size = u32_at(bytes, cursor + 20)? as usize;
        let name_len = u16_at(bytes, cursor + 28)? as usize;
        let extra = u16_at(bytes, cursor + 30)? as usize;
        let comment = u16_at(bytes, cursor + 32)? as usize;
        let local = u32_at(bytes, cursor + 42)? as usize;
        let start = cursor + 46;
        let current = bytes
            .get(start..start + name_len)
            .ok_or_else(|| invalid("VSIX central directory is corrupt"))?;
        cursor = start + name_len + extra + comment;
        if current != name.as_bytes() {
            continue;
        }
        if size > MAX_ENTRY {
            return Err(invalid("VSIX manifest is too large"));
        }
        if bytes.get(local..local + 4) != Some(&LOCAL[..]) {
            return Err(invalid("VSIX entry header is corrupt"));
        }
        let header_name = u16_at(bytes, local + 26)? as usize;
        let header_extra = u16_at(bytes, local + 28)? as usize;
        let data = local + 30 + header_name + header_extra;
        let raw = bytes
            .get(data..data + size)
            .ok_or_else(|| invalid("VSIX entry is truncated"))?;
        let mut out = Vec::with_capacity(size);
        match method {
            0 => out.extend_from_slice(raw),
            8 => {
                DeflateDecoder::new(raw)
                    .take(MAX_ENTRY as u64)
                    .read_to_end(&mut out)?;
            }
            _ => return Err(invalid("VSIX entry uses an unsupported compression")),
        }
        return Ok(Some(out));
    }
    Ok(None)
}

fn u16_at(bytes: &[u8], at: usize) -> io::Result<u16> {
    bytes
        .get(at..at + 2)
        .and_then(|slice| slice.try_into().ok())
        .map(u16::from_le_bytes)
        .ok_or_else(|| invalid("VSIX is truncated"))
}

fn u32_at(bytes: &[u8], at: usize) -> io::Result<u32> {
    bytes
        .get(at..at + 4)
        .and_then(|slice| slice.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| invalid("VSIX is truncated"))
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    pub(crate) fn archive(name: &str, payload: &[u8], method: u16, stored: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&LOCAL);
        out.extend_from_slice(&[20, 0, 0, 0]);
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(stored);
        let central = out.len() as u32;
        out.extend_from_slice(&CENTRAL);
        out.extend_from_slice(&[20, 0, 20, 0]);
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        let size = (out.len() as u32) - central;
        out.extend_from_slice(&EOCD);
        out.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&central.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = DeflateEncoder::new(&mut out, Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap();
        out
    }

    const MANIFEST: &[u8] = br#"{"publisher":"probe","name":"parity","version":"0.0.1"}"#;

    #[test]
    fn reads_a_stored_manifest() {
        let bytes = archive("extension/package.json", MANIFEST, 0, MANIFEST);
        let found = entry(&bytes, "extension/package.json").unwrap().unwrap();
        assert_eq!(found, MANIFEST);
        assert!(entry(&bytes, "extension/other.json").unwrap().is_none());
    }

    #[test]
    fn reads_a_deflated_manifest() {
        let stored = deflate(MANIFEST);
        let bytes = archive("extension/package.json", MANIFEST, 8, &stored);
        let found = entry(&bytes, "extension/package.json").unwrap().unwrap();
        let value: Value = serde_json::from_slice(&found).unwrap();
        assert_eq!(value["name"], "parity");
    }

    #[test]
    fn rejects_a_non_zip() {
        assert!(entry(b"not a zip archive at all", "extension/package.json").is_err());
    }
}
