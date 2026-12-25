use crate::fixtures::*;

use assert_cmd::prelude::*;
use evtx::EvtxParser;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

#[test]
fn template_instance_dump_formats_nested_binxml_without_panicking() {
    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["dump-template-instances", "-i"])
        .arg(regular_sample())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.stdout.is_empty());
    for line in output
        .stdout
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let value: serde_json::Value = serde_json::from_slice(line).unwrap();
        assert!(value["substitutions"].is_array());
    }
}

/// The warnings of `evtx_dump -v` about the string table of a chunk with one record, whose
/// buckets are `buckets`, and which `fill` writes into. The record must render as without them.
fn string_table_warnings(buckets: &[u32], fill: impl FnOnce(&mut [u8])) -> Vec<String> {
    let mut evtx = synthetic_evtx(|record| {
        record.fragment_header();
        record.open("Event", false).close_empty().eof();
    });
    let d = tempdir().unwrap();
    let path = d.path().join("string-table.evtx");
    let dump = |evtx: &[u8]| {
        std::fs::write(&path, evtx).unwrap();
        let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(["-v", "-t", "1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        output
    };
    let intact = dump(&evtx).stdout;
    let chunk = &mut evtx[EVTX_FILE_HEADER_SIZE..];
    for (entry, bucket) in chunk[128..384].chunks_exact_mut(4).zip(buckets) {
        entry.copy_from_slice(&bucket.to_le_bytes());
    }
    fill(chunk);
    let output = dump(&evtx);
    assert_eq!(output.stdout, intact);
    String::from_utf8(output.stderr)
        .unwrap()
        .lines()
        .filter(|line| line.to_lowercase().contains("string table"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn it_warns_once_about_a_damaged_name_that_two_buckets_reach() {
    // A at 50,000 links to B at 50,100, which links past the end of the chunk.
    let warnings = string_table_warnings(&[50_000, 50_100], |chunk| {
        for (at, next, name) in [(50_000, 50_100u32, b'A'), (50_100, 70_000, b'B')] {
            chunk[at..at + 4].copy_from_slice(&next.to_le_bytes());
            chunk[at + 6] = 1;
            chunk[at + 8] = name;
        }
    });
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("String table chain at offset 50000 is damaged"));
}

#[test]
fn it_warns_once_about_a_string_table_with_more_text_than_its_chunk_can_hold() {
    // Each bucket reads the run as a link that leads nowhere and a name of 16,705 letters.
    let buckets: Vec<u32> = (0..64).map(|i| 10_000 + 2 * i).collect();
    let warnings = string_table_warnings(&buckets, |chunk| chunk[10_000..50_000].fill(0x41));
    let (damaged, full): (Vec<_>, Vec<_>) =
        (warnings.iter()).partition(|warning| warning.contains("is damaged"));
    // The names are read until their text passes the limit of 98,304 bytes.
    assert_eq!(damaged.len(), 2, "{warnings:?}");
    assert_eq!(full.len(), 1, "{warnings:?}");
    assert!(full[0].contains("holds more text than its chunk can"));
}

#[test]
fn it_warns_about_a_corrupt_file_header_and_reads_the_file() {
    let mut evtx = std::fs::read(regular_sample()).unwrap();
    // The next record ID, which the header's CRC32 covers.
    evtx[24] ^= 1;
    let d = tempdir().unwrap();
    let path = d.path().join("corrupt-header.evtx");
    std::fs::write(&path, &evtx).unwrap();

    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["-o", "jsonl"])
        .arg(&path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr
            .contains("warning: the file header's CRC32 is invalid (stored 0x3f6e33d5, computed "),
        "{stderr}"
    );
    let intact = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["-o", "jsonl"])
        .arg(regular_sample())
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&intact.stderr).contains("CRC32"));
    assert_eq!(output.stdout, intact.stdout);
}

fn evtx_dump_info(path: &std::path::Path) -> String {
    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["info", "-i"])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn subcommands_never_ignore_dump_arguments() {
    let log = "samples/security.evtx";
    for args in [
        &[][..],
        &[log, "info", "-i", log],
        &["--validate-checksums", "info", "-i", log],
        &["info", log, "-i", log],
    ] {
        let result = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2), "{args:?}");
        if args.get(1) == Some(&"info") {
            assert!(String::from_utf8_lossy(&result.stderr).contains("Put 'info' first"));
        }
        assert!(result.stdout.is_empty());
    }
}

#[test]
fn info_shows_the_header_and_each_chunk() {
    let log = regular_sample();
    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .arg("info")
        .arg(&log)
        .output()
        .unwrap();
    assert!(output.status.success());
    let info = evtx_dump_info(&log);
    assert_eq!(output.stdout, info.as_bytes());
    insta::assert_snapshot!(info);
}

#[test]
fn info_reports_a_single_record() {
    let info = evtx_dump_info(&samples_dir().join("MSExchange_Management_wec.evtx"));
    assert!(info.contains("1 record by the chunk headers."), "{info}");
}

#[test]
fn info_shows_what_is_damaged() {
    let mut evtx = std::fs::read(samples_dir().join("sample_with_a_bad_chunk_magic.evtx")).unwrap();
    // The next record ID, which the header's CRC32 covers.
    evtx[24] ^= 1;
    let d = tempdir().unwrap();
    let path = d.path().join("damaged.evtx");
    std::fs::write(&path, &evtx).unwrap();

    let info = evtx_dump_info(&path);
    for line in [
        "  CRC32            BAD (stored 0xab5d45a8, computed 0x",
        "0      0x00001000  46728-46857     46728-46857  DIRTY  ok            BAD\n",
        "6      0x00061000  unreadable: Failed to parse chunk header: Invalid EVTX chunk header magic",
        "\n16 chunks: 4 with records, 10 empty, 2 unreadable. 467 records by the chunk headers. 3 chunks fail a CRC32 check.\n",
    ] {
        assert!(info.contains(line), "{line:?} in\n{info}");
    }

    // Neither its header nor its chunk stores CRC32s.
    let info = evtx_dump_info(&samples_dir().join("Application_no_crc32.evtx"));
    for line in [
        "  CRC32            none (NO_CRC32)\n",
        "0      0x00001000  1-17            426-442     DIRTY | NO_CRC32  none          none\n",
    ] {
        assert!(info.contains(line), "{line:?} in\n{info}");
    }
}

#[test]
fn it_respects_directory_output() {
    let d = tempdir().unwrap();
    let f = d.as_ref().join("test.out");

    let sample = regular_sample();

    let mut cmd = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
    cmd.args(["-f", &f.to_string_lossy(), sample.to_str().unwrap()]);

    assert!(
        cmd.output().unwrap().stdout.is_empty(),
        "Expected output to be printed to file, but was printed to stdout"
    );

    let mut expected = vec![];

    File::open(&f).unwrap().read_to_end(&mut expected).unwrap();
    assert!(
        !expected.is_empty(),
        "Expected output to be printed to file"
    )
}

#[test]
fn test_it_refuses_to_overwrite_directory() {
    let d = tempdir().unwrap();

    let sample = regular_sample();
    let mut cmd = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
    cmd.args(["-f", &d.path().to_string_lossy(), sample.to_str().unwrap()]);

    cmd.assert().failure().code(1);
}

#[test]
fn dump_overwrites_with_either_spelling() {
    let d = tempdir().unwrap();
    let output = d.path().join("test.out");
    let sample = samples_dir().join("new-user-security.evtx");
    for flag in ["--overwrite", "--no-confirm-overwrite"] {
        std::fs::write(&output, b"old").unwrap();
        Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args([flag, "-f"])
            .arg(&output)
            .arg(&sample)
            .assert()
            .success();
        assert!(std::fs::read(&output).unwrap().starts_with(b"Record "));
    }
}

#[test]
fn it_supports_stdin_input_with_dash() {
    let sample = regular_sample();

    // Pick a single record id to keep CLI output small/deterministic.
    let record_id = {
        let mut parser = EvtxParser::from_path(&sample).unwrap();
        parser
            .records()
            .filter_map(|r| r.ok())
            .next()
            .expect("sample should contain at least one parsable record")
            .event_record_id
            .to_string()
    };

    let mut cmd_file = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
    cmd_file.args([
        "-o",
        "jsonl",
        "--events",
        &record_id,
        sample.to_str().unwrap(),
    ]);
    let out_file = cmd_file.output().unwrap();
    assert!(
        out_file.status.success(),
        "expected file-input run to succeed"
    );
    assert!(
        !out_file.stdout.is_empty(),
        "expected file-input run to produce output"
    );

    let stdin_file = File::open(&sample).unwrap();
    let mut cmd_stdin = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
    cmd_stdin.args(["-o", "jsonl", "--events", &record_id, "-"]);
    cmd_stdin.stdin(stdin_file);
    let out_stdin = cmd_stdin.output().unwrap();
    assert!(
        out_stdin.status.success(),
        "expected stdin-input run to succeed"
    );
    assert_eq!(
        out_stdin.stdout, out_file.stdout,
        "stdin and file input should produce identical output for the selected record"
    );
}

