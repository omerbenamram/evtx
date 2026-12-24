//! These tests have a program of their own. `a_reader_moved_onto_a_worker_finishes_in_order` waits,
//! with a time limit, for chunks that it queued on the global pool, and no other test should fill
//! that pool meanwhile.

#![cfg(feature = "multithreading")]

use std::convert::Infallible;
use std::fs::File;
use std::sync::{Barrier, mpsc};
use std::time::Duration;

use evtx::carve::CarvedEvtx;
use evtx::rebuild::{EvtxInput, Rebuild};
use evtx::{EvtxParser, ParserSettings, RenderFormat, RenderOptions};
use rayon::ThreadPoolBuilder;

const LOG: &str = "samples/new-user-security.evtx";

// Occupy every worker in a private pool. If each reader waits for jobs it queued on
// that same pool, fail the test instead of hanging the rest of the test process.
fn on_every_worker(expected: usize, read: fn() -> usize) {
    let (send, recv) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let pool = ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let ready = Barrier::new(2);
        let counts = pool.broadcast(|_| {
            ready.wait();
            read()
        });
        send.send(counts).unwrap();
    });
    let counts = recv
        .recv_timeout(Duration::from_secs(10))
        .expect("both readers should finish on a fully occupied pool");
    thread.join().unwrap();
    assert_eq!(counts, [expected; 2]);
}

#[test]
fn parser_makes_progress_inside_rayon() {
    on_every_worker(4, || {
        let settings = ParserSettings::new().num_threads(2);
        EvtxParser::from_path(LOG)
            .unwrap()
            .with_configuration(settings)
            .records()
            .map(Result::unwrap)
            .count()
    });
}

#[test]
fn carved_reader_makes_progress_inside_rayon() {
    on_every_worker(4, || {
        let settings = ParserSettings::new().num_threads(2);
        let mut carved = CarvedEvtx::new(File::open(LOG).unwrap()).unwrap();
        let options = RenderOptions {
            format: RenderFormat::Xml,
            record_numbers: false,
        };
        let mut records = 0;
        let Ok(()) = carved.try_for_each_rendered_chunk(settings, options, |chunk| {
            records += chunk.records().count();
            Ok::<_, Infallible>(())
        });
        records
    });
}

#[test]
fn rebuild_makes_progress_inside_rayon() {
    on_every_worker(4, || {
        let rebuilt = Rebuild::new()
            .evtx(EvtxInput::from_path(LOG))
            .write_to_memory()
            .unwrap();
        rebuilt
            .report
            .files()
            .map(|file| file.records as usize)
            .sum()
    });
}

#[test]
fn a_reader_moved_onto_a_worker_finishes_in_order() {
    on_every_worker(2261, || {
        let settings = ParserSettings::new().num_threads(2);
        let mut parser = EvtxParser::from_path("samples/security.evtx")
            .unwrap()
            .with_configuration(settings);
        // Start the iterator on a plain thread, which queues several chunks on the
        // global pool. Continue on this worker with batches still in flight.
        let mut records = parser.records();
        let first =
            std::thread::scope(|scope| scope.spawn(|| records.next()).join().unwrap().unwrap());
        let ids: Vec<_> = std::iter::once(first)
            .chain(records)
            .map(|record| record.unwrap().event_record_id)
            .collect();
        assert_eq!(ids, (1..=2261).collect::<Vec<_>>());
        ids.len()
    });
}
