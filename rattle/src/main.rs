//! `evtx_dump_port FILE [-o xml|jsonl] [-t THREADS]`: writes the records of a Windows event log.

mod bytes;
mod chunk;
mod exec;
mod file;
mod json;
mod keys;
mod names;
mod out;
mod program;
mod text;
mod tree;
mod value;
mod workers;
mod xml;

use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::process::ExitCode;

use chunk::Format;
use file::{Fatal, Log};
use workers::Missing;

const USAGE: &str = "usage: evtx_dump_port FILE [-o xml|jsonl] [-t THREADS]";

/// More threads than this don't help.
const MAX_THREADS: usize = 64;

fn main() -> ExitCode {
    let mut path = None;
    let mut format = Format::Xml;
    let mut threads = 0;
    let mut args = std::env::args_os();
    args.next();
    while let Some(arg) = args.next() {
        if arg == "-o" {
            match args.next() {
                Some(name) if name == "xml" => format = Format::Xml,
                Some(name) if name == "jsonl" => format = Format::Jsonl,
                _ => return usage(),
            }
        } else if arg == "-t" {
            let count = args.next();
            match count.as_ref().and_then(|count| count.to_str()) {
                Some(count) => match count.parse::<usize>() {
                    Ok(count) => threads = count,
                    Err(_) => return usage(),
                },
                None => return usage(),
            }
        } else if path.is_none() {
            path = Some(arg);
        } else {
            return usage();
        }
    }
    let Some(path) = path else { return usage() };
    if threads == 0 {
        threads = std::thread::available_parallelism().map_or(1, |count| count.get());
    }

    match dump(Path::new(&path), format, threads.min(MAX_THREADS)) {
        Ok(missing) if missing.records == 0 && missing.chunks == 0 => ExitCode::SUCCESS,
        Ok(missing) => {
            eprintln!(
                "Error: could not read {} records and {} chunks",
                missing.records, missing.chunks
            );
            ExitCode::from(3)
        }
        // Whoever read the output has seen enough.
        Err(Fatal::Io(error)) if error.kind() == ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(Fatal::Io(error)) => {
            eprintln!("Error: {}: {error}", path.display());
            ExitCode::from(1)
        }
        Err(Fatal::Header(what)) => {
            eprintln!("Error: {}: {what}", path.display());
            ExitCode::from(1)
        }
    }
}

fn dump(path: &Path, format: Format, threads: usize) -> Result<Missing, Fatal> {
    workers::dump(Log::new(File::open(path)?)?, format, threads)
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}