/// A reader that stops early, as `head` does, closes the pipe: `evtx_dump` and its subcommands
/// stop there without an error. (The output is megabytes, past what a pipe buffers.)
#[cfg(unix)]
#[test]
fn it_stops_quietly_when_the_reader_closes_the_pipe() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    for args in [
        &["-o", "jsonl", "-t", "1"][..],
        &["-o", "jsonl"][..],
        &["dump-template-instances", "-i"][..],
    ] {
        let mut child = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(args)
            .arg(regular_sample())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert!(line.starts_with('{'), "{line}");
        drop(stdout);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{args:?}");
    }
}

/// `evtx_dump` enlarges the pipe that it writes to as far as the system allows, and does not
/// shrink a larger one. Its output is the same when the system refuses.
#[cfg(target_os = "linux")]
#[test]
fn it_enlarges_the_pipe_it_writes_to() {
    use rustix::pipe::{fcntl_getpipe_size, fcntl_setpipe_size};

    // A pipe that was asked to hold `size`. The system rounds a size up, and it refuses one above
    // `/proc/sys/fs/pipe-max-size` or above what the user's pipes may hold together. The pipe
    // then keeps the size that it had.
    let pipe_of = |size: usize| {
        let (reader, writer) = std::io::pipe().unwrap();
        let _ = fcntl_setpipe_size(&writer, size);
        (reader, writer)
    };
    // What `evtx_dump` asks for (`SIZE` in its `enlarge_pipe`).
    const ASKED: usize = 256 << 10;
    for size in [4 << 10, 512 << 10] {
        let (mut reader, writer) = pipe_of(size);
        let before = fcntl_getpipe_size(&reader).unwrap();
        // What a pipe of this size becomes when it is asked for that.
        let after = if before < ASKED {
            let (probe, writer) = pipe_of(before);
            let _ = fcntl_setpipe_size(&writer, ASKED);
            fcntl_getpipe_size(&probe).unwrap()
        } else {
            before
        };
        let mut child = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(["-o", "jsonl", "--events=1"])
            .arg(regular_sample())
            .stdout(writer)
            .spawn()
            .unwrap();
        let mut output = String::new();
        reader.read_to_string(&mut output).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(output.lines().count(), 1, "{output}");
        assert_eq!(fcntl_getpipe_size(&reader).unwrap(), after, "from {before}");
    }
}

/// A failure to write is an error. Output still buffered at the end is written before `evtx_dump`
/// exits, and a failure to write that is not lost either.
#[cfg(target_os = "linux")]
#[test]
fn it_reports_a_failure_to_write_the_output() {
    for args in [&[][..], &["--events=1"]] {
        let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(["-o", "jsonl"])
            .args(args)
            .arg(regular_sample())
            .stdout(File::create("/dev/full").unwrap())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("No space left on device"),
            "{args:?}: {output:?}"
        );
    }
}

#[cfg(feature = "multithreading")]
#[test]
fn the_number_of_threads_changes_nothing_in_the_output() {
    // Records in the middle of it fail.
    let failures = sample_with_a_bad_checksum();
    // Two of its chunks have no magic, and a record in another fails.
    let damaged_chunks = sample_with_a_bad_chunk_magic();
    for (sample, args, status) in [
        (&regular_sample(), &[][..], 0),
        (&failures, &[], 3),
        (&failures, &["--stop-after-one-error"], 1),
        (&damaged_chunks, &["--recover-records"], 3),
        (&damaged_chunks, &["--carve"], 3),
    ] {
        for format in ["xml", "jsonl"] {
            let run = |threads: &[&str]| {
                let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
                    .args(["-o", format])
                    .args(args)
                    .args(threads)
                    .arg(sample)
                    // An error's backtrace shows the thread it is from.
                    .env_remove("RUST_BACKTRACE")
                    .env_remove("RUST_LIB_BACKTRACE")
                    .output()
                    .unwrap();
                (
                    output.status.code(),
                    String::from_utf8(output.stdout).unwrap(),
                    String::from_utf8(output.stderr).unwrap(),
                )
            };
            let one = run(&["-t", "1"]);
            assert_eq!(one.0, Some(status), "{sample:?} {args:?}: {}", one.2);
            assert!(!one.1.is_empty());
            for threads in [&["-t", "2"][..], &[]] {
                assert!(
                    run(threads) == one,
                    "{sample:?} {args:?} {format} {threads:?}"
                );
            }
        }
    }
}

/// A run whose threads the system refuses goes on without them, and writes what a run with
/// its threads writes: a dump, the scan of `--carve`, and a rebuild from a log and from raw
/// bytes.
#[cfg(target_os = "linux")]
#[test]
fn it_goes_on_when_the_system_refuses_its_threads() {
    let sample = regular_sample();
    let sample = sample.to_str().unwrap();
    // No thread can start with a stack that is larger than the address space.
    let stacks = [1u64 << 60, 2 << 20];
    let run = |stack: u64, args: &[&str]| {
        let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(args)
            .env("RUST_MIN_STACK", stack.to_string())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
        output.stdout
    };
    for args in [&["-o", "jsonl", sample][..], &["--carve", sample]] {
        let [refused, given] = stacks.map(|stack| run(stack, args));
        assert!(!refused.is_empty() && refused == given, "{args:?}");
    }
    for source in ["--from-log", "--from-raw"] {
        let [refused, given] = stacks.map(|stack| {
            let dir = tempdir().unwrap();
            let out = dir.path().to_str().unwrap();
            run(stack, &["rebuild", source, sample, "-o", out]);
            let mut files: Vec<_> = std::fs::read_dir(out)
                .unwrap()
                .map(|entry| entry.unwrap())
                .map(|entry| (entry.file_name(), std::fs::read(entry.path()).unwrap()))
                .collect();
            files.sort();
            files
        });
        // Two logs and the report.
        assert!(refused.len() == 3 && refused == given, "rebuild {source}");
    }
}

#[test]
fn dump_and_carve_render_the_same_bytes_with_or_without_record_numbers() {
    let input = samples_dir().join("new-user-security.evtx");
    for format in ["xml", "json", "jsonl"] {
        for hide_ids in [false, true] {
            let run = |carve| {
                let mut cmd = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
                cmd.args(["-o", format]);
                if hide_ids {
                    cmd.arg("--dont-show-record-number");
                }
                if carve {
                    cmd.arg("--carve");
                }
                let output = cmd.arg(&input).output().unwrap();
                assert!(output.status.success(), "{output:?}");
                output.stdout
            };
            let dump = run(false);
            assert!(!dump.is_empty());
            assert_eq!(dump.starts_with(b"Record "), format != "jsonl" && !hide_ids);
            assert_eq!(dump, run(true), "{format}, hide_ids={hide_ids}");
        }
    }
}

#[test]
fn it_carves_chunks_from_raw_data() {
    let evtx = std::fs::read(regular_sample()).unwrap();
    // The log's chunks without its file header, between runs of noise.
    let mut image: Vec<u8> = (0..50_001u32).map(|i| (i * 13 + 5) as u8).collect();
    image.extend_from_slice(&evtx[4096..]);
    image.extend_from_slice(&[0x5A; 777]);
    let d = tempdir().unwrap();
    let path = d.path().join("image.bin");
    std::fs::write(&path, &image).unwrap();

    let carved = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["--carve", "-o", "jsonl"])
        .arg(&path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&carved.stderr);
    assert!(carved.status.success(), "{stderr}");
    assert!(stderr.contains("Carved 26 chunks from "), "{stderr}");

    let intact = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["-o", "jsonl"])
        .arg(regular_sample())
        .output()
        .unwrap();
    assert_eq!(carved.stdout, intact.stdout);
}

