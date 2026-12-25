use crate::err::{ChunkError, EvtxError, InputError, Result};

use crate::AnsiCodec;
use crate::binxml::compiled::{
    ChunkBudget, CompiledRenderer, JsonProgram, MAX_RENDER_NODES, ProgramCache, ProgramStore,
    StoredProgram, XmlProgram, try_render_cached, try_render_compiled,
};
use crate::binxml::value_render::write_uint;
use crate::evtx_chunk::{
    ChunkMode, EVTX_CHUNK_HEADER_SIZE, EvtxChunk, EvtxChunkData, EvtxChunkHeader, RawRecord,
};
use crate::evtx_file_header::EvtxFileHeader;
use crate::evtx_record::SerializedEvtxRecord;
use crate::in_order;
use crate::mta::MtaFile;
use bumpalo::Bump;
use encoding_rs::WINDOWS_1252;

use log::{debug, info, trace, warn};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

use crate::EvtxRecord;
use std::fmt;
use std::fmt::Debug;
use std::iter::Iterator;
use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "multithreading")]
use rayon::spawn;

/// Without `multithreading`, `num_threads` is always 1, so `next_chunk_batch`
/// processes inline and never reaches this.
#[cfg(not(feature = "multithreading"))]
fn spawn(f: impl FnOnce()) {
    f()
}

/// Size in bytes of an EVTX chunk.
pub const EVTX_CHUNK_SIZE: usize = 65536;
/// Size in bytes of the EVTX file header block.
pub const EVTX_FILE_HEADER_SIZE: usize = 4096;

/// Where chunk `chunk_number` starts in the file, if that fits a `u64`.
fn chunk_offset(chunk_number: u64) -> Option<u64> {
    chunk_number
        .checked_mul(EVTX_CHUNK_SIZE as u64)?
        .checked_add(EVTX_FILE_HEADER_SIZE as u64)
}

/// The bytes of chunk `chunk_number` of `data`: 64 KiB, or fewer where `data` ends. The end of
/// the data is a short read, not an error: an error is the reader's (a disk that can't be
/// read, an exception from a Python file object).
pub(crate) fn read_chunk_bytes<T: Read + Seek + ?Sized>(
    data: &mut T,
    chunk_number: u64,
) -> std::result::Result<Vec<u8>, ChunkError> {
    let mut bytes = Vec::new();
    read_chunk_into(data, chunk_number, &mut bytes)?;
    Ok(bytes)
}

/// Read into a reusable buffer, keeping only the bytes read on success.
fn read_chunk_into<T: Read + Seek + ?Sized>(
    data: &mut T,
    chunk_number: u64,
    bytes: &mut Vec<u8>,
) -> std::result::Result<(), ChunkError> {
    // No file reaches an offset that doesn't fit.
    let offset = chunk_offset(chunk_number).ok_or(ChunkError::IncompleteChunk)?;
    data.seek(SeekFrom::Start(offset))
        .map_err(ChunkError::FailedToSeekToChunk)?;
    fill_chunk(bytes, |buf, _| data.read(buf))
}

/// Fill `bytes` with up to one chunk, calling `read(buf, filled)` to read the bytes that start
/// `filled` bytes into the chunk until it returns 0 or the chunk is full.
fn fill_chunk(
    bytes: &mut Vec<u8>,
    mut read: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
) -> std::result::Result<(), ChunkError> {
    // A reused buffer can still hold an earlier chunk's bytes, and resizing it keeps them.
    // Reading writes `bytes[..filled]` and the truncate below drops everything after that, so
    // a short read never leaves an earlier chunk's bytes in the result.
    bytes.resize(EVTX_CHUNK_SIZE, 0);
    let mut filled = 0;
    while filled < bytes.len() {
        match read(&mut bytes[filled..], filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(ChunkError::FailedToReadChunk(err)),
        }
    }
    bytes.truncate(filled);
    Ok(())
}

/// The file that the parser and its worker threads share (see [`EvtxParser::from_file`]).
/// Only Unix can read a file at an offset without moving its position, which the parser's own
/// reads use; Windows' `seek_read` moves it. Elsewhere there is no such file, and no value of
/// this type can be made.
#[cfg(all(unix, feature = "multithreading"))]
type ChunkFile = Arc<File>;
#[cfg(not(all(unix, feature = "multithreading")))]
type ChunkFile = Arc<std::convert::Infallible>;

#[cfg(all(unix, feature = "multithreading"))]
fn shared_file(file: &ChunkFile) -> &File {
    file
}

#[cfg(not(all(unix, feature = "multithreading")))]
fn shared_file(file: &ChunkFile) -> &File {
    match **file {}
}

/// [`read_chunk_into`], reading at the chunk's offset instead of seeking, so that the file's
/// position doesn't move.
#[cfg(all(unix, feature = "multithreading"))]
fn read_chunk_at(
    file: &ChunkFile,
    chunk_number: u64,
    bytes: &mut Vec<u8>,
) -> std::result::Result<(), ChunkError> {
    use std::os::unix::fs::FileExt;
    let offset = chunk_offset(chunk_number).ok_or(ChunkError::IncompleteChunk)?;
    fill_chunk(bytes, |buf, filled| file.read_at(buf, offset + filled))
}

#[cfg(not(all(unix, feature = "multithreading")))]
fn read_chunk_at(file: &ChunkFile, _: u64, _: &mut Vec<u8>) -> std::result::Result<(), ChunkError> {
    match **file {}
}

/// What the parser reads its data through.
enum Reader<T> {
    /// The reader that it was given.
    Plain(T),
    /// A regular file from [`EvtxParser::from_file`]. The parser seeks and reads it through a
    /// shared reference, and its worker threads read whole chunks from it at their offsets.
    #[cfg_attr(not(all(unix, feature = "multithreading")), allow(dead_code))]
    Shared(ChunkFile),
}

impl<T: Read> Read for Reader<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Reader::Plain(data) => data.read(buf),
            Reader::Shared(file) => shared_file(file).read(buf),
        }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Reader::Plain(data) => data.read_exact(buf),
            Reader::Shared(file) => shared_file(file).read_exact(buf),
        }
    }
}

impl<T: Seek> Seek for Reader<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Reader::Plain(data) => data.seek(pos),
            Reader::Shared(file) => shared_file(file).seek(pos),
        }
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        match self {
            Reader::Plain(data) => data.stream_position(),
            Reader::Shared(file) => shared_file(file).stream_position(),
        }
    }
}

/// Read and validate a chunk, whether the caller seeks to it or a worker uses its offset.
fn read_checked_chunk(
    chunk_number: u64,
    mode: ChunkMode,
    buffer: &mut Vec<u8>,
    read: impl FnOnce(&mut Vec<u8>) -> std::result::Result<(), ChunkError>,
) -> Result<Option<EvtxChunkData>> {
    trace!("Reading chunk number `{}`", chunk_number);
    read(buffer).map_err(|err| EvtxError::chunk(chunk_number, err))?;
    chunk_from_bytes(buffer, chunk_number, mode)
}

/// Check chunk `chunk_number` in `buffer`. A nonempty chunk takes the buffer. Empty
/// chunks in dirty logs leave it for the next read. If the final chunk is cut short
/// but its header is whole, read the records that fit.
pub(crate) fn chunk_from_bytes(
    buffer: &mut Vec<u8>,
    chunk_number: u64,
    mode: ChunkMode,
) -> Result<Option<EvtxChunkData>> {
    let amount_read = buffer.len();

    if amount_read < EVTX_CHUNK_HEADER_SIZE {
        return Err(EvtxError::chunk(chunk_number, ChunkError::IncompleteChunk));
    }

    // There might be empty chunks in the middle of a dirty file.
    if buffer.iter().all(|x| *x == 0) {
        return Ok(None);
    }

    let mut chunk = EvtxChunkData::read(std::mem::take(buffer), mode)
        .map_err(|e| EvtxError::chunk(chunk_number, e))?;
    chunk.number = Some(chunk_number);
    if amount_read < EVTX_CHUNK_SIZE {
        warn!(
            "Chunk {chunk_number} is cut off by the end of the file after {amount_read} of \
             its {EVTX_CHUNK_SIZE} bytes; reading the records that fit"
        );
    }
    Ok(Some(chunk))
}

/// Finds the first chunk of `data`, an EVTX file with `whole_chunks` whole chunks after its
/// header, whose number is in `numbers`: returns it, or the error reading it, with its number.
/// Chunks of zeros are skipped. A chunk that can't be read or parsed is an error, unless it is
/// past the whole chunks and is not a chunk: then the file ends. In recovery mode a full
/// chunk with bad magic defers the error to the record iterator.
pub(crate) fn find_next_chunk<T: Read + Seek + ?Sized>(
    data: &mut T,
    numbers: std::ops::Range<u64>,
    whole_chunks: u64,
    mode: ChunkMode,
    buffer: &mut Vec<u8>,
) -> Option<(Result<EvtxChunkData>, u64)> {
    for chunk_number in numbers {
        // Bytes past the last known whole chunk need a valid header to identify them.
        let mode = if mode == ChunkMode::Recover && chunk_number >= whole_chunks {
            ChunkMode::Read
        } else {
            mode
        };
        let chunk = read_checked_chunk(chunk_number, mode, buffer, |bytes| {
            read_chunk_into(data, chunk_number, bytes)
        });
        match chunk {
            Ok(Some(chunk)) => return Some((Ok(chunk), chunk_number)),
            // A dirty file can have chunks of zeros in the middle: read past them.
            Ok(None) => {}
            Err(err) => {
                // Past the last whole chunk there is a cut-off chunk, which is read like the
                // others, or the end of the file, or bytes that aren't a chunk.
                let not_a_chunk = matches!(
                    &err,
                    EvtxError::FailedToParseChunk { source, .. } if matches!(
                        **source,
                        ChunkError::IncompleteChunk | ChunkError::FailedToParseChunkHeader(_)
                    )
                );
                if chunk_number > whole_chunks || (chunk_number == whole_chunks && not_a_chunk) {
                    return None;
                }
                return Some((Err(err), chunk_number));
            }
        }
    }
    None
}

/// The input buffer and parse arena for one chunk in flight.
#[derive(Default)]
struct Scratch {
    data: Vec<u8>,
    /// Allocate the arena only when there is a nonempty chunk to parse.
    arena: Option<Bump>,
}

