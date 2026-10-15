use std::collections::{HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub enum Value {
    String(Vec<u8>),
    Hash(HashMap<Vec<u8>, Vec<u8>>),
    List(VecDeque<Vec<u8>>),
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub value: Value,
    /// Unix epoch milliseconds. `None` = no expiry.
    pub expire_at_ms: Option<u64>,
}

#[derive(Default, Debug)]
pub struct Store {
    pub entries: HashMap<Vec<u8>, Entry>,
}

impl Store {
    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn expire_due(&mut self) {
        let now = Self::now_ms();
        self.entries
            .retain(|_, e| e.expire_at_ms.map(|t| t > now).unwrap_or(true));
    }

    pub fn get(&mut self, key: &[u8]) -> Option<&Entry> {
        self.expire_due();
        let expired = self
            .entries
            .get(key)
            .and_then(|e| e.expire_at_ms)
            .map(|t| t <= Self::now_ms())
            .unwrap_or(false);
        if expired {
            self.entries.remove(key);
            return None;
        }
        self.entries.get(key)
    }

    pub fn get_mut(&mut self, key: &[u8]) -> Option<&mut Entry> {
        if self.get(key).is_none() {
            return None;
        }
        self.entries.get_mut(key)
    }

    pub fn insert(&mut self, key: Vec<u8>, value: Value, expire_at_ms: Option<u64>) {
        self.entries.insert(key, Entry { value, expire_at_ms });
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<Entry> {
        self.get(key)?;
        self.entries.remove(key)
    }

    pub fn len(&mut self) -> usize {
        self.expire_due();
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}
