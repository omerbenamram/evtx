//! Crafted records: ones that would make the renderers do far more work than any real record,
//! and ones whose header holds a time that no real record has.

use std::error::Error;
use std::sync::Arc;

use crate::fixtures::*;
use evtx::mta::MtaFile;
use evtx::{
    EvtxParser, FileTime, ParserSettings, RenderedChunkItem, SerializedEvtxRecord, Timestamp,
};

const SIZE_ERROR: &str = "record renders to more than 16 MiB";
const NODES_ERROR: &str = "record renders more than 2^18 nodes";
const DEPTH_ERROR: &str = "rendered elements nested too deeply";
const CHUNK_ERROR: &str = "earlier records of the chunk spent its render budget";

/// A record whose template nests its root `depth` elements deep, around `uses` elements that
/// each hold its one value. The value is a fragment with another instance of the same
/// template, `instances` deep, then a string: it renders `uses.pow(instances)` times.
fn fan_out(instances: u32, uses: usize, depth: usize) -> Vec<u8> {
    fan_out_named(["R", "A"], instances, uses, depth)
}

/// As `fan_out`, with the root and the value's elements named `names`.
fn fan_out_named(names: [&str; 2], instances: u32, uses: usize, depth: usize) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    for _ in 0..depth {
                        root.open(names[0], true).close_start();
                    }
                    for _ in 0..uses {
                        root.open(names[1], true)
                            .close_start()
                            .substitution(0, 0x21)
                            .end_element();
                    }
                    for _ in 0..depth {
                        root.end_element();
                    }
                },
                vec![nested_refs(instances - 1, string_x)],
            )
            .eof();
    })
}

/// A value that holds an instance of the template defined last, whose value holds another,
/// `instances` deep, and then the value `leaf` makes.
fn nested_refs<'v>(instances: u32, leaf: impl Fn() -> Value<'v> + Copy + 'v) -> Value<'v> {
    if instances == 0 {
        return leaf();
    }
    value(0x21, move |fragment| {
        fragment
            .fragment_header()
            .template_ref(vec![nested_refs(instances - 1, leaf)])
            .eof();
    })
}

/// The string `x`.
fn string_x<'v>() -> Value<'v> {
    value(0x01, |text| {
        text.utf16("x");
    })
}

/// Each record of `evtx` through the records API in XML and JSON, then evtx_dump's chunk
/// renderer in XML and JSON: the rendered size, or the error with its causes. The chunk
/// renderer's buffer keeps the capacity its records took, which must stay within `capacity`.
fn render_passes(evtx: &[u8], capacity: usize) -> [Vec<Result<usize, String>>; 4] {
    render_passes_with(evtx, capacity, ParserSettings::new())
}

/// As `render_passes`, with `settings`.
fn render_passes_with(
    evtx: &[u8],
    capacity: usize,
    settings: ParserSettings,
) -> [Vec<Result<usize, String>>; 4] {
    fn causes(mut err: &dyn Error) -> String {
        let mut text = err.to_string();
        while let Some(source) = err.source() {
            text = format!("{text}: {source}");
            err = source;
        }
        text
    }
    let parser = || {
        EvtxParser::from_buffer(evtx.to_vec())
            .unwrap()
            .with_configuration(settings.clone().num_threads(1))
    };
    let chunk_renderer = |chunks: &mut dyn Iterator<Item = evtx::RenderedChunk>| {
        let mut results = Vec::new();
        for chunk in chunks {
            assert!(
                chunk.data.capacity() <= capacity,
                "{} bytes",
                chunk.data.capacity()
            );
            let mut start = 0;
            for item in &chunk.items {
                results.push(match item {
                    RenderedChunkItem::Record { end, .. } => {
                        let size = end - start;
                        start = *end;
                        Ok(size)
                    }
                    RenderedChunkItem::Failed(err) => Err(causes(err)),
                });
            }
        }
        results
    };
    [
        (parser().records())
            .map(|r| r.map(|r| r.data.len()).map_err(|e| causes(&e)))
            .collect(),
        (parser().records_json())
            .map(|r| r.map(|r| r.data.len()).map_err(|e| causes(&e)))
            .collect(),
        chunk_renderer(&mut parser().chunks_xml_bytes(false)),
        chunk_renderer(&mut parser().chunks_json_bytes(false)),
    ]
}

/// `result` is an error that says `error`.
fn assert_error(result: &Result<usize, String>, error: &str) {
    let err = result.as_ref().unwrap_err();
    assert!(err.contains(error), "{err}");
}

fn assert_fails_everywhere(evtx: &[u8], error: &str) {
    assert_fails_as(evtx, Some(error), Some(error));
}

/// The one record of `evtx` fails with `xml` in XML and `json` in JSON, in both APIs. `None`
/// for a format that renders it, within the cap.
fn assert_fails_as(evtx: &[u8], xml: Option<&str>, json: Option<&str>) {
    // For each record here, the checks that stop a record as it renders keep its output under
    // twice the cap.
    let passes = render_passes(evtx, 32 << 20);
    for (pass, error) in passes.iter().zip([xml, json, xml, json]) {
        let [result] = pass.as_slice() else {
            panic!("{} records", pass.len());
        };
        match error {
            Some(error) => assert_error(result, error),
            None => assert!(*result.as_ref().unwrap() <= 16 << 20),
        }
    }
}

/// Each of `passes` renders `records` records: the first `failing` fail with `error`, and the
/// others with `CHUNK_ERROR`.
fn assert_chunk_spent(
    passes: [Vec<Result<usize, String>>; 4],
    records: usize,
    failing: usize,
    error: &str,
) {
    for pass in passes {
        assert_eq!(pass.len(), records);
        for (i, result) in pass.iter().enumerate() {
            assert_error(result, if i < failing { error } else { CHUNK_ERROR });
        }
    }
}

/// `count` records that each hold an instance of one template, which `definition` writes, with
/// the values `values` makes. The first record defines it.
fn records_of_one_template<'v>(
    count: usize,
    definition: impl Fn(&mut BinXml),
    values: impl Fn() -> Vec<Value<'v>>,
) -> Vec<u8> {
    synthetic_evtx_records(count, |i, record| {
        record.fragment_header();
        if i == 0 {
            record.template_instance(&definition, values());
        } else {
            record.template_ref(values());
        }
        record.eof();
    })
}