impl Scratch {
    /// Parses chunk `chunk_number` into the arena and gives it to `f`. The chunk took the buffer
    /// when it was read, so its bytes come back here with the arena.
    fn with_chunk<P>(
        &mut self,
        chunk_data: EvtxChunkData,
        chunk_number: u64,
        settings: &Arc<ParserSettings>,
        programs: &Arc<ProgramStore>,
        f: impl FnOnce(&mut EvtxChunk<'_>) -> P,
    ) -> P {
        let mut chunk = EvtxChunk::new_with_arena(
            &chunk_data.data,
            &chunk_data.header,
            Arc::clone(settings),
            (self.arena.take()).unwrap_or_else(|| Bump::with_capacity(EVTX_CHUNK_SIZE)),
            Arc::clone(programs),
            Some(chunk_number),
        );
        let payload = f(&mut chunk);
        self.arena = Some(chunk.arena);
        self.data = chunk_data.data;
        payload
    }
}

/// One processed chunk's payload plus its memory, for the next chunk to reuse.
struct ChunkBatch<P> {
    payload: P,
    scratch: Scratch,
}

/// Where a worker gets its chunk.
pub(crate) enum ChunkSource {
    /// Read already, by the walk over the chunks.
    Read(Result<EvtxChunkData>),
    /// A whole chunk, which the worker reads from this file.
    File(ChunkFile),
}

impl ChunkSource {
    /// The chunk, read and checked first if it is in the file (see [`chunk_from_bytes`]).
    /// `None` for an empty chunk.
    fn into_chunk(
        self,
        chunk_number: u64,
        mode: ChunkMode,
        buffer: &mut Vec<u8>,
    ) -> Option<Result<EvtxChunkData>> {
        match self {
            ChunkSource::Read(chunk) => Some(chunk),
            ChunkSource::File(file) => read_checked_chunk(chunk_number, mode, buffer, |bytes| {
                read_chunk_at(&file, chunk_number, bytes)
            })
            .transpose(),
        }
    }
}

/// The input to a chunk pipeline. The caller reads each chunk into a reusable buffer,
/// unless a worker can read a whole chunk at its file offset. The tag travels with the
/// chunk, including on error, so a rebuild can identify its input and a carve its losses.
pub(crate) trait ChunkInput<T> {
    fn next_numbered(&mut self, buffer: &mut Vec<u8>) -> Option<(Result<EvtxChunkData>, u64, T)>;

    fn claim_whole_chunk(&mut self) -> Option<(ChunkFile, u64, T)> {
        None
    }

    /// The next chunk for a worker, which reads it itself if it can.
    fn claim(&mut self, buffer: &mut Vec<u8>) -> Option<(ChunkSource, u64, T)> {
        if let Some((file, number, tag)) = self.claim_whole_chunk() {
            return Some((ChunkSource::File(file), number, tag));
        }
        let (chunk, number, tag) = self.next_numbered(buffer)?;
        Some((ChunkSource::Read(chunk), number, tag))
    }
}

impl<T, F> ChunkInput<T> for F
where
    F: FnMut(&mut Vec<u8>) -> Option<(Result<EvtxChunkData>, u64, T)>,
{
    fn next_numbered(&mut self, buffer: &mut Vec<u8>) -> Option<(Result<EvtxChunkData>, u64, T)> {
        self(buffer)
    }
}

/// Returns a function that parses the next chunk of the source that it is given and turns it
/// into a payload with `f` (a chunk that fails to read or parse becomes `on_err(err, tag)`). It
/// gives one payload per chunk, in the order of the source. Each chunk comes with its number in
/// its file and a `tag` that goes with it to `f`.
///
/// The Rayon pool keeps up to two chunks in flight per configured worker.
/// All chunks share a store of compiled templates keyed by contents.
///
/// The function borrows the source for one step at a time. A rebuild updates the same report
/// while reading inputs and while consuming their parsed chunks, both on the caller's thread.
pub(crate) fn next_chunk_batch<T, P, I>(
    settings: Arc<ParserSettings>,
    on_err: impl Fn(EvtxError, T) -> P + Send + Sync + Clone + 'static,
    f: impl Fn(&mut EvtxChunk<'_>, T) -> P + Send + Sync + Clone + 'static,
) -> impl FnMut(&mut I) -> Option<P>
where
    T: Send + 'static,
    P: Send + 'static,
    I: ChunkInput<T>,
{
    let schedule = Arc::clone(&settings);
    let mode = settings.chunk_mode();
    let programs = Arc::new(ProgramStore::default());
    let work =
        move |chunk_res: Result<EvtxChunkData>, chunk_number: u64, tag: T, mut scratch: Scratch| {
            let payload = match chunk_res {
                Ok(chunk_data) => {
                    scratch.with_chunk(chunk_data, chunk_number, &settings, &programs, |chunk| {
                        f(chunk, tag)
                    })
                }
                Err(err) => on_err(err, tag),
            };
            ChunkBatch { payload, scratch }
        };

    // Recycle each buffer and arena when its batch is yielded. The pool needs
    // at most one pair per chunk in flight.
    let mut pool: Vec<Scratch> = Vec::new();

    // `thread::Result` so a panicking `work` propagates to the consumer thread
    // (matching the old `par_iter().collect()` behavior) instead of hitting
    // rayon's global handler, which aborts the process by default.
    // Only the threaded path needs a channel. A batch without a payload is an empty
    // chunk that a worker read, which the walk skips.
    let mut channel = None;
    let mut reorder: std::collections::BTreeMap<u64, std::thread::Result<ChunkBatch<Option<P>>>> =
        std::collections::BTreeMap::new();
    let mut next_seq = 0u64;
    let mut next_yield = 0u64;
    let mut in_flight = 0usize;
    let mut exhausted = false;

    move |chunks| {
        // A caller can move an iterator into a Rayon worker between calls to next().
        // Stop queuing work there and finish earlier batches in order before reading inline.
        let num_threads = schedule.worker_count();
        let max_in_flight = num_threads.saturating_mul(2);
        loop {
            if in_flight == 0 {
                if exhausted {
                    return None;
                }
                if num_threads == 1 {
                    let mut scratch = pool.pop().unwrap_or_default();
                    let (chunk_res, chunk_number, tag) = chunks.next_numbered(&mut scratch.data)?;
                    let batch = work(chunk_res, chunk_number, tag, scratch);
                    pool.push(batch.scratch);
                    return Some(batch.payload);
                }
            }
            let (tx, rx) = channel.get_or_insert_with(
                std::sync::mpsc::channel::<(u64, std::thread::Result<ChunkBatch<Option<P>>>)>,
            );
            // Keep the pipeline full. The consumer thread walks the chunks and reads
            // those that workers don't; parsing + serialization go to the rayon pool.
            while num_threads > 1 && !exhausted && in_flight < max_in_flight {
                let mut scratch = pool.pop().unwrap_or_default();
                let Some((source, chunk_number, tag)) = chunks.claim(&mut scratch.data) else {
                    exhausted = true;
                    break;
                };
                let seq = next_seq;
                next_seq += 1;
                in_flight += 1;
                let tx = tx.clone();
                let work = work.clone();
                spawn(move || {
                    let batch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let chunk = source.into_chunk(chunk_number, mode, &mut scratch.data);
                        let Some(chunk_res) = chunk else {
                            return ChunkBatch {
                                payload: None,
                                scratch,
                            };
                        };
                        let batch = work(chunk_res, chunk_number, tag, scratch);
                        ChunkBatch {
                            payload: Some(batch.payload),
                            scratch: batch.scratch,
                        }
                    }));
                    // The receiver may be gone if the iterator was dropped.
                    let _ = tx.send((seq, batch));
                });
            }

            if let Some(batch) = reorder.remove(&next_yield) {
                next_yield += 1;
                in_flight -= 1;
                let batch = match batch {
                    Ok(batch) => batch,
                    Err(panic) => std::panic::resume_unwind(panic),
                };
                pool.push(batch.scratch);
                match batch.payload {
                    Some(payload) => return Some(payload),
                    // An empty chunk: keep the pipeline full and look at the next batch.
                    None => continue,
                }
            }

            if in_flight == 0 {
                return None;
            }

            // Only an iterator moved mid-stream can have outstanding work here on a
            // Rayon thread. Help the pool finish it instead of blocking its last worker.
            #[cfg(feature = "multithreading")]
            if num_threads == 1 {
                match rx.try_recv() {
                    Ok((seq, batch)) => {
                        reorder.insert(seq, batch);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        // Jobs from another pool can only finish there. Wait briefly
                        // for a batch before trying to help this pool again.
                        if rayon::yield_now() != Some(rayon::Yield::Executed)
                            && let Ok((seq, batch)) =
                                rx.recv_timeout(std::time::Duration::from_millis(1))
                        {
                            reorder.insert(seq, batch);
                        }
                    }
                    Err(_) => return None,
                }
                continue;
            }
            let (seq, batch) = rx.recv().ok()?;
            reorder.insert(seq, batch);
        }
    }
}

/// How records are rendered into a [`RenderedChunk`]. `evtx_dump` uses it; it is not part of
/// the supported API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOptions {
    /// The output format.
    pub format: RenderFormat,
    /// Whether each record starts with a line that gives its event record ID.
    pub record_numbers: bool,
}

/// The output format of a [`RenderedChunk`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderFormat {
    Xml,
    Json,
}

/// Renders the records of each chunk of `chunks` (see
/// [`EvtxParser::try_for_each_rendered_chunk`]), and lets `adjust` change them with the chunk's
/// tag before `f` gets them. `chunks` has `chunk_limit` chunks at most, so no more threads than
/// that render.
///
/// The threads that render call `f` too. One thread for all the calls would need every rendered
/// chunk moved to its core.
pub(crate) fn try_for_each_rendered<T, E: Send>(
    settings: Arc<ParserSettings>,
    mut chunks: impl ChunkInput<T> + Send,
    chunk_limit: u64,
    options: RenderOptions,
    adjust: impl Fn(&mut RenderedChunk, T) + Sync,
    mut f: impl FnMut(&mut RenderedChunk) -> std::result::Result<(), E> + Send,
) -> std::result::Result<(), E> {
    let mode = settings.chunk_mode();
    let programs = Arc::new(ProgramStore::default());
    in_order::run(
        settings.render_thread_count(chunk_limit),
        |scratch: &mut Scratch| chunks.claim(&mut scratch.data),
        |(source, chunk_number, tag), scratch, rendered: &mut RenderedChunk| {
            // New, or emptied by `pass_on`.
            debug_assert!(rendered.data.is_empty() && rendered.items.is_empty());
            match source.into_chunk(chunk_number, mode, &mut scratch.data) {
                Some(Ok(chunk_data)) => {
                    scratch.with_chunk(chunk_data, chunk_number, &settings, &programs, |chunk| {
                        match options.format {
                            RenderFormat::Json => {
                                render_chunk::<JsonProgram>(chunk, options.record_numbers, rendered)
                            }
                            RenderFormat::Xml => {
                                render_chunk::<XmlProgram>(chunk, options.record_numbers, rendered)
                            }
                        }
                        adjust(rendered, tag);
                    })
                }
                Some(Err(err)) => rendered.items.push(RenderedChunkItem::Failed(err)),
                // An empty chunk.
                None => {}
            }
        },
        |rendered| pass_on(rendered, &mut f),
    )
}

/// The most room for rendered bytes that a [`RenderedChunk`] keeps for a later chunk.
const KEPT_ROOM: usize = 16 * EVTX_CHUNK_SIZE;

/// Calls `f` with `rendered`, unless it is empty, then empties it for a later chunk.
///
/// The room of a chunk that rendered more than most is given back here and not when `rendered` is
/// used next, because it can lie unused until the end of the run.
fn pass_on<E>(
    rendered: &mut RenderedChunk,
    f: impl FnOnce(&mut RenderedChunk) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    // A worker that reads its chunk itself finds an empty one only here.
    if !rendered.items.is_empty() {
        f(rendered)?;
    }
    rendered.data.clear();
    rendered.data.shrink_to(KEPT_ROOM);
    rendered.items.clear();
    Ok(())
}

