//! The integration tests, as one program. Cargo makes a program of each file directly under
//! `tests/` and links all of `evtx` into it, which is slow. So a new test file goes here, unless
//! it needs a process of its own.

mod fixtures;
mod test_carve_fragments;
mod test_carve_lone_records;
#[cfg(feature = "evtx_dump")]
mod test_cli;
mod test_crafted_records;
mod test_crafted_rendering;
mod test_full_samples;
mod test_full_samples_streaming;
mod test_messages;
mod test_mta;
mod test_rebuild;
mod test_record_id_public;
mod test_record_samples;
mod test_recover_records;
mod test_streaming_eventdata_aggregated;
mod test_wevt_cache_fallback;
mod test_wevt_templates;
mod test_windows_samples;
mod test_windows_types;

/// Cargo never compiles a file of this folder that has no `mod` line above, so its tests would
/// never run and nothing would say so.
#[test]
fn every_file_of_the_suite_is_a_module_of_it() {
    let suite = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/suite");
    for entry in std::fs::read_dir(suite).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        if path.extension().is_some_and(|extension| extension == "rs") && name != "main" {
            let line = format!("mod {name};");
            assert!(
                include_str!("main.rs").lines().any(|l| l == line),
                "tests/suite/main.rs has no `{line}` line"
            );
        }
    }
}
