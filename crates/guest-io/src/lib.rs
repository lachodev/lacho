//! Host-side wire formats behind a guest's socket calls: an outbound fetch
//! and an addon call, as the host's workers run them (`OP_FETCH`,
//! `OP_ADDON`). HTTP itself reaches the guest as raw HTTP/1.1 bytes.
use anyhow::{anyhow, bail, Result};

/// The operations a guest's socket calls become on the host.
pub mod abi {
    pub const OP_FETCH: i32 = 1;
    pub const OP_ADDON: i32 = 2;

    /// Status of a completed operation.
    pub const STATUS_OK: i32 = 0;
    /// The payload is a UTF-8 error message.
    pub const STATUS_ERROR: i32 = 1;

    /// `OP_ADDON` payload: addon kind, then one addon-protocol packet.
    pub fn encode_addon_op(kind: &str, packet: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + kind.len() + packet.len());
        out.extend_from_slice(&(kind.len() as u32).to_le_bytes());
        out.extend_from_slice(kind.as_bytes());
        out.extend_from_slice(packet);
        out
    }

    pub fn parse_addon_op(bytes: &[u8]) -> Option<(&str, &[u8])> {
        let len = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        let kind = std::str::from_utf8(bytes.get(4..4 + len)?).ok()?;
        Some((kind, &bytes[4 + len..]))
    }
}

pub const FETCH_REQ_MAGIC: u32 = 0x025A_4F30; // "2OZ\0"
pub const FETCH_RESP_MAGIC: u32 = 0x035A_4F30; // "3OZ\0"
pub const VERSION: u32 = 1;

/// Reserved: the host strips it from inbound requests.
pub const REQUEST_ID_HEADER: &str = "x-lacho-request-id";

fn read_u32(bytes: &[u8], off: &mut usize) -> Result<u32> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| anyhow!("truncated header"))?;
    if end > bytes.len() {
        bail!("truncated u32");
    }
    let v = u32::from_le_bytes(bytes[*off..end].try_into()?);
    *off = end;
    Ok(v)
}

fn read_bytes<'a>(bytes: &'a [u8], off: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow!("truncated payload"))?;
    if end > bytes.len() {
        bail!("truncated payload");
    }
    let slice = &bytes[*off..end];
    *off = end;
    Ok(slice)
}

fn read_str(bytes: &[u8], off: &mut usize, len: usize) -> Result<String> {
    let slice = read_bytes(bytes, off, len)?;
    Ok(String::from_utf8_lossy(slice).into_owned())
}

#[derive(Debug)]
pub struct ParsedFetchRequest {
    pub url: String,
    pub method: String,
    pub headers_json: String,
    pub body: Vec<u8>,
}

pub fn encode_fetch_request(url: &str, method: &str, headers_json: &str, body: &[u8]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(24 + url.len() + method.len() + headers_json.len() + body.len());
    out.extend_from_slice(&FETCH_REQ_MAGIC.to_le_bytes());
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(url.len() as u32).to_le_bytes());
    out.extend_from_slice(&(method.len() as u32).to_le_bytes());
    out.extend_from_slice(&(headers_json.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(url.as_bytes());
    out.extend_from_slice(method.as_bytes());
    out.extend_from_slice(headers_json.as_bytes());
    out.extend_from_slice(body);
    out
}

pub fn parse_fetch_request(bytes: &[u8]) -> Result<ParsedFetchRequest> {
    let mut off = 0;
    if read_u32(bytes, &mut off)? != FETCH_REQ_MAGIC {
        bail!("bad fetch request magic");
    }
    if read_u32(bytes, &mut off)? != VERSION {
        bail!("unsupported fetch request version");
    }
    let url_len = read_u32(bytes, &mut off)? as usize;
    let method_len = read_u32(bytes, &mut off)? as usize;
    let headers_len = read_u32(bytes, &mut off)? as usize;
    let body_len = read_u32(bytes, &mut off)? as usize;
    Ok(ParsedFetchRequest {
        url: read_str(bytes, &mut off, url_len)?,
        method: read_str(bytes, &mut off, method_len)?,
        headers_json: read_str(bytes, &mut off, headers_len)?,
        body: read_bytes(bytes, &mut off, body_len)?.to_vec(),
    })
}

pub fn encode_fetch_response(status: u16, headers_json: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + headers_json.len() + body.len());
    out.extend_from_slice(&FETCH_RESP_MAGIC.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&(headers_json.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(headers_json.as_bytes());
    out.extend_from_slice(body);
    out
}

pub fn parse_fetch_response(bytes: &[u8]) -> Result<(u16, String, Vec<u8>)> {
    let mut off = 0;
    if read_u32(bytes, &mut off)? != FETCH_RESP_MAGIC {
        bail!("bad fetch response magic");
    }
    let status = u16::from_le_bytes(
        bytes
            .get(off..off + 2)
            .ok_or_else(|| anyhow!("truncated fetch status"))?
            .try_into()?,
    );
    off += 2;
    let headers_len = read_u32(bytes, &mut off)? as usize;
    let body_len = read_u32(bytes, &mut off)? as usize;
    let headers_json = read_str(bytes, &mut off, headers_len)?;
    let body = read_bytes(bytes, &mut off, body_len)?.to_vec();
    Ok((status, headers_json, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_roundtrip() {
        let req = encode_fetch_request(
            "https://api.example.com/v1/x",
            "POST",
            r#"{"accept":"application/json"}"#,
            b"{}",
        );
        let parsed = parse_fetch_request(&req).unwrap();
        assert_eq!(parsed.url, "https://api.example.com/v1/x");
        assert_eq!(parsed.method, "POST");
        let resp = encode_fetch_response(200, r#"{"content-type":"text/plain"}"#, b"ok");
        let (status, headers, body) = parse_fetch_response(&resp).unwrap();
        assert_eq!(status, 200);
        assert!(headers.contains("text/plain"));
        assert_eq!(body, b"ok");
    }

    #[test]
    fn addon_op_roundtrip() {
        let op = abi::encode_addon_op("sqlite", b"LAC1...");
        assert_eq!(abi::parse_addon_op(&op), Some(("sqlite", b"LAC1...".as_slice())));
        assert_eq!(abi::parse_addon_op(&op[..6]), None);
    }
}