#[test]
fn small_fan_out_renders() {
    let (xml, json) = render_record(&fan_out(3, 2, 1), 1);
    assert_eq!(xml.matches("<A>x</A>").count(), 8);
    assert_eq!(json.matches(r#":"x""#).count(), 8);
}

#[test]
fn value_used_at_two_depths_renders_at_each() {
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    root.open("A", true)
                        .close_start()
                        .substitution(0, 0x21)
                        .end_element();
                    root.open("B", true).close_start();
                    root.open("C", true)
                        .close_start()
                        .substitution(0, 0x21)
                        .end_element();
                    root.end_element().end_element();
                },
                vec![value(0x21, |fragment| {
                    fragment
                        .fragment_header()
                        .template_instance(
                            |d| {
                                d.open("D", true)
                                    .close_start()
                                    .substitution(0, 0x01)
                                    .end_element();
                            },
                            vec![value(0x01, |text| {
                                text.utf16("x");
                            })],
                        )
                        .eof();
                })],
            )
            .eof();
    });
    let (xml, json) = render_record(&evtx, 1);
    // The compiled lanes used to indent both as the last one.
    assert_eq!(
        xml.trim_end(),
        r#"<?xml version="1.0" encoding="utf-8"?>
<R>
  <A>
    <D>x</D>
  </A>
  <B>
    <C>
      <D>x</D>
    </C>
  </B>
</R>"#
    );
    assert_eq!(json, r#"{"R":{"A":{"D":"x"},"B":{"C":{"D":"x"}}}}"#);
}

#[test]
fn fan_out_is_capped() {
    // 64 uses, 8 instances deep: the string would render 64^8 times, and preparing the
    // records API's compiled lanes took 64^7 steps.
    assert_fails_everywhere(&fan_out(8, 64, 1), NODES_ERROR);
    // Past the nesting the compiled lanes take, each instance doubles the output. XML indents
    // it, so it reaches 16 MiB first.
    assert_fails_as(&fan_out(40, 2, 1), Some(SIZE_ERROR), Some(NODES_ERROR));
    // JSON renders unnamed `Data` in an `EventData` as one array.
    assert_fails_everywhere(&fan_out_named(["EventData", "Data"], 8, 64, 1), NODES_ERROR);
}

/// A record whose template uses its value, an element with `attributes` attributes of `values`
/// NULL values each, `uses` times. The value holds another instance of the template, `instances`
/// deep: the element is visited `uses.pow(instances)` times, and renders to a few bytes.
fn null_attributes(instances: u32, uses: usize, attributes: usize, values: usize) -> Vec<u8> {
    let element = move || {
        value(0x21, move |fragment| {
            fragment.fragment_header();
            null_attributes_element(fragment, false, attributes, values);
            fragment.eof();
        })
    };
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    for _ in 0..uses {
                        root.substitution(0, 0x21);
                    }
                    root.end_element();
                },
                vec![nested_refs(instances - 1, element)],
            )
            .eof();
    })
}

/// An empty `<X>` with `attributes` attributes that share the name `A`, of `values` NULL values
/// each.
fn null_attributes_element(
    x: &mut BinXml,
    in_template_definition: bool,
    attributes: usize,
    values: usize,
) {
    x.open_with_attributes("X", in_template_definition)
        .attribute("A");
    for attribute in 0..attributes {
        if attribute > 0 {
            x.reattribute();
        }
        for _ in 0..values {
            x.null();
        }
    }
    x.close_empty();
}

#[test]
fn visits_are_capped() {
    // 64^4 visits of 6,500 attributes that render nothing kept the walkers busy for a minute.
    assert_fails_everywhere(&null_attributes(4, 64, 6500, 1), NODES_ERROR);
    // 64^3 visits of one attribute of 6,500 values: 1.7 billion values read.
    assert_fails_everywhere(&null_attributes(3, 64, 1, 6500), NODES_ERROR);
}

/// A record whose template holds `count` values, each a fragment of an `<F>` around an
/// instance of a template that uses its value, an element with 2,000 NULL attributes, 40
/// times: 160,000 nodes to walk in each.
fn fragments(count: u16) -> Vec<u8> {
    let element = || {
        value(0x21, |fragment| {
            fragment.fragment_header();
            null_attributes_element(fragment, false, 2000, 1);
            fragment.eof();
        })
    };
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    for slot in 0..count {
                        match slot {
                            0 => root.open("A", true),
                            _ => root.reopen(true),
                        }
                        .close_start()
                        .substitution(slot, 0x21)
                        .end_element();
                    }
                    root.end_element();
                },
                (0..count)
                    .map(|slot| {
                        value(0x21, move |fragment| {
                            fragment.fragment_header().open("F", false).close_start();
                            if slot == 0 {
                                fragment.template_instance(
                                    |uses| {
                                        uses.open("U", true).close_start();
                                        for _ in 0..40 {
                                            uses.substitution(0, 0x21);
                                        }
                                        uses.end_element();
                                    },
                                    vec![element()],
                                );
                            } else {
                                fragment.template_ref(vec![element()]);
                            }
                            fragment.end_element().eof();
                        })
                    })
                    .collect(),
            )
            .eof();
    })
}

#[test]
fn the_fragments_of_a_record_share_its_cap() {
    // The compiled XML lanes walk each fragment of a record on its own, within what the record
    // has left: one renders, and two fail.
    let (xml, json) = render_record(&fragments(1), 1);
    assert_eq!(xml.matches("<X").count(), 40);
    assert_eq!(json.matches(r#""X"#).count(), 40);
    assert_fails_everywhere(&fragments(2), NODES_ERROR);
}

/// A record whose template uses its value, a string of `chars` characters, `uses` times between
/// what `open` and `close` write.
fn repeated_value(
    uses: usize,
    chars: usize,
    open: fn(&mut BinXml),
    close: fn(&mut BinXml),
) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |l| {
                    open(l);
                    for _ in 0..uses {
                        l.substitution(0, 0x01);
                    }
                    close(l);
                },
                vec![value(0x01, |text| {
                    text.utf16(&"x".repeat(chars));
                })],
            )
            .eof();
    })
}

fn open_l(l: &mut BinXml) {
    l.open("L", true).close_start();
}

fn close_l(l: &mut BinXml) {
    l.end_element();
}