/// One record inside a [`RenderedChunk`]: either the half-open end offset of
/// its bytes in `RenderedChunk::data`, or the error it produced.
///
/// `Failed` holds the error of a record that failed to parse, in its place among the records, or of
/// a chunk that failed as a whole. The function that renders the chunks returns `Ok` all the same.
#[doc(hidden)]
#[derive(Debug)]
pub enum RenderedChunkItem {
    Record { event_record_id: u64, end: usize },
    Failed(EvtxError),
}

/// CLI-internal: a whole chunk's records rendered into one output buffer
/// (each record's bytes end with `\n`), with per-record items in record order.
///
/// A record that fails to parse is a [`RenderedChunkItem::Failed`] in `items`, in its place among
/// the records. A chunk that fails as a whole has that one item and no data.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct RenderedChunk {
    pub data: Vec<u8>,
    pub items: Vec<RenderedChunkItem>,
}

impl RenderedChunk {
    /// Each rendered record's ID and bytes, without the trailing `\n`. This leaves out the records
    /// that failed, without a sign of them. A caller that must not miss them reads `items`.
    pub fn records(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let mut start = 0;
        self.items.iter().filter_map(move |item| match *item {
            RenderedChunkItem::Record {
                event_record_id,
                end,
            } => {
                let record = &self.data[start..end - 1];
                start = end;
                Some((event_record_id, record))
            }
            RenderedChunkItem::Failed(_) => None,
        })
    }
}

/// Use the same compiled programs as `EvtxRecord::render_into`. With no
/// template cache this can only render a complete instance of known
/// templates. On a miss the iterator will decode this record as usual. An
/// error, such as output past the record's limit, is the record's error.
fn render_cached_record<'a>(
    chunk: &'a EvtxChunk<'a>,
    raw: &RawRecord<'a>,
    json: bool,
    renderer: &mut CompiledRenderer<'a>,
) -> Option<Result<SerializedEvtxRecord<Vec<u8>>>> {
    let mut data = Vec::new();
    let result = chunk
        .render_budget
        .render(MAX_RENDER_NODES, &mut data, |budget, out| {
            let caches = &mut chunk.render_caches.borrow_mut();
            try_render_cached(raw, chunk, caches, json, renderer, budget, out)
        });
    let id = raw.event_record_id;
    match result {
        Ok(false) => None,
        Ok(true) => Some(Ok(SerializedEvtxRecord {
            event_record_id: id,
            timestamp: raw.filetime.saturating_timestamp(),
            filetime: raw.filetime,
            data,
            recovered: raw.recovered,
        })),
        Err(err) => Some(Err(EvtxError::record(id, err))),
    }
}

/// Render all of a parsed chunk's records into `rendered`, which is empty, in `P`'s format.
fn render_chunk<P: StoredProgram>(
    chunk: &mut EvtxChunk<'_>,
    record_numbers: bool,
    rendered: &mut RenderedChunk,
) {
    use crate::binxml::ir::{IrTemplateCache, build_tree_from_binxml_bytes_direct};

    let chunk_ref: &EvtxChunk = chunk;
    let settings = &chunk_ref.settings;
    let RenderedChunk { data, items } = rendered;
    // A buffer that has no room yet starts with this much, because growing it copies it.
    data.reserve(2 * EVTX_CHUNK_SIZE);
    let templates = chunk_ref.estimated_template_buckets();
    let mut ir_cache = IrTemplateCache::with_capacity(templates, &chunk_ref.arena);
    // The estimate counts the used buckets of the template table. A bucket can hold several
    // templates, and a template has a program for each indentation it is used at, and one as a
    // record's root, so most chunks hold more programs than used buckets.
    let mut progs = ProgramCache::<P>::with_capacity(2 * templates);
    let mut renderer = CompiledRenderer::default();
    let budget = ChunkBudget::default();

    let mut raw_records = chunk_ref.iter_raw();
    while let Some(raw) = raw_records.next() {
        let raw = match raw {
            Ok(raw) => raw,
            Err(err) => {
                items.push(RenderedChunkItem::Failed(err));
                continue;
            }
        };
        let record_start = data.len();
        let event_record_id = raw.event_record_id;
        if record_numbers {
            // The CLI's banner, here so that the consumer writes the chunk at once.
            data.extend_from_slice(b"Record ");
            write_uint(data, event_record_id);
            if raw.recovered {
                data.extend_from_slice(b" (recovered)");
            }
            data.push(b'\n');
        }
        let body_start = data.len();
        let rendered = budget
            .render(MAX_RENDER_NODES, data, |budget, data| {
                let compiled = !settings.needs_tree_for_strings()
                    && try_render_compiled(
                        &raw,
                        chunk_ref,
                        Some(&mut ir_cache),
                        &mut progs,
                        &mut renderer,
                        budget,
                        data,
                    )?;
                if compiled {
                    return Ok(());
                }
                // Slow lane: fully materialize, then run the same walker the
                // compiler uses — one output semantics for every record shape.
                let mut tree = build_tree_from_binxml_bytes_direct(
                    raw.bytes,
                    chunk_ref,
                    &mut ir_cache,
                    budget,
                )?;
                settings.add_rendering_info(&mut tree, event_record_id, &chunk_ref.arena);
                P::render_tree(&tree, settings, budget, data)
            })
            // Errors match the shape of `into_xml_bytes`/`into_json_bytes`.
            .map_err(|err| EvtxError::record(event_record_id, err));
        match rendered {
            Ok(()) => {
                if raw.recovered {
                    P::mark_recovered(data, body_start);
                }
                data.push(b'\n');
                items.push(RenderedChunkItem::Record {
                    event_record_id,
                    end: data.len(),
                });
            }
            Err(err) => {
                data.truncate(record_start);
                if raw.recovered {
                    debug!("Skipping carved record {event_record_id}: {err:?}");
                    raw_records.rescan_after(&raw);
                } else {
                    items.push(RenderedChunkItem::Failed(err));
                }
            }
        }
    }
}

// Stable shim until https://github.com/rust-lang/rust/issues/59359 is merged.
// Taken from proposed std code.
pub trait ReadSeek: Read + Seek {
    fn tell(&mut self) -> io::Result<u64> {
        self.stream_position()
    }
    fn stream_len(&mut self) -> io::Result<u64> {
        let old_pos = self.tell()?;
        let len = self.seek(SeekFrom::End(0))?;

        // Avoid seeking a third time when we were already at the end of the
        // stream. The branch is usually way cheaper than a seek operation.
        if old_pos != len {
            self.seek(SeekFrom::Start(old_pos))?;
        }

        Ok(len)
    }
}

impl<T: Read + Seek> ReadSeek for T {}

/// Wraps a single `EvtxFileHeader`.
///
///
/// Example usage (single threaded):
///
/// ```rust
/// # use evtx::EvtxParser;
/// # let fp = std::path::PathBuf::from(format!("{}/samples/security.evtx", std::env::var("CARGO_MANIFEST_DIR").unwrap()));
///
///
/// let mut parser = EvtxParser::from_path(fp).unwrap();
///
/// for record in parser.records() {
///     match record {
///         Ok(r) => println!("Record {}\n{}", r.event_record_id, r.data),
///         Err(e) => eprintln!("{}", e),
///     }
/// }
///
///
/// ```
/// Example usage (multi-threaded):
///
/// ```rust
/// # use evtx::{EvtxParser, ParserSettings};
/// # let fp = std::path::PathBuf::from(format!("{}/samples/security.evtx", std::env::var("CARGO_MANIFEST_DIR").unwrap()));
///
///
/// let settings = ParserSettings::default().num_threads(0);
/// let mut parser = EvtxParser::from_path(fp).unwrap().with_configuration(settings);
///
/// for record in parser.records() {
///     match record {
///         Ok(r) => println!("Record {}\n{}", r.event_record_id, r.data),
///         Err(e) => eprintln!("{}", e),
///     }
/// }
///
/// ```
///
pub struct EvtxParser<T: ReadSeek> {
    data: Reader<T>,
    header: EvtxFileHeader,
    config: Arc<ParserSettings>,
    /// Whole chunks after the file header. A file can contain more chunks than
    /// its 16-bit header field can count.
    calculated_chunk_count: u64,
    /// The most chunks that a walk over the file can find (see [`chunk_limit`]).
    chunk_limit: u64,
}
impl<T: ReadSeek> Debug for EvtxParser<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> ::std::fmt::Result {
        f.debug_struct("EvtxParser")
            .field("header", &self.header)
            .field("config", &self.config)
            .finish()
    }
}

#[derive(Clone)]
pub struct ParserSettings {
    /// Controls the number of threads used for parsing chunks concurrently.
    num_threads: usize,
    /// If enabled, chunk with bad checksums will be skipped.
    pub(crate) validate_checksums: bool,
    /// If enabled, XML attributes will be separated in JSON
    /// into a separate field. Example:
    /// {
    ///   "EventID": {
    ///     "#attributes": {
    ///       "Qualifiers": 16384
    ///     },
    ///     "#text": 4111
    ///   }
    /// }
    ///
    /// Becomes:
    /// {
    ///   "EventID": 4111,
    ///   "EventID_attributes": {
    ///     "Qualifiers": 16384
    ///   }
    /// }
    separate_json_attributes: bool,
    /// If true, output will be indented.
    indent: bool,
    /// Controls the ANSI code page used to deserialize ANSI strings inside the xml document.
    ansi_codec: AnsiCodec,
    /// If enabled, also carve stale records from unallocated chunk space
    /// (cleared chunks and the slack past the last record).
    recover_records: bool,
    /// Optional offline WEVT template cache used as a fallback when embedded EVTX templates
    /// are missing/corrupt (common in carved/dirty logs).
    wevt_cache: Option<Arc<crate::wevt_templates::WevtCache>>,
    /// Optional `.MTA` file whose localized strings are added to records as `RenderingInfo`.
    mta: Option<Arc<MtaFile>>,
    /// Optional provider messages added to records as `RenderingInfo`.
    #[cfg(feature = "wevt_templates")]
    messages: Option<Arc<crate::wevt_templates::messages::MessageCatalog>>,
}

impl Debug for ParserSettings {
    fn fmt(&self, f: &mut fmt::Formatter) -> ::std::fmt::Result {
        let mut ds = f.debug_struct("ParserSettings");
        ds.field("num_threads", &self.num_threads)
            .field("validate_checksums", &self.validate_checksums)
            .field("separate_json_attributes", &self.separate_json_attributes)
            .field("indent", &self.indent)
            .field("ansi_codec", &self.ansi_codec.name())
            .field("recover_records", &self.recover_records)
            .field("wevt_cache", &self.wevt_cache.is_some())
            .field("mta", &self.mta.is_some());
        #[cfg(feature = "wevt_templates")]
        ds.field("messages", &self.messages.is_some());

        ds.finish()
    }
}

