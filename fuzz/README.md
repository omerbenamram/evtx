# Fuzzing evtx

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for the parsers that read untrusted
input:

| Target | Input |
| --- | --- |
| `evtx_file` | A whole log, read with `EvtxParser`: each record as XML, then as a JSON value, with the records recovered from slack space too. |
| `evtx_chunk` | One chunk, read with `EvtxChunkData`: each record as XML, then as JSON. |
| `wevt_template` | A `WEVT_TEMPLATE` resource (a CRIM manifest), as `--wevt-cache` loads it, with each template in it rendered. |
| `wevt_pe` | A PE file (a provider DLL), as `evtx_dump extract-wevt-templates` reads it: its resource directory, walked for `WEVT_TEMPLATE` resources, each then loaded into a cache. |
| `mta` | A LocaleMetaData (`.MTA`) file. |
| `carve` | Raw data, read with `CarvedEvtx`: the chunks found in it, as they are or decoded from NTFS compression (LZNT1), and each record as JSON. |

They need a nightly toolchain and cargo-fuzz (`cargo install cargo-fuzz`). Seed the corpora from
`samples/` (the `wevt_pe` and `WEVT_TEMPLATE` seeds come from the DLLs in `samples/dlls`, which git-lfs keeps),
then fuzz a target:

```
python3 fuzz/seed_corpus.py
cargo +nightly fuzz run evtx_chunk -- -timeout=10
```

A crashing input is saved under `fuzz/artifacts/<target>/`, and
`cargo +nightly fuzz run <target> <file>` runs it again. CI does not run the targets:
after a change to the parser, run every seed through every target once, as `AGENTS.md` says.
