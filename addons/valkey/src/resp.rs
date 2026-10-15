//! RESP2 codec. Incomplete frames return `None` so the caller can wait.

#[derive(Clone, Debug, PartialEq)]
pub enum Resp {
    Nil,
    Simple(Vec<u8>),
    Error(Vec<u8>),
    Int(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<Resp>>),
}

pub fn encode(value: &Resp) -> Vec<u8> {
    let mut out = Vec::new();
    write_resp(&mut out, value);
    out
}

fn write_resp(out: &mut Vec<u8>, value: &Resp) {
    match value {
        Resp::Nil | Resp::Bulk(None) => out.extend_from_slice(b"$-1\r\n"),
        Resp::Simple(s) => {
            out.push(b'+');
            out.extend_from_slice(s);
            out.extend_from_slice(b"\r\n");
        }
        Resp::Error(s) => {
            out.push(b'-');
            out.extend_from_slice(s);
            out.extend_from_slice(b"\r\n");
        }
        Resp::Int(n) => {
            out.push(b':');
            out.extend_from_slice(n.to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Resp::Bulk(Some(s)) => {
            out.push(b'$');
            out.extend_from_slice(s.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(s);
            out.extend_from_slice(b"\r\n");
        }
        Resp::Array(None) => out.extend_from_slice(b"*-1\r\n"),
        Resp::Array(Some(items)) => {
            out.push(b'*');
            out.extend_from_slice(items.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            for item in items {
                write_resp(out, item);
            }
        }
    }
}

pub fn ok() -> Resp {
    Resp::Simple(b"OK".to_vec())
}

pub fn pong() -> Resp {
    Resp::Simple(b"PONG".to_vec())
}

pub fn err(msg: impl AsRef<[u8]>) -> Resp {
    let mut s = b"ERR ".to_vec();
    s.extend_from_slice(msg.as_ref());
    Resp::Error(s)
}

pub fn bulk(bytes: impl Into<Vec<u8>>) -> Resp {
    Resp::Bulk(Some(bytes.into()))
}

pub fn nil() -> Resp {
    Resp::Bulk(None)
}

pub fn integer(n: i64) -> Resp {
    Resp::Int(n)
}

/// Parse one complete RESP value. `None` if the buffer is a truncated frame.
pub fn parse(input: &[u8]) -> Option<(Resp, usize)> {
    parse_at(input, 0)
}

fn parse_at(input: &[u8], offset: usize) -> Option<(Resp, usize)> {
    if offset >= input.len() {
        return None;
    }
    match input[offset] {
        b'+' => parse_line(input, offset + 1).map(|(s, n)| (Resp::Simple(s), n)),
        b'-' => parse_line(input, offset + 1).map(|(s, n)| (Resp::Error(s), n)),
        b':' => parse_line(input, offset + 1).and_then(|(s, n)| {
            let text = std::str::from_utf8(&s).ok()?;
            Some((Resp::Int(text.parse().ok()?), n))
        }),
        b'$' => {
            let (len_bytes, hdr_end) = parse_line(input, offset + 1)?;
            let n: i64 = std::str::from_utf8(&len_bytes).ok()?.parse().ok()?;
            if n < 0 {
                return Some((Resp::Bulk(None), hdr_end));
            }
            let n = n as usize;
            let data_end = hdr_end + n;
            let crlf_end = data_end + 2;
            if input.len() < crlf_end {
                return None;
            }
            if &input[data_end..crlf_end] != b"\r\n" {
                return None;
            }
            Some((Resp::Bulk(Some(input[hdr_end..data_end].to_vec())), crlf_end))
        }
        b'*' => {
            let (len_bytes, hdr_end) = parse_line(input, offset + 1)?;
            let n: i64 = std::str::from_utf8(&len_bytes).ok()?.parse().ok()?;
            if n < 0 {
                return Some((Resp::Array(None), hdr_end));
            }
            let mut items = Vec::with_capacity(n as usize);
            let mut cur = hdr_end;
            for _ in 0..n {
                let (item, next) = parse_at(input, cur)?;
                items.push(item);
                cur = next;
            }
            Some((Resp::Array(Some(items)), cur))
        }
        _ => parse_inline(input, offset),
    }
}

fn parse_line(input: &[u8], offset: usize) -> Option<(Vec<u8>, usize)> {
    let slice = input.get(offset..)?;
    let pos = slice.windows(2).position(|w| w == b"\r\n")?;
    Some((slice[..pos].to_vec(), offset + pos + 2))
}

fn parse_inline(input: &[u8], offset: usize) -> Option<(Resp, usize)> {
    let (line, end) = parse_line(input, offset)?;
    if line.is_empty() {
        return Some((Resp::Array(Some(Vec::new())), end));
    }
    let parts: Vec<Resp> = line
        .split(|b| *b == b' ')
        .filter(|p| !p.is_empty())
        .map(|p| Resp::Bulk(Some(p.to_vec())))
        .collect();
    Some((Resp::Array(Some(parts)), end))
}

/// Walk a buffer of pipelined commands. Stops at the first incomplete frame.
pub fn parse_all(input: &[u8]) -> Result<(Vec<Resp>, usize), &'static str> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < input.len() {
        match parse_at(input, offset) {
            Some((value, next)) => {
                out.push(value);
                offset = next;
            }
            None => break,
        }
    }
    Ok((out, offset))
}

impl Resp {
    pub fn as_bulk(&self) -> Option<&[u8]> {
        match self {
            Resp::Bulk(Some(b)) | Resp::Simple(b) => Some(b),
            _ => None,
        }
    }

    pub fn into_cmd_args(self) -> Option<Vec<Vec<u8>>> {
        match self {
            Resp::Array(Some(items)) => {
                let mut args = Vec::with_capacity(items.len());
                for item in items {
                    args.push(item.as_bulk()?.to_vec());
                }
                Some(args)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_round_trip() {
        let raw = b"*1\r\n$4\r\nPING\r\n";
        let (value, n) = parse(raw).unwrap();
        assert_eq!(n, raw.len());
        assert_eq!(value.into_cmd_args().unwrap(), vec![b"PING".to_vec()]);
        assert_eq!(encode(&pong()), b"+PONG\r\n");
    }

    #[test]
    fn incomplete_bulk_returns_none() {
        assert!(parse(b"$6\r\nFOO").is_none());
    }
}