#[test]
fn repeated_values_are_capped() {
    // A 4,500-character string 8,000 times, 36 MB: in an element, in an attribute, and after an
    // element.
    assert_fails_everywhere(&repeated_value(8000, 4500, open_l, close_l), SIZE_ERROR);
    let in_attribute = repeated_value(
        8000,
        4500,
        |l| {
            l.open_with_attributes("L", true).attribute("A");
        },
        |l| {
            l.close_empty();
        },
    );
    assert_fails_everywhere(&in_attribute, SIZE_ERROR);
    let after_element = repeated_value(
        8000,
        4500,
        |l| {
            l.open("L", true)
                .close_start()
                .open("E", true)
                .close_empty();
        },
        close_l,
    );
    assert_fails_everywhere(&after_element, SIZE_ERROR);
    // 50 places hold an element that holds a 1,000-character string 1,000 times: 50 MB.
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    for _ in 0..50 {
                        root.substitution(0, 0x21);
                    }
                    root.end_element();
                },
                vec![value(0x21, |fragment| {
                    fragment
                        .fragment_header()
                        .template_instance(
                            |l| {
                                l.open("L", true).close_start();
                                for _ in 0..1000 {
                                    l.substitution(0, 0x01);
                                }
                                l.end_element();
                            },
                            vec![value(0x01, |text| {
                                text.utf16(&"x".repeat(1000));
                            })],
                        )
                        .eof();
                })],
            )
            .eof();
    });
    assert_fails_everywhere(&evtx, SIZE_ERROR);
    // 4,096 places in an `EventData` hold 16 `Data` of 600 characters: 40 MB, which JSON
    // renders as one array.
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("E", true).close_start();
                    root.open("EventData", true).close_start();
                    for _ in 0..4096 {
                        root.substitution(0, 0x21);
                    }
                    root.end_element().end_element();
                },
                vec![value(0x21, |fragment| {
                    fragment.fragment_header();
                    for _ in 0..16 {
                        fragment.text_element("Data", &"x".repeat(600));
                    }
                    fragment.eof();
                })],
            )
            .eof();
    });
    assert_fails_everywhere(&evtx, SIZE_ERROR);
}

/// A template of `elements` empty elements that share one 4,000-character name, and then,
/// `with_value`, an `<A>` that holds its value.
fn shared_names(root: &mut BinXml, elements: usize, with_value: bool) {
    root.open("R", true).close_start();
    // Each element ends with an end tag, so XML writes its name twice: `<N…></N…>`.
    root.open(&"N".repeat(4000), true)
        .close_start()
        .end_element();
    for _ in 1..elements {
        root.reopen(true).close_start().end_element();
    }
    if with_value {
        root.open("A", true)
            .close_start()
            .substitution(0, 0x21)
            .end_element();
    }
    root.end_element();
}

#[test]
fn shared_names_are_capped() {
    // 9 instances of a template naming 1,000 elements with one long name: 72 MB.
    let z = || {
        value(0x21, |fragment| {
            fragment.fragment_header().text_element("Z", "z").eof();
        })
    };
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| shared_names(root, 1000, true),
                vec![nested_refs(8, z)],
            )
            .eof();
    });
    assert_fails_everywhere(&evtx, SIZE_ERROR);
    // One element with 3,000 attributes that share an 11,500-character name: 35 MB. Their
    // values are strings, then numbers, which JSON writes without quotes.
    let values: [fn(&mut BinXml); 2] = [
        |attribute| {
            attribute.text("x");
        },
        |attribute| {
            attribute.uint32(1);
        },
    ];
    for write_value in values {
        let evtx = synthetic_evtx(|record| {
            record
                .fragment_header()
                .template_instance(
                    |root| {
                        root.open_with_attributes("R", true)
                            .attribute(&"N".repeat(11500));
                        write_value(root);
                        for _ in 1..3000 {
                            write_value(root.reattribute());
                        }
                        root.close_empty();
                    },
                    vec![],
                )
                .eof();
        });
        assert_fails_everywhere(&evtx, SIZE_ERROR);
    }
}

/// Each pass through a chunk of `evtx`'s: how many records render before its records start to
/// fail with `CHUNK_ERROR`, and the bytes those render.
fn rendered_before_chunk_error(evtx: &[u8]) -> Vec<(usize, usize)> {
    render_passes(evtx, 128 << 20)
        .into_iter()
        .map(|pass| {
            let first_error = pass.iter().position(|r| r.is_err()).unwrap();
            let chunk_errors = &pass[first_error..];
            assert!(chunk_errors.len() > 1);
            for err in chunk_errors {
                assert_error(err, CHUNK_ERROR);
            }
            let rendered = &pass[..first_error];
            (
                rendered.len(),
                rendered.iter().map(|r| r.as_ref().unwrap()).sum(),
            )
        })
        .collect()
}

#[test]
fn chunks_are_capped() {
    // Records share their chunk's templates: each of these 40 instances of a template that names
    // 1,000 elements with one long name renders 8 MB of XML, 320 MB in all.
    let evtx = records_of_one_template(40, |root| shared_names(root, 1000, false), Vec::new);
    for (rendered, bytes) in rendered_before_chunk_error(&evtx) {
        assert!(rendered >= 4, "{rendered}");
        assert!(bytes <= 64 << 20, "{bytes}");
    }
    // Records that fail on the node cap count too, and so do the nodes of records that render
    // little: each of these visits an element of 2,000 NULL attributes 64^3 times.
    let null = || value(0x00, |_| {});
    let evtx = records_of_one_template(
        10,
        |root| {
            root.open("R", true).close_start();
            null_attributes_element(root, true, 2000, 1);
            for _ in 0..64 {
                root.substitution(0, 0x21);
            }
            root.end_element();
        },
        || vec![nested_refs(3, null)],
    );
    assert_chunk_spent(render_passes(&evtx, 32 << 20), 10, 4, NODES_ERROR);
    // A compiled template's fragment renders through the walkers, whose nodes count too: each of
    // these records visits 67,000 nodes in its `<F>`.
    let evtx = synthetic_evtx_records(16, |_, record| {
        record
            .fragment_header()
            .template_instance(
                |e| {
                    e.open("E", true)
                        .close_start()
                        .substitution(0, 0x21)
                        .end_element();
                },
                vec![value(0x21, |fragment| {
                    fragment
                        .fragment_header()
                        .open("F", false)
                        .close_start()
                        .template_instance(
                            |root| {
                                root.open("R", true).close_start();
                                for _ in 0..40 {
                                    root.substitution(0, 0x21);
                                }
                                root.end_element();
                            },
                            vec![nested_refs(2, null)],
                        )
                        .end_element()
                        .eof();
                })],
            )
            .eof();
    });
    for (rendered, _) in rendered_before_chunk_error(&evtx) {
        assert_eq!(rendered, 12);
    }
    // So do records that the compiled lanes fail on the size cap.
    let evtx = synthetic_evtx_records(4, |_, record| shared_program(record));
    assert_chunk_spent(render_passes(&evtx, 128 << 20), 4, 3, SIZE_ERROR);
}