impl PartialEq for ParserSettings {
    fn eq(&self, other: &ParserSettings) -> bool {
        // Caches and MTA files compare by identity.
        #[cfg(feature = "wevt_templates")]
        if self.messages.as_ref().map(Arc::as_ptr) != other.messages.as_ref().map(Arc::as_ptr) {
            return false;
        }
        self.ansi_codec.name() == other.ansi_codec.name()
            && self.num_threads == other.num_threads
            && self.validate_checksums == other.validate_checksums
            && self.separate_json_attributes == other.separate_json_attributes
            && self.indent == other.indent
            && self.recover_records == other.recover_records
            && self.wevt_cache.as_ref().map(Arc::as_ptr)
                == other.wevt_cache.as_ref().map(Arc::as_ptr)
            && self.mta.as_ref().map(Arc::as_ptr) == other.mta.as_ref().map(Arc::as_ptr)
    }
}

/// Whether Rayon's global pool is there to queue chunks on. Starts the pool if nothing has.
///
/// Left alone, Rayon starts the pool at its first use, and panics at that use and at each one
/// after it when the system refuses the pool a thread. Started here, a pool that can't start is
/// an error, and the caller parses the chunks itself.
#[cfg(feature = "multithreading")]
fn rayon_pool_started() -> bool {
    static STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *STARTED.get_or_init(|| {
        // On a target without threads, the pool that Rayon starts by itself runs on the
        // current thread. A pool that is started here has no such way out.
        if cfg!(target_arch = "wasm32") {
            return true;
        }
        let Err(err) = rayon::ThreadPoolBuilder::new().build_global() else {
            return true;
        };
        // Without a source, the error says that the pool was started before. That is also what
        // it says after a start that failed elsewhere, where Rayon panics as it always did.
        let Some(refusal) = std::error::Error::source(&err) else {
            return true;
        };
        warn!("Rayon's thread pool can't start ({refusal}); parsing chunks on the calling thread");
        false
    })
}

impl Default for ParserSettings {
    fn default() -> Self {
        ParserSettings {
            num_threads: 1,
            validate_checksums: false,
            separate_json_attributes: false,
            indent: true,
            ansi_codec: WINDOWS_1252,
            recover_records: false,
            wevt_cache: None,
            mta: None,
            #[cfg(feature = "wevt_templates")]
            messages: None,
        }
    }
}

impl ParserSettings {
    pub fn new() -> Self {
        ParserSettings::default()
    }

    /// Sets the parallelism for parsing chunks. By default the caller parses each
    /// chunk itself (`1`). Zero uses the size of the shared Rayon pool. Values above
    /// one queue up to twice that many chunks without resizing the pool.
    ///
    /// `evtx_dump` dumps a log without the pool. It starts its own threads: at most this many,
    /// and never more than one for each core, which is what zero asks for.
    ///
    /// Inside a Rayon worker or without the `multithreading` feature, the caller
    /// always parses chunks itself.
    pub fn num_threads(mut self, num_threads: usize) -> Self {
        if cfg!(feature = "multithreading") {
            self.num_threads = num_threads;
        } else {
            warn!(
                "Setting num_threads has no effect when compiling without multithreading support."
            );
        }
        self
    }

    /// The threads asked for, where zero asks for as many as fit. `None` when the caller parses
    /// the chunks itself: for one thread, without the `multithreading` feature, and inside a
    /// Rayon worker. A worker that waits for chunks queued on its own pool can starve its peers,
    /// and that pool has the cores already.
    fn threads_asked(&self) -> Option<usize> {
        #[cfg(feature = "multithreading")]
        if self.num_threads != 1 && rayon::current_thread_index().is_none() {
            return Some(self.num_threads);
        }
        None
    }

    /// How many chunks the Rayon pipeline works on at a time: one when the caller parses them
    /// itself, which it also does when Rayon's pool can't start. Zero is resolved only here,
    /// when reading: setting it must never start the Rayon pool.
    pub(crate) fn worker_count(&self) -> usize {
        match self.threads_asked() {
            None => 1,
            #[cfg(feature = "multithreading")]
            Some(_) if !rayon_pool_started() => 1,
            #[cfg(feature = "multithreading")]
            Some(0) => rayon::current_num_threads(),
            Some(n) => n,
        }
    }

    /// How many threads [`EvtxParser::try_for_each_rendered_chunk`] uses for a log of at most
    /// `chunk_limit` chunks: one for each core and one for each chunk at most, since one more
    /// would have nothing to do. It does not use the Rayon pool, so this never starts it.
    fn render_thread_count(&self, chunk_limit: u64) -> usize {
        let Some(asked) = self.threads_asked() else {
            return 1;
        };
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let chunks = usize::try_from(chunk_limit).unwrap_or(usize::MAX);
        let most = cores.min(chunks).max(1);
        match asked {
            0 => most,
            n => n.min(most),
        }
    }

    /// Sets the [`AnsiCodec`] used to decode ANSI strings.
    pub fn ansi_codec(mut self, ansi_codec: AnsiCodec) -> Self {
        self.ansi_codec = ansi_codec;

        self
    }

    /// Attach an offline WEVT template cache used as a fallback during parsing.
    pub fn wevt_cache(mut self, cache: Option<Arc<crate::wevt_templates::WevtCache>>) -> Self {
        self.wevt_cache = cache;
        self
    }

    /// Add the localized strings of an `.MTA` file (from the `LocaleMetaData` folder next to a
    /// log saved with display information) to every record as a `RenderingInfo` element. See
    /// [`crate::mta`].
    ///
    /// It must be the file saved with the log. An event's message is found by its record's
    /// position and `EventRecordID`, so a record that is not an event of that log (another
    /// log's, a carved one, one recovered from slack) can get another event's message.
    ///
    /// This slows rendering down, most of all through the record API ([`EvtxParser::records`]
    /// and the like), which then builds each record's tree to add the element.
    pub fn mta(mut self, mta: Option<Arc<MtaFile>>) -> Self {
        self.mta = mta;
        self
    }

    /// Add each record's message, and its level, task, opcode and keyword names, from provider
    /// binaries as a `RenderingInfo` element. See [`crate::wevt_templates::messages`]. An `.MTA`
    /// file's strings ([`ParserSettings::mta`]) win over these.
    ///
    /// Rendering then builds each record's tree, which makes it several times slower.
    #[cfg(feature = "wevt_templates")]
    pub fn messages(
        mut self,
        messages: Option<Arc<crate::wevt_templates::messages::MessageCatalog>>,
    ) -> Self {
        self.messages = messages;
        self
    }

    /// Skip chunks with invalid checksums or unreadable headers, even when
    /// [`recover_records`](Self::recover_records) is enabled.
    pub fn validate_checksums(mut self, validate_checksums: bool) -> Self {
        self.validate_checksums = validate_checksums;

        self
    }

    pub fn separate_json_attributes(mut self, separate: bool) -> Self {
        self.separate_json_attributes = separate;

        self
    }

    pub fn indent(mut self, pretty: bool) -> Self {
        self.indent = pretty;

        self
    }

    /// Also yield records carved from unallocated chunk space (cleared chunks, chunk slack).
    /// Such records have `recovered` set. The record iterators skip one that fails to parse
    /// or render, that fails to convert to a string or JSON value, or whose
    /// [`EvtxParser::serialized_records`] callback returns an error, and look for other records
    /// inside the bytes it claimed. `evtx_dump --recover-records` marks them in its output.
    ///
    /// A full chunk with an unreadable header yields its error first, then the records
    /// whose data and template definitions are intact. [`validate_checksums`](Self::validate_checksums)
    /// skips such a chunk entirely.
    ///
    /// ```rust
    /// # use evtx::{EvtxParser, ParserSettings};
    /// # let fp = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("samples/security.evtx");
    /// let settings = ParserSettings::new().recover_records(true);
    /// let mut parser = EvtxParser::from_path(fp).unwrap().with_configuration(settings);
    /// for record in parser.records_json().filter_map(Result::ok) {
    ///     if record.recovered {
    ///         println!("carved record {}", record.event_record_id);
    ///     }
    /// }
    /// ```
    pub fn recover_records(mut self, recover: bool) -> Self {
        self.recover_records = recover;

        self
    }

    pub(crate) fn get_ansi_codec(&self) -> AnsiCodec {
        self.ansi_codec
    }

    pub(crate) fn get_wevt_cache(&self) -> Option<&Arc<crate::wevt_templates::WevtCache>> {
        self.wevt_cache.as_ref()
    }

    pub(crate) fn get_mta(&self) -> Option<&MtaFile> {
        self.mta.as_deref()
    }

    /// Whether records get strings that only their tree can give, so the compiled renderer
    /// can't render them.
    ///
    /// With a message catalog, that is every record, even one whose provider the catalog
    /// doesn't have: telling them apart before the tree is built would need the provider's
    /// GUID from the compiled program, as `mta::SystemFields` reads the provider's name.
    pub(crate) fn needs_tree_for_strings(&self) -> bool {
        #[cfg(feature = "wevt_templates")]
        if self.messages.is_some() {
            return true;
        }
        false
    }

    /// Whether the record API must render records from their tree: it adds the `RenderingInfo`
    /// of an `.MTA` file or a message catalog to the tree. The chunk renderer splices the `.MTA`
    /// part into compiled output instead (see `try_render_compiled`), so it checks only
    /// [`Self::needs_tree_for_strings`].
    pub(crate) fn record_needs_tree(&self) -> bool {
        self.get_mta().is_some() || self.needs_tree_for_strings()
    }

    /// Adds the `RenderingInfo` element of the `.MTA` file, then of the message catalog, to a
    /// record's tree.
    pub(crate) fn add_rendering_info<'a>(
        &'a self,
        tree: &mut crate::model::ir::IrTree<'a>,
        record_number: u64,
        bump: &'a bumpalo::Bump,
    ) {
        if let Some(mta) = self.get_mta() {
            crate::mta::add_rendering_info(tree, record_number, mta, bump);
        }
        #[cfg(feature = "wevt_templates")]
        if let Some(messages) = &self.messages {
            crate::wevt_templates::messages::add_rendering_info(tree, messages, bump);
        }
    }

    pub(crate) fn should_separate_json_attributes(&self) -> bool {
        self.separate_json_attributes
    }

    pub(crate) fn should_indent(&self) -> bool {
        self.indent
    }

    pub(crate) fn get_num_threads(&self) -> usize {
        self.num_threads
    }

    pub(crate) fn chunk_mode(&self) -> ChunkMode {
        ChunkMode::new(self.validate_checksums, self.recover_records)
    }

    pub(crate) fn should_recover_records(&self) -> bool {
        self.recover_records
    }
}

impl EvtxParser<File> {
    /// Attempts to load an evtx file from a given path, will fail if the path does not exist,
    /// or if evtx header is invalid.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path
            .as_ref()
            .canonicalize()
            .map_err(|e| InputError::failed_to_open_file(e, &path))?;