#[test]
fn carve_reports_a_single_fragmented_chunk_and_a_single_lone_record() {
    let log = std::fs::read(regular_sample()).unwrap();
    let chunk = chunk_of(&log, 1);
    let records = records_in(chunk);
    let dir = tempdir().unwrap();
    let path = dir.path().join("image.raw");
    let carve = || dump_jsonl(&["--carve".as_ref(), path.as_os_str()]);

    // Split the chunk as in the recovery guide, with a 1 MiB gap after 20 KiB.
    let mut image = chunk.to_vec();
    let split = 20 * 1024;
    image.splice(split..split, std::iter::repeat_n(0, 1024 * 1024));
    std::fs::write(&path, image).unwrap();
    let (status, output, stderr) = carve();
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(output.lines().count(), records.len());
    assert!(stderr.contains("Carved 1 chunk from "), "{stderr}");
    assert!(stderr.contains("Reassembled 1 chunk from "), "{stderr}");

    std::fs::write(&path, &chunk[records[1].clone()]).unwrap();
    let (status, output, stderr) = carve();
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(output.lines().count(), 1);
    assert!(
        stderr.contains("Found 1 record outside the carved chunks"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Missing templates left 1 isolated record with unnamed values"),
        "{stderr}"
    );
}

#[test]
fn carve_says_when_the_search_for_the_rest_of_a_cut_chunk_stopped_at_its_limit() {
    use crate::test_carve_fragments::cut_chunk_among_cut_copies_of_its_rest;

    let dir = tempdir().unwrap();
    let path = dir.path().join("image.raw");
    let carve = |verbose: bool| {
        let verbose = verbose.then_some("-v".as_ref());
        let args = ["--carve".as_ref(), path.as_os_str()];
        dump_jsonl(&args.into_iter().chain(verbose).collect::<Vec<_>>())
    };
    let stopped = "The search for the rest of 1 cut chunk stopped at its limit: records of that \
                   chunk may be missing from the output. Use -v for the offsets.\n";
    let chunk_stopped = "; cut short, and the search for its rest stopped at its limit\n";
    let error_stopped = " bytes of the input, and the search for the rest of 1 cut chunk stopped \
                         at its limit. See the errors above";

    // The rest of the chunk can be in the image: the run says so without -v, and in the error
    // that comes with exit status 3. -v names the chunk.
    std::fs::write(&path, cut_chunk_among_cut_copies_of_its_rest(48)).unwrap();
    let (status, _, stderr) = carve(false);
    assert_eq!(status, Some(3), "{stderr}");
    assert!(stderr.contains("Carved 1 chunk from "), "{stderr}");
    assert!(stderr.contains(stopped), "{stderr}");
    assert!(stderr.contains(error_stopped), "{stderr}");
    assert!(!stderr.contains(chunk_stopped), "{stderr}");
    let (_, _, stderr) = carve(true);
    assert!(stderr.contains(stopped), "{stderr}");
    assert!(stderr.contains(chunk_stopped), "{stderr}");
}

#[test]
fn it_carves_records_whose_chunk_header_is_gone() {
    let evtx = std::fs::read(regular_sample()).unwrap();
    // The log's chunk 3, whose header sector is overwritten, in noise.
    let chunk = &evtx[4096 + 3 * 65536..4096 + 4 * 65536];
    let mut image: Vec<u8> = (0..50_001u32).map(|i| (i * 13 + 5) as u8).collect();
    image.extend_from_slice(&[0x5A; 512]);
    image.extend_from_slice(&chunk[512..]);
    let d = tempdir().unwrap();
    let path = d.path().join("image.bin");
    std::fs::write(&path, &image).unwrap();

    let carved = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["--carve", "-v", "-o", "jsonl"])
        .arg(&path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&carved.stderr);
    assert!(carved.status.success(), "{stderr}");
    assert!(stderr.contains("Carved 0 chunks from "), "{stderr}");
    assert!(
        stderr.contains("Found 89 records outside the carved chunks\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "lone record 261: offset 50513 (0xc551), chunk 0, template defined in the record"
        ),
        "{stderr}"
    );
    assert_eq!(String::from_utf8_lossy(&carved.stdout).lines().count(), 89);
}

#[test]
fn log_lines_start_with_the_time_and_the_level_and_name_the_thread_from_debug_on() {
    let stderr_of = |verbosity: &str| {
        let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args([verbosity, "-t", "1"])
            .arg(regular_sample())
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    // `12:34:56 [INFO] Initializing string cache`
    let info = stderr_of("-v");
    for line in info.lines() {
        let (time, message) = line.split_once(' ').unwrap();
        let is_time = time.len() == 8
            && time.bytes().enumerate().all(|(i, byte)| match i {
                2 | 5 => byte == b':',
                _ => byte.is_ascii_digit(),
            });
        assert!(is_time && message.starts_with("[INFO] "), "{line}");
    }
    assert!(
        info.contains(" [INFO] Initializing string cache\n"),
        "{info}"
    );
    // `12:34:56 [DEBUG] ThreadId(1) evtx::evtx_parser: EVTX Header: EvtxFileHeader {`
    let debug = stderr_of("-vv");
    let line = debug.lines().find(|line| line.contains("[DEBUG]")).unwrap();
    let (_, after_level) = line.split_once(" [DEBUG] ThreadId(").unwrap();
    assert!(after_level.contains(") evtx::evtx_parser: "), "{line}");
}

#[test]
fn a_lone_record_too_large_to_write_is_counted_as_missing() {
    // A record outside any chunk whose template is lost, with so many values that its made-up
    // template doesn't fit in a chunk with it.
    let values: Vec<(u8, Vec<u8>)> = (0..12_000).map(|_| (0x00, Vec::new())).collect();
    let mut image: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
    image.extend(crafted_record(
        8,
        &crafted_instance(0x66, 600, &[], &values),
    ));
    image.extend((0..1000u32).map(|i| (i * 11 + 1) as u8));
    let d = tempdir().unwrap();
    let path = d.path().join("image.bin");
    std::fs::write(&path, &image).unwrap();

    let carved = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["--carve", "-o", "jsonl"])
        .arg(&path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&carved.stderr);
    assert_eq!(carved.status.code(), Some(3), "{stderr}");
    assert!(!stderr.contains("Found "), "{stderr}");
    assert!(
        stderr.contains("Left out 1 record outside the carved chunks"),
        "{stderr}"
    );
    assert!(
        stderr.contains("could not read 1 record, 0 chunks and 0 bytes"),
        "{stderr}"
    );
    assert!(carved.stdout.is_empty());
}

/// The JSON lines that `evtx_dump <args>` prints.
fn json_lines(args: &[&str]) -> Vec<serde_json::Value> {
    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let lines = output.stdout.split(|&b| b == b'\n');
    lines
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[test]
fn template_instance_dump_lists_the_instances_inside_the_outer_one() {
    let sample = regular_sample();
    let sample = sample.to_str().unwrap();
    // Record 3 is event 4902: `System`'s instance, and inside it `EventData`'s.
    let args = ["dump-template-instances", "-i", sample, "--record-id", "3"];
    let lines = json_lines(&args);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["template_instance_index"], 0);
    assert_eq!(lines[0]["substitutions"][3], "4902");
    assert_eq!(lines[1]["template_instance_index"], 1);
    assert_eq!(
        lines[1]["substitutions"],
        serde_json::json!(["0", "0x35cb0"])
    );

    let only = json_lines(&[&args[..], &["--template-instance-index", "1"]].concat());
    assert_eq!(only, lines[1..]);
}

/// Builds a template cache in `dir` from `samples/dlls/adtschema.dll`.
fn adtschema_cache(dir: &Path) -> PathBuf {
    let cache = dir.join("templates.wevtcache");
    Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["extract-wevt-templates", "--output"])
        .arg(&cache)
        .arg("--input")
        .arg(samples_dir().join("dlls").join("adtschema.dll"))
        .assert()
        .success();
    cache
}

/// `apply-wevt-cache` for event 4902 of Microsoft-Windows-Security-Auditing, from the cache
/// that `adtschema_cache` builds. The caller adds where the values come from.
fn apply_event_4902(cache: &Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
    cmd.args(["apply-wevt-cache", "--cache"])
        .arg(cache)
        .args(["--provider-guid", "54849625-5478-4994-a5ba-3e3b0328c30d"])
        .args(["--event-id", "4902", "--version", "0"]);
    cmd
}

