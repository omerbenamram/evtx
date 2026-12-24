#![cfg(feature = "multithreading")]

use std::convert::Infallible;

use evtx::rebuild::{EvtxInput, Rebuild};
use evtx::{EvtxParser, ParserSettings, RenderFormat, RenderOptions};

// This test has its own process so an unrelated reader cannot start the global pool.
#[test]
fn serial_readers_and_dumps_do_not_initialize_rayon() {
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
    // A dump of more than one chunk starts threads of its own.
    let mut reader = EvtxParser::from_path("samples/security.evtx")
        .unwrap()
        .with_configuration(ParserSettings::new().num_threads(0));
    let options = RenderOptions {
        format: RenderFormat::Json,
        record_numbers: false,
    };
    let mut records = 0;
    let Ok(()) = reader.try_for_each_rendered_chunk(options, |chunk| {
        records += chunk.records().count();
        Ok::<_, Infallible>(())
    });
    assert_eq!(records, 2261);
    // This would fail if any of the reads above had initialized the global pool.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build_global()
        .unwrap();
}