#[test]
fn each_pass_over_a_chunk_has_its_budget() {
    // As in `chunks_are_capped`: 8 MB of XML a record.
    let evtx = records_of_one_template(10, |root| shared_names(root, 1000, false), Vec::new);
    let mut parser = EvtxParser::from_buffer(evtx).unwrap();
    let mut data = parser.chunks().next().unwrap().unwrap();
    let mut chunk = data.parse(Arc::new(ParserSettings::new())).unwrap();
    let mut rendered = || {
        (chunk.iter())
            .map(|record| record.and_then(|record| record.into_xml()))
            .filter(Result::is_ok)
            .count()
    };
    assert_eq!([rendered(), rendered()], [7, 7]);
}

/// Opens an `<Event>` whose `<System>` names its provider, `P`.
fn open_event(root: &mut BinXml) {
    root.open("Event", true).close_start();
    root.open("System", true).close_start();
    (root.open_with_attributes("Provider", true))
        .attribute("Name")
        .text("P")
        .close_empty();
    root.end_element();
}

/// Settings with an `.MTA` file that names level 0 of `P`.
fn naming_level(level: &str) -> ParserSettings {
    let mta = mta_naming_level("P", level);
    ParserSettings::new().mta(Some(Arc::new(MtaFile::from_bytes(&mta).unwrap())))
}

/// Settings with an `.MTA` file that names level 0 of `P` with 16 Mi characters: the
/// `RenderingInfo` of an event of `P` passes the cap on its own. The JSON writer reserves six
/// bytes a character for a string, so the chunk renderer's buffer reaches 96 MiB.
fn long_level_name() -> ParserSettings {
    naming_level(&"L".repeat(16 << 20))
}

#[test]
fn rendering_info_counts_toward_the_caps() {
    let event = |event: &mut BinXml| {
        open_event(event);
        event.end_element();
    };
    let evtx = records_of_one_template(5, event, Vec::new);
    let passes = render_passes_with(&evtx, 100 << 20, long_level_name());
    assert_chunk_spent(passes, 5, 3, SIZE_ERROR);
}

/// A record whose 100 values each hold an instance of one template that renders to 800 KB of
/// XML. Both templates compile.
fn shared_program(record: &mut BinXml) {
    record
        .fragment_header()
        .template_instance(
            |root| {
                root.open("R", true).close_start();
                for slot in 0..100 {
                    root.open("A", true)
                        .close_start()
                        .substitution(slot, 0x21)
                        .end_element();
                }
                root.end_element();
            },
            (0..100)
                .map(|slot| {
                    value(0x21, move |fragment| {
                        fragment.fragment_header();
                        if slot == 0 {
                            fragment.template_instance(
                                |shared| shared_names(shared, 100, false),
                                vec![],
                            );
                        } else {
                            fragment.template_ref(vec![]);
                        }
                        fragment.eof();
                    })
                })
                .collect(),
        )
        .eof();
}

#[test]
fn programs_shared_by_many_instances_are_capped() {
    assert_fails_everywhere(&synthetic_evtx(shared_program), SIZE_ERROR);
}

/// A record whose template is an event of `P` that holds `a` `<A>` elements and then `b` `<B>`
/// elements, each around a value. Each `<A>`'s holds an instance of a template of one element
/// with 2,000 NULL attributes, and each `<B>`'s an instance of `shared_names`' of 100 elements:
/// 800 KB of XML.
fn visits_then_output(a: u16, b: u16) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    open_event(root);
                    for slot in 0..a + b {
                        match slot {
                            0 => root.open("A", true),
                            _ if slot == a => root.open("B", true),
                            _ => root.reopen(true),
                        }
                        .close_start()
                        .substitution(slot, 0x21)
                        .end_element();
                    }
                    root.end_element();
                },
                (0..a + b)
                    .map(|slot| {
                        value(0x21, move |fragment| {
                            fragment.fragment_header();
                            if slot == 0 {
                                fragment.template_instance(
                                    |x| null_attributes_element(x, true, 2000, 1),
                                    vec![],
                                );
                            } else if slot == a {
                                fragment.template_instance(
                                    |shared| shared_names(shared, 100, false),
                                    vec![],
                                );
                            } else {
                                fragment.template_ref(vec![]);
                            }
                            fragment.eof();
                        })
                    })
                    .collect(),
            )
            .eof();
    })
}

#[test]
fn size_errors_are_not_rendered_again_from_the_tree() {
    // The compiled lanes don't count nodes, and fail this record on its `<B>`s: 40 MB of XML,
    // 20 MB of JSON. Rendering it again from its tree would first build the 600,000 attributes
    // of its `<A>`s, and then fail on their visits.
    assert_fails_everywhere(&visits_then_output(300, 50), SIZE_ERROR);
    // Nor is a record that its `RenderingInfo` takes past the cap. The records API renders a
    // record from its tree when it has an `.MTA` file, so there this one fails on the visits.
    let passes = render_passes_with(&visits_then_output(300, 0), 100 << 20, long_level_name());
    let errors = [NODES_ERROR, NODES_ERROR, SIZE_ERROR, SIZE_ERROR];
    for (pass, error) in passes.iter().zip(errors) {
        assert_error(&pass[0], error);
    }
}

/// A template that nests `<Data>` `depth` elements deep (their indentation is in its compiled
/// program) and gives it an array of `items` empty strings.
fn deep_array(depth: usize, items: usize) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    for _ in 1..depth {
                        root.reopen(true).close_start();
                    }
                    root.open("Data", true)
                        .close_start()
                        .substitution(0, 0x81)
                        .end_element();
                    for _ in 0..depth {
                        root.end_element();
                    }
                },
                vec![value(0x81, move |array| {
                    for _ in 0..items {
                        array.raw(&[0, 0]);
                    }
                })],
            )
            .eof();
    })
}

#[test]
fn array_items_are_capped() {
    // A 59 KB record: each of its 26,000 items repeats 1,022 spaces of indentation twice, 54 MB
    // in all. JSON doesn't indent.
    assert_fails_as(&deep_array(511, 26000), Some(SIZE_ERROR), None);
}

