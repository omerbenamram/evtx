//! `evtx_dump rebuild`: writes the records of EVTX files and carves back out as EVTX files, a
//! set of files for each log, with a report.

use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command};
use indoc::indoc;

use evtx::carve::CarvedEvtx;
use evtx::rebuild::{
    CarveInput, EvtxInput, InputKind, OnExisting, OutputDir, REPORT_FILE_NAME, Rebuild,
    RebuildReport,
};

use crate::{
    Incomplete, carve_options, describe_carve, init_logging, is_stdin_input, load_wevt_cache,
    open_input, parser_args, path_identity, plural, stdin_identity, verbosity,
};

pub fn command() -> Command {
    Command::new("rebuild")
        .about("Rebuild Windows event logs from EVTX files and raw data")
        .long_about(indoc!(
            "
            Rebuild Windows event logs from EVTX files and raw data. Use --from-log for
            each EVTX file and --from-raw for each raw source. You can mix the two options
            and repeat either one. Use - once with either option to read from stdin.

            Rebuild reads chunks even if the EVTX file header is damaged. If one input
            cannot be read, the others continue.

            Each computer and channel gets its own log, such as Security_PC1.evtx.
            Repeated IDs with different contents start new generations (_gen2, _gen3, ...).
            Copies are written once. Records without both names go to unknown-log.evtx.

            The output directory contains the rebuilt logs and rebuild-report.json. The
            report lists missing IDs, sources, duplicates and losses. Exit status is 0 for
            a complete run, 3 for partial results, 1 for a fatal error and 2 for usage."
        ))
        .after_help(indoc!(
            "
            Examples:
              evtx_dump rebuild --from-log Security.evtx -o logs
              evtx_dump rebuild --from-raw disk.raw -o logs
              evtx_dump rebuild --from-log System.evtx --from-log Security.evtx -o logs
              evtx_dump rebuild --from-log Security.evtx --from-raw disk.raw -o logs"
        ))
        .group(
            ArgGroup::new("inputs")
                .args(["from-log", "from-raw"])
                .required(true)
                .multiple(true),
        )
        .arg(
            Arg::new("from-log")
                .long("from-log")
                .value_name("FILE")
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf))
                .help("Read an EVTX file, even if damaged. Repeat for each log."),
        )
        .arg(
            Arg::new("from-raw")
                .long("from-raw")
                .value_name("SOURCE")
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf))
                .help("Scan raw bytes for chunks, lone records and provider templates. Repeat for each source."),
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
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Also write the report to stdout, even if the rebuild fails. Diagnostics stay on stderr."),
        )
        .args(parser_args())
        .arg(
            Arg::new("wevt-cache")
                .long("wevt-cache")
                .value_name("WEVTCACHE")
                .value_parser(clap::value_parser!(PathBuf))
                .requires("from-raw")
                .help("Use this WEVT template cache (.wevtcache) for records found outside chunks. Requires --from-raw."),
        )
}

/// The files in `dir` that are the file on standard input. [`OutputDir`] protects a file by its
/// path, and standard input doesn't have one.
fn names_of_stdin_in(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(stdin) = stdin_identity() else {
        return Ok(Vec::new());
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // The rebuild creates it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path_identity(&path).as_ref() == Some(&stdin) {
            names.push(path);
        }
    }
    Ok(names)
}

