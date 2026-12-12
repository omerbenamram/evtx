//! `evtx_dump rebuild`: writes the records of EVTX files and carves back out as EVTX files, a
//! set of files for each log, with a report.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Arg, ArgAction, ArgMatches, Command};
use indoc::indoc;

use evtx::carve::CarvedEvtx;
use evtx::rebuild::{
    CarveInput, EvtxInput, InputKind, MAX_LOGS, OnExisting, OutputDir, REPORT_FILE_NAME, Rebuild,
    RebuildReport,
};

use crate::{
    Incomplete, carve_options, describe_carve, init_logging, load_wevt_cache, parser_args, plural,
    verbosity,
};

pub fn command() -> Command {
    Command::new("rebuild")
        .about("Rebuild Windows event logs from EVTX files and raw data")
        .long_about(indoc!(
            "
            Rebuild Windows event logs from EVTX files and raw data. Give EVTX files as
            inputs and use --carve for each raw source. The rebuild reads chunks even if
            the EVTX file header is damaged. If an input cannot be read, the others continue.

            Each computer and channel gets its own log, such as Security_PC1.evtx.
            Repeated IDs with different contents start new generations (_gen2, _gen3, ...).
            Copies are written once. Records without both names go to unknown-log.evtx.

            The output directory contains the rebuilt logs and rebuild-report.json. The
            report lists missing IDs, sources, duplicates and losses. Exit status is 0 for
            a complete run, 3 for partial results, 1 for a fatal error and 2 for usage."
        ))
        .arg(
            Arg::new("input")
                .value_name("INPUT")
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf))
                .required_unless_present("carve")
                .help("An EVTX file, which can be damaged. Can be given more than once."),
        )
        .arg(
            Arg::new("carve")
                .long("carve")
                .value_name("SOURCE")
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf))
                .help("Scan a raw source for chunks, lone records and template manifests. Repeat for each source."),
        )
        .arg(
            Arg::new("output")
                .long("output")
                .short('o')
                .value_name("DIR")
                .required(true)
                .value_parser(clap::value_parser!(PathBuf))
                .help("Write logs and the report here. Create the directory if needed."),
        )
        .arg(
            Arg::new("overwrite")
                .long("overwrite")
                .action(ArgAction::SetTrue)
                .help("Replace existing output logs and the report. By default a matching name stops the rebuild. Inputs and the template cache are always protected."),
        )
        .args(parser_args())
        .arg(
            Arg::new("wevt-cache")
                .long("wevt-cache")
                .value_name("WEVTCACHE")
                .value_parser(clap::value_parser!(PathBuf))
                .requires("carve")
                .help("A WEVT template cache file (`.wevtcache`) in which --carve looks for the templates of records outside every chunk."),
        )
}

pub fn run(matches: &ArgMatches) -> Result<()> {
    init_logging(verbosity(matches));
    let evtx_paths = matches.get_many::<PathBuf>("input").into_iter().flatten();
    let carve_paths = matches.get_many::<PathBuf>("carve").into_iter().flatten();
    let wevt_cache_path = matches.get_one::<PathBuf>("wevt-cache");
    let dir = matches.get_one::<PathBuf>("output").expect("required");
    // EvtxInput::from_path protects EVTX inputs. Protect the paths opened by closures too.
    let mut dir = OutputDir::new(dir).protect(carve_paths.clone().chain(wevt_cache_path));
    if matches.get_flag("overwrite") {
        dir = dir.on_existing(OnExisting::Replace);
    }

    let wevt_cache = load_wevt_cache(wevt_cache_path.map(PathBuf::as_path))?;
    let threads: u32 = *matches.get_one("num-threads").expect("has default");
    let mut rebuild = Rebuild::new()
        .threads(threads as usize)
        .recover_records(matches.get_flag("recover-records"))
        .validate_checksums(matches.get_flag("validate-checksums"))
        .ansi_codec(*matches.get_one("ansi-codec").expect("has default"));
    for path in evtx_paths {
        rebuild = rebuild.evtx(EvtxInput::from_path(path));
    }
    // A source that can't be opened or carved is reported as an input that can't be read.
    for path in carve_paths {
        let options = carve_options(wevt_cache.as_ref());
        rebuild = rebuild.carve(CarveInput::from_fn(path.display().to_string(), move || {
            let carved = CarvedEvtx::with_options(File::open(path)?, options)?;
            if !describe_carve(path, &carved) {
                eprintln!(
                    "warning: no EVTX chunks or records were found in {}",
                    path.display()
                );
            }
            Ok(carved)
        }));
    }
    let report = match rebuild.write_to(&dir) {
        Ok(report) => report,
        Err(error) => {
            let completed: Vec<_> = error.report.files().collect();
            if !completed.is_empty() {
                eprintln!(
                    "Wrote {} whole {} into {} before the rebuild stopped:",
                    completed.len(),
                    plural(completed.len() as u64, "file", "files"),
                    dir.path().display()
                );
                for file in completed {
                    eprintln!("  {}", file.file_name);
                }
            }
            return Err(anyhow::Error::new(error).context("Failed to rebuild the logs"));
        }
    };
    summarize(&report, dir.path())?;
    // The exit status says what the report says.
    if report.is_incomplete() {
        return Err(Incomplete {
            records: report.records_lost(),
            chunks: report.unreadable_chunks(),
            unread_bytes: report.unreadable_bytes(),
            inputs: report.inputs_not_read() as u64,
        }
        .into());
    }
    Ok(())
}