/// A record whose template holds `uses + 1` values: `uses` instances of a template of 124
/// elements that share a 4,000-character name, then a chain of 8 instances of a template that
/// ends with 110 more of them, after the value it holds.
fn output_after_instances(uses: u16) -> Vec<u8> {
    let name = "N".repeat(4000);
    let name = &name;
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("Q", true).close_start();
                    for slot in 0..=uses {
                        root.open("P", true)
                            .close_start()
                            .substitution(slot, 0x21)
                            .end_element();
                    }
                    root.end_element();
                },
                (0..=uses)
                    .map(|slot| {
                        value(0x21, move |fragment| {
                            fragment.fragment_header();
                            if slot == 0 {
                                fragment.template_instance(
                                    |u| {
                                        u.open("U", true).close_start();
                                        // `<N…></N…>`: the name twice in XML.
                                        u.open(name, true).close_start().end_element();
                                        for _ in 1..124 {
                                            u.reopen(true).close_start().end_element();
                                        }
                                        u.end_element();
                                    },
                                    vec![],
                                );
                            } else if slot < uses {
                                fragment.template_ref(vec![]);
                            } else {
                                fragment.template_instance(
                                    |t| {
                                        t.open("T", true).close_start();
                                        t.open("A", true)
                                            .close_start()
                                            .substitution(0, 0x21)
                                            .end_element();
                                        t.open(name, true).close_empty();
                                        for _ in 1..110 {
                                            t.reopen(true).close_empty();
                                        }
                                        t.end_element();
                                    },
                                    vec![nested_refs(7, string_x)],
                                );
                            }
                            fragment.eof();
                        })
                    })
                    .collect(),
            )
            .eof();
    })
}

#[test]
fn output_after_the_last_instance_is_capped() {
    // 16 instances of 1 MB take the output to just under 16 MiB, then each instance of the
    // chain writes 880 KB more once the one it holds is rendered: 23 MB. JSON writes each name
    // once, 11 MB.
    assert_fails_as(&output_after_instances(16), Some(SIZE_ERROR), None);
}

/// A template that nests `depth` elements that share a name of `chars` CJK characters.
fn long_named_nest(depth: usize, chars: usize) -> Vec<u8> {
    let name = "\u{4e2d}".repeat(chars);
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open(&name, true).close_start();
                    for _ in 2..depth {
                        root.reopen(true).close_start();
                    }
                    root.reopen(true).close_empty();
                    for _ in 1..depth {
                        root.end_element();
                    }
                },
                vec![],
            )
            .eof();
    })
}

#[test]
fn closing_tags_are_capped() {
    // 348 elements whose name renders to 48 KB, too long to compile: opening them takes 16 MB
    // and closing them 16 MB more. JSON writes each name once.
    assert_fails_as(&long_named_nest(348, 16000), Some(SIZE_ERROR), None);
}

#[test]
fn the_last_node_is_capped() {
    // A 2,397-character string 7,000 times in an element: the output is under 16 MiB before
    // the last one, and 1,800 bytes over after it.
    assert_fails_everywhere(&repeated_value(7000, 2397, open_l, close_l), SIZE_ERROR);
}

/// A template that nests `outer` elements around two uses of its value, a template that
/// nests 300 elements around an empty one: `outer + 301` levels.
fn nested(outer: usize) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    for _ in 0..outer {
                        root.open("R", true).close_start();
                    }
                    root.substitution(0, 0x21).substitution(0, 0x21);
                    for _ in 0..outer {
                        root.end_element();
                    }
                },
                vec![value(0x21, |fragment| {
                    fragment
                        .fragment_header()
                        .template_instance(
                            |inner| {
                                for _ in 0..300 {
                                    inner.open("I", true).close_start();
                                }
                                inner.open("E", true).close_empty();
                                for _ in 0..300 {
                                    inner.end_element();
                                }
                            },
                            vec![],
                        )
                        .eof();
                })],
            )
            .eof();
    })
}

