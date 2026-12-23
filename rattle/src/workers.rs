//! Reading, rendering and writing a log's chunks, on several threads.
//!
//! Each worker takes the next chunk, renders it, and leaves the result at its place. Whoever
//! brings the one whose turn it is writes it, and those after it that are there.

use std::io::{self, Write};
use std::sync::{Condvar, Mutex};
use std::thread;

use crate::bytes::Error;
use crate::chunk::{CHUNK, Format, Writer};
use crate::file::{Chunk, Fatal, Log};
use crate::out::Out;

/// A thread's stack, which is as large as Linux makes the first thread's.
const STACK: usize = 8 << 20;

/// How many records and chunks couldn't be read.
#[derive(Clone, Copy, Default)]
pub struct Missing {
    pub records: usize,
    pub chunks: usize,
}

/// A chunk on its way through a worker, and what the worker makes of it.
struct Batch {
    data: Vec<u8>,
    out: Out,
    errors: Vec<Error>,
    /// The chunk's number.
    number: u64,
    /// Whether the one error is the chunk's.
    is_lost: bool,
}

/// Where the workers get their chunks.
struct Input {
    log: Log,
    /// The place of the next chunk in the output.
    next: u64,
    is_over: bool,
    error: Option<io::Error>,
}

/// Where the workers leave their batches.
struct Output {
    /// The batches that wait for their turn, each at its place modulo the length.
    parked: Vec<Option<Batch>>,
    /// The batches that were written, for the next chunks. The last one is the one to take,
    /// because the caches still have it.
    free: Vec<Batch>,
    /// How many more batches may be made.
    more: usize,
    /// The place of the next batch to write.
    next: u64,
    missing: Missing,
    error: Option<io::Error>,
}

struct Shared {
    format: Format,
    input: Mutex<Input>,
    output: Mutex<Output>,
    /// Notified for each batch that becomes free.
    is_free: Condvar,
}

/// Writes all the records of `log` to standard output, on `workers` threads.
///
/// There are at most two batches for each worker, so memory stays bounded. A worker takes one
/// before it takes a chunk. So if all the others wait for one slow chunk, the worker that has
/// that chunk has its batch too, and goes on.
pub fn dump(log: Log, format: Format, workers: usize) -> Result<Missing, Fatal> {
    let count = if workers == 1 { 1 } else { workers * 2 };
    let mut parked = Vec::new();
    parked.resize_with(count, || None);
    let shared = Shared {
        format,
        input: Mutex::new(Input {
            log,
            next: 0,
            is_over: false,
            error: None,
        }),
        output: Mutex::new(Output {
            parked,
            free: Vec::new(),
            more: count,
            next: 0,
            missing: Missing::default(),
            error: None,
        }),
        is_free: Condvar::new(),
    };
    thread::scope(|scope| {
        for _ in 1..workers {
            let worker = thread::Builder::new().stack_size(STACK);
            // Fewer workers do as well, if the system has no room for another.
            if worker.spawn_scoped(scope, || shared.work()).is_err() {
                break;
            }
        }
        shared.work();
    });
    let output = shared.output.into_inner().unwrap();
    if let Some(error) = output.error {
        return Err(Fatal::Io(error));
    }
    if let Some(error) = shared.input.into_inner().unwrap().error {
        return Err(Fatal::Io(error));
    }
    io::stdout().flush()?;
    Ok(output.missing)
}

impl Shared {
    /// Renders chunks until there are none left.
    fn work(&self) {
        let mut writer = Writer::new(self.format);
        loop {
            let mut batch = self.take_batch();
            let taken = self.input.lock().unwrap().take(&mut batch.data);
            let Some((place, chunk)) = taken else {
                self.output.lock().unwrap().free.push(batch);
                // Another worker may wait for a batch only to find that nothing is left.
                self.is_free.notify_one();
                return;
            };
            batch.number = chunk.number;
            batch.errors.clear();
            batch.is_lost = false;
            match chunk.header {
                Ok(header) => {
                    let data = &batch.data[..chunk.len];
                    writer.chunk(data, &header, &mut batch.out, &mut batch.errors);
                }
                Err(error) => {
                    batch.out.clear();
                    batch.errors.push(error);
                    batch.is_lost = true;
                }
            }
            if !self.put(place, batch) {
                self.input.lock().unwrap().is_over = true;
            }
        }
    }

    /// Gives a free batch, or a new one, or waits for one.
    fn take_batch(&self) -> Batch {
        let mut output = self.output.lock().unwrap();
        loop {
            if let Some(batch) = output.free.pop() {
                return batch;
            }
            if output.more > 0 {
                output.more -= 1;
                drop(output);
                return Batch {
                    data: vec![0; CHUNK],
                    out: Out::with_capacity(8 * CHUNK),
                    errors: Vec::new(),
                    number: 0,
                    is_lost: false,
                };
            }
            output = self.is_free.wait(output).unwrap();
        }
    }

    /// Leaves a batch at its place, and writes those whose turn it is. Gives whether the output
    /// takes more.
    fn put(&self, place: u64, batch: Batch) -> bool {
        let mut output = self.output.lock().unwrap();
        let count = output.parked.len() as u64;
        output.parked[(place % count) as usize] = Some(batch);
        loop {
            let turn = (output.next % count) as usize;
            let Some(batch) = output.parked[turn].take() else {
                return output.error.is_none();
            };
            output.next += 1;
            output.write(&batch);
            output.free.push(batch);
            self.is_free.notify_one();
        }
    }
}

impl Input {
    /// Reads the next chunk into `buffer`, and says what its place in the output is.
    fn take(&mut self, buffer: &mut [u8]) -> Option<(u64, Chunk)> {
        if self.is_over {
            return None;
        }
        match self.log.next_chunk(buffer) {
            Ok(Some(chunk)) => {
                self.next += 1;
                return Some((self.next - 1, chunk));
            }
            Ok(None) => {}
            Err(error) => self.error = Some(error),
        }
        self.is_over = true;
        None
    }
}

impl Output {
    fn write(&mut self, batch: &Batch) {
        if self.error.is_some() {
            return;
        }
        for error in &batch.errors {
            eprintln!(
                "Error: chunk {}, at {:#x}: {}",
                batch.number, error.at, error.what
            );
        }
        if batch.is_lost {
            self.missing.chunks += 1;
        } else {
            self.missing.records += batch.errors.len();
        }
        if let Err(error) = io::stdout().write_all(batch.out.bytes()) {
            self.error = Some(error);
        }
    }
}