pub fn run(matches: &ArgMatches) -> Result<()> {
    init_logging(verbosity(matches));
    let evtx_paths = matches
        .get_many::<PathBuf>("from-log")
        .into_iter()
        .flatten();
    let carve_paths = matches
        .get_many::<PathBuf>("from-raw")
        .into_iter()
        .flatten();
    let wevt_cache_path = matches.get_one::<PathBuf>("wevt-cache");
    let dir = matches.get_one::<PathBuf>("output").expect("required");
    let stdin_inputs = evtx_paths
        .clone()
        .chain(carve_paths.clone())
        .filter(|path| is_stdin_input(path))
        .count();
    if stdin_inputs > 1 {
        clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            "Use stdin only once, with --from-log - or --from-raw -.\n",
        )
        .exit();
    }
    // EvtxInput::from_path protects EVTX inputs. Protect files opened by closures too.
    let mut dir = OutputDir::new(dir).protect(
        carve_paths
            .clone()
            .filter(|p| !is_stdin_input(p))
            .chain(wevt_cache_path),
    );
    if matches.get_flag("overwrite") {
        if stdin_inputs > 0 {
            let names = names_of_stdin_in(dir.path()).with_context(|| {
                format!(
                    "Failed to look for the file on stdin in {}",
                    dir.path().display()
                )
            })?;
            dir = dir.protect(names);
        }
        dir = dir.on_existing(OnExisting::Replace);
    }

    let json = matches.get_flag("json");
    let wevt_cache =
        load_wevt_cache(wevt_cache_path.map(PathBuf::as_path)).inspect_err(|error| {
            if json {
                let mut report = RebuildReport::default();
                report.error = Some(format!("{error:#}"));
                if let Err(write) = write_report(&report) {
                    eprintln!("warning: Failed to write the report to stdout: {write}");
                }
            }
        })?;
    let threads: u32 = *matches.get_one("num-threads").expect("has default");
    let mut rebuild = Rebuild::new()
        .threads(threads as usize)
        .recover_records(matches.get_flag("recover-records"))
        .validate_checksums(matches.get_flag("validate-checksums"))
        .ansi_codec(*matches.get_one("ansi-codec").expect("has default"));
    for path in evtx_paths {
        let input = if is_stdin_input(path) {
            // Reopen the spool for the second pass without consuming stdin again.
            let mut spool: Option<File> = None;
            EvtxInput::open_with(path.display().to_string(), move || match &spool {
                Some(file) => {
                    let mut reader = file.try_clone()?;
                    reader.rewind()?;
                    Ok(reader)
                }
                None => spool.insert(open_input(path)?).try_clone(),
            })
        } else {
            EvtxInput::from_path(path)
        };
        rebuild = rebuild.evtx(input);
    }
    // A source that can't be opened or carved is reported as an input that can't be read.
    for path in carve_paths {
        let options = carve_options(wevt_cache.as_ref());
        rebuild = rebuild.carve(CarveInput::from_fn(path.display().to_string(), move || {
            let carved = CarvedEvtx::with_options(open_input(path)?, options)?;
            if !describe_carve(path, &carved) {
                eprintln!(
                    "warning: no EVTX chunks or records were found in {}",
                    path.display()
                );
            }
            Ok(carved)
        }));
    }
    let result = rebuild.write_to(&dir);
    if json {
        // Use this run's report even if we could not replace an older one on disk.
        let report = result.as_ref().unwrap_or_else(|error| &error.report);
        if let Err(error) = write_report(report) {
            // A closed pipe must not turn a failed or incomplete rebuild into a success.
            if result.is_ok()
                && !(report.is_incomplete() && error.kind() == io::ErrorKind::BrokenPipe)
            {
                return Err(error).context("Failed to write the report to stdout");
            }
            eprintln!("warning: Failed to write the report to stdout: {error}");
        }
    }
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let completed = error.report.files().count() as u64;
            if completed > 0 {
                eprintln!(
                    "Wrote {completed} complete {} in {} before the rebuild stopped:",
                    plural(completed, "file", "files"),
                    dir.path().display()
                );
                for file in error.report.files() {
                    eprintln!("  {}", file.file_name);
                }
            }
            return Err(anyhow::Error::new(error).context("Failed to rebuild the logs"));
        }
    };
    summarize(&report, dir.path());
    if report.is_incomplete() {
        let inputs = report.inputs_not_read() as u64;
        let records = report.records_lost();
        let chunks = report.unreadable_chunks();
        let bytes = report.unreadable_bytes();
        let stopped = report.searches_stopped();
        let missing = counts([
            (inputs, plural(inputs, "input skipped", "inputs skipped")),
            (records, plural(records, "record lost", "records lost")),
            (
                chunks,
                plural(chunks, "unreadable chunk", "unreadable chunks"),
            ),
            (bytes, plural(bytes, "unreadable byte", "unreadable bytes")),
            (
                stopped,
                plural(
                    stopped,
                    "search for the rest of a cut chunk stopped at its limit",
                    "searches for the rest of a cut chunk stopped at their limit",
                ),
            ),
        ]);
        return Err(Incomplete(format!("Incomplete rebuild: {missing}")).into());
    }
    Ok(())
}

fn write_report(report: &RebuildReport) -> io::Result<()> {
    let mut writer = BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut writer, report)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn counts<const N: usize>(counts: [(u64, &str); N]) -> String {
    counts
        .into_iter()
        .filter(|(count, _)| *count != 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Prints a summary of `report` on stderr.
fn summarize(report: &RebuildReport, dir: &Path) {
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
        let ids = file.missing_records();
        let missing = match file.missing.len() as u64 {
            0 => "no IDs missing".to_string(),
            gaps => format!(
                "{ids} {} missing in {gaps} {}",
                plural(ids, "ID", "IDs"),
                plural(gaps, "gap", "gaps")
            ),
        };
        let sources = file.sources;
        let found = counts([
            (sources.chunk, "in chunks"),
            (sources.compressed_chunk, "in compressed chunks"),
            (sources.slack, "in chunk slack"),
            (sources.lone_record, "lone"),
        ]);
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
        eprintln!(
            "Dropped {duplicates} duplicate {}",
            plural(duplicates, "record", "records")
        );
    }
    for log in &report.logs {
        if log.past_log_limit > 0 {
            eprintln!(
                "Grouped {} {} under the unknown log after reaching the limit on distinct log names",
                log.past_log_limit,
                plural(log.past_log_limit, "record", "records")
            );
        }
        if log.generations_not_written > 0 {
            eprintln!(
                "Skipped {} {} of {} with no writable records",
                log.generations_not_written,
                plural(log.generations_not_written, "generation", "generations"),
                log.name.as_ref().map_or_else(
                    || "the unknown log".to_string(),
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
                "Read the chunks of {} despite a damaged file header",
                input.label
            );
        }
        let losses = input.losses;
        let lost = losses.total();
        if lost > 0 {
            let reasons = counts([
                (losses.unreadable, "unreadable"),
                (losses.not_rewritten, "could not be rewritten unchanged"),
                (losses.too_large, "too large for a chunk"),
                (losses.over_file_limit, "over the file limit"),
                (losses.lone_records.total(), "left out by the carve"),
            ]);
            eprintln!(
                "Lost {lost} {} from {}: {reasons}",
                plural(lost, "record", "records"),
                input.label,
            );
        }
    }
    // Files of another run, which the report does not name, would pass for this run's.
    let written: std::collections::HashSet<&str> =
        report.files().map(|file| file.file_name.as_str()).collect();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!(
                "warning: could not check {} for other logs: {error}",
                dir.display()
            );
            return;
        }
    };
    let others = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.to_lowercase().ends_with(".evtx")
                && !written.contains(name.as_ref())
                && entry.path().is_file()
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
}