#[test]
fn depth_is_capped() {
    // As in one stream, 512 elements can nest around an empty one, in both formats.
    let (xml, json) = render_record(&nested(212), 1);
    assert_eq!(xml.matches("<E/>").count(), 2);
    assert_eq!(json.matches(r#""E":null"#).count(), 2);
    assert_fails_everywhere(&nested(213), DEPTH_ERROR);
    // Each instance nests 101 elements: 1,212 levels would overflow the stack of the walkers.
    assert_fails_everywhere(&fan_out(12, 1, 100), DEPTH_ERROR);
}

#[test]
fn a_deep_template_renders_from_its_tree_on_a_small_stack() {
    // Cloning a template into a record's tree recursed once per element level, with frames of
    // nearly 4 KiB a level in a debug build: a template nesting elements as deep as the cap
    // (`MAX_ELEMENT_DEPTH`, 512) overflowed 1 MiB.
    // The records API renders from the tree when it has an `.MTA` file.
    let evtx = synthetic_evtx(|record| {
        record.fragment_header().template_instance(
            |root| {
                for _ in 0..512 {
                    root.open("R", true).close_start();
                }
                root.open("E", true).close_empty();
                for _ in 0..512 {
                    root.end_element();
                }
            },
            Vec::new(),
        );
    });
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            for pass in render_passes_with(&evtx, 2 << 20, naming_level("Info")) {
                assert!(pass[0].is_ok(), "{:?}", pass[0]);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn many_children_of_one_name_get_distinct_keys() {
    // 4,096 places hold a fragment of 16 `<D/>`, then one more: 65,537 children named D.
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    for _ in 0..4096 {
                        root.substitution(0, 0x21);
                    }
                    root.open("D", true).close_empty().end_element();
                },
                vec![value(0x21, |fragment| {
                    fragment.fragment_header();
                    for _ in 0..16 {
                        fragment.open("D", false).close_empty();
                    }
                    fragment.eof();
                })],
            )
            .eof();
    });
    let (xml, json) = render_record(&evtx, 1);
    assert_eq!(xml.matches("<D/>").count(), 65537);
    assert!(
        json.ends_with(r#""D_65536":null}}"#),
        "{}",
        &json[json.len() - 100..]
    );
}

#[test]
fn children_of_many_names_get_distinct_keys() {
    // Each of 20 names twice, more names than real elements have: in the template, where a
    // value adds two more, and in a value.
    let names: Vec<String> = (0..20).map(|i| format!("N{i}")).collect();
    let children = |parent: &mut BinXml, in_template_definition| {
        for name in names.iter().chain(&names) {
            parent.open(name, in_template_definition).close_empty();
        }
    };
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    root.open("T", true).close_start();
                    children(root, true);
                    root.substitution(0, 0x21).end_element();
                    root.open("V", true)
                        .close_start()
                        .substitution(1, 0x21)
                        .end_element();
                    root.end_element();
                },
                vec![
                    value(0x21, |fragment| {
                        fragment.fragment_header();
                        fragment.open("N0", false).close_empty();
                        fragment.open("N19", false).close_empty();
                        fragment.eof();
                    }),
                    value(0x21, |fragment| {
                        fragment.fragment_header();
                        children(fragment, false);
                        fragment.eof();
                    }),
                ],
            )
            .eof();
    });
    let (_, json) = render_record(&evtx, 1);
    let members: Vec<String> = (names.iter().map(|name| format!(r#""{name}":null"#)))
        .chain(names.iter().map(|name| format!(r#""{name}_1":null"#)))
        .collect();
    let members = members.join(",");
    assert!(
        json.contains(&format!(r#""T":{{{members},"N0_2":null,"N19_2":null}}"#)),
        "{json}"
    );
    assert!(json.contains(&format!(r#""V":{{{members}}}"#)), "{json}");
}

/// What the chunk's arena holds once the records API has rendered each record of `evtx` as
/// XML, the trees it built included.
fn arena_bytes(evtx: &[u8]) -> usize {
    let mut parser = EvtxParser::from_buffer(evtx.to_vec()).unwrap();
    let mut data = parser.chunks().next().unwrap().unwrap();
    let mut chunk = data.parse(Arc::new(ParserSettings::new())).unwrap();
    for record in chunk.iter() {
        let _ = record.and_then(|record| record.into_xml());
    }
    chunk.arena.allocated_bytes()
}

/// A record whose template uses its value, a fragment of `roots` empty elements, `uses` times.
fn placed_roots(uses: usize, roots: usize) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    for _ in 0..uses {
                        root.substitution(0, 0x21);
                    }
                    root.end_element();
                },
                vec![value(0x21, move |fragment| {
                    fragment.fragment_header().open("D", false).close_empty();
                    for _ in 1..roots {
                        fragment.reopen(false).close_empty();
                    }
                    fragment.eof();
                })],
            )
            .eof();
    })
}

#[test]
fn placing_a_value_counts_toward_the_cap() {
    // A value's elements become children wherever it is used: 8,000 uses of 3,000 elements
    // built 1.7 GB of tree before the walk failed the record.
    let evtx = placed_roots(8000, 3000);
    assert_fails_everywhere(&evtx, NODES_ERROR);
    assert!(arena_bytes(&evtx) < 32 << 20);
}

/// A record of an instance of a template whose BinXML value holds two instances of the template
/// before it, and so on, `levels` templates in all. The first holds an `<L>`.
fn doubling_templates(levels: usize) -> Vec<u8> {
    fn instance(x: &mut BinXml, levels: usize) {
        x.template_instance(
            |d| {
                d.open("D", true).close_start();
                if levels == 1 {
                    d.open("L", true).close_empty();
                } else {
                    d.binxml(|fragment| {
                        fragment.fragment_header();
                        instance(fragment, levels - 1);
                        fragment.template_ref(Vec::new()).eof();
                    });
                }
                d.end_element();
            },
            Vec::new(),
        );
    }
    synthetic_evtx(|record| {
        record.fragment_header();
        instance(record, levels);
        record.eof();
    })
}

#[test]
fn templates_pay_for_the_instances_they_hold() {
    // A BinXML value in a template can hold instances, which become part of the template: 30
    // templates of two instances of the one before took 2^29 copies of the first to parse.
    let (xml, json) = render_record(&doubling_templates(3), 1);
    assert_eq!(xml.matches("<L").count(), 4);
    assert_eq!(json.matches(r#""L""#).count(), 4);
    let evtx = doubling_templates(30);
    assert_fails_everywhere(&evtx, NODES_ERROR);
    assert!(arena_bytes(&evtx) < 32 << 20);
}

/// A record of an instance of a template whose BinXML value holds an instance of a template that
/// uses its value `uses` times: a `<V>` of `children` empty elements.
fn shared_in_template(uses: usize, children: usize) -> Vec<u8> {
    let v = move |v: &mut BinXml| {
        v.fragment_header().open("V", false).close_start();
        for child in 0..children {
            match child {
                0 => v.open("C", false),
                _ => v.reopen(false),
            }
            .close_empty();
        }
        v.end_element().eof();
    };
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |d| {
                    (d.open("D", true).close_start())
                        .binxml(|fragment| {
                            fragment
                                .fragment_header()
                                .template_instance(
                                    |t| {
                                        t.open("T", true).close_start();
                                        for _ in 0..uses {
                                            t.substitution(0, 0x21);
                                        }
                                        t.end_element();
                                    },
                                    vec![value(0x21, v)],
                                )
                                .eof();
                        })
                        .end_element();
                },
                Vec::new(),
            )
            .eof();
    })
}

#[test]
fn templates_that_share_elements_pay_for_each_copy() {
    // The template places one `<V>` 600 times, which each instance copies: 720,000 nodes for the
    // 1,800 the template holds.
    let (xml, json) = render_record(&shared_in_template(20, 20), 1);
    assert_eq!(xml.matches("<C").count(), 400);
    assert_eq!(json.matches(r#""C"#).count(), 400);
    assert_fails_everywhere(&shared_in_template(600, 600), NODES_ERROR);
}

/// A record of an instance of a template that nests `depths[0]` elements around a BinXML value,
/// which holds an instance of a template that nests `depths[1]`, and so on.
fn deep_templates(depths: &[usize]) -> Vec<u8> {
    fn instance(x: &mut BinXml, depths: &[usize]) {
        x.template_instance(
            |d| {
                for level in 0..depths[0] {
                    match level {
                        0 => d.open("N", true),
                        _ => d.reopen(true),
                    }
                    .close_start();
                }
                if depths.len() > 1 {
                    d.binxml(|fragment| {
                        fragment.fragment_header();
                        instance(fragment, &depths[1..]);
                        fragment.eof();
                    });
                }
                for _ in 0..depths[0] {
                    d.end_element();
                }
            },
            Vec::new(),
        );
    }
    synthetic_evtx(|record| {
        record.fragment_header();
        instance(record, depths);
        record.eof();
    })
}

#[test]
fn templates_nest_at_most_512_elements() {
    // As in one stream, 512 elements can nest around an empty one. Each of these templates nests
    // fewer, but not with the instance it holds, and instantiating or compiling a template
    // recurses once per level.
    let (xml, json) = render_record(&deep_templates(&[256, 257]), 1);
    assert_eq!(xml.matches("<N").count(), 513);
    assert_eq!(json.matches(r#""N""#).count(), 513);
    let error = "BinXML elements nested too deeply";
    assert_fails_everywhere(&deep_templates(&[257, 257]), error);
}

#[test]
fn array_copies_count_toward_the_cap() {
    // An instance repeats an element once for each item of each array in it, in turn: 6 arrays
    // of 16 items made 16^6 copies, which took 20 s and 7 GB before the walk failed the record.
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    root.open("D", true).close_start();
                    for slot in 0..6 {
                        root.substitution(slot, 0x81);
                    }
                    root.end_element().end_element();
                },
                (0..6)
                    .map(|_| {
                        value(0x81, |strings| {
                            for _ in 0..16 {
                                strings.utf16("a\0");
                            }
                        })
                    })
                    .collect(),
            )
            .eof();
    });
    assert_fails_everywhere(&evtx, NODES_ERROR);
    assert!(arena_bytes(&evtx) < 32 << 20);
}

#[test]
fn copies_an_array_makes_share_their_children() {
    // The 1,000 copies of the `<D>` share its `<C>` of 1,000 elements: building them takes 4,000
    // nodes, and walking them 2,000,000.
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("R", true).close_start();
                    (root.open_with_attributes("D", true).attribute("a"))
                        .substitution(0, 0x81)
                        .close_start()
                        .open("C", true)
                        .close_start();
                    for child in 0..1000 {
                        match child {
                            0 => root.open("G", true),
                            _ => root.reopen(true),
                        }
                        .close_empty();
                    }
                    root.end_element().end_element().end_element();
                },
                vec![value(0x81, |strings| {
                    for _ in 0..1000 {
                        strings.utf16("a\0");
                    }
                })],
            )
            .eof();
    });
    assert_fails_everywhere(&evtx, NODES_ERROR);
}

