use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply, Value};

use lacho_guest_io::abi;

use crate::op;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddonError {
    /// The addon is not attached to this app, or the host could not reach it.
    /// The host logs the cause in the app's logs.
    Unavailable(String),
    /// The addon ran the call and returned an error (bad SQL, wrong type...).
    Failed(String),
    /// The reply could not be decoded.
    Protocol(String),
}

impl std::fmt::Display for AddonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddonError::Unavailable(m) => write!(f, "addon unavailable: {m}"),
            AddonError::Failed(m) => f.write_str(m),
            AddonError::Protocol(m) => write!(f, "addon protocol error: {m}"),
        }
    }
}

impl std::error::Error for AddonError {}

pub(crate) async fn call(kind: &str, method: &str, args: Value) -> Result<Value, AddonError> {
    let packet = encode_call(&Call {
        method: method.to_string(),
        args,
    })
    .map_err(|e| AddonError::Protocol(e.to_string()))?;
    let pending = op::submit(abi::OP_ADDON, &abi::encode_addon_op(kind, &packet));
    // Requests can be large; do not keep them alive while waiting.
    drop(packet);
    let (status, bytes) = pending.await;
    if status != abi::STATUS_OK {
        return Err(AddonError::Unavailable(String::from_utf8_lossy(&bytes).into_owned()));
    }
    match decode_reply(&bytes).map_err(|e| AddonError::Protocol(e.to_string()))? {
        Reply::Ok(v) => Ok(v),
        Reply::Err(e) => Err(AddonError::Failed(e)),
    }
}

pub(crate) fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub(crate) fn field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    match v {
        Value::Map(entries) => entries.iter().find(|(k, _)| k == name).map(|(_, v)| v),
        _ => None,
    }
}
