//! Generic, allocation-bounded wire format for cross-WASM addon calls.
//!
//! The host routes by addon id and reads `method` only to tell writes from
//! reads when a disk limit is already exceeded. Addons interpret the args.

use std::fmt;

const CALL_MAGIC: &[u8; 4] = b"LAC1";
const REPLY_MAGIC: &[u8; 4] = b"LAR1";
const MAX_ITEMS: usize = 1_000_000;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Integer(i64),
    Real(f64),
    Text(Vec<u8>),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub method: String,
    pub args: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Ok(Value),
    Err(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProtocolError(&'static str);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProtocolError {}

pub fn encode_call(call: &Call) -> Result<Vec<u8>, ProtocolError> {
    let mut out = Vec::new();
    out.extend_from_slice(CALL_MAGIC);
    put_bytes(&mut out, call.method.as_bytes())?;
    put_value(&mut out, &call.args)?;
    Ok(out)
}

pub fn decode_call(bytes: &[u8]) -> Result<Call, ProtocolError> {
    let mut input = Input::new(bytes);
    input.expect(CALL_MAGIC)?;
    let method = String::from_utf8(input.bytes()?.to_vec())
        .map_err(|_| ProtocolError("method is not UTF-8"))?;
    let args = input.value()?;
    input.finish()?;
    Ok(Call { method, args })
}

pub fn encode_reply(reply: &Reply) -> Result<Vec<u8>, ProtocolError> {
    let mut out = Vec::new();
    out.extend_from_slice(REPLY_MAGIC);
    match reply {
        Reply::Ok(value) => {
            out.push(0);
            put_value(&mut out, value)?;
        }
        Reply::Err(message) => {
            out.push(1);
            put_bytes(&mut out, message.as_bytes())?;
        }
    }
    Ok(out)
}

pub fn decode_reply(bytes: &[u8]) -> Result<Reply, ProtocolError> {
    let mut input = Input::new(bytes);
    input.expect(REPLY_MAGIC)?;
    let status = input.u8()?;
    let reply = match status {
        0 => Reply::Ok(input.value()?),
        1 => Reply::Err(
            String::from_utf8(input.bytes()?.to_vec())
                .map_err(|_| ProtocolError("error message is not UTF-8"))?,
        ),
        _ => return Err(ProtocolError("unknown reply status")),
    };
    input.finish()?;
    Ok(reply)
}

impl Value {
    pub fn map_get<'a>(&'a self, key: &str) -> Option<&'a Value> {
        match self {
            Value::Map(entries) => entries
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(values) => Some(values),
            _ => None,
        }
    }

    pub fn as_text_str(&self) -> Option<String> {
        match self {
            Value::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Integer(value) => Some(*value),
            Value::Bool(value) => Some(i64::from(*value)),
            _ => None,
        }
    }
}

fn put_value(out: &mut Vec<u8>, value: &Value) -> Result<(), ProtocolError> {
    match value {
        Value::Null => out.push(0),
        Value::Bool(value) => {
            out.push(1);
            out.push(u8::from(*value));
        }
        Value::Integer(value) => {
            out.push(2);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Real(value) => {
            out.push(3);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Text(value) => {
            out.push(4);
            put_bytes(out, value)?;
        }
        Value::Bytes(value) => {
            out.push(5);
            put_bytes(out, value)?;
        }
        Value::List(values) => {
            out.push(6);
            put_u32(out, values.len())?;
            for value in values {
                put_value(out, value)?;
            }
        }
        Value::Map(entries) => {
            out.push(7);
            put_u32(out, entries.len())?;
            for (key, value) in entries {
                put_bytes(out, key.as_bytes())?;
                put_value(out, value)?;
            }
        }
    }
    Ok(())
}

fn put_u32(out: &mut Vec<u8>, value: usize) -> Result<(), ProtocolError> {
    let value = u32::try_from(value).map_err(|_| ProtocolError("field is too large"))?;
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ProtocolError> {
    put_u32(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

struct Input<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Input<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self
            .offset
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(ProtocolError("truncated packet"))?;
        let value = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(value)
    }

    fn expect(&mut self, expected: &[u8]) -> Result<(), ProtocolError> {
        if self.take(expected.len())? == expected {
            Ok(())
        } else {
            Err(ProtocolError("bad packet magic"))
        }
    }

    fn finish(&self) -> Result<(), ProtocolError> {
        if self.offset == self.bytes.len() {
            Ok(())
        } else {
            Err(ProtocolError("trailing packet bytes"))
        }
    }

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(bytes))
    }

    fn i64(&mut self) -> Result<i64, ProtocolError> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(i64::from_le_bytes(bytes))
    }

    fn f64(&mut self) -> Result<f64, ProtocolError> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(f64::from_le_bytes(bytes))
    }

    fn count(&mut self) -> Result<usize, ProtocolError> {
        let value = self.u32()? as usize;
        if value > MAX_ITEMS {
            Err(ProtocolError("packet contains too many items"))
        } else {
            Ok(value)
        }
    }

    fn bytes(&mut self) -> Result<&'a [u8], ProtocolError> {
        let length = self.u32()? as usize;
        self.take(length)
    }

    fn value(&mut self) -> Result<Value, ProtocolError> {
        match self.u8()? {
            0 => Ok(Value::Null),
            1 => Ok(Value::Bool(self.u8()? != 0)),
            2 => Ok(Value::Integer(self.i64()?)),
            3 => Ok(Value::Real(self.f64()?)),
            4 => Ok(Value::Text(self.bytes()?.to_vec())),
            5 => Ok(Value::Bytes(self.bytes()?.to_vec())),
            6 => {
                let count = self.count()?;
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    values.push(self.value()?);
                }
                Ok(Value::List(values))
            }
            7 => {
                let count = self.count()?;
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = String::from_utf8(self.bytes()?.to_vec())
                        .map_err(|_| ProtocolError("map key is not UTF-8"))?;
                    let value = self.value()?;
                    entries.push((key, value));
                }
                Ok(Value::Map(entries))
            }
            _ => Err(ProtocolError("unknown value tag")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_call_and_reply() {
        let call = Call {
            method: "exec".into(),
            args: Value::Map(vec![
                ("sql".into(), Value::Text(b"SELECT ?".to_vec())),
                (
                    "params".into(),
                    Value::List(vec![Value::Integer(42), Value::Bool(true)]),
                ),
            ]),
        };
        assert_eq!(decode_call(&encode_call(&call).unwrap()).unwrap(), call);

        let reply = Reply::Ok(Value::Map(vec![
            (
                "columns".into(),
                Value::List(vec![Value::Text(b"id".to_vec())]),
            ),
            (
                "rows".into(),
                Value::List(vec![Value::List(vec![Value::Integer(42)])]),
            ),
            ("changes".into(), Value::Integer(0)),
            ("last_insert_rowid".into(), Value::Integer(42)),
        ]));
        assert_eq!(decode_reply(&encode_reply(&reply).unwrap()).unwrap(), reply);
    }

    #[test]
    fn rejects_truncated_packet() {
        assert!(decode_call(b"LAC1\x04\0").is_err());
    }
}
