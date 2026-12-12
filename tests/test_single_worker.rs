#![cfg(feature = "multithreading")]

use evtx::rebuild::{EvtxInput, Rebuild};
use evtx::{EvtxParser, ParserSettings};

// This test has its own process so an unrelated reader cannot start the global pool.
#[test]
fn serial_readers_do_not_initialize_rayon() {
    let log = "samples/new-user-security.evtx";
    for settings in [
        ParserSettings::new(),
        ParserSettings::new().num_threads(0).num_threads(1),
    ] {
        let mut reader = EvtxParser::from_path(log)
            .unwrap()
            .with_configuration(settings);
        assert_eq!(reader.records().map(Result::unwrap).count(), 4);
    }
    let rebuilt = Rebuild::new()
        .threads(1)
        .evtx(EvtxInput::from_path(log))
        .write_to_memory()
        .unwrap();
    assert_eq!(rebuilt.report.files().next().unwrap().records, 4);
    // This would fail if any of the reads above had initialized the global pool.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build_global()
        .unwrap();
}