        let f = File::open(&path).map_err(|e| InputError::failed_to_open_file(e, &path))?;
        Self::from_file(f)
    }

    /// Loads an evtx file from a file that is already open. Like
    /// [`EvtxParser::from_read_seek`], it reads the file header at the file's current position,
    /// but it reads every chunk at its offset from the start of the file. So pass a file that is
    /// positioned at its start. Fails if there is no EVTX file header at the file's position.
    ///
    /// On Unix with the `multithreading` feature, when the file is a regular file, the worker
    /// threads read its whole chunks themselves, each at its offset, through the same handle.
    /// Their reads don't move the file's position, and the parser opens no other handle to the
    /// file. Records and errors come in the same order as with `from_read_seek`.
    ///
    /// ```rust
    /// # use evtx::EvtxParser;
    /// # let fp = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("samples/security.evtx");
    /// let file = std::fs::File::open(fp).unwrap();
    /// let mut parser = EvtxParser::from_file(file).unwrap();
    /// assert_eq!(parser.records().count(), 2261);
    /// ```
    pub fn from_file(file: File) -> Result<Self> {
        // Anything else, such as a pipe, can't be read at an offset.
        #[cfg(all(unix, feature = "multithreading"))]
        if file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Self::with_reader(file, |file| Reader::Shared(Arc::new(file)));
        }
        Self::from_read_seek(file)
    }
}

impl EvtxParser<Cursor<Vec<u8>>> {
    /// Loads an evtx file from a buffer that holds all of its bytes. Fails if the buffer doesn't
    /// start with an EVTX file header.
    pub fn from_buffer(buffer: Vec<u8>) -> Result<Self> {
        let cursor = Cursor::new(buffer);
        Self::from_read_seek(cursor)
    }
}

/// The whole chunks that a file of `file_size` bytes holds.
///
/// The chunks start `EVTX_FILE_HEADER_SIZE` bytes into the file, where [`chunk_offset`] reads
/// them. The file header also gives a size for itself, which Windows sets to the same 4096. It
/// is not used: a header that is damaged or crafted can give any size, and the chunks are where
/// they are.
pub(crate) fn whole_chunks(file_size: u64) -> u64 {
    file_size.saturating_sub(EVTX_FILE_HEADER_SIZE as u64) / EVTX_CHUNK_SIZE as u64
}

/// The most chunks that a file of `file_size` bytes can hold. It counts each chunk that has a byte
/// in the file, so also one that the end of the file cuts off. [`whole_chunks`] leaves that chunk
/// out, and it is read too.
fn chunk_limit(file_size: u64) -> u64 {
    file_size
        .saturating_sub(EVTX_FILE_HEADER_SIZE as u64)
        .div_ceil(EVTX_CHUNK_SIZE as u64)
}

/// The chunk that holds the oldest records of the log in `data`, which has `chunk_count` whole
/// chunks. Windows starts reading a log there: it is the chunk whose header names the lowest
/// record ID. A full log writes each new chunk over its oldest one, so once it has wrapped around,
/// its oldest chunk can be anywhere in the file. The file header names that chunk too, but a log
/// that wasn't closed cleanly can be ahead of its header: the LiveId sample's header names the
/// chunk after its oldest.
pub(crate) fn oldest_chunk(data: &mut (impl Read + Seek), chunk_count: u64) -> u64 {
    let mut oldest = (u64::MAX, 0);
    let mut header = [0; EVTX_CHUNK_HEADER_SIZE];
    // One more than the whole chunks, for a last chunk that the end of the file cuts off.
    for chunk_number in 0..=chunk_count {
        let Some(offset) = chunk_offset(chunk_number) else {
            break;
        };
        if data.seek(SeekFrom::Start(offset)).is_err() || data.read_exact(&mut header).is_err() {
            break;
        }
        // A header whose range is reversed says nothing about where its records belong.
        if let Ok(chunk) = EvtxChunkHeader::from_bytes(&header)
            && let Some(ids) = chunk.record_id_range()
            && *ids.start() < oldest.0
        {
            oldest = (*ids.start(), chunk_number);
        }
    }
    oldest.1
}

impl<T: ReadSeek> EvtxParser<T> {
    /// Loads an evtx file from any seekable reader, such as a `File` or a `Cursor`. Fails if it
    /// doesn't start with an EVTX file header.
    pub fn from_read_seek(read_seek: T) -> Result<Self> {
        Self::with_reader(read_seek, Reader::Plain)
    }

    /// Reads the file header from `read_seek`, then reads the rest through
    /// `into_reader(read_seek)`.
    fn with_reader<R: ReadSeek>(
        mut read_seek: R,
        into_reader: impl FnOnce(R) -> Reader<T>,
    ) -> Result<Self> {
        let evtx_header = EvtxFileHeader::from_stream(&mut read_seek)?;

        let stream_size = ReadSeek::stream_len(&mut read_seek)?;

        debug!("EVTX Header: {:#?}", evtx_header);
        if !evtx_header.validate_checksum() {
            warn!(
                "EVTX file header CRC32 invalid (stored {:#010x}, computed {:#010x}); reading the file anyway",
                evtx_header.checksum, evtx_header.computed_checksum
            );
        }
        if usize::from(evtx_header.header_block_size) != EVTX_FILE_HEADER_SIZE {
            warn!(
                "EVTX file header gives {} bytes for its own size, where Windows writes {}; reading the chunks from offset {} anyway",
                evtx_header.header_block_size, EVTX_FILE_HEADER_SIZE, EVTX_FILE_HEADER_SIZE
            );
        }
        Ok(EvtxParser {
            data: into_reader(read_seek),
            header: evtx_header,
            config: Arc::new(ParserSettings::default()),
            calculated_chunk_count: whole_chunks(stream_size),
            chunk_limit: chunk_limit(stream_size),
        })
    }

    pub fn with_configuration(mut self, configuration: ParserSettings) -> Self {
        self.config = Arc::new(configuration);
        self
    }

    /// The file header, as read when the parser was created.
    ///
    /// Check [`EvtxFileHeader::validate_checksum`] to see whether it is intact: the parser reads
    /// a file whose header isn't, since it doesn't need the header to find chunks.
    pub fn header(&self) -> &EvtxFileHeader {
        &self.header
    }

    /// The next chunk in record order and its number, advancing `cursor` past it.
    fn next_chunk(
        &mut self,
        cursor: &mut ChunkCursor,
        buffer: &mut Vec<u8>,
    ) -> Option<(Result<EvtxChunkData>, u64)> {
        loop {
            let end = cursor.end();
            if let Some((chunk, chunk_number)) = find_next_chunk(
                &mut self.data,
                cursor.next..end,
                self.calculated_chunk_count,
                self.config.chunk_mode(),
                buffer,
            ) {
                cursor.next = chunk_number.checked_add(1)?;
                return Some((chunk, chunk_number));
            }
            if cursor.wrapped || cursor.oldest == 0 {
                return None;
            }
            cursor.wrapped = true;
            cursor.next = 0;
        }
    }

    /// The chunk that holds the oldest records: see [`oldest_chunk`].
    pub(crate) fn oldest_chunk(&mut self) -> u64 {
        oldest_chunk(&mut self.data, self.calculated_chunk_count)
    }

    /// Return an iterator over all the chunks, in record order: from the chunk that holds the
    /// oldest records to the end of the file, then from the start of the file, as Windows reads
    /// a log that has wrapped around.
    /// Each chunk lets you iterate over its records before conversion to XML or JSON.
    /// With [record recovery](ParserSettings::recover_records), a full chunk with a
    /// damaged header has no live records. Its record iterator yields the header error
    /// before any recovered records.
    pub fn chunks(&mut self) -> IterChunks<'_, T> {
        let cursor = ChunkCursor::at(self.oldest_chunk());
        IterChunks {
            parser: self,
            cursor,
        }
    }

    /// Consumes the parser, returning an iterator over all the chunks, in record order (see
    /// [`Self::chunks`]).
    pub fn into_chunks(mut self) -> IntoIterChunks<T> {
        let cursor = ChunkCursor::at(self.oldest_chunk());
        IntoIterChunks {
            parser: self,
            cursor,
        }
    }
    /// Parse each chunk and turn it into a payload with `f` (a chunk that fails to
    /// read or parse becomes `on_err(err)`); yields one payload per chunk, in chunk order
    /// (see [`next_chunk_batch`]).
    fn chunk_pipeline<'a, P: Send + 'static>(
        &'a mut self,
        on_err: impl Fn(EvtxError) -> P + Send + Sync + Clone + 'static,
        f: impl Fn(&mut EvtxChunk<'_>) -> P + Send + Sync + Clone + 'static,
    ) -> impl Iterator<Item = P> + 'a {
        let mut next = next_chunk_batch(
            Arc::clone(&self.config),
            move |err, ()| on_err(err),
            move |chunk, ()| f(chunk),
        );
        let mut chunks = self.chunks();
        std::iter::from_fn(move || next(&mut chunks))
    }

    /// Return an iterator over all the records.
    /// The callback `f` must produce owned data from each record. If it returns an
    /// error for a recovered record, the iterator drops that result and looks for
    /// other records inside the bytes the rejected record claimed. `f` then runs on
    /// those records too, so it can see records that overlap the rejected one, and
    /// whatever `f` did before it returned the error is not undone.
    pub fn serialized_records<'a, U: Send + 'static>(
        &'a mut self,
        f: impl FnMut(Result<EvtxRecord<'_>>) -> Result<U> + Send + Sync + Clone + 'static,
    ) -> impl Iterator<Item = Result<U>> + 'a {
        self.chunk_pipeline(
            |err| vec![Err(err)],
            move |chunk| {
                let mut f = f.clone();
                let mut records = chunk.iter();
                std::iter::from_fn(|| records.next_with(|_, _| None, &mut f)).collect()
            },
        )
        .flatten()
    }

    /// Renders the records of each chunk and calls `f` with them, in the order of
    /// [`Self::chunks`], until `f` returns an error, which this returns. A chunk without a record
    /// or an error is passed over. `f` may change what it gets: its buffers are only kept for a
    /// later chunk.
    ///
    /// The result is only that of `f`. `Ok` does not mean that everything was parsed: a chunk or a
    /// record that fails to parse does not end the walk. `f` gets its error as a
    /// [`RenderedChunkItem::Failed`] in [`RenderedChunk::items`], in its place among the records. A
    /// chunk that fails as a whole arrives as a chunk with that one item.
    /// [`RenderedChunk::records`] leaves the failed ones out, so a caller that must not miss them
    /// reads `items`.
    ///
    /// `f` runs on the threads that render. It is called for one chunk at a time, but not always
    /// from the same thread. `evtx_dump` uses this. It is not part of the supported API.
    #[doc(hidden)]
    pub fn try_for_each_rendered_chunk<E: Send>(
        &mut self,
        options: RenderOptions,
        f: impl FnMut(&mut RenderedChunk) -> std::result::Result<(), E> + Send,
    ) -> std::result::Result<(), E>
    where
        T: Send,
    {
        let settings = Arc::clone(&self.config);
        let chunk_limit = self.chunk_limit;
        try_for_each_rendered(settings, self.chunks(), chunk_limit, options, |_, ()| {}, f)
    }

    /// Render directly from the record's bytes once the decoder has
    /// validated its template. Custom callbacks still get an EvtxRecord.
    fn rendered_records<U: Send + 'static>(
        &mut self,
        json: bool,
        convert: fn(SerializedEvtxRecord<Vec<u8>>) -> Result<U>,
    ) -> impl Iterator<Item = Result<U>> + '_ {
        self.chunk_pipeline(
            |err| vec![Err(err)],
            move |chunk| {
                let settings = &chunk.settings;
                let use_programs = !settings.record_needs_tree();
                let mut renderer = use_programs.then(CompiledRenderer::default);
                let mut iter = chunk.iter();
                std::iter::from_fn(|| {
                    iter.next_with(
                        |chunk, raw| {
                            if raw.recovered {
                                return None;
                            }
                            let renderer = renderer.as_mut()?;
                            render_cached_record(chunk, raw, json, renderer)
                                .map(|record| record.and_then(convert))
                        },
                        |record| record.and_then(|r| r.render_bytes(json)).and_then(convert),
                    )
                })
                .collect()
            },
        )
        .flatten()
    }

    /// Return an iterator over all the records.
    /// Records will be XML-formatted.
    pub fn records(&mut self) -> impl Iterator<Item = Result<SerializedEvtxRecord<String>>> + '_ {
        self.rendered_records(false, SerializedEvtxRecord::into_string_record)
    }

    /// Return an iterator over all the records as rendered XML bytes (skips UTF-8 validation).
    pub fn records_bytes(
        &mut self,
    ) -> impl Iterator<Item = Result<SerializedEvtxRecord<Vec<u8>>>> + '_ {
        self.rendered_records(false, Ok)
    }

    /// Return an iterator over all the records as rendered JSON bytes (skips UTF-8 validation).
    pub fn records_json_bytes(
        &mut self,
    ) -> impl Iterator<Item = Result<SerializedEvtxRecord<Vec<u8>>>> + '_ {
        self.rendered_records(true, Ok)
    }

    /// Return an iterator over all the records.
    /// Records will be JSON-formatted.
    pub fn records_json(
        &mut self,
    ) -> impl Iterator<Item = Result<SerializedEvtxRecord<String>>> + '_ {
        self.rendered_records(true, SerializedEvtxRecord::into_string_record)
    }

    /// Return an iterator over all the records.
    /// Records will have a `serde_json::Value` data attribute.
    pub fn records_json_value(
        &mut self,
    ) -> impl Iterator<Item = Result<SerializedEvtxRecord<serde_json::Value>>> + '_ {
        self.rendered_records(true, |bytes| bytes.into_string_record()?.into_json_value())
    }
}