#[test]
fn applying_a_cached_template_takes_the_values_of_the_records_own_instance() {
    let d = tempdir().unwrap();
    let cache = adtschema_cache(d.path());

    // The values of record 3. It used to get the values of the instance that fills in
    // `System`, and print 0 for both.
    let sample = regular_sample();
    let apply = |extra: &[&str]| {
        let output = apply_event_4902(&cache)
            .args(["--record-id", "3", "--evtx"])
            .arg(&sample)
            .args(extra)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        String::from_utf8(output.stdout).unwrap()
    };
    let xml = apply(&[]);
    assert!(xml.contains(r#"<Data Name="PuaCount">0</Data>"#), "{xml}");
    assert!(
        xml.contains(r#"<Data Name="PuaPolicyId">0x35cb0</Data>"#),
        "{xml}"
    );
    assert_eq!(apply(&["--template-instance-index", "1"]), xml);
    assert_ne!(apply(&["--template-instance-index", "0"]), xml);
}

#[test]
fn carving_fails_when_there_is_nothing_to_carve() {
    let d = tempdir().unwrap();
    let no_chunks = d.as_ref().join("zeros.bin");
    std::fs::write(&no_chunks, vec![0u8; 100_000]).unwrap();

    // On Linux a directory opens like a file, is as long as a file can be, and fails every
    // read: this used to never end. Elsewhere it fails in its own way.
    for (input, message) in [
        (d.as_ref(), ""),
        (
            no_chunks.as_path(),
            "No EVTX chunks or records were found in",
        ),
    ] {
        let assert = assert_cmd::Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .arg("--carve")
            .arg(input)
            .timeout(std::time::Duration::from_secs(60))
            .assert()
            .failure();
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
        assert!(stderr.contains(message), "{stderr}");
    }
}

/// Runs `evtx_dump -f <output> --no-confirm-overwrite <args>`, which must fail, and returns
/// what it printed to stderr.
fn failing_dump_to(output: &std::path::Path, args: &[&str]) -> String {
    let mut cmd = Command::new(assert_cmd::cargo_bin!("evtx_dump"));
    cmd.args(["-f", output.to_str().unwrap(), "--no-confirm-overwrite"]);
    cmd.args(args);
    let assert = cmd.assert().failure();
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

#[test]
fn a_run_that_cannot_start_leaves_the_output_file_as_it_was() {
    let d = tempdir().unwrap();
    let output = d.as_ref().join("kept.xml");
    let missing = d.as_ref().join("missing");
    let missing = missing.to_str().unwrap();
    let not_a_log = d.as_ref().join("not-a-log.evtx");
    std::fs::write(&not_a_log, b"not an EVTX file").unwrap();
    let sample = regular_sample();
    let sample = sample.to_str().unwrap();

    for args in [
        // No input, an input that isn't a log, and side files that can't be loaded.
        &[missing][..],
        &[not_a_log.to_str().unwrap()],
        &["--wevt-cache", missing, sample],
        &["--mta", missing, sample],
    ] {
        std::fs::write(&output, b"precious").unwrap();
        failing_dump_to(&output, args);
        assert_eq!(std::fs::read(&output).unwrap(), b"precious", "{args:?}");
    }
}

#[test]
fn a_file_the_run_reads_is_refused_as_the_output_file() {
    let d = tempdir().unwrap();
    let log = d.as_ref().join("log.evtx");
    std::fs::copy(regular_sample(), &log).unwrap();
    let original = std::fs::read(&log).unwrap();
    let log_arg = log.to_str().unwrap();

    // The input under its own name, another spelling of it, and a hard link to it.
    let other_spelling = d.as_ref().join(".").join("log.evtx");
    let link = d.as_ref().join("link.evtx");
    std::fs::hard_link(&log, &link).unwrap();
    for output in [&log, &other_spelling, &link] {
        let stderr = failing_dump_to(output, &[log_arg]);
        assert!(stderr.contains("which this run reads"), "{stderr}");
        assert!(std::fs::read(&log).unwrap() == original);
    }

    // The side files are refused before they are read, so they needn't be valid.
    let side = d.as_ref().join("side-file");
    for flag in ["--wevt-cache", "--mta", "--messages"] {
        std::fs::write(&side, b"precious").unwrap();
        let stderr = failing_dump_to(&side, &[flag, side.to_str().unwrap(), log_arg]);
        assert!(stderr.contains("which this run reads"), "{stderr}");
        assert_eq!(std::fs::read(&side).unwrap(), b"precious");
    }
}

/// Runs `cmd`, which must fail because its output is a file that it reads.
fn assert_refuses_its_input_as_output(cmd: &mut Command) {
    let assert = cmd.assert().failure().code(1);
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(stderr.contains("refusing to overwrite it"), "{stderr}");
}

#[test]
fn a_dump_refuses_the_log_on_its_standard_input_as_the_output_file() {
    let d = tempdir().unwrap();
    let log = d.path().join("log.evtx");
    std::fs::copy(regular_sample(), &log).unwrap();
    let original = std::fs::read(&log).unwrap();
    let link = d.path().join("link.evtx");
    std::fs::hard_link(&log, &link).unwrap();

    for (output, input) in [(&log, "-"), (&log, "/dev/stdin"), (&link, "-")] {
        assert_refuses_its_input_as_output(
            Command::new(assert_cmd::cargo_bin!("evtx_dump"))
                .args(["--overwrite", "-f"])
                .arg(output)
                .arg(input)
                .stdin(File::open(&log).unwrap()),
        );
        assert!(std::fs::read(&log).unwrap() == original);
    }
}

#[test]
fn a_dump_from_standard_input_overwrites_a_file_that_it_does_not_read() {
    let d = tempdir().unwrap();
    let output = d.path().join("out.xml");
    std::fs::write(&output, b"old").unwrap();
    Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["--overwrite", "-f"])
        .arg(&output)
        .arg("-")
        .stdin(File::open(samples_dir().join("new-user-security.evtx")).unwrap())
        .assert()
        .success();
    assert!(std::fs::read(&output).unwrap().starts_with(b"Record "));
}

#[test]
fn apply_wevt_cache_refuses_a_file_it_reads_as_the_output() {
    let d = tempdir().unwrap();
    let cache = adtschema_cache(d.path());
    let log = d.path().join("log.evtx");
    std::fs::copy(regular_sample(), &log).unwrap();
    let substitutions = d.path().join("substitutions.json");
    std::fs::write(&substitutions, r#"["0", "0x35cb0"]"#).unwrap();
    let link = d.path().join("link.evtx");
    std::fs::hard_link(&log, &link).unwrap();

    // Each run is a good one but for its output: it used to write the XML there and succeed.
    let from_log = ["--record-id", "3", "--evtx", log.to_str().unwrap()];
    let from_json = ["--substitutions-file", substitutions.to_str().unwrap()];
    for (output, values) in [
        (&log, &from_log[..]),
        (&link, &from_log),
        (&cache, &from_log),
        (&substitutions, &from_json),
    ] {
        let original = std::fs::read(output).unwrap();
        assert_refuses_its_input_as_output(
            apply_event_4902(&cache)
                .args(values)
                .arg("--output")
                .arg(output),
        );
        assert!(std::fs::read(output).unwrap() == original, "{output:?}");
    }
}

#[test]
fn extract_wevt_templates_refuses_a_file_it_reads_as_the_output() {
    let d = tempdir().unwrap();
    // It is refused before it is read, so it needn't be a PE file.
    let input = d.path().join("input.wevtcache");
    std::fs::write(&input, b"precious").unwrap();
    let link = d.path().join("link.wevtcache");
    std::fs::hard_link(&input, &link).unwrap();

    for output in [&input, &link] {
        assert_refuses_its_input_as_output(
            Command::new(assert_cmd::cargo_bin!("evtx_dump"))
                .args(["extract-wevt-templates", "--overwrite", "--input"])
                .arg(&input)
                .arg("--output")
                .arg(output),
        );
        assert_eq!(std::fs::read(&input).unwrap(), b"precious");
    }
}

/// On Unix, `new/../log.evtx` names no file until `new` exists, so the check of the output
/// can't see what it leads to. The run creates `new` for its output.
#[test]
fn a_file_behind_a_folder_that_the_run_creates_is_refused_as_the_output_file() {
    let d = tempdir().unwrap();
    let log = d.as_ref().join("log.evtx");
    std::fs::copy(regular_sample(), &log).unwrap();
    let original = std::fs::read(&log).unwrap();

    let output = d.as_ref().join("new").join("..").join("log.evtx");
    let stderr = failing_dump_to(&output, &[log.to_str().unwrap()]);
    assert!(stderr.contains("refusing to overwrite it"), "{stderr}");
    assert!(std::fs::read(&log).unwrap() == original);
}

/// The run creates a file only where it saw none, and opening through a link would create one
/// at a place that it has not compared with the files it reads. The link is refused with the
/// other checks of the output, before the input is read: this one doesn't exist.
#[test]
#[cfg(unix)]
fn a_symbolic_link_to_no_file_is_refused_as_the_output_file() {
    let d = tempdir().unwrap();
    let target = d.as_ref().join("target.xml");
    let link = d.as_ref().join("link.xml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let missing = d.as_ref().join("missing.evtx");

    let stderr = failing_dump_to(&link, &[missing.to_str().unwrap()]);
    assert!(
        stderr.contains("is a symbolic link to a file that can't be found"),
        "{stderr}"
    );
    assert!(!target.exists());
}

/// `NUL` is no file that the run could find or create on Windows, and it is a common output.
#[test]
fn the_output_file_can_be_the_null_device() {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["--overwrite", "-f", null])
        .arg(regular_sample())
        .assert()
        .success();
}

#[test]
#[cfg(unix)]
fn the_output_file_can_be_a_named_pipe() {
    let d = tempdir().unwrap();
    let pipe = d.as_ref().join("pipe");
    let mkfifo = Command::new("mkfifo").arg(&pipe).status();
    assert!(mkfifo.unwrap().success());
    let reader = std::thread::spawn({
        let pipe = pipe.clone();
        move || std::fs::read(pipe).unwrap()
    });

    assert_cmd::Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["-o", "jsonl", "--no-confirm-overwrite", "-f"])
        .arg(&pipe)
        .arg(regular_sample())
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .success();
    let written = reader.join().unwrap();
    assert!(written.starts_with(b"{"), "{} bytes", written.len());
}

#[test]
fn a_bad_output_path_fails_before_the_input_is_read() {
    let d = tempdir().unwrap();
    // The input doesn't exist, and the complaint is about the output.
    let missing = d.as_ref().join("missing.evtx");
    let stderr = failing_dump_to(d.as_ref(), &[missing.to_str().unwrap()]);
    assert!(stderr.contains("There is a directory at"), "{stderr}");
}

/// Runs `evtx_dump -o jsonl <args>` and gives its exit status, stdout and stderr.
fn dump_jsonl(args: &[&std::ffi::OsStr]) -> (Option<i32>, String, String) {
    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["-o", "jsonl"])
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn a_run_that_could_not_read_everything_says_so_in_its_exit_status() {
    // Eight of this log's chunks have no magic. The run used to print eight errors and exit
    // with 0, as it does for a log it read all of.
    let sample = samples_dir().join("sysmon.evtx");
    let (status, stdout, stderr) = dump_jsonl(&[sample.as_os_str()]);
    assert_eq!(status, Some(3), "{stderr}");
    assert!(
        stderr.contains("Error: could not read 0 records, 8 chunks and 0 bytes"),
        "{stderr}"
    );
    // What could be read was all written.
    assert_eq!(stdout.lines().count(), 358);

    let (status, _, stderr) = dump_jsonl(&[regular_sample().as_os_str()]);
    assert_eq!(status, Some(0), "{stderr}");
}

#[test]
fn events_leaves_out_the_errors_of_the_records_it_leaves_out() {
    // Records 1 and 3 render; record 2 has an element name that can't be written.
    let evtx = synthetic_evtx_records(3, |index, record| {
        let name = if index == 1 { "not a name" } else { "Event" };
        record.fragment_header();
        record.open(name, false).close_empty();
        record.eof();
    });
    let d = tempdir().unwrap();
    let path = d.path().join("one-bad-record.evtx");
    std::fs::write(&path, evtx).unwrap();
    let events =
        |ranges: &str| dump_jsonl(&["--events".as_ref(), ranges.as_ref(), path.as_os_str()]);

    let (status, stdout, stderr) = events("1-3");
    assert_eq!(status, Some(3), "{stderr}");
    assert!(
        stderr.contains("could not read 1 record, 0 chunks and 0 bytes"),
        "{stderr}"
    );
    assert_eq!(stdout.lines().count(), 2);
    assert!(
        stderr.contains("Failed to parse record number 2"),
        "{stderr}"
    );

    let (status, stdout, stderr) = events("3,1");
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stdout.lines().count(), 2);
    assert!(!stderr.contains("record number 2"), "{stderr}");

    // A range that ends before it starts holds nothing: it used to print nothing and succeed.
    // (2 is clap's status for arguments it refuses.)
    let (status, stdout, stderr) = events("3-1");
    assert_eq!(status, Some(2), "{stderr}");
    assert!(stdout.is_empty());
    assert!(stderr.contains("ends before it starts"), "{stderr}");
}

#[test]
fn extract_wevt_templates_refuses_inputs_it_would_read_nothing_from() {
    let d = tempdir().unwrap();
    let cache = d.path().join("templates.wevtcache");
    let extract = |args: &[&std::ffi::OsStr]| {
        let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(["extract-wevt-templates", "--overwrite", "--output"])
            .arg(&cache)
            .args(args)
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };

    // It used to write an empty cache and say "wrote 0 resource blob(s)".
    let missing = d.path().join("no-such.dll");
    let (ok, stderr) = extract(&["--input".as_ref(), missing.as_os_str()]);
    assert!(!ok && stderr.contains("does not exist"), "{stderr}");
    let dlls = samples_dir().join("dlls");
    let (ok, stderr) = extract(&["--input".as_ref(), dlls.as_os_str()]);
    assert!(!ok && stderr.contains("pass --recursive"), "{stderr}");
    // A glob may match a directory, which is passed over: with nothing else, nothing is read.
    let (ok, stderr) = extract(&["--glob".as_ref(), dlls.as_os_str()]);
    assert!(!ok && stderr.contains("No files to read"), "{stderr}");
    assert!(!cache.exists());

    // A link back up the tree used to keep the walk going until paths got too long.
    #[cfg(unix)]
    {
        let tree = d.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::copy(dlls.join("adtschema.dll"), tree.join("adtschema.dll")).unwrap();
        std::os::unix::fs::symlink(&tree, tree.join("again")).unwrap();
        let (ok, once) = extract(&["--recursive".as_ref(), "--input".as_ref(), tree.as_os_str()]);
        assert!(ok, "{once}");
        assert!(once.contains("resource blob(s)"), "{once}");
        assert!(!once.contains("wrote 0 "), "{once}");
        // Nor is the directory read again for being named again, through the link.
        let (ok, twice) = extract(&[
            "--recursive".as_ref(),
            "--input".as_ref(),
            tree.as_os_str(),
            "--input".as_ref(),
            tree.join("again").as_os_str(),
        ]);
        assert!(ok, "{twice}");
        assert_eq!(twice, once);
    }
}

#[test]
fn it_carves_and_names_the_chunks_of_a_log_that_ntfs_compressed() {
    // `samples/post-Security.evtx` on a volume with 512-byte clusters, compressed.
    let image = samples_dir().join("ntfs_compressed/post-Security_c512.bin");
    let (status, carved, stderr) =
        dump_jsonl(&["--carve".as_ref(), "-v".as_ref(), image.as_os_str()]);
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stderr.contains("Carved 2 chunks from "), "{stderr}");
    // No search for the rest of a chunk stopped at a limit: nothing says so.
    assert!(!stderr.contains("stopped at its limit"), "{stderr}");
    assert!(
        stderr.contains("chunk 0: offset 364 (0x16c), NTFS-compressed: "),
        "{stderr}"
    );
    assert!(stderr.contains(", 512-byte clusters"), "{stderr}");

    let (status, intact, _) = dump_jsonl(&[samples_dir().join("post-Security.evtx").as_os_str()]);
    assert_eq!(status, Some(0));
    assert_eq!(carved, intact);
}

/// What a run of `evtx_dump rebuild` did.
struct RebuildRun {
    status: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
    /// The report in the output directory, if there is one.
    report: Option<serde_json::Value>,
}

/// Runs `evtx_dump rebuild -o <out>` with `args`, with no terminal to ask, and reads the
/// report that it wrote.
fn run_rebuild<S: AsRef<std::ffi::OsStr>>(out: &std::path::Path, args: &[S]) -> RebuildRun {
    let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["rebuild", "-o"])
        .arg(out)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let report = std::fs::read(out.join("rebuild-report.json"))
        .ok()
        .map(|report| serde_json::from_slice(&report).unwrap());
    RebuildRun {
        status: output.status.code(),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        report,
    }
}

