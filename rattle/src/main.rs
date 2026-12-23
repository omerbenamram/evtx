//! `evtx_dump_port FILE [-o xml|jsonl]`: writes the records of a Windows event log.

mod bytes;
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
mod xml;

use std::process::ExitCode;

use file::{Fatal, Format};

const USAGE: &str = "usage: evtx_dump_port FILE [-o xml|jsonl]";

fn main() -> ExitCode {
    let mut path = None;
    let mut format = Format::Xml;
    let mut args = std::env::args_os();
    args.next();
    while let Some(arg) = args.next() {
        if arg == "-o" {
            match args.next() {
                Some(name) if name == "xml" => format = Format::Xml,
                Some(name) if name == "jsonl" => format = Format::Jsonl,
                _ => return usage(),
            }
        } else if path.is_none() {
            path = Some(arg);
        } else {
            return usage();
        }
    }
    let Some(path) = path else { return usage() };

    let mut input = match std::fs::File::open(&path) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("Error: {}: {error}", path.display());
            return ExitCode::from(1);
        }
    };
    match file::dump(&mut input, format, &mut std::io::stdout().lock()) {
        Ok(missing) if missing.records == 0 && missing.chunks == 0 => ExitCode::SUCCESS,
        Ok(missing) => {
            eprintln!(
                "Error: could not read {} records and {} chunks",
                missing.records, missing.chunks
            );
            ExitCode::from(3)
        }
        Err(Fatal::Io(error)) => {
            eprintln!("Error: {error}");
            ExitCode::from(1)
        }
        Err(Fatal::Header(what)) => {
            eprintln!("Error: {what}");
            ExitCode::from(1)
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}
