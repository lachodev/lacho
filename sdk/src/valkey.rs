//! The app's Valkey (Redis-compatible) store (`valkey` addon).
//!
//! ```ignore
//! use lacho_sdk::valkey;
//! valkey::set("greeting", "hi").await?;
//! let v = valkey::get("greeting").await?; // Some(b"hi".to_vec())
//! let n = valkey::cmd(&["INCR", "visits"]).await?.as_int();
//! ```

use lacho_addon_protocol::Value as Wire;

use crate::addon::{self, AddonError};

const KIND: &str = "valkey";

/// A RESP reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Status(String),
    Error(String),
    Int(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<Reply>>),
}

impl Reply {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Reply::Int(n) => Some(*n),
            Reply::Bulk(Some(b)) => std::str::from_utf8(b).ok()?.parse().ok(),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Reply::Bulk(Some(b)) => Some(b),
            Reply::Status(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.as_bytes()?).ok()
    }

    pub fn is_nil(&self) -> bool {
        matches!(self, Reply::Bulk(None) | Reply::Array(None))
    }
}

/// Run one command. A RESP error reply becomes `AddonError::Failed`.
pub async fn cmd<A: AsRef<[u8]>>(args: &[A]) -> Result<Reply, AddonError> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        let a = a.as_ref();
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
    let reply = addon::call(
        KIND,
        "wire",
        addon::map(vec![("bytes", Wire::Bytes(out))]),
    )
    .await?;
    let Wire::Bytes(bytes) = reply else {
        return Err(AddonError::Protocol("valkey reply is not bytes".into()));
    };
    let (reply, _) = parse(&bytes)?;
    match reply {
        Reply::Error(e) => Err(AddonError::Failed(e)),
        r => Ok(r),
    }
}

pub async fn get(key: &str) -> Result<Option<Vec<u8>>, AddonError> {
    Ok(cmd(&["GET", key]).await?.as_bytes().map(<[u8]>::to_vec))
}

pub async fn set(key: &str, value: impl AsRef<[u8]>) -> Result<(), AddonError> {
    cmd(&[b"SET".as_slice(), key.as_bytes(), value.as_ref()]).await.map(|_| ())
}

/// `SET key value EX seconds`.
pub async fn set_ex(key: &str, value: impl AsRef<[u8]>, seconds: u64) -> Result<(), AddonError> {
    let secs = seconds.to_string();
    cmd(&[
        b"SET".as_slice(),
        key.as_bytes(),
        value.as_ref(),
        b"EX",
        secs.as_bytes(),
    ])
    .await
    .map(|_| ())
}

pub async fn del(key: &str) -> Result<bool, AddonError> {
    Ok(cmd(&["DEL", key]).await?.as_int().unwrap_or(0) > 0)
}

fn parse(b: &[u8]) -> Result<(Reply, usize), AddonError> {
    let bad = |m: &str| AddonError::Protocol(format!("RESP: {m}"));
    let line_end = b
        .windows(2)
        .position(|w| w == b"\r\n")
        .ok_or_else(|| bad("missing CRLF"))?;
    let line = std::str::from_utf8(&b[1..line_end]).map_err(|_| bad("non-UTF-8 header"))?;
    let rest = line_end + 2;
    let int = || line.parse::<i64>().map_err(|_| bad("bad integer"));
    match b.first() {
        Some(b'+') => Ok((Reply::Status(line.to_string()), rest)),
        Some(b'-') => Ok((Reply::Error(line.to_string()), rest)),
        Some(b':') => Ok((Reply::Int(int()?), rest)),
        Some(b'$') => {
            let n = int()?;
            if n < 0 {
                return Ok((Reply::Bulk(None), rest));
            }
            let end = rest + n as usize;
            let data = b.get(rest..end).ok_or_else(|| bad("short bulk"))?;
            Ok((Reply::Bulk(Some(data.to_vec())), end + 2))
        }
        Some(b'*') => {
            let n = int()?;
            if n < 0 {
                return Ok((Reply::Array(None), rest));
            }
            let mut items = Vec::with_capacity(n as usize);
            let mut at = rest;
            for _ in 0..n {
                let (item, used) = parse(b.get(at..).ok_or_else(|| bad("short array"))?)?;
                items.push(item);
                at += used;
            }
            Ok((Reply::Array(Some(items)), at))
        }
        _ => Err(bad("unknown reply type")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_resp() {
        assert_eq!(parse(b"+OK\r\n").unwrap().0, Reply::Status("OK".into()));
        assert_eq!(parse(b":42\r\n").unwrap().0.as_int(), Some(42));
        assert!(parse(b"$-1\r\n").unwrap().0.is_nil());
        assert_eq!(parse(b"$2\r\nhi\r\n").unwrap().0.as_str(), Some("hi"));
        let (arr, used) = parse(b"*2\r\n$1\r\na\r\n:1\r\n").unwrap();
        assert_eq!(used, 15);
        assert_eq!(
            arr,
            Reply::Array(Some(vec![Reply::Bulk(Some(b"a".to_vec())), Reply::Int(1)]))
        );
        assert!(parse(b"$5\r\nhi\r\n").is_err());
    }
}