#[test]
fn rebuild_requires_a_named_option_for_each_input() {
    let d = tempdir().unwrap();
    let out = d.path().join("logs");
    let no_inputs = run_rebuild::<&str>(&out, &[]);
    assert_eq!(no_inputs.status, Some(2), "{}", no_inputs.stderr);
    assert!(no_inputs.stderr.contains("--from-log"));
    assert!(no_inputs.stderr.contains("--from-raw"));
    assert!(!out.exists());

    for args in [
        &["Security.evtx"][..],
        &["--carve", "disk.raw"],
        &["--from-log", "Security.evtx", "--carve", "disk.raw"],
        &["--from-log", "Security.evtx", "System.evtx"],
        &["--from-raw", "disk.raw", "memory.raw"],
        &["--from-log"],
        &["--from-raw"],
    ] {
        let run = run_rebuild(&out, args);
        assert_eq!(run.status, Some(2), "{args:?}: {}", run.stderr);
        assert!(!out.exists(), "{args:?}");
    }
}

#[test]
fn rebuild_accepts_repeated_and_mixed_log_and_raw_inputs() {
    let d = tempdir().unwrap();
    let first = samples_dir().join("new-user-security.evtx");
    let second = samples_dir().join("post-Security.evtx");
    let run = run_rebuild(
        d.path(),
        &[
            "--from-raw".as_ref(),
            first.as_os_str(),
            "--from-log".as_ref(),
            first.as_os_str(),
            "--from-raw".as_ref(),
            second.as_os_str(),
            "--from-log".as_ref(),
            second.as_os_str(),
        ],
    );
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    let report = run.report.unwrap();
    let inputs = report["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 4, "{report}");
    for path in [first, second] {
        for kind in ["evtx", "carve"] {
            assert!(
                inputs.iter().any(|input| {
                    input["kind"] == kind && input["label"] == path.to_str().unwrap()
                }),
                "{report}"
            );
        }
    }
}

#[test]
fn rebuild_json_matches_the_saved_report_on_complete_partial_and_failed_runs() {
    let log = samples_dir().join("new-user-security.evtx");
    for expected in [0, 3, 1] {
        let d = tempdir().unwrap();
        let missing = d.path().join("missing.evtx");
        let mut args = vec![
            "--json".as_ref(),
            "-v".as_ref(),
            "--from-log".as_ref(),
            log.as_os_str(),
            "--from-raw".as_ref(),
            log.as_os_str(),
            "--from-raw".as_ref(),
            log.as_os_str(),
        ];
        match expected {
            3 => args.extend(["--from-log".as_ref(), missing.as_os_str()]),
            1 => std::fs::create_dir(d.path().join("Security_IE8Win7.evtx")).unwrap(),
            _ => {}
        }
        let run = run_rebuild(d.path(), &args);
        assert_eq!(run.status, Some(expected), "{}", run.stderr);
        assert_eq!(
            run.stdout,
            std::fs::read(d.path().join("rebuild-report.json")).unwrap()
        );
        let report = run.report.unwrap();
        assert_eq!(report["incomplete"], expected != 0);
        assert_eq!(report["error"].is_string(), expected == 1);
        if expected != 1 {
            assert!(run.stderr.contains("offset 4096"), "{}", run.stderr);
            assert_eq!(report["logs"][0]["files"][0]["found_in"]["both"], 4);
            assert_eq!(
                report["inputs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|input| input["kind"] == "carve")
                    .count(),
                2
            );
        }
    }
}

#[test]
fn rebuild_json_reports_the_current_error_when_the_disk_report_cannot_be_replaced() {
    let d = tempdir().unwrap();
    std::fs::write(
        d.path().join("rebuild-report.json"),
        br#"{"previous":true}"#,
    )
    .unwrap();
    let log = samples_dir().join("new-user-security.evtx");
    let run = run_rebuild(
        d.path(),
        &["--json".as_ref(), "--from-log".as_ref(), log.as_os_str()],
    );
    assert_eq!(run.status, Some(1), "{}", run.stderr);
    assert_eq!(run.report.unwrap()["previous"], true);
    let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["incomplete"], true);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("rebuild-report.json")
    );
}

