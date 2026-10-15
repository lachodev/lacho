//! Durable dump at `/data/dump.rdb`. Closed after save/load (no lingering fds).

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::path::Path;

use crate::store::{Entry, Store, Value};

const MAGIC: &[u8; 4] = b"LKV1";
const VERSION: u32 = 1;
const TY_STRING: u8 = 0;
const TY_HASH: u8 = 1;
const TY_LIST: u8 = 2;

pub fn save(path: &Path, store: &mut Store) -> io::Result<()> {
    store.expire_due();
    let mut buf = Vec::new();
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_be_bytes());
    buf.extend_from_slice(&(store.entries.len() as u32).to_be_bytes());
    for (key, entry) in &store.entries {
        let ty = match &entry.value {
            Value::String(_) => TY_STRING,
            Value::Hash(_) => TY_HASH,
            Value::List(_) => TY_LIST,
        };
        buf.push(ty);
        put_bytes(&mut buf, key);
        buf.extend_from_slice(&entry.expire_at_ms.unwrap_or(0).to_be_bytes());
        match &entry.value {
            Value::String(v) => put_bytes(&mut buf, v),
            Value::Hash(map) => {
                buf.extend_from_slice(&(map.len() as u32).to_be_bytes());
                for (k, v) in map {
                    put_bytes(&mut buf, k);
                    put_bytes(&mut buf, v);
                }
            }
            Value::List(list) => {
                buf.extend_from_slice(&(list.len() as u32).to_be_bytes());
                for v in list {
                    put_bytes(&mut buf, v);
                }
            }
        }
    }
    // Write then drop the File so no fd survives a later heap dump.
    std::fs::write(path, buf)?;
    Ok(())
}

pub fn load(path: &Path, store: &mut Store) -> io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    drop(file);
    parse_into(&buf, store)
}

fn parse_into(buf: &[u8], store: &mut Store) -> io::Result<()> {
    let mut i = 0;
    if buf.len() < 8 || &buf[0..4] != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not an LKV1 dump"));
    }
    i += 4;
    let version = u32_be(buf, &mut i)?;
    if version != VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported dump version"));
    }
    let n = u32_be(buf, &mut i)? as usize;
    store.entries.clear();
    for _ in 0..n {
        let ty = *buf.get(i).ok_or_else(trunc)?;
        i += 1;
        let key = get_bytes(buf, &mut i)?;
        let expire = u64_be(buf, &mut i)?;
        let expire_at_ms = if expire == 0 { None } else { Some(expire) };
        let value = match ty {
            TY_STRING => Value::String(get_bytes(buf, &mut i)?),
            TY_HASH => {
                let m = u32_be(buf, &mut i)? as usize;
                let mut map = HashMap::with_capacity(m);
                for _ in 0..m {
                    let k = get_bytes(buf, &mut i)?;
                    let v = get_bytes(buf, &mut i)?;
                    map.insert(k, v);
                }
                Value::Hash(map)
            }
            TY_LIST => {
                let m = u32_be(buf, &mut i)? as usize;
                let mut list = VecDeque::with_capacity(m);
                for _ in 0..m {
                    list.push_back(get_bytes(buf, &mut i)?);
                }
                Value::List(list)
            }
            _ => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown value type"));
            }
        };
        store.entries.insert(
            key,
            Entry {
                value,
                expire_at_ms,
            },
        );
    }
    Ok(())
}

fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn get_bytes(buf: &[u8], i: &mut usize) -> io::Result<Vec<u8>> {
    let n = u32_be(buf, i)? as usize;
    if *i + n > buf.len() {
        return Err(trunc());
    }
    let out = buf[*i..*i + n].to_vec();
    *i += n;
    Ok(out)
}

fn u32_be(buf: &[u8], i: &mut usize) -> io::Result<u32> {
    if *i + 4 > buf.len() {
        return Err(trunc());
    }
    let mut b = [0u8; 4];
    b.copy_from_slice(&buf[*i..*i + 4]);
    *i += 4;
    Ok(u32::from_be_bytes(b))
}

fn u64_be(buf: &[u8], i: &mut usize) -> io::Result<u64> {
    if *i + 8 > buf.len() {
        return Err(trunc());
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[*i..*i + 8]);
    *i += 8;
    Ok(u64::from_be_bytes(b))
}

fn trunc() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated dump")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Value;

    #[test]
    fn save_load_strings() {
        let dir = std::env::temp_dir().join(format!("lacho-valkey-rdb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("dump.rdb");
        let mut store = Store::default();
        store.insert(b"k".to_vec(), Value::String(b"v".to_vec()), None);
        save(&path, &mut store).unwrap();
        let mut loaded = Store::default();
        load(&path, &mut loaded).unwrap();
        match loaded.get(b"k").map(|e| &e.value) {
            Some(Value::String(v)) => assert_eq!(v, b"v"),
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
