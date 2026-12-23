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

/// What is known of a key, or of the members of one name.
struct Entry {
    /// The hash of the key or the name.
    hash: u64,
    /// How many members of that name there were.
    count: u32,
    /// Whether a member has this key.
    is_key: bool,
}

/// Numbers the members of one name: the second `X` is `X_1`. A number that would make a key
/// that is there already, such as a member that is itself named `X_1`, is passed over.
///
/// One of these serves an object and all those in it.
#[derive(Default)]
pub struct Keys {
    /// The entries of every open object, the innermost one's last.
    entries: Vec<Entry>,
    /// Where the innermost object's start.
    start: usize,
    /// An open-addressed table of the innermost object's entries, by their place plus one. It is
    /// empty until there are `LONG`, and till then they are searched.
    table: Vec<u32>,
}

/// What `Keys` goes back to at the end of an object.
pub struct Outer {
    start: usize,
    table: Vec<u32>,
}

const LONG: usize = 16;

impl Keys {
    /// Starts an object in the one that is open.
    pub fn open(&mut self) -> Outer {
        let outer = Outer {
            start: self.start,
            table: std::mem::take(&mut self.table),
        };
        self.start = self.entries.len();
        outer
    }

    /// Ends the innermost object, which began when `open` gave `outer`.
    pub fn close(&mut self, outer: Outer) {
        self.entries.truncate(self.start);
        self.start = outer.start;
        self.table = outer.table;
    }

    /// The place in the table of the entry for `hash`, or where it would go.
    fn slot(&self, hash: u64) -> usize {
        let mask = self.table.len() - 1;
        let mut slot = (hash ^ hash >> 32) as usize & mask;
        loop {
            let entry = self.table[slot];
            if entry == 0 || self.entries[entry as usize - 1].hash == hash {
                return slot;
            }
            slot = (slot + 1) & mask;
        }
    }

    /// The place of the innermost object's entry for `hash`, which is new if there was none.
    fn entry(&mut self, hash: u64) -> usize {
        let new = self.entries.len();
        if self.table.is_empty() {
            for at in self.start..new {
                if self.entries[at].hash == hash {
                    return at;
                }
            }
        } else {
            let slot = self.slot(hash);
            if self.table[slot] != 0 {
                return self.table[slot] as usize - 1;
            }
            self.table[slot] = new as u32 + 1;
        }
        self.entries.push(Entry {
            hash,
            count: 0,
            is_key: false,
        });
        let len = new + 1 - self.start;
        if len >= LONG && len * 2 > self.table.len() {
            self.table.clear();
            self.table.resize((len * 4).next_power_of_two(), 0);
            for at in self.start..=new {
                let slot = self.slot(self.entries[at].hash);
                self.table[slot] = at as u32 + 1;
            }
        }
        new
    }

    /// The number for the next member of this name, which is 0 for the first.
    pub fn next(&mut self, name: &[u8]) -> u32 {
        let name = hash(START, name);
        let at = self.entry(name);
        loop {
            let number = self.entries[at].count;
            self.entries[at].count = number + 1;
            let key = if number == 0 {
                at
            } else {
                self.entry(numbered(name, number))
            };
            if !self.entries[key].is_key {
                self.entries[key].is_key = true;
                return number;
            }
        }
    }
}

/// The hash of a name, whose own hash is `name`, with `_` and `number` after it.
fn numbered(name: u64, number: u32) -> u64 {
    let mut digits = [0; 10];
    let mut at = digits.len();
    let mut rest = number;
    while rest != 0 {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    hash(hash(name, b"_"), &digits[at..])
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