#[test]
fn rebuild_json_reports_a_bad_cache_before_changing_the_output() {
    let d = tempdir().unwrap();
    let cache = d.path().join("broken.wevtcache");
    std::fs::write(&cache, b"not a cache").unwrap();
    let out = d.path().join("out");
    let log = samples_dir().join("new-user-security.evtx");
    let run = run_rebuild(
        &out,
        &[
            "--json".as_ref(),
            "--from-raw".as_ref(),
            log.as_os_str(),
            "--wevt-cache".as_ref(),
            cache.as_os_str(),
        ],
    );
    assert_eq!(run.status, Some(1), "{}", run.stderr);
    let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["incomplete"], true);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("broken.wevtcache")
    );
    assert!(!out.exists());
}

#[test]
fn rebuild_reads_stdin_only_once_as_a_log_or_a_raw_source() {
    let log = samples_dir().join("new-user-security.evtx");
    for option in ["--from-log", "--from-raw"] {
        let d = tempdir().unwrap();
        let run = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(["rebuild", "--json", "-o"])
            .arg(d.path())
            .args([option, "-"])
            .stdin(File::open(&log).unwrap())
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        assert_eq!(report["inputs"][0]["label"], "-");
        assert!(d.path().join("Security_IE8Win7.evtx").is_file());
    }
    let d = tempdir().unwrap();
    for args in [
        ["--from-log", "-", "--from-raw", "-"],
        ["--from-log", "-", "--from-log", "-"],
        ["--from-raw", "-", "--from-raw", "/dev/stdin"],
    ] {
        let repeated = run_rebuild(d.path(), &args);
        assert_eq!(repeated.status, Some(2), "{args:?}");
        assert!(repeated.stderr.contains("stdin"), "{}", repeated.stderr);
        assert!(repeated.report.is_none());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn rebuild_fails_on_full_stdout_even_for_a_partial_run() {
    let d = tempdir().unwrap();
    let result = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["rebuild", "--json", "-o"])
        .arg(d.path())
        .arg("--from-log")
        .arg(d.path().join("missing.evtx"))
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(d.path().join("rebuild-report.json").is_file());
}

#[test]
fn it_rebuilds_the_logs_of_a_carve_into_a_directory() {
    // Two copies of the Security log of the same computer, one of them NTFS compressed, with
    // record IDs that start again at 1: they come out as two generations.
    let d = tempdir().unwrap();
    let mut image = vec![0x5a; 1000];
    image.extend_from_slice(&std::fs::read(regular_sample()).unwrap()[4096..]);
    image.resize(image.len().next_multiple_of(512), 0);
    image.extend(
        std::fs::read(samples_dir().join("ntfs_compressed/post-Security_c512.bin")).unwrap(),
    );
    let image_path = d.path().join("image.bin");
    std::fs::write(&image_path, &image).unwrap();
    let out = d.path().join("logs");
    let rebuild = |extra: &[&str]| {
        let mut args = vec!["--from-raw", image_path.to_str().unwrap()];
        args.extend_from_slice(extra);
        run_rebuild(&out, &args)
    };
    let run = rebuild(&[]);
    let stderr = &run.stderr;
    assert_eq!(run.status, Some(0), "{stderr}");
    // The records are in the files, not on stdout.
    assert!(run.stdout.is_empty());
    assert!(stderr.contains("Rebuilt 3 logs as 4 files in "), "{stderr}");
    assert!(
        stderr.contains("Security_WIN-03DLIIOFRRA.evtx: 2219 records, IDs 43 to 2261"),
        "{stderr}"
    );
    let mut names: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "Security_37L4247F27-25.evtx",
            "Security_37L4247F27-25_gen2.evtx",
            "Security_John-PC.evtx",
            "Security_WIN-03DLIIOFRRA.evtx",
            "rebuild-report.json"
        ]
    );
    let report = run.report.unwrap();
    let files: Vec<&serde_json::Value> = report["logs"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|log| log["files"].as_array().unwrap())
        .collect();
    assert_eq!(files.len(), 4);
    let security = report["logs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|log| log["name"]["computer"] == "37L4247F27-25")
        .unwrap();
    assert_eq!(security["generations"], 2, "{security}");
    assert_eq!(report["inputs"][0]["label"], image_path.to_str().unwrap());
    assert_eq!(report["inputs"][0]["kind"], "carve");
    assert_eq!(report["incomplete"], false, "{report}");
    assert_eq!(report["records_lost"], 0, "{report}");
    let john = files
        .iter()
        .find(|file| file["file_name"] == "Security_John-PC.evtx")
        .unwrap();
    assert_eq!(john["records"], 88, "{john}");
    assert_eq!(john["sources"]["compressed_chunk"], 88, "{john}");
    // Each log reads with its CRC32s checked.
    let (status, records, stderr) = dump_jsonl(&[
        "--validate-checksums".as_ref(),
        out.join("Security_WIN-03DLIIOFRRA.evtx").as_os_str(),
    ]);
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(records.lines().count(), 2219);

    // Without --overwrite, the existing report stops this run before any output changes.
    let before = std::fs::read(out.join("Security_John-PC.evtx")).unwrap();
    std::fs::write(out.join("Security_John-PC.evtx"), b"changed").unwrap();
    let run = rebuild(&[]);
    assert_eq!(run.status, Some(1), "{}", run.stderr);
    assert!(run.stderr.contains("rebuild-report.json"), "{}", run.stderr);
    assert_eq!(
        std::fs::read(out.join("Security_John-PC.evtx")).unwrap(),
        b"changed"
    );
    // Only other log files trigger a warning, even in a directory with unrelated entries.
    std::fs::create_dir(out.join("folder.evtx")).unwrap();
    std::fs::write(out.join("Security_Old-PC.evtx"), b"old").unwrap();
    let run = rebuild(&["--overwrite"]);
    let stderr = &run.stderr;
    assert_eq!(run.status, Some(0), "{stderr}");
    assert_eq!(
        std::fs::read(out.join("Security_John-PC.evtx")).unwrap(),
        before
    );
    assert!(
        stderr.contains("contains 1 other .evtx file that this run did not write"),
        "{stderr}"
    );

    // The options that only shape the records printed are not options of `rebuild`.
    for extra in [
        &["-f", d.path().join("x.xml").to_str().unwrap()][..],
        &["--no-indent"],
        &["--separate-json-attributes"],
        &["--stop-after-one-error"],
        &["--events", "1-5"],
    ] {
        let run = rebuild(extra);
        let stderr = &run.stderr;
        assert_eq!(run.status, Some(2), "{extra:?}: {stderr}");
        assert!(
            stderr.contains("unexpected argument"),
            "{extra:?}: {stderr}"
        );
    }
}