/// Where a walk over the chunks in record order is (see [`EvtxParser::chunks`]).
#[derive(Debug, Clone, Copy)]
struct ChunkCursor {
    /// The next chunk number to look at.
    next: u64,
    /// The chunk that holds the oldest records, where the walk starts.
    oldest: u64,
    /// Whether the walk has gone past the end of the file, on to its first chunk.
    wrapped: bool,
}

impl ChunkCursor {
    fn at(oldest: u64) -> Self {
        ChunkCursor {
            next: oldest,
            oldest,
            wrapped: false,
        }
    }

    /// The chunk number before which the walk ends: once it has wrapped around, it ends where
    /// it started.
    fn end(&self) -> u64 {
        if self.wrapped { self.oldest } else { u64::MAX }
    }
}

pub struct IterChunks<'c, T: ReadSeek> {
    parser: &'c mut EvtxParser<T>,
    cursor: ChunkCursor,
}

impl<T: ReadSeek> ChunkInput<()> for IterChunks<'_, T> {
    fn next_numbered(&mut self, buffer: &mut Vec<u8>) -> Option<(Result<EvtxChunkData>, u64, ())> {
        let (chunk, number) = self.parser.next_chunk(&mut self.cursor, buffer)?;
        Some((chunk, number, ()))
    }

    // Leave the end of the file, where the walk can end or wrap around, to `next_chunk`.
    fn claim_whole_chunk(&mut self) -> Option<(ChunkFile, u64, ())> {
        let Reader::Shared(file) = &self.parser.data else {
            return None;
        };
        let cursor = &mut self.cursor;
        let chunk_number = cursor.next;
        if chunk_number >= self.parser.calculated_chunk_count.min(cursor.end()) {
            return None;
        }
        cursor.next = chunk_number + 1;
        Some((Arc::clone(file), chunk_number, ()))
    }
}

impl<T: ReadSeek> Iterator for IterChunks<'_, T> {
    type Item = Result<EvtxChunkData>;
    fn next(&mut self) -> Option<<Self as Iterator>::Item> {
        // A new buffer, so each chunk owns its bytes.
        self.next_numbered(&mut Vec::new())
            .map(|(chunk, _, ())| chunk)
    }
}

pub struct IntoIterChunks<T: ReadSeek> {
    parser: EvtxParser<T>,
    cursor: ChunkCursor,
}

impl<T: ReadSeek> Iterator for IntoIterChunks<T> {
    type Item = Result<EvtxChunkData>;
    fn next(&mut self) -> Option<<Self as Iterator>::Item> {
        info!("Chunk {}", self.cursor.next);
        self.parser
            .next_chunk(&mut self.cursor, &mut Vec::new())
            .map(|(chunk, _)| chunk)
    }
}

#[cfg(test)]
mod tests {
    #![allow(unused_variables)]

    use super::*;
    use crate::ensure_env_logger_initialized;
    use std::convert::Infallible;

    fn process_90_records(buffer: &'static [u8]) -> crate::err::Result<()> {
        let mut parser = EvtxParser::from_buffer(buffer.to_vec())?;

        for (i, record) in parser.records().take(90).enumerate() {
            let r = record?;
            assert_eq!(r.event_record_id, i as u64 + 1);
        }

        Ok(())
    }

    // For clion profiler
    #[test]
    fn test_process_single_chunk() -> crate::err::Result<()> {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        process_90_records(evtx_file)?;

        Ok(())
    }

    #[test]
    fn test_sample_2() {
        let evtx_file = include_bytes!("../samples/system.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        let records: Vec<_> = parser.records().take(10).collect();

        for (i, record) in records.iter().enumerate() {
            match record {
                Ok(r) => {
                    assert_eq!(
                        r.event_record_id,
                        i as u64 + 1,
                        "Parser is skipping records!"
                    );
                }
                Err(e) => panic!("Error while reading record {}, {:?}", i, e),
            }
        }

        // Its Binary depends on a NULL value, so it is left out, as Windows does.
        assert!(!records[0].as_ref().unwrap().data.contains("<Binary"));
        assert!(
            records[1]
                .as_ref()
                .unwrap()
                .data
                .contains("<Binary>E107070003000C00110010001C00D6000000000000000000</Binary>")
        );
    }

    #[test]
    fn test_parses_first_10_records() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        for (i, record) in parser.records().take(10).enumerate() {
            match record {
                Ok(r) => {
                    assert_eq!(
                        r.event_record_id,
                        i as u64 + 1,
                        "Parser is skipping records!"
                    );
                }
                Err(e) => panic!("Error while reading record {}, {:?}", i, e),
            }
        }
    }

    #[test]
    fn file_with_a_corrupt_header_is_read() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let mut corrupt = evtx_file.to_vec();
        // The last chunk number, which the header's CRC32 covers.
        corrupt[16] ^= 0xff;

        let mut parser = EvtxParser::from_buffer(corrupt).unwrap();
        let header = parser.header();
        assert_eq!(header.checksum, 0x3f6e_33d5);
        assert!(!header.validate_checksum());
        let records = parser.records().filter(Result::is_ok).count();

