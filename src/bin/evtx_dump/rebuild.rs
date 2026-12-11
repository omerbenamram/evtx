//! `evtx_dump rebuild`: writes the records of EVTX files and carves back out as EVTX files, a
//! set of files for each log, with a report.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, ArgMatches, Command};
use indoc::indoc;
use log::Level;

use evtx::carve::{CarveOptions, CarvedEvtx};
use evtx::rebuild::{
    CarveInput, EvtxInput, OnExisting, OutputDir, REPORT_FILE_NAME, Rebuild, RebuildReport,
};

use crate::{Incomplete, confirm, describe_carve, parse_ansi_codec, plural};

pub fn command() -> Command {
    Command::new("rebuild")
        .about("Write the records of EVTX files and carves back out as EVTX files, one set for each log")
        .long_about(indoc!(
            r#"
            Write the records of EVTX files (positional INPUT) and of raw data to carve
            (--carve) as EVTX files into DIR, a set of files for each log, with a report.

            A log is a Channel on a Computer, as each record's System element names them:
            Security_PC1.evtx, Microsoft-Windows-Sysmon%4Operational_PC1.evtx. Records whose
            System element does not name both go to unknown-log.evtx. Each record renders as
            it does when evtx_dump prints it. A log whose record IDs repeat (it was cleared and
            started again) comes out in a file for each generation: the oldest has the log's
            name, later ones _gen2, _gen3, ... A record found more than once, in one input or
            in several, is written once.

            Also writes rebuild-report.json: for each log and file, its records, first and
            last record ID and time, where they were found, the kinds of input that contained
            them, and each range of record IDs that is missing; for each input, what it
            contained and what was lost. Prints a summary, and exits with 3 when anything was
            lost.

            An EVTX input can be damaged: if its file header can't be read, its chunks are
            read anyway. An input that can't be read at all, or that is no EVTX file, is
            reported, and the others are rebuilt; so is a --carve source that can't be opened
            or carved. DIR is created if needed; if it contains files, asks before replacing
            those with the same names, unless --no-confirm-overwrite. It never replaces an
            input, a --carve source or the --wevt-cache.
        "#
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
                .help("Raw data to carve EVTX chunks and records from (a disk image, unallocated space, a memory dump), as `evtx_dump --carve` does. Can be given more than once."),
        )
        .arg(
            Arg::new("output")
                .long("output")
                .short('o')
                .value_name("DIR")
                .required(true)
                .value_parser(clap::value_parser!(PathBuf))
                .help("The directory to write the files and the report into."),
        )
        .arg(
            Arg::new("no-confirm-overwrite")
                .long("no-confirm-overwrite")
                .action(ArgAction::SetTrue)
                .help("Replace files in DIR with the names of the files written without asking."),
        )
        .arg(
            Arg::new("recover-records")
                .long("recover-records")
                .action(ArgAction::SetTrue)
                .help("Also take deleted or stale records from unallocated chunk space (cleared chunks, chunk slack)."),
        )
        .arg(
            Arg::new("validate-checksums")
                .long("validate-checksums")
                .action(ArgAction::SetTrue)
                .help("Skip the records of chunks whose CRC32s do not match."),
        )
        .arg(
            Arg::new("num-threads")
                .short('t')
                .long("threads")
                .default_value("0")
                .value_parser(clap::value_parser!(u32).range(0..))
                .help("The number of worker threads; 0 (the default) for one for each CPU."),
        )
        .arg(
            Arg::new("ansi-codec")
                .long("ansi-codec")
                .value_parser(parse_ansi_codec)
                .default_value(encoding_rs::WINDOWS_1252.name())
                .help("Code page for ANSI strings. An Encoding Standard label such as windows-1252 (the default), windows-1251, or gbk."),
        )
        .arg(
            Arg::new("wevt-cache")
                .long("wevt-cache")
                .value_name("WEVTCACHE")
                .value_parser(clap::value_parser!(PathBuf))
                .requires("carve")
                .help("A WEVT template cache file (`.wevtcache`) in which --carve looks for the templates of records outside every chunk."),
        )
        .arg(
            Arg::new("chunk-provenance")
                .long("chunk-provenance")
                .action(ArgAction::SetTrue)
                .help("List in the report, for each --carve source, the records found in each of its chunks and how many of them no INPUT has."),
        )
        .arg(
            Arg::new("verbose")
                .short('v')
                .action(ArgAction::Count)
                .help("Prints warnings and where each carved chunk and record is (-v); -vv and -vvv print more."),
        )
}

pub fn run(matches: &ArgMatches) -> Result<()> {
    let level = match matches.get_count("verbose") {
        0 => None,
        1 => Some(Level::Info),
        2 => Some(Level::Debug),
        _ => Some(Level::Trace),
    };
    if let Some(level) = level {
        simplelog::WriteLogger::init(
            level.to_level_filter(),
            simplelog::Config::default(),
            std::io::stderr(),
        )
        .context("Failed to initialize logging")?;
    }
    let evtx_paths: Vec<&PathBuf> = matches.get_many("input").into_iter().flatten().collect();
    let carve_paths: Vec<&PathBuf> = matches.get_many("carve").into_iter().flatten().collect();
    let wevt_cache_path = matches.get_one::<PathBuf>("wevt-cache");
    let dir = matches.get_one::<PathBuf>("output").expect("required");
    let on_existing = check_dir(dir, !matches.get_flag("no-confirm-overwrite"))?;
    // The EVTX inputs are protected as inputs given by their paths.
    let dir = OutputDir::new(dir)
        .on_existing(on_existing)
        .protect(carve_paths.iter().copied().chain(wevt_cache_path));

    let wevt_cache = wevt_cache_path
        .map(|path| evtx::wevt_templates::WevtCache::load(path).map(Arc::new))
        .transpose()?;
    let threads: u32 = *matches.get_one("num-threads").expect("has default");
    let mut rebuild = Rebuild::new()
        .threads(threads as usize)
        .recover_records(matches.get_flag("recover-records"))
        .validate_checksums(matches.get_flag("validate-checksums"))
        .ansi_codec(*matches.get_one("ansi-codec").expect("has default"))
        .chunk_provenance(matches.get_flag("chunk-provenance"));
    for path in evtx_paths {
        rebuild = rebuild.input(EvtxInput::path(path));
    }
    // A source that can't be opened or carved is reported as an input that can't be read.
    for path in carve_paths {
        let wevt_cache = wevt_cache.clone();
        rebuild = rebuild.input(CarveInput::open_with(
            path.display().to_string(),
            move || {
                let options = CarveOptions::new().wevt_cache(wevt_cache);
                let carved = CarvedEvtx::with_options(File::open(path)?, options)?;
                if !describe_carve(path, &carved) {
                    eprintln!(
                        "warning: no EVTX chunks or records were found in {}",
                        path.display()
                    );
                }
                Ok(carved)
            },
        ));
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
        let inputs = &report.inputs;
        return Err(Incomplete {
            records: report.records_left_out(),
            chunks: inputs.iter().map(|input| input.unreadable_chunks).sum(),
            unread_bytes: inputs.iter().map(|input| input.unreadable_bytes).sum(),
            inputs: inputs.iter().filter(|input| input.error.is_some()).count() as u64,
        }
        .into());
    }
    Ok(())
}

/// Refuse a directory that this run can't or mustn't write into, without touching it. A
/// directory that contains files already is written into only when the user agrees (or passed
/// `--no-confirm-overwrite`): files there with the names of the files written are replaced.
fn check_dir(dir: &Path, prompt: bool) -> Result<OnExisting> {
    if dir.exists() && !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let has_files = dir.is_dir()
        && fs::read_dir(dir)
            .with_context(|| format!("Failed to read the directory {}", dir.display()))?
            .next()
            .is_some();
    if !has_files {
        return Ok(OnExisting::Fail);
    }
    if prompt {
        confirm(format!(
            "{} is not empty: replace the files there that have the names of the rebuilt logs?",
            dir.display()
        ))?;
    }
    Ok(OnExisting::Replace)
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
                "{} records name a log first seen after 4096 others, and are in the unknown \
                 log's file",
                log.past_log_limit
            );
        }
        if log.generations_not_written > 0 {
            eprintln!(
                "{} {} of the log {} had no record that could be written, and no file",
                log.generations_not_written,
                plural(log.generations_not_written, "generation", "generations"),
                log.log.as_ref().map_or_else(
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
        if input.damaged_file_header {
            eprintln!(
                "The file header of {} could not be read; its chunks were read anyway",
                input.label
            );
        }
        let losses = input.losses;
        if losses.total() > 0 {
            eprintln!(
                "Left out {} records of {}: {} unreadable, {} that can't be written to render \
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