/// A record of an `<E>` around `instances` instances of an element of 2,000 NULL attributes,
/// which the first defines unless `defined`.
fn null_attribute_instances(record: &mut BinXml, instances: usize, defined: bool) {
    record.fragment_header().open("E", false).close_start();
    if defined {
        record.template_ref(Vec::new());
    } else {
        record.template_instance(|x| null_attributes_element(x, true, 2000, 1), Vec::new());
    }
    for _ in 1..instances {
        record.template_ref(Vec::new());
    }
    record.end_element().eof();
}

#[test]
fn trees_that_share_nothing_are_walked_without_counting() {
    // 60 instances of 4,001 nodes: walking them would charge their nodes again, if any of their
    // elements were a child in two places.
    let evtx = synthetic_evtx(|record| null_attribute_instances(record, 60, false));
    let (xml, json) = render_record(&evtx, 1);
    assert_eq!(xml.matches("<X").count(), 60);
    assert_eq!(json.matches(r#""X"#).count(), 60);
}

#[test]
fn building_counts_toward_the_chunk() {
    // Each record builds 65 instances of 4,001 nodes, which the records API does before it
    // renders the record: 4 records' worth spends the chunk.
    let evtx = synthetic_evtx_records(8, |i, record| null_attribute_instances(record, 65, i > 0));
    for (rendered, _) in rendered_before_chunk_error(&evtx) {
        assert_eq!(rendered, 4);
    }
}

#[test]
fn a_record_builds_within_one_budget() {
    // The records API builds a value that isn't one instance before it renders the record, and
    // the record's instances as it renders it: 50 instances of 4,001 nodes each time. XML
    // renders the instances from their programs, so only JSON goes past the cap.
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |r| {
                    r.open("R", true).close_start();
                    for slot in 0..51 {
                        match slot {
                            0 => r.open("A", true),
                            _ => r.reopen(true),
                        }
                        .close_start()
                        .substitution(slot, 0x21)
                        .end_element();
                    }
                    r.end_element();
                },
                (0..51)
                    .map(|slot| {
                        value(0x21, move |fragment| match slot {
                            0 => null_attribute_instances(fragment, 50, false),
                            _ => {
                                fragment.fragment_header().template_ref(Vec::new()).eof();
                            }
                        })
                    })
                    .collect(),
            )
            .eof();
    });
    assert_fails_as(&evtx, None, Some(NODES_ERROR));
}

/// Settings with the messages of `samples/dlls`, which has event 4624 of
/// `Microsoft-Windows-Security-Auditing`.
#[cfg(feature = "wevt_templates")]
fn security_messages() -> ParserSettings {
    use evtx::wevt_templates::messages::MessageCatalog;
    let catalog = MessageCatalog::from_directory(samples_dir().join("dlls"), None).unwrap();
    ParserSettings::new().messages(Some(Arc::new(catalog)))
}

/// Event 4624 of `Microsoft-Windows-Security-Auditing` (which `security_messages` has the
/// message of), whose `UserData` holds an instance of the template `definition` writes. Its
/// value 0 holds another instance of that template, `instances` deep, then a string.
#[cfg(feature = "wevt_templates")]
fn logon_with_user_data(instances: u32, definition: impl FnOnce(&mut BinXml)) -> Vec<u8> {
    synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("Event", true).close_start();
                    root.open("System", true).close_start();
                    (root.open_with_attributes("Provider", true))
                        .attribute("Guid")
                        .text("{54849625-5478-4994-a5ba-3e3b0328c30d}")
                        .close_empty();
                    root.open("EventID", true)
                        .close_start()
                        .text("4624")
                        .end_element();
                    root.end_element();
                    root.open("UserData", true)
                        .close_start()
                        .substitution(0, 0x21)
                        .end_element();
                    root.end_element();
                },
                vec![value(0x21, move |fragment| {
                    fragment
                        .fragment_header()
                        .template_instance(definition, vec![nested_refs(instances - 1, string_x)])
                        .eof();
                })],
            )
            .eof();
    })
}

