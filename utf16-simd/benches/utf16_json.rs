use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use std::mem::MaybeUninit;

use utf16_simd::{
    Scratch, escape_json_utf16le, escape_json_utf16le_into, escape_json_utf16le_scalar,
    max_escaped_len,
};

struct Case {
    name: &'static str,
    utf16le: Vec<u8>,
}

fn utf16le_from_str(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn build_cases() -> Vec<Case> {
    let case = |name, text: &str| Case {
        name,
        utf16le: utf16le_from_str(text),
    };
    vec![
        case("ascii", "Hello &<>\"' World"),
        case(
            "long_ascii",
            "aaaaaaa&bbbbbbb&ccccccc<dddddd>eeeeee\"fffffff'gggggg",
        ),
        case("mixed", "Hello \u{20AC} \u{00E9} \u{1F600} World"),
        case("win_path", r#"C:\Windows\System32\drivers\etc\hosts"#),
        // NUL, backspace, newline, unit separator, quote, backslash.
        case("controls", "\0\u{8}\n\u{1F}\"\\"),
        case("dirty_block_repetitive", &"aaaa\"bbb".repeat(1000)),
    ]
}

fn bench_utf16_json(c: &mut Criterion) {
    let cases = build_cases();
    let mut group = c.benchmark_group("utf16_json");

    for case in cases {
        let num_units = case.utf16le.len() / 2;
        let max_len = max_escaped_len(num_units, true);
        group.throughput(Throughput::Bytes(case.utf16le.len() as u64));

        group.bench_with_input(
            BenchmarkId::new("scalar_direct", case.name),
            &case,
            |b, case| {
                let mut out = vec![MaybeUninit::uninit(); max_len];
                b.iter(|| {
                    let len = escape_json_utf16le_scalar(&case.utf16le, num_units, &mut out, true);
                    black_box(len);
                });
            },
        );

        group.bench_with_input(BenchmarkId::new("vec_into", case.name), &case, |b, case| {
            let mut out = Vec::with_capacity(max_len);
            b.iter(|| {
                escape_json_utf16le_into(&case.utf16le, num_units, &mut out, true);
                black_box(out.len());
            });
        });

        group.bench_with_input(
            BenchmarkId::new("write_vec", case.name),
            &case,
            |b, case| {
                let mut scratch = Scratch::new();
                let mut out: Vec<u8> = Vec::new();
                b.iter(|| {
                    out.clear();
                    scratch
                        .write_json_utf16le_to(&mut out, &case.utf16le, num_units, true)
                        .unwrap();
                    black_box(out.len());
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("simd_direct", case.name),
            &case,
            |b, case| {
                let mut out = vec![MaybeUninit::uninit(); max_len];
                b.iter(|| {
                    let len = escape_json_utf16le(&case.utf16le, num_units, &mut out, true);
                    black_box(len);
                });
            },
        );
    }

    group.finish();
}

criterion_group!(benches, bench_utf16_json);
criterion_main!(benches);