        let mut intact = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();
        assert!(intact.header().validate_checksum());
        assert_eq!(records, intact.records().filter(Result::is_ok).count());
    }

    /// `security.evtx` cut `cut` bytes short of the end of its last chunk with records (its
    /// 26th, which holds records 2202 to 2261): the IDs of the records read, and the errors.
    fn records_of_cut_off_log(cut: usize, settings: ParserSettings) -> (Vec<u64>, Vec<EvtxError>) {
        let evtx_file = include_bytes!("../samples/security.evtx");
        let end = EVTX_FILE_HEADER_SIZE + 26 * EVTX_CHUNK_SIZE;
        let mut parser = EvtxParser::from_buffer(evtx_file[..end - cut].to_vec())
            .unwrap()
            .with_configuration(settings);
        let (mut ids, mut errors) = (Vec::new(), Vec::new());
        for record in parser.records() {
            match record {
                Ok(record) => ids.push(record.event_record_id),
                Err(error) => errors.push(error),
            }
        }
        (ids, errors)
    }

    #[test]
    fn last_chunk_cut_off_in_its_free_space_is_read() {
        ensure_env_logger_initialized();
        for settings in [
            ParserSettings::new(),
            // What is left holds all that the chunk's CRC32s cover.
            ParserSettings::new().validate_checksums(true),
            ParserSettings::new().recover_records(true),
        ] {
            let (ids, errors) = records_of_cut_off_log(1000, settings);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(ids, (1..=2261).collect::<Vec<_>>());
        }
    }

    #[test]
    fn last_chunk_cut_off_in_its_records_is_read_up_to_the_cut() {
        ensure_env_logger_initialized();
        let (ids, errors) = records_of_cut_off_log(40_000, ParserSettings::new());
        let last = *ids.last().unwrap();
        assert!((2202..2261).contains(&last), "{last}");
        assert_eq!(ids, (1..=last).collect::<Vec<_>>());
        // The record that the end of the file cuts off.
        let [error] = &errors[..] else {
            panic!("{errors:?}")
        };
        assert!(
            matches!(
                error,
                EvtxError::FailedToReadRecordAt {
                    chunk: Some(25),
                    ..
                }
            ),
            "{error:?}"
        );

        // The records' CRC32 covers bytes that are gone.
        let settings = ParserSettings::new().validate_checksums(true);
        let (ids, errors) = records_of_cut_off_log(40_000, settings);
        assert_eq!(ids, (1..=2201).collect::<Vec<_>>());
        assert!(
            matches!(
                &errors[..],
                [EvtxError::FailedToParseChunk { chunk_id: 25, source }]
                    if matches!(**source, ChunkError::InvalidFreeSpaceOffset { .. })
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn last_chunk_cut_off_between_two_records_reports_the_loss() {
        ensure_env_logger_initialized();
        // Record 2232 starts 25,656 bytes into the chunk.
        let (ids, errors) = records_of_cut_off_log(EVTX_CHUNK_SIZE - 25_656, ParserSettings::new());
        assert_eq!(ids, (1..=2231).collect::<Vec<_>>());
        assert!(
            matches!(
                &errors[..],
                [EvtxError::FailedToReadRecordAt {
                    chunk: Some(25),
                    offset: 25_656,
                    ..
                }]
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn last_chunk_cut_off_in_its_header_is_left_out() {
        ensure_env_logger_initialized();
        for cut in [EVTX_CHUNK_SIZE - 511, EVTX_CHUNK_SIZE - 1] {
            let (ids, errors) = records_of_cut_off_log(cut, ParserSettings::new());
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(ids, (1..=2201).collect::<Vec<_>>());
        }
    }

    #[test]
    fn wrapped_log_with_a_cut_off_last_chunk_starts_at_its_oldest_chunk() {
        ensure_env_logger_initialized();
        // The first two chunks of security.evtx in reverse order, the second cut off in its
        // free space: the oldest records are in the chunk that isn't whole.
        let evtx_file = include_bytes!("../samples/security.evtx");
        let chunk = |n: usize| {
            let start = EVTX_FILE_HEADER_SIZE + n * EVTX_CHUNK_SIZE;
            &evtx_file[start..start + EVTX_CHUNK_SIZE]
        };
        let mut wrapped = evtx_file[..EVTX_FILE_HEADER_SIZE].to_vec();
        wrapped.extend_from_slice(chunk(1));
        wrapped.extend_from_slice(&chunk(0)[..EVTX_CHUNK_SIZE - 100]);

        let mut parser = EvtxParser::from_buffer(wrapped).unwrap();
        let ids: Vec<_> = parser
            .records()
            .map(|record| record.unwrap().event_record_id)
            .collect();
        assert_eq!(ids.len(), 177);
        assert!(ids.is_sorted(), "{ids:?}");
        assert_eq!(ids[0], 1);
    }

    #[test]
    fn read_errors_are_reported_as_they_are() {
        /// Fails the reads of the second chunk's records.
        struct FailingReader(Cursor<Vec<u8>>);
        impl Read for FailingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                // After the chunk's header, which finding the oldest chunk reads.
                let records = EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE + EVTX_CHUNK_HEADER_SIZE;
                let end = EVTX_FILE_HEADER_SIZE + 2 * EVTX_CHUNK_SIZE;
                let position = self.0.position() as usize;
                if (records..end).contains(&position) {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "no entry"));
                }
                // A read never runs into those bytes from before them.
                let room = records.checked_sub(position).unwrap_or(buf.len());
                let len = buf.len().min(room);
                self.0.read(&mut buf[..len])
            }
        }
        impl Seek for FailingReader {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.0.seek(pos)
            }
        }

        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let reader = FailingReader(Cursor::new(evtx_file.to_vec()));
        let mut parser = EvtxParser::from_read_seek(reader).unwrap();
        let (mut records, mut errors) = (0, Vec::new());
        for record in parser.records() {
            match record {
                Ok(_) => records += 1,
                Err(error) => errors.push(error),
            }
        }
        // Every record but the second chunk's (92 to 177).
        assert_eq!(records, 2261 - 86);
        let [
            EvtxError::FailedToParseChunk {
                chunk_id: 1,
                source,
            },
        ] = &errors[..]
        else {
            panic!("{errors:?}")
        };
        let ChunkError::FailedToReadChunk(source) = &**source else {
            panic!("{source:?}")
        };
        assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(source.to_string(), "no entry");
    }

    #[test]
    fn a_reused_chunk_buffer_holds_only_the_bytes_of_its_last_read() {
        /// Returns at most 100 bytes a read, and fails every other read as interrupted.
        struct Trickle {
            data: Cursor<Vec<u8>>,
            interrupt: bool,
        }
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let len = buf.len().min(100);
                self.data.read(&mut buf[..len])
            }
        }
        impl Seek for Trickle {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.data.seek(pos)
            }
        }

        // A whole chunk of 0xAA, then 300 bytes of 0x55 that the end of the data cuts off.
        let mut data = vec![0; EVTX_FILE_HEADER_SIZE];
        data.extend(std::iter::repeat_n(0xAA, EVTX_CHUNK_SIZE));
        data.extend(std::iter::repeat_n(0x55, 300));
        let mut reader = Trickle {
            data: Cursor::new(data),
            interrupt: false,
        };

        let mut bytes = Vec::new();
        read_chunk_into(&mut reader, 0, &mut bytes).unwrap();
        assert_eq!(bytes.len(), EVTX_CHUNK_SIZE);
        assert!(bytes.iter().all(|&byte| byte == 0xAA));
        read_chunk_into(&mut reader, 1, &mut bytes).unwrap();
        assert_eq!(bytes, [0x55; 300]);
        read_chunk_into(&mut reader, 2, &mut bytes).unwrap();
        assert!(bytes.is_empty());
    }

    #[test]
    fn single_and_multi_threaded_walks_reuse_buffers_alike() {
        ensure_env_logger_initialized();
        // Whole chunks only, then a last chunk cut off in its free space and in its records,
        // so a buffer that held a whole chunk is reused for one that is shorter.
        for cut in [0, 1000, 40_000] {
            for settings in [
                ParserSettings::new(),
                ParserSettings::new().validate_checksums(true),
                ParserSettings::new().recover_records(true),
            ] {
                let read =
                    |threads| records_of_cut_off_log(cut, settings.clone().num_threads(threads));
                let (ids, errors) = read(1);
                assert!(ids.is_sorted(), "{ids:?}");
                // Both walks reuse buffers, so also check the sample's known IDs.
                if cut == 1000 || (cut == 0 && !settings.recover_records) {
                    assert_eq!(ids, (1..=2261).collect::<Vec<_>>());
                    assert!(errors.is_empty(), "{errors:?}");
                } else if cut == 40_000 && settings.validate_checksums {
                    assert_eq!(ids, (1..=2201).collect::<Vec<_>>());
                }
                let (parallel_ids, parallel_errors) = read(4);
                assert_eq!(ids, parallel_ids, "cut {cut}, {settings:?}");
                assert_eq!(
                    format!("{errors:?}"),
                    format!("{parallel_errors:?}"),
                    "cut {cut}, {settings:?}"
                );
            }
        }
    }

    #[test]
    fn a_file_is_read_by_offset_like_a_buffer() {
        use std::io::Write;

        /// The IDs of the records that `parser` reads, and its errors.
        fn read<T: ReadSeek>(
            parser: EvtxParser<T>,
            settings: &ParserSettings,
            threads: usize,
        ) -> (Vec<u64>, String) {
            let mut parser = parser.with_configuration(settings.clone().num_threads(threads));
            let (mut ids, mut errors) = (Vec::new(), Vec::new());
            for record in parser.records() {
                match record {
                    Ok(record) => ids.push(record.event_record_id),
                    Err(error) => errors.push(error),
                }
            }
            (ids, format!("{errors:?}"))
        }

        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let chunk = |n: usize| {
            let start = EVTX_FILE_HEADER_SIZE + n * EVTX_CHUNK_SIZE;
            evtx_file[start..start + EVTX_CHUNK_SIZE].to_vec()
        };
        let empty = vec![0; EVTX_CHUNK_SIZE];
        let mut damaged = chunk(5);
        damaged[0] ^= 0xff; // Its magic.
        let logs = [
            // A wrapped log, with its oldest chunk in the middle, an empty and a damaged chunk,
            // and a last chunk that the end of the file cuts off.
            vec![
                chunk(3),
                empty.clone(),
                damaged,
                chunk(0),
                chunk(1),
                chunk(2)[..EVTX_CHUNK_SIZE - 100].to_vec(),
            ],
            // Empty chunks at the end, then bytes that aren't a chunk.
            vec![
                chunk(0),
                chunk(1),
                empty.clone(),
                empty.clone(),
                vec![0x55; 300],
            ],
            vec![empty.clone(); 3],
        ];
        for (log, chunks) in logs.iter().enumerate() {
            let mut bytes = evtx_file[..EVTX_FILE_HEADER_SIZE].to_vec();
            bytes.extend(chunks.concat());
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(&bytes).unwrap();
            for settings in [
                ParserSettings::new(),
                ParserSettings::new().validate_checksums(true),
            ] {
                let expected = read(
                    EvtxParser::from_buffer(bytes.clone()).unwrap(),
                    &settings,
                    1,
                );
                match log {
                    0 => {
                        assert!(expected.0.is_sorted() && expected.0[0] == 1, "{expected:?}");
                        assert!(expected.1.contains("chunk_id: 2,"), "{expected:?}");
                    }
                    1 => assert_eq!(expected, ((1..=177).collect(), "[]".into())),
                    _ => assert_eq!(expected, (vec![], "[]".into())),
                }
                let buffer = EvtxParser::from_buffer(bytes.clone()).unwrap();
                assert_eq!(read(buffer, &settings, 4), expected, "log {log}");
                let from_path = EvtxParser::from_path(file.path()).unwrap();
                let from_file = EvtxParser::from_file(file.reopen().unwrap()).unwrap();
                #[cfg(all(unix, feature = "multithreading"))]
                assert!(
                    matches!(from_path.data, Reader::Shared(_))
                        && matches!(from_file.data, Reader::Shared(_))
                );
                assert_eq!(read(from_path, &settings, 4), expected, "log {log}");
                assert_eq!(read(from_file, &settings, 4), expected, "log {log}");
            }
        }
    }

    /// The parser keeps the file it was given. The extra reference lets the tests observe
    /// the position of that same open file.
    #[cfg(all(unix, feature = "multithreading"))]
    fn shared_parser(file: File, threads: usize) -> (EvtxParser<File>, Arc<File>) {
        use std::os::fd::AsRawFd;

        let fd = file.as_raw_fd();
        let parser = EvtxParser::from_file(file)
            .unwrap()
            .with_configuration(ParserSettings::new().num_threads(threads));
        let Reader::Shared(shared) = &parser.data else {
            panic!("a regular file isn't shared with the workers");
        };
        assert_eq!(shared.as_raw_fd(), fd);
        let probe = Arc::clone(shared);
        (parser, probe)
    }

    /// The worker threads read whole chunks at their offsets, through the parser's only handle
    /// to the file, without moving its position.
    #[cfg(all(unix, feature = "multithreading"))]
    #[test]
    fn workers_read_whole_chunks_at_their_offsets() {
        use std::io::Write;

        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        // Six whole chunks, more than the four that two threads keep in flight.
        let bytes = &evtx_file[..EVTX_FILE_HEADER_SIZE + 6 * EVTX_CHUNK_SIZE];
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        let mut buffer = EvtxParser::from_buffer(bytes.to_vec()).unwrap();
        let expected: Vec<u64> = buffer
            .records()
            .map(|record| record.unwrap().event_record_id)
            .collect();
        assert!(expected.is_sorted() && expected[0] == 1, "{expected:?}");

        let (mut parser, probe) = shared_parser(file.reopen().unwrap(), 2);
        let position = || (&*probe).stream_position().unwrap();

        let mut records = parser.records();
        assert_eq!(records.next().unwrap().unwrap().event_record_id, 1);
        // Looking for the oldest chunk reads every chunk header, up to the end of the file. The
        // four chunks in flight have been read since, but not through the file's position: a
        // reader that seeks would have left it at the end of the fourth chunk.
        assert_eq!(position(), bytes.len() as u64);
        let rest = records.map(|record| record.unwrap().event_record_id);
        assert_eq!([1].into_iter().chain(rest).collect::<Vec<_>>(), expected);

        // A read at a chunk's offset gets that chunk and leaves the position where it was.
        (&*probe).seek(SeekFrom::Start(123)).unwrap();
        let mut chunk = Vec::new();
        read_chunk_at(&probe, 2, &mut chunk).unwrap();
        let start = EVTX_FILE_HEADER_SIZE + 2 * EVTX_CHUNK_SIZE;
        assert_eq!(chunk, &bytes[start..start + EVTX_CHUNK_SIZE]);
        assert_eq!(position(), 123);
    }

    /// With one thread, and to walk the chunks, the parser reads its one handle to the file
    /// itself and lends it to no worker.
    #[cfg(all(unix, feature = "multithreading"))]
    #[test]
    fn one_thread_and_chunks_need_no_other_handle() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/security.evtx");
        let (mut parser, probe) = shared_parser(File::open(path).unwrap(), 1);

        let mut records = parser.records();
        assert_eq!(records.next().unwrap().unwrap().event_record_id, 1);
        // Only the parser and `probe` hold the file.
        assert_eq!(Arc::strong_count(&probe), 2);
        assert_eq!(records.count(), 2260);

        let mut chunks = parser.chunks();
        assert!(chunks.next().unwrap().is_ok());
        assert_eq!(Arc::strong_count(&probe), 2);
        assert!(chunks.all(|chunk| chunk.is_ok()));
        assert_eq!(Arc::strong_count(&probe), 2);
    }

    #[test]
    fn test_parses_records_from_different_chunks() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        for (i, record) in parser.records().take(1000).enumerate() {
            match record {
                Ok(r) => {
                    assert_eq!(r.event_record_id, i as u64 + 1);
                }
                Err(e) => println!("Error while reading record {}, {:?}", i, e),
            }
        }
    }

    #[test]
    fn settings_compare_wevt_caches_by_identity() {
        use crate::wevt_templates::WevtCache;

        let cache = Arc::new(WevtCache::new());
        let with = |cache| ParserSettings::new().wevt_cache(cache);
        assert_eq!(
            with(Some(Arc::clone(&cache))),
            with(Some(Arc::clone(&cache)))
        );
        assert_ne!(
            with(Some(Arc::clone(&cache))),
            with(Some(Arc::new(WevtCache::new())))
        );
        assert_ne!(with(Some(cache)), with(None));
    }

    #[test]
    fn parser_defaults_to_one_worker() {
        let settings = ParserSettings::new();
        assert_eq!(settings.worker_count(), 1);
        assert_eq!(settings.clone().num_threads(1).worker_count(), 1);
        #[cfg(feature = "multithreading")]
        assert_eq!(
            settings.num_threads(0).worker_count(),
            rayon::current_num_threads()
        );
        #[cfg(not(feature = "multithreading"))]
        for threads in [0, 3] {
            assert_eq!(settings.clone().num_threads(threads).worker_count(), 1);
        }
    }

    #[test]
    fn a_dump_uses_at_most_one_thread_for_each_core() {
        let threads = |n| {
            let settings = ParserSettings::new().num_threads(n);
            settings.render_thread_count(u64::MAX)
        };
        assert_eq!(ParserSettings::new().render_thread_count(u64::MAX), 1);
        assert_eq!(threads(1), 1);
        #[cfg(feature = "multithreading")]
        {
            let cores = std::thread::available_parallelism().unwrap().get();
            assert_eq!(threads(0), cores);
            assert_eq!(threads(2), cores.min(2));
            assert_eq!(threads(cores + 1), cores);
            rayon::scope(|_| assert_eq!([threads(0), threads(2)], [1, 1]));
        }
        #[cfg(not(feature = "multithreading"))]
        assert_eq!([threads(0), threads(3)], [1, 1]);
    }

    #[test]
    #[cfg(feature = "multithreading")]
    fn test_multithreading() {
        use std::collections::HashSet;

        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        let mut record_ids = HashSet::new();
        for record in parser.records().take(1000) {
            match record {
                Ok(r) => {
                    record_ids.insert(r.event_record_id);
                }
                Err(e) => panic!("Error while reading record {:?}", e),
            }
        }

        assert_eq!(record_ids.len(), 1000);
    }

    #[test]
    fn test_file_with_only_a_single_chunk() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/new-user-security.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        assert_eq!(parser.records().count(), 4);
    }

    #[test]
    fn test_parses_chunk2() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");

        let mut chunk = EvtxChunkData::new(
            evtx_file[EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE
                ..EVTX_FILE_HEADER_SIZE + 2 * EVTX_CHUNK_SIZE]
                .to_vec(),
            false,
        )
        .unwrap();

        assert!(chunk.validate_checksum());

        for record in chunk
            .parse(Arc::new(ParserSettings::default()))
            .unwrap()
            .iter()
        {
            record.unwrap();
        }
    }

    #[test]
    fn test_into_chunks() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/new-user-security.evtx");
        let parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        assert_eq!(parser.into_chunks().count(), 1);
    }

    #[test]
    fn test_into_json_value_records() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/new-user-security.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        let records: Vec<_> = parser.records_json_value().collect();

        for record in records {
            let record = record.unwrap();

            assert!(record.data.is_object());
            assert!(record.data.as_object().unwrap().contains_key("Event"));
        }
    }

    #[test]
    fn test_parse_event_with_zero_() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/new-user-security.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec()).unwrap();

        let records: Vec<_> = parser.records_json_value().collect();

        for record in records {
            let record = record.unwrap();

            assert!(record.data.is_object());
            assert!(record.data.as_object().unwrap().contains_key("Event"));
        }
    }

    #[test]
    fn chunks_render_into_a_buffer_that_keeps_its_room() {
        ensure_env_logger_initialized();
        // 18 of its 53 chunks render more than 2 * EVTX_CHUNK_SIZE of XML.
        let evtx_file = include_bytes!("../samples/Application.evtx");
        let mut parser = EvtxParser::from_buffer(evtx_file.to_vec())
            .unwrap()
            .with_configuration(ParserSettings::new().num_threads(1));
        let options = RenderOptions {
            format: RenderFormat::Xml,
            record_numbers: false,
        };

        let mut largest = 0;
        let Ok(()) = parser.try_for_each_rendered_chunk(options, |chunk| {
            let room = largest.clamp(2 * EVTX_CHUNK_SIZE, KEPT_ROOM);
            assert!(chunk.data.capacity() >= room);
            largest = largest.max(chunk.data.len());
            Ok::<_, Infallible>(())
        });
        assert!(largest > 2 * EVTX_CHUNK_SIZE);
    }

    #[test]
    fn a_large_buffer_is_given_back_once_its_chunk_is_passed_on() {
        // With an item, which `f` gets, and without one, as a chunk whose records were all
        // dropped after they were rendered.
        for items in [1, 0] {
            let mut rendered = RenderedChunk {
                data: vec![0; 2 * KEPT_ROOM],
                items: Vec::from_iter((0..items).map(|_| RenderedChunkItem::Record {
                    event_record_id: 1,
                    end: 2 * KEPT_ROOM,
                })),
            };
            let mut calls = 0;
            let Ok(()) = pass_on(&mut rendered, |chunk| {
                calls += 1;
                assert_eq!(chunk.data.len(), 2 * KEPT_ROOM);
                Ok::<_, Infallible>(())
            });
            assert_eq!(calls, items);
            assert!(rendered.data.is_empty() && rendered.items.is_empty());
            assert_eq!(rendered.data.capacity(), KEPT_ROOM);
        }
    }

    #[test]
    fn a_dump_uses_at_most_one_thread_for_each_chunk() {
        let settings = ParserSettings::new().num_threads(0);
        let threads = settings.render_thread_count(u64::MAX);
        assert_eq!(settings.render_thread_count(0), 1);
        assert_eq!(settings.render_thread_count(1), 1);
        assert_eq!(settings.render_thread_count(2), threads.min(2));
    }

    #[test]
    fn a_log_of_one_chunk_is_dumped_on_the_calling_thread() {
        let log = include_bytes!("../samples/new-user-security.evtx");
        let caller = std::thread::current().id();
        let options = RenderOptions {
            format: RenderFormat::Xml,
            record_numbers: false,
        };
        // With more threads, any of them can be the one that gets the chunk.
        for _ in 0..50 {
            let mut parser = EvtxParser::from_buffer(log.to_vec())
                .unwrap()
                .with_configuration(ParserSettings::new().num_threads(4));
            let mut chunks = 0;
            let Ok(()) = parser.try_for_each_rendered_chunk(options, |_| {
                assert_eq!(std::thread::current().id(), caller);
                chunks += 1;
                Ok::<_, Infallible>(())
            });
            assert_eq!(chunks, 1);
        }
    }

    #[test]
    fn a_log_has_no_more_chunks_than_its_limit() {
        // Two chunks, the second one whole, cut off or absent, with file headers that give a wrong
        // size of the header. The walk starts at the second chunk in the logs that are swapped.
        let log = include_bytes!("../samples/security.evtx");
        let (header, chunks) = log.split_at(EVTX_FILE_HEADER_SIZE);
        let (first, second) = chunks[..2 * EVTX_CHUNK_SIZE].split_at(EVTX_CHUNK_SIZE);
        for (first, second) in [(first, second), (second, first)] {
            for (second_len, limit) in [(0, 1), (1000, 2), (EVTX_CHUNK_SIZE, 2)] {
                for header_block_size in [0, EVTX_FILE_HEADER_SIZE as u16, u16::MAX] {
                    let mut log = [header, first, &second[..second_len]].concat();
                    log[40..42].copy_from_slice(&header_block_size.to_le_bytes());
                    let mut parser = EvtxParser::from_buffer(log).unwrap();
                    assert_eq!(parser.chunk_limit, limit);
                    assert_eq!(parser.chunks().count() as u64, limit);
                }
            }
        }
    }

    #[test]
    fn the_size_that_the_file_header_gives_for_itself_changes_nothing() {
        // Each log is read with a file header that gives 4096 bytes for its own size, as Windows
        // writes it, and with headers that give another size. The records and the errors must
        // be the same.
        let log = include_bytes!("../samples/security.evtx");
        let (header, chunks) = log.split_at(EVTX_FILE_HEADER_SIZE);
        let chunk = |n: usize| &chunks[n * EVTX_CHUNK_SIZE..][..EVTX_CHUNK_SIZE];
        let mut no_magic = chunk(1).to_vec();
        no_magic[..8].fill(b'x');
        let logs = [
            // A log shorter than the largest size that the header can give. With that size the
            // parser refused to open it.
            ("one chunk, cut off", [header, &chunk(0)[..30_000]].concat()),
            ("whole chunks", [header, chunk(0), chunk(1)].concat()),
            // With a size above 4096 the parser took this chunk for bytes after the end of the
            // log: it gave no error for it, and recovered none of its records.
            (
                "a last chunk without its magic",
                [header, chunk(0), &no_magic].concat(),
            ),
            // With a size of 0 these bytes counted as a whole chunk.
            (
                "a last chunk cut off near its end",
                [header, chunk(0), &chunk(1)[..62_000]].concat(),
            ),
            (
                "the oldest records in the last chunk",
                [header, chunk(1), chunk(0)].concat(),
            ),
        ];
        for (name, log) in logs {
            for recover in [false, true] {
                let read = |header_block_size: u16| {
                    let mut log = log.clone();
                    log[40..42].copy_from_slice(&header_block_size.to_le_bytes());
                    let settings = ParserSettings::new()
                        .num_threads(1)
                        .recover_records(recover);
                    let mut parser = EvtxParser::from_buffer(log)
                        .unwrap()
                        .with_configuration(settings);
                    parser
                        .records()
                        .map(|record| match record {
                            Ok(record) => Ok(record.event_record_id),
                            Err(err) => Err(err.to_string()),
                        })
                        .collect::<Vec<_>>()
                };
                let expected = read(EVTX_FILE_HEADER_SIZE as u16);
                assert!(expected.iter().any(|record| record.is_ok()), "{name}");
                for header_block_size in [0, 128, u16::MAX] {
                    assert_eq!(
                        read(header_block_size),
                        expected,
                        "{name}, recover {recover}, header_block_size {header_block_size}"
                    );
                }
            }
        }
    }
}