#[test]
fn a_rebuild_that_leaves_records_out_says_so_in_its_report_and_exit_status() {
    // Scanning an image with a damaged chunk leaves unreadable records out.
    // The report and exit status should agree about the loss.
    let d = tempdir().unwrap();
    let mut log = std::fs::read(samples_dir().join("security.evtx")).unwrap();
    // Damage a record header in the first chunk past its CRC32s: the parser cannot read it.
    let record = 4096 + 512;
    log[record + 4..record + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut image = vec![0x5a; 1000];
    image.extend_from_slice(&log[4096..]);
    let image_path = d.path().join("image.bin");
    std::fs::write(&image_path, &image).unwrap();
    let out = d.path().join("logs");
    let run = run_rebuild(&out, &["--from-raw".as_ref(), image_path.as_os_str()]);
    let report = run.report.unwrap();
    assert_eq!(report["incomplete"], true, "{report}");
    assert!(report["records_lost"].as_u64().unwrap() > 0, "{report}");
    assert!(run.stderr.contains("Lost 1 record from "), "{}", run.stderr);
    assert!(run.stderr.contains(": 1 unreadable\n"), "{}", run.stderr);
    assert!(
        run.stderr.contains("Incomplete rebuild: 1 record lost"),
        "{}",
        run.stderr
    );
    assert_eq!(run.status, Some(3), "{}", run.stderr);
}

#[test]
fn a_rebuild_says_when_the_search_for_the_rest_of_a_cut_chunk_stopped_at_its_limit() {
    let d = tempdir().unwrap();
    let image_path = d.path().join("image.raw");
    let image = crate::test_carve_fragments::cut_chunk_among_cut_copies_of_its_rest(48);
    std::fs::write(&image_path, image).unwrap();
    let out = d.path().join("logs");
    let run = run_rebuild(&out, &["--from-raw".as_ref(), image_path.as_os_str()]);
    let report = run.report.unwrap();
    assert_eq!(report["inputs"][0]["searches_stopped"], 1, "{report}");
    assert_eq!(report["incomplete"], true, "{report}");
    assert!(
        run.stderr
            .contains("The search for the rest of 1 cut chunk stopped at its limit: "),
        "{}",
        run.stderr
    );
    let error = run.stderr.lines().last().unwrap();
    assert!(error.starts_with("Error: Incomplete rebuild: "), "{error}");
    assert!(
        error.ends_with("1 search for the rest of a cut chunk stopped at its limit"),
        "{error}"
    );
    assert_eq!(run.status, Some(3), "{}", run.stderr);
}

#[test]
fn rebuild_requires_a_raw_source_for_a_wevt_cache() {
    let d = tempdir().unwrap();
    let run = run_rebuild(
        &d.path().join("logs"),
        &[
            "--wevt-cache".as_ref(),
            d.path().join("cache").as_os_str(),
            "--from-log".as_ref(),
            samples_dir().join("post-Security.evtx").as_os_str(),
        ],
    );
    assert_eq!(run.status, Some(2), "{}", run.stderr);
    assert!(run.stderr.contains("--from-raw"), "{}", run.stderr);
    assert!(!d.path().join("logs").exists());
}

#[test]
fn it_rebuilds_a_log_file() {
    let d = tempdir().unwrap();
    let out = d.path().join("logs");
    let log = samples_dir().join("post-Security.evtx");
    let run = run_rebuild(&out, &["--from-log".as_ref(), log.as_os_str()]);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    let (_, rebuilt_a, _) = dump_jsonl(&[out.join("Security_37L4247F27-25.evtx").as_os_str()]);
    let (_, rebuilt_b, _) = dump_jsonl(&[out.join("Security_John-PC.evtx").as_os_str()]);
    let (_, intact, _) = dump_jsonl(&[samples_dir().join("post-Security.evtx").as_os_str()]);
    assert_eq!(rebuilt_a + &rebuilt_b, intact);
}

#[test]
fn it_rebuilds_log_files_and_a_carve_together() {
    // A log, a file that is not a log, and a carve of an image that holds the same log: each record
    // comes out once, found in both kinds of input, and the file that can't be read is
    // reported without stopping the others.
    let d = tempdir().unwrap();
    let log = samples_dir().join("post-Security.evtx");
    let mut image = vec![0x5a; 1000];
    image.extend_from_slice(&std::fs::read(&log).unwrap()[4096..]);
    let image_path = d.path().join("image.bin");
    std::fs::write(&image_path, &image).unwrap();
    let missing = d.path().join("missing.evtx");
    let out = d.path().join("logs");
    let run = run_rebuild(
        &out,
        &[
            "--from-log".as_ref(),
            log.as_os_str(),
            "--from-log".as_ref(),
            missing.as_os_str(),
            "--from-raw".as_ref(),
            image_path.as_os_str(),
        ],
    );
    let stderr = &run.stderr;
    // The input that could not be read makes the rebuild incomplete.
    assert_eq!(run.status, Some(3), "{stderr}");
    assert!(
        stderr.contains("Incomplete rebuild: 1 input skipped"),
        "{stderr}"
    );
    assert!(stderr.contains("Rebuilt 2 logs as 2 files in "), "{stderr}");
    let report = run.report.unwrap();
    let inputs = report["inputs"].as_array().unwrap();
    let kinds: Vec<&str> = inputs.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["evtx", "evtx", "carve"]);
    assert!(inputs[0]["error"].is_null(), "{report}");
    assert!(inputs[1]["error"].is_string(), "{report}");
    assert_eq!(inputs[2]["duplicates"], inputs[2]["records"], "{report}");
    for log in report["logs"].as_array().unwrap() {
        let records: u64 = log["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["records"].as_u64().unwrap())
            .sum();
        assert_eq!(log["files"][0]["found_in"]["both"], records, "{log}");
    }
    // The inputs are as they were.
    assert_eq!(std::fs::read(&image_path).unwrap(), image);
}

#[test]
fn a_rebuild_reports_an_input_that_is_not_a_log_and_a_carve_source_that_is_missing() {
    let d = tempdir().unwrap();
    let notes = d.path().join("notes.txt");
    std::fs::write(&notes, "some notes\n").unwrap();
    let out = d.path().join("logs");
    let run = run_rebuild(
        &out,
        &[
            "--from-log".as_ref(),
            notes.as_os_str(),
            "--from-log".as_ref(),
            samples_dir().join("post-Security.evtx").as_os_str(),
            "--from-raw".as_ref(),
            d.path().join("missing.raw").as_os_str(),
        ],
    );
    assert_eq!(run.status, Some(3), "{}", run.stderr);
    let report = run.report.unwrap();
    let inputs = report["inputs"].as_array().unwrap();
    assert!(inputs[0]["error"].is_string(), "{report}");
    assert!(inputs[1]["error"].is_null(), "{report}");
    assert_eq!(inputs[2]["kind"], "carve", "{report}");
    assert!(inputs[2]["error"].is_string(), "{report}");
    assert_eq!(report["logs"].as_array().unwrap().len(), 2, "{report}");
}

#[test]
fn rebuild_refuses_inputs_and_options_that_would_be_ignored() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("logs");
    for args in [
        &["samples/security.evtx", "rebuild"][..],
        &["--validate-checksums", "rebuild"],
        &["--events", "7", "rebuild"],
        &[
            "rebuild",
            "--from-raw",
            "samples/security.evtx",
            "--scan",
            "chunks",
        ],
        &[
            "rebuild",
            "--from-raw",
            "samples/security.evtx",
            "--chunk-provenance",
        ],
    ] {
        let output = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(args)
            .arg("--from-log")
            .arg(regular_sample())
            .arg("-o")
            .arg(&out)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(!out.exists(), "{args:?}");
    }
}