/// Each pass renders the one record of `evtx` with `settings`, which fails with `error`.
#[cfg(feature = "wevt_templates")]
fn assert_fails_with(evtx: &[u8], settings: ParserSettings, error: &str) {
    for pass in render_passes_with(evtx, 32 << 20, settings) {
        let [result] = pass.as_slice() else {
            panic!("{} records", pass.len());
        };
        assert_error(result, error);
    }
}

#[cfg(feature = "wevt_templates")]
#[test]
fn message_inserts_of_deep_user_data_are_bounded() {
    // 60 instances of 500 elements: reading the message's inserts recursed 30,000 times, and
    // overflowed the stack.
    let evtx = logon_with_user_data(60, |d| {
        for level in 0..500 {
            match level {
                0 => d.open("N", true),
                _ => d.reopen(true),
            }
            .close_start();
        }
        d.substitution(0, 0x21);
        for _ in 0..500 {
            d.end_element();
        }
    });
    // The tree builder recurses through the 500 levels of one instance, which takes more than the
    // 2 MiB of a test thread in a debug build on some targets (macOS on arm64). 4 MiB is enough
    // for that, and still too little for the 30,000 levels the inserts used to recurse through.
    let messages = security_messages();
    std::thread::Builder::new()
        .stack_size(4 << 20)
        .spawn(move || assert_fails_with(&evtx, messages, DEPTH_ERROR))
        .unwrap()
        .join()
        .unwrap();
}

#[cfg(feature = "wevt_templates")]
#[test]
fn message_inserts_of_shared_user_data_are_bounded() {
    // 16 uses, 8 instances deep: reading the message's inserts walked to 16^8 leaves, and ran
    // out of memory.
    let evtx = logon_with_user_data(8, |d| {
        d.open("R", true).close_start();
        for _ in 0..16 {
            d.open("A", true)
                .close_start()
                .substitution(0, 0x21)
                .end_element();
        }
        d.end_element();
    });
    assert_fails_with(&evtx, security_messages(), NODES_ERROR);
}

/// The message of event 4624 of `Microsoft-Windows-Security-Auditing` whose `EventData` holds
/// `strings` strings, then the number 255.
#[cfg(feature = "wevt_templates")]
fn logon_message(strings: usize) -> String {
    let evtx = synthetic_evtx(|record| {
        record
            .fragment_header()
            .template_instance(
                |root| {
                    root.open("Event", true).close_start();
                    root.open("System", true).close_start();
                    (root.open_with_attributes("Provider", true))
                        .attribute("Guid")
                        .text("{54849625-5478-4994-a5ba-3e3b0328c30d}")
                        .close_empty();
                    root.open("EventID", true)
                        .close_start()
                        .text("4624")
                        .end_element();
                    root.end_element();
                    root.open("EventData", true).close_start();
                    for _ in 0..strings {
                        root.open("Data", true)
                            .close_start()
                            .text("s")
                            .end_element();
                    }
                    root.open("Data", true)
                        .close_start()
                        .substitution(0, 0x0A)
                        .end_element();
                    root.end_element();
                    root.end_element();
                },
                vec![value(0x0A, |v| {
                    v.raw(&255u64.to_le_bytes());
                })],
            )
            .eof();
    });
    let mut parser = EvtxParser::from_buffer(evtx)
        .unwrap()
        .with_configuration(security_messages());
    let record = parser.records_json_value().next().unwrap().unwrap();
    record.data["Event"]["RenderingInfo"]["Message"]
        .as_str()
        .unwrap()
        .to_string()
}

#[cfg(feature = "wevt_templates")]
#[test]
fn message_inserts_are_hex_only_by_their_own_item() {
    // The fourth item of event 4624's template, `SubjectLogonId`, is shown in hex. Its value
    // here is the fourth of four, but the template has 27 items: the values can't be told to
    // be the template's items, and render as their XML does.
    let message = logon_message(3);
    assert!(message.contains("255"), "{message}");
    assert!(!message.contains("0xFF"), "{message}");
}

/// The records of `log` with `settings`, which must all parse: each `EvtxRecord` rendered as XML,
/// which must be what `records()` gives, and as JSON, then the records of `records_json()` and
/// `records_json_value()`.
fn every_form(
    log: &[u8],
    settings: &ParserSettings,
) -> (
    [Vec<SerializedEvtxRecord<String>>; 3],
    Vec<SerializedEvtxRecord<serde_json::Value>>,
) {
    let mut parser = EvtxParser::from_buffer(log.to_vec())
        .unwrap()
        .with_configuration(settings.clone());
    let (mut xml, mut json) = (vec![], vec![]);
    for chunk in parser.chunks() {
        let mut chunk = chunk.unwrap();
        for record in chunk.parse(Arc::new(settings.clone())).unwrap().iter() {
            let record = record.unwrap();
            xml.push(record.clone().into_xml().unwrap());
            json.push(record.into_json().unwrap());
        }
    }
    let records: Vec<_> = parser.records().map(Result::unwrap).collect();
    assert_eq!(records, xml);
    let records_json = parser.records_json().map(Result::unwrap).collect();
    let values = parser.records_json_value().map(Result::unwrap).collect();
    ([xml, json, records_json], values)
}

#[test]
fn a_record_with_any_header_time_is_read_like_any_other() {
    // 9999-12-30T22:00:00.9999999Z, the last FILETIME that `Timestamp` holds.
    const LAST: u64 = 2_650_466_808_009_999_999;
    fn set_time<T>(records: &mut [SerializedEvtxRecord<T>], filetime: u64) {
        records[1].filetime = FileTime(filetime);
        records[1].timestamp = match filetime {
            LAST => "9999-12-30T22:00:00.9999999Z".parse().unwrap(),
            _ => Timestamp::MAX,
        };
    }

    let log = sample("new-user-security.evtx");
    for recover in [false, true] {
        let settings = ParserSettings::new().recover_records(recover);
        let (mut texts, mut values) = every_form(&log, &settings);
        // The chunk's slack holds three stale records.
        assert_eq!(values.len(), if recover { 7 } else { 4 });
        for filetime in [LAST, LAST + 1, i64::MAX as u64, 1 << 63, u64::MAX] {
            // Only the time of the one record changes.
            for records in &mut texts {
                set_time(records, filetime);
            }
            set_time(&mut values, filetime);
            let changed = every_form(&with_header_time(&log, 1, filetime), &settings);
            assert_eq!(
                changed,
                (texts.clone(), values.clone()),
                "FILETIME {filetime:#x}"
            );
        }
    }
}