/// Prints a summary of `report` on stderr.
fn summarize(report: &RebuildReport, dir: &Path) -> Result<()> {
    let files = report.files().count() as u64;
    let logs = report.logs.len() as u64;
    eprintln!(
        "Rebuilt {logs} {} as {files} {} in {} (report: {})",
        plural(logs, "log", "logs"),
        plural(files, "file", "files"),
        dir.display(),
        dir.join(REPORT_FILE_NAME).display()
    );
    let time = |t: evtx::Timestamp| t.strftime("%Y-%m-%d %H:%M:%S").to_string();
    for file in report.files() {
        let missing = match file.missing.len() as u64 {
            0 => "no IDs missing".to_string(),
            gaps => format!(
                "{} IDs missing in {gaps} {}",
                file.missing_records(),
                plural(gaps, "gap", "gaps")
            ),
        };
        let sources = file.sources;
        let found = [
            (sources.chunk, "in chunks"),
            (sources.compressed_chunk, "in compressed chunks"),
            (sources.slack, "in chunk slack"),
            (sources.lone_record, "lone"),
        ]
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, place)| format!("{count} {place}"))
        .collect::<Vec<_>>()
        .join(", ");
        eprintln!(
            "  {}: {} {}, IDs {} to {} ({} to {} UTC), {missing}; {found}",
            file.file_name,
            file.records,
            plural(file.records, "record", "records"),
            file.first.event_record_id,
            file.last.event_record_id,
            time(file.first.timestamp),
            time(file.last.timestamp),
        );
    }
    let duplicates = report.duplicates();
    if duplicates > 0 {
        eprintln!("Dropped {duplicates} copies of records found more than once");
    }
    for log in &report.logs {
        if log.past_log_limit > 0 {
            eprintln!(
                "{} records name a log first seen after {MAX_LOGS} others, and are in the \
                 unknown log's file",
                log.past_log_limit
            );
        }
        if log.generations_not_written > 0 {
            eprintln!(
                "{} {} of the log {} had no record that could be written, and no file",
                log.generations_not_written,
                plural(log.generations_not_written, "generation", "generations"),
                log.name.as_ref().map_or_else(
                    || "of unknown records".to_string(),
                    |name| format!("{} on {}", name.channel, name.computer)
                ),
            );
        }
    }
    for input in &report.inputs {
        if let Some(error) = &input.error {
            eprintln!("Could not read {}: {error}", input.label);
        }
        if let InputKind::Evtx {
            damaged_file_header: true,
            ..
        } = input.kind
        {
            eprintln!(
                "The file header of {} could not be read; its chunks were read anyway",
                input.label
            );
        }
        let losses = input.losses;
        if losses.total() > 0 {
            eprintln!(
                "Lost {} records of {}: {} unreadable, {} that can't be written to render \
                 the same, {} too large for a chunk, {} past the limit of files, {} found \
                 outside the carved chunks that the carve could not write (see the warnings \
                 with -v)",
                losses.total(),
                input.label,
                losses.unreadable,
                losses.not_rewritten,
                losses.too_large,
                losses.over_file_limit,
                losses.lone_records.total(),
            );
        }
    }
    // Files of another run, which the report does not name, would pass for this run's.
    let written: std::collections::HashSet<&str> =
        report.files().map(|file| file.file_name.as_str()).collect();
    let others = fs::read_dir(dir)
        .with_context(|| format!("Failed to read the directory {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.to_lowercase().ends_with(".evtx") && !written.contains(name.as_ref())
        })
        .count() as u64;
    if others > 0 {
        eprintln!(
            "warning: {} contains {others} other .evtx {} that this run did not write and \
             its report does not list",
            dir.display(),
            plural(others, "file", "files")
        );
    }
    Ok(())
}