#[test]
fn rebuild_replaces_only_conflicting_outputs_and_only_when_requested() {
    let d = tempdir().unwrap();
    let out = d.path();
    let unrelated = out.join(".DS_Store");
    std::fs::write(&unrelated, b"untouched").unwrap();
    let log = samples_dir().join("new-user-security.evtx");
    let args = ["--from-log".as_ref(), log.as_os_str()];
    let first = run_rebuild(out, &args);
    assert_eq!(first.status, Some(0), "{}", first.stderr);
    let file = out.join("Security_IE8Win7.evtx");
    let expected = std::fs::read(&file).unwrap();
    std::fs::remove_file(out.join("rebuild-report.json")).unwrap();
    std::fs::write(&file, b"previous log").unwrap();

    let refused = run_rebuild(out, &args);
    assert_eq!(refused.status, Some(1), "{}", refused.stderr);
    assert!(refused.stderr.contains("Security_IE8Win7.evtx"));
    assert_eq!(std::fs::read(&file).unwrap(), b"previous log");
    let replaced = run_rebuild(
        out,
        &[
            "--overwrite".as_ref(),
            "--from-log".as_ref(),
            log.as_os_str(),
        ],
    );
    assert_eq!(replaced.status, Some(0), "{}", replaced.stderr);
    assert_eq!(std::fs::read(&file).unwrap(), expected);
    assert_eq!(std::fs::read(unrelated).unwrap(), b"untouched");
}

#[test]
fn rebuild_never_overwrites_an_input_alias() {
    let d = tempdir().unwrap();
    let log = d.path().join("source.evtx");
    let bytes = sample("new-user-security.evtx");
    std::fs::write(&log, &bytes).unwrap();
    for option in ["--from-log", "--from-raw"] {
        let out = d.path().join(option);
        std::fs::create_dir(&out).unwrap();
        let alias = out.join("Security_IE8Win7.evtx");
        std::fs::hard_link(&log, &alias).unwrap();
        let args = ["--overwrite".as_ref(), option.as_ref(), log.as_os_str()];
        let run = run_rebuild(&out, &args);
        assert_eq!(run.status, Some(1), "{}", run.stderr);
        assert_eq!(std::fs::read(&alias).unwrap(), bytes);
        assert!(same_file::is_same_file(&alias, &log).unwrap());
    }
    let cache = d.path().join("input.wevtcache");
    evtx::wevt_templates::WevtCacheWriter::create(&cache, false)
        .unwrap()
        .finish()
        .unwrap();
    let out = d.path().join("cache");
    std::fs::create_dir(&out).unwrap();
    let alias = out.join("Security_IE8Win7.evtx");
    std::fs::hard_link(&cache, &alias).unwrap();
    let run = run_rebuild(
        &out,
        &[
            "--overwrite".as_ref(),
            "--from-raw".as_ref(),
            log.as_os_str(),
            "--wevt-cache".as_ref(),
            cache.as_os_str(),
        ],
    );
    assert_eq!(run.status, Some(1), "{}", run.stderr);
    assert!(
        run.stderr.contains("Security_IE8Win7.evtx"),
        "{}",
        run.stderr
    );
    assert!(same_file::is_same_file(&alias, &cache).unwrap());
}

#[test]
fn rebuild_never_overwrites_the_file_on_standard_input() {
    let log = sample("new-user-security.evtx");
    let rebuild = |out: &std::path::Path, option: &str, stdin: &std::path::Path| {
        Command::new(assert_cmd::cargo_bin!("evtx_dump"))
            .args(["rebuild", "--overwrite", option, "-", "-o"])
            .arg(out)
            .stdin(File::open(stdin).unwrap())
            .output()
            .unwrap()
    };
    for option in ["--from-log", "--from-raw"] {
        let d = tempdir().unwrap();
        let out = d.path().join("logs");
        let source = d.path().join("source.evtx");
        std::fs::write(&source, &log).unwrap();

        // The first run creates the folder. The second one replaces a file that it doesn't read.
        for _ in 0..2 {
            let run = rebuild(&out, option, &source);
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(run.status.success(), "{stderr}");
        }

        // Under the name of the rebuilt log: the log itself, then a hard link to it.
        let target = out.join("Security_IE8Win7.evtx");
        for link in [false, true] {
            std::fs::remove_file(&target).unwrap();
            let stdin = if link {
                std::fs::hard_link(&source, &target).unwrap();
                &source
            } else {
                std::fs::write(&target, &log).unwrap();
                &target
            };
            let run = rebuild(&out, option, stdin);
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert_eq!(run.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("is the file on standard input"), "{stderr}");
            assert!(std::fs::read(&target).unwrap() == log);
        }
    }
}

/// A folder that can be written to but not listed, and a log through a pipe: nothing there can
/// be the input, and the run needn't look.
#[cfg(unix)]
#[test]
fn rebuild_from_a_pipe_overwrites_in_a_folder_that_it_cannot_list() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Stdio;

    let d = tempdir().unwrap();
    let out = d.path().join("logs");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("Security_IE8Win7.evtx"), b"previous log").unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o300)).unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["rebuild", "--overwrite", "--from-log", "-", "-o"])
        .arg(&out)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&sample("new-user-security.evtx")).unwrap();
    drop(stdin);
    let run = child.wait_with_output().unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{stderr}");
    let rebuilt = std::fs::read(out.join("Security_IE8Win7.evtx")).unwrap();
    assert!(rebuilt.starts_with(b"ElfFile"));
}

#[test]
fn dump_and_rebuild_report_a_damaged_chunk_even_after_recovery() {
    let d = tempdir().unwrap();
    let log = d.path().join("damaged.evtx");
    std::fs::write(&log, log_with_damaged_chunk_header()).unwrap();
    for (recover, validate, expected) in [(false, false, 0), (true, true, 0), (true, false, 86)] {
        let mut args = vec![log.as_os_str(), "--threads".as_ref(), "4".as_ref()];
        if recover {
            args.push("--recover-records".as_ref());
        }
        if validate {
            args.push("--validate-checksums".as_ref());
        }
        let (status, stdout, stderr) = dump_jsonl(&args);
        assert_eq!(status, Some(3), "{stderr}");
        assert_eq!(stdout.lines().count(), expected);
        assert!(
            stderr.contains("could not read 0 records, 1 chunk and 0 bytes"),
            "{stderr}"
        );

        let out = tempdir().unwrap();
        args.insert(0, "--from-log".as_ref());
        let run = run_rebuild(out.path(), &args);
        assert_eq!(run.status, Some(3), "{}", run.stderr);
        let report = run.report.unwrap();
        assert_eq!(report["inputs"][0]["written"], expected);
        assert_eq!(report["inputs"][0]["unreadable_chunks"], 1);
    }
}

#[test]
fn dump_and_rebuild_only_read_chunk_slack_when_requested() {
    let log = samples_dir().join("Microsoft-Windows-WorkFolders%4WHC.evtx");
    for recover in [false, true] {
        let mut args = vec![log.as_os_str()];
        if recover {
            args.push("--recover-records".as_ref());
        }
        let (status, stdout, stderr) = dump_jsonl(&args);
        assert_eq!(status, Some(0), "{stderr}");
        let expected = if recover { 2 } else { 0 };
        assert_eq!(stdout.lines().count(), expected);
        let d = tempdir().unwrap();
        args.insert(0, "--from-log".as_ref());
        let run = run_rebuild(d.path(), &args);
        assert_eq!(run.status, Some(0), "{}", run.stderr);
        assert_eq!(run.report.unwrap()["inputs"][0]["written"], expected);
    }
}

#[test]
fn rebuild_rejects_dump_flags_even_when_output_looks_like_a_dump_option() {
    let d = tempdir().unwrap();
    let out = d.path().join("logs");
    let result = Command::new(assert_cmd::cargo_bin!("evtx_dump"))
        .args(["--validate-checksums", "rebuild", "--output"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(!out.exists());
}

#[test]
fn a_dump_writes_a_record_whose_header_time_is_out_of_range() {
    let log = sample("new-user-security.evtx");
    let d = tempdir().unwrap();
    let path = d.path().join("log.evtx");
    std::fs::write(&path, &log).unwrap();
    let (_, expected, _) = dump_jsonl(&[path.as_os_str()]);
    assert_eq!(expected.lines().count(), 4);

    std::fs::write(&path, with_header_time(&log, 1, i64::MAX as u64)).unwrap();
    let (status, stdout, stderr) = dump_jsonl(&[path.as_os_str()]);
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stdout, expected);
}
