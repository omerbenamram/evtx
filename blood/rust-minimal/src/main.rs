//! Prints the records of an EVTX file, as `evtx_dump` does, with the same command line as the
//! Blood port in the directory above.
//!
//! `evtx_dump` also has carving, rebuilding, message tables and more, so its size says little about
//! the parser's. This program has only what the port has.

use std::io::{ErrorKind, Write};
use std::process::ExitCode;

use evtx::err::EvtxError;
use evtx::{EvtxParser, ParserSettings, RenderFormat, RenderOptions, RenderedChunkItem};

const USAGE: &str = "usage: evtx-minimal FILE [-o xml|jsonl] [-t THREADS]";
/// Some records or chunks of the input aren't in the output.
const EXIT_INCOMPLETE: u8 = 3;

fn main() -> ExitCode {
    let mut path = None;
    let mut json = false;
    let mut threads = 0;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-o" {
            match args.next() {
                Some(format) if format == "jsonl" => json = true,
                Some(format) if format == "xml" => {}
                _ => return usage(),
            }
        } else if arg == "-t" {
            match args.next().and_then(|n| n.to_str()?.parse().ok()) {
                Some(n) => threads = n,
                None => return usage(),
            }
        } else if path.replace(arg).is_some() {
            return usage();
        }
    }
    let Some(path) = path else {
        return usage();
    };
    let mut parser = match EvtxParser::from_path(&path) {
        Ok(parser) => parser.with_configuration(ParserSettings::default().num_threads(threads)),
        Err(err) => {
            eprintln!("Error: {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    };
    match dump(&mut parser, json) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(EXIT_INCOMPLETE),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

/// Returns whether all of the input is in the output.
fn dump(parser: &mut EvtxParser<std::fs::File>, json: bool) -> std::io::Result<bool> {
    let options = RenderOptions {
        format: if json {
            RenderFormat::Json
        } else {
            RenderFormat::Xml
        },
        record_numbers: !json,
    };
    let mut stdout = std::io::stdout().lock();
    let (mut records, mut chunks) = (0, 0);
    for chunk in parser.rendered_chunks(options) {
        for item in &chunk.items {
            if let RenderedChunkItem::Failed(err) = item {
                eprintln!("Error: {err}");
                match err {
                    EvtxError::FailedToParseChunk { .. } => chunks += 1,
                    _ => records += 1,
                }
            }
        }
        stdout.write_all(&chunk.data)?;
    }
    stdout.flush()?;
    if records + chunks > 0 {
        eprintln!("Error: could not read {records} record(s) and {chunks} chunk(s)");
    }
    Ok(records + chunks == 0)
}
