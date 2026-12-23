//! The names that a JSON object's members have so far.

use crate::out::Out;
use crate::text;

const START: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a, from a hash of the bytes before.
fn hash(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash = (hash ^ byte as u64).wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// How often each number was counted. Few are, so a list is searched until it is long.
struct Counts {
    list: Vec<(u64, u32)>,
    /// An open-addressed table of places in `list` plus one, once that has `LONG` of them.
    table: Vec<u32>,
}

const LONG: usize = 16;

impl Counts {
    fn new() -> Counts {
        Counts {
            list: Vec::new(),
            table: Vec::new(),
        }
    }

    fn slot(&self, key: u64) -> usize {
        let mask = self.table.len() - 1;
        let mut slot = (key ^ key >> 32) as usize & mask;
        loop {
            let entry = self.table[slot];
            if entry == 0 || self.list[entry as usize - 1].0 == key {
                return slot;
            }
            slot = (slot + 1) & mask;
        }
    }

    fn find(&self, key: u64) -> Option<usize> {
        if self.table.is_empty() {
            return self.list.iter().position(|entry| entry.0 == key);
        }
        match self.table[self.slot(key)] {
            0 => None,
            entry => Some(entry as usize - 1),
        }
    }

    fn has(&self, key: u64) -> bool {
        self.find(key).is_some()
    }

    /// Counts `key`, and gives how often it was before.
    fn count(&mut self, key: u64) -> u32 {
        if let Some(at) = self.find(key) {
            let count = self.list[at].1;
            self.list[at].1 = count + 1;
            return count;
        }
        self.list.push((key, 1));
        if self.list.len() * 2 > self.table.len() && self.list.len() >= LONG {
            let size = (self.table.len() * 2).max(LONG * 4);
            self.table.clear();
            self.table.resize(size, 0);
            for at in 0..self.list.len() {
                let slot = self.slot(self.list[at].0);
                self.table[slot] = at as u32 + 1;
            }
        } else if !self.table.is_empty() {
            let slot = self.slot(key);
            self.table[slot] = self.list.len() as u32;
        }
        0
    }
}

/// Numbers the members of one name: the second `X` is `X_1`. A number that would make a key
/// that is there already, such as a member that is itself named `X_1`, is passed over.
pub struct Keys {
    numbers: Counts,
    seen: Counts,
}

impl Keys {
    pub fn new() -> Keys {
        Keys {
            numbers: Counts::new(),
            seen: Counts::new(),
        }
    }

    /// The number for the next member of this name, which is 0 for the first.
    pub fn next(&mut self, name: &[u8]) -> u32 {
        let name = hash(START, name);
        loop {
            let number = self.numbers.count(name);
            let mut key = name;
            if number != 0 {
                let mut digits = Out::with_capacity(16);
                digits.push(b'_');
                text::decimal(&mut digits, number as u64);
                key = hash(name, digits.bytes());
            }
            if !self.seen.has(key) {
                self.seen.count(key);
                return number;
            }
        }
    }
}

/// Ends a key whose name was written after a quote.
pub fn end_key(out: &mut Out, number: u32) {
    if number != 0 {
        out.push(b'_');
        text::decimal(out, number as u64);
    }
    out.put(b"\":");
}

pub fn put_key(out: &mut Out, name: &[u8], number: u32) {
    out.push(b'"');
    out.put(name);
    end_key(out, number);
}

/// Whether `name` ends in `_` and digits, as a numbered key does.
pub fn is_numbered(name: &[u8]) -> bool {
    let mut at = name.len();
    while at > 0 && name[at - 1] >= b'0' && name[at - 1] <= b'9' {
        at -= 1;
    }
    at > 0 && at < name.len() && name[at - 1] == b'_'
}
