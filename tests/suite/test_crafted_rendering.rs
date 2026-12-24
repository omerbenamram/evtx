//! Crafted records that Windows would not write, which must not render as something they
//! are not.

use crate::fixtures::*;

/// A record with one name in each place a name can be: `element`, `attribute`, `entity` and
/// `target` in `<Event><element attribute="v">&entity;<?target data?></element></Event>`.
/// From a template, as plain tokens, or as plain tokens in a value of a template.
#[derive(Clone, Copy, Debug)]
enum Place {
    Template,
    Record,
    Value,
}

fn named([element, attribute, entity, target]: [&str; 4], place: Place) -> Vec<u8> {
    let event = |root: &mut BinXml, in_template: bool| {
        root.open("Event", in_template).close_start();
        root.open_with_attributes(element, in_template)
            .attribute(attribute)
            .text("v")
            .close_start()
            .entity_ref(entity)
            .processing_instruction(target, "data")
            .end_element();
        root.end_element();
    };
    synthetic_evtx(|record| {
        record.fragment_header();
        match place {
            Place::Template => {
                record.template_instance(|root| event(root, true), vec![]);
            }
            Place::Record => event(record, false),
            Place::Value => {
                record.template_instance(
                    |root| {
                        root.open("Outer", true)
                            .close_start()
                            .substitution(0, 0x21)
                            .end_element();
                    },
                    vec![value(0x21, |fragment| {
                        fragment.fragment_header();
                        event(fragment, false);
                        fragment.eof();
                    })],
                );
            }
        }
        record.eof();
    })
}

const PLACES: [Place; 3] = [Place::Template, Place::Record, Place::Value];

#[test]
fn names_that_are_not_xml_names_fail_the_record() {
    // Names are written as they are, so each of these would end its tag or its JSON key and
    // have its tail read as an attribute, an element or another key.
    for bad in [
        "",
        "a b",
        "a\"",
        "a'",
        "a>",
        "a<",
        "a=",
        "a/",
        "a&",
        "a;",
        "a?",
        "a\\",
        "a\n",
        "a\u{85}",
        "a\u{a0}b",
        "a\u{d7}",
        "a\u{ffff}",
        "\u{b7}a",
        "1a",
        "-a",
        r#"x":1,"y"#,
        r#"x y="1""#,
    ] {
        for place in PLACES {
            for position in 0..4 {
                let mut names = ["E", "A", "amp", "T"];
                names[position] = bad;
                for result in render_everywhere(&named(names, place)) {
                    let err = result.expect_err(bad);
                    assert!(
                        err.contains(&format!("{bad:?}, the name at offset"))
                            && err.ends_with("is not an XML name"),
                        "{bad:?} in {place:?}: {err}"
                    );
                }
            }
        }
    }
}

#[test]
fn xml_names_render() {
    for good in ["a", "_a", "a:b", "a-b.c_1", "é", "名前", "a·b", "𐐀"] {
        for place in PLACES {
            let [xml, json, chunk_xml, chunk_json] =
                render_everywhere(&named([good; 4], place)).map(Result::unwrap);
            // A reference to an entity XML doesn't define is its text.
            let element = format!("<{good} {good}=\"v\">&amp;{good};<?{good} data?></{good}>");
            assert!(xml.contains(&element), "{xml}");
            assert_eq!(chunk_xml.trim_end(), xml.trim_end());
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            let event = match place {
                Place::Value => &parsed["Outer"]["Event"],
                _ => &parsed["Event"],
            };
            assert_eq!(event[good]["#attributes"][good], "v", "{json}");
            assert_eq!(chunk_json.trim_end(), json.trim_end());
        }
    }
}

/// `evtx` with the string-table name `from` of its first chunk replaced by `to`, of the same
/// length.
fn rename_in_string_table(mut evtx: Vec<u8>, from: &str, to: &str) -> Vec<u8> {
    let entry = |name: &str| -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        std::iter::once(units.len() as u16)
            .chain(units)
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    let (from, to) = (entry(from), entry(to));
    assert_eq!(from.len(), to.len());
    let chunk = EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE;
    let at = evtx[chunk.clone()]
        .windows(from.len())
        .position(|window| window == from)
        .expect("the name in the first chunk");
    evtx[chunk.start + at..][..to.len()].copy_from_slice(&to);
    evtx
}

#[test]
fn a_string_table_name_that_is_not_an_xml_name_fails_the_records_that_use_it() {
    // Every record of the sample has a `Correlation` element, named in its chunk's table.
    let sample = std::fs::read(regular_sample()).unwrap();
    let evtx = rename_in_string_table(sample, "Correlation", "Correla\"><x");
    let mut parser = evtx::EvtxParser::from_buffer(evtx).unwrap();
    let xml: Vec<_> = parser.records().collect();
    let json: Vec<_> = parser.records_json().collect();
    // The 91 records of the first chunk fail, and the others render: each chunk has its own
    // table.
    for records in [xml, json] {
        let failed: Vec<String> = records
            .iter()
            .filter_map(|record| record.as_ref().err().map(|err| causes(err)))
            .collect();
        assert_eq!((failed.len(), records.len()), (91, 2261));
        for err in failed {
            assert!(
                err.contains(r#""Correla\"><x", the name at offset"#) && err.ends_with("XML name"),
                "{err}"
            );
        }
    }
}

/// A record `<Event><EventData>…</EventData></Event>` whose children `children` writes, in a
/// template or as plain tokens.
fn event_data(in_template: bool, children: impl Fn(&mut BinXml, bool)) -> Vec<u8> {
    event(in_template, |root, in_template| {
        root.open("EventData", in_template).close_start();
        children(root, in_template);
        root.end_element();
    })
}

/// `<Data Name="name">text</Data>`.
fn named_data(parent: &mut BinXml, in_template: bool, name: &str, text: &str) {
    parent
        .open_with_attributes("Data", in_template)
        .attribute("Name")
        .text(name)
        .close_start()
        .text(text)
        .end_element();
}

/// `<name>text</name>`.
fn el(parent: &mut BinXml, in_template: bool, name: &str, text: &str) {
    parent
        .open(name, in_template)
        .close_start()
        .text(text)
        .end_element();
}

/// The members of `Event.EventData` in each JSON rendering of `evtx`, which agree.
fn event_data_members(evtx: &[u8]) -> serde_json::Map<String, serde_json::Value> {
    let [_, json, _, chunk_json] = render_everywhere(evtx).map(Result::unwrap);
    assert_eq!(chunk_json.trim_end(), json.trim_end());
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    parsed["Event"]["EventData"].as_object().unwrap().clone()
}

#[test]
fn json_keys_of_one_object_never_repeat() {
    // An element and a named `Data` under each of three names, of which a number after the
    // first gives the other two.
    let names = ["A", "A_1", "A_1_1"];
    let kinds: Vec<(bool, &str)> = names
        .iter()
        .flat_map(|name| [(false, *name), (true, *name)])
        .collect();
    let mut children: Vec<Vec<(bool, &str)>> = vec![vec![]];
    for at in 0.. {
        if children[at].len() == 4 {
            break;
        }
        for kind in &kinds {
            let mut longer = children[at].clone();
            longer.push(*kind);
            children.push(longer);
        }
    }
    for children in &children[1..] {
        let members = [true, false].map(|in_template| {
            event_data_members(&event_data(in_template, |parent, in_template| {
                for (at, (named, name)) in children.iter().enumerate() {
                    let text = at.to_string();
                    if *named {
                        named_data(parent, in_template, name, &text);
                    } else {
                        el(parent, in_template, name, &text);
                    }
                }
            }))
        });
        assert_eq!(members[0], members[1], "{children:?}");
        // A key written twice would lose the value of the first. Every child's text is
        // there, alone or in the array that named `Data` of one name gather into.
        let mut texts: Vec<usize> = members[0]
            .values()
            .flat_map(|value| match value {
                serde_json::Value::Array(values) => values.clone(),
                value => vec![value.clone()],
            })
            .map(|text| text.as_str().unwrap().parse().unwrap())
            .collect();
        texts.sort_unstable();
        assert!(
            texts.iter().copied().eq(0..children.len()),
            "{children:?}: {:?}",
            members[0]
        );
    }
}

#[test]
fn a_repeated_json_key_takes_the_next_free_number() {
    let keys = |children: &[(bool, &str)]| -> Vec<String> {
        let members = event_data_members(&event_data(true, |parent, in_template| {
            for (named, name) in children {
                if *named {
                    named_data(parent, in_template, name, "v");
                } else {
                    el(parent, in_template, name, "v");
                }
            }
        }));
        members.keys().cloned().collect()
    };
    let (element, data) = (false, true);
    // What a log Windows wrote has: one name, repeated.
    assert_eq!(
        keys(&[(element, "A"), (element, "A"), (element, "A")]),
        ["A", "A_1", "A_2"]
    );
    // The number a repeat would take is a name of its own.
    assert_eq!(
        keys(&[(element, "A"), (element, "A"), (element, "A_1")]),
        ["A", "A_1", "A_1_1"]
    );
    assert_eq!(
        keys(&[(element, "A"), (element, "A_1"), (element, "A")]),
        ["A", "A_1", "A_2"]
    );
    // A named `Data` and an element share the object.
    assert_eq!(
        keys(&[(data, "A"), (element, "A"), (data, "A"), (data, "A_1")]),
        ["A", "A_1", "A_2", "A_1_1"]
    );
}

/// A record whose `<Event>` holds what `children` writes, in a template or as plain tokens.
fn event(in_template: bool, children: impl Fn(&mut BinXml, bool)) -> Vec<u8> {
    let event = |root: &mut BinXml| {
        root.open("Event", in_template).close_start();
        children(root, in_template);
        root.end_element();
    };
    synthetic_evtx(|record| {
        record.fragment_header();
        if in_template {
            record.template_instance(event, vec![]);
        } else {
            event(record);
        }
        record.eof();
    })
}

#[test]
fn a_data_named_as_the_attributes_key_keeps_the_attributes() {
    for in_template in [true, false] {
        let evtx = event(in_template, |root, in_template| {
            root.open_with_attributes("EventData", in_template)
                .attribute("Name")
                .text("n")
                .close_start();
            named_data(root, in_template, "#attributes", "1");
            named_data(root, in_template, "x", "2");
            root.end_element();
        });
        let [_, json, _, chunk_json] = render_everywhere(&evtx).map(Result::unwrap);
        assert_eq!(
            json,
            r##"{"Event":{"EventData":{"#attributes":{"Name":"n"},"#attributes_1":"1","x":"2"}}}"##
        );
        assert_eq!(chunk_json.trim_end(), json);
    }
}

/// The record's JSON from the records API and the chunk renderer, which agree, then with
/// attributes apart (see `separate_everywhere`).
fn json_and_separate(evtx: &[u8]) -> [String; 2] {
    let [_, json, _, chunk_json] = render_everywhere(evtx).map(Result::unwrap);
    assert_eq!(chunk_json.trim_end(), json);
    let [separate]: [String; 1] = separate_everywhere(evtx).try_into().unwrap();
    [json, separate]
}

/// Each record's JSON with attributes apart from the records iterator, from a chunk's
/// records and from the chunk renderer, which agree to the byte. The records iterator renders
/// a record after the first from its bytes with the programs that decoding one compiled.
fn separate_everywhere(evtx: &[u8]) -> Vec<String> {
    let settings = || {
        evtx::ParserSettings::new()
            .num_threads(1)
            .separate_json_attributes(true)
    };
    let parser = || {
        evtx::EvtxParser::from_buffer(evtx.to_vec())
            .unwrap()
            .with_configuration(settings())
    };
    let iterated: Vec<String> = (parser().records_json())
        .map(|record| record.unwrap().data)
        .collect();
    let mut data = parser().chunks().next().unwrap().unwrap();
    let mut chunk = data.parse(std::sync::Arc::new(settings())).unwrap();
    let records: Vec<String> = (chunk.iter())
        .map(|record| record.unwrap().into_json().unwrap().data)
        .collect();
    let rendered = parser().chunks_json_bytes(false).next().unwrap();
    let chunked: Vec<String> = (rendered.records())
        .map(|(_, record)| String::from_utf8(record.to_vec()).unwrap())
        .collect();
    assert_eq!(records, iterated);
    assert_eq!(chunked, iterated);
    iterated
}

#[test]
fn attributes_apart_render_alike_everywhere() {
    // `<Event xmlns="e"><A k="a" s="%0">%1</A><B s="%2"/><C>%3</C><D k="x">%4</D>
    // <D k="y">%5</D></Event>`, whose values 0 to 3 are optional.
    let definition = |root: &mut BinXml| {
        (root.open_with_attributes("Event", true))
            .attribute("xmlns")
            .text("e")
            .close_start();
        (root.open_with_attributes("A", true))
            .attribute("k")
            .text("a")
            .attribute("s")
            .optional_substitution(0, 0x01)
            .close_start()
            .optional_substitution(1, 0x01)
            .end_element();
        (root.open_with_attributes("B", true))
            .attribute("s")
            .optional_substitution(2, 0x01)
            .close_empty();
        (root.open("C", true).close_start())
            .optional_substitution(3, 0x01)
            .end_element();
        for (k, id, value_type) in [("x", 4, 0x01), ("y", 5, 0x08)] {
            (root.open_with_attributes("D", true))
                .attribute("k")
                .text(k)
                .close_start()
                .substitution(id, value_type)
                .end_element();
        }
        root.end_element();
    };
    // Every value, or NULL for the first five.
    let values = |all: bool| {
        let mut values: Vec<Value> = ["s0", "v1", "s2", "c3", "d4"]
            .into_iter()
            .map(|text| {
                if all {
                    value(0x01, move |v| {
                        v.utf16(text);
                    })
                } else {
                    value(0x00, |_| {})
                }
            })
            .collect();
        values.push(value(0x08, |v| {
            v.raw(&5u32.to_le_bytes());
        }));
        values
    };
    let evtx = synthetic_evtx_records(3, |i, record| {
        record.fragment_header();
        match i {
            0 => record.template_instance(&definition, values(true)),
            _ => record.template_ref(values(i == 2)),
        };
        record.eof();
    });
    let all = concat!(
        r#"{"Event_attributes":{"xmlns":"e"},"Event":{"A_attributes":{"k":"a","s":"s0"},"A":"v1","#,
        r#""B_attributes":{"s":"s2"},"C":"c3","D_attributes":{"k":"x"},"D":"d4","#,
        r#""D_1_attributes":{"k":"y"},"D_1":5}}"#
    );
    // A member whose attributes are written and whose content is empty is its attributes.
    let nulls = concat!(
        r#"{"Event_attributes":{"xmlns":"e"},"Event":{"A_attributes":{"k":"a"},"B":null,"#,
        r#""C":null,"D_attributes":{"k":"x"},"D_1_attributes":{"k":"y"},"D_1":5}}"#
    );
    assert_eq!(separate_everywhere(&evtx), [all, nulls, all]);
}

#[test]
fn separate_attributes_keys_never_repeat() {
    for in_template in [true, false] {
        // The second `A` is `A_1`, so the element `A_1` is `A_1_1`, and the element
        // `A_1_attributes`, which is the key of the second `A`'s attributes, takes a number.
        let evtx = event_data(in_template, |parent, in_template| {
            for name in ["A", "A", "A_1", "A_1_attributes"] {
                parent
                    .open_with_attributes(name, in_template)
                    .attribute("k")
                    .text("a")
                    .close_start()
                    .text("v")
                    .end_element();
            }
        });
        let [_, json] = json_and_separate(&evtx);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let keys: Vec<_> = parsed["Event"]["EventData"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(
            keys,
            [
                "A_attributes",
                "A",
                "A_1_attributes",
                "A_1",
                "A_1_1_attributes",
                "A_1_1",
                "A_1_attributes_1_attributes",
                "A_1_attributes_1"
            ]
        );
    }
}

#[test]
fn data_names_that_render_alike_get_keys_of_their_own() {
    // An unpaired surrogate renders as U+FFFD, whichever it is.
    for in_template in [true, false] {
        let evtx = event_data(in_template, |parent, in_template| {
            for surrogate in [0xd800u16, 0xd801] {
                parent
                    .open_with_attributes("Data", in_template)
                    .attribute("Name")
                    .raw(&[0x05, 0x01, 1, 0])
                    .raw(&surrogate.to_le_bytes())
                    .close_start()
                    .text("v")
                    .end_element();
            }
        });
        for json in json_and_separate(&evtx) {
            assert_eq!(
                json,
                "{\"Event\":{\"EventData\":{\"\u{fffd}\":\"v\",\"\u{fffd}_1\":\"v\"}}}"
            );
        }
    }
}

#[test]
fn a_key_is_not_numbered_after_a_member_that_was_left_out() {
    // `<A>` depends on a value that is NULL, so the `Data` named `A` is the only `A`.
    let evtx = synthetic_evtx(|record| {
        record.fragment_header().template_instance(
            |root| {
                root.open("Event", true).close_start();
                root.open("EventData", true).close_start();
                root.open_depending("A", 0)
                    .close_start()
                    .optional_substitution(0, 0x01)
                    .end_element();
                named_data(root, true, "A", "v");
                root.end_element().end_element();
            },
            vec![value(0x00, |_| {})],
        );
        record.eof();
    });
    for json in json_and_separate(&evtx) {
        assert_eq!(json, r#"{"Event":{"EventData":{"A":"v"}}}"#);
    }
}

#[test]
fn a_name_takes_its_next_number_that_is_free() {
    let members = event_data_members(&event_data(true, |parent, in_template| {
        for name in ["A", "A_1", "A", "A_1"] {
            el(parent, in_template, name, "v");
        }
    }));
    let keys: Vec<_> = members.keys().collect();
    assert_eq!(keys, ["A", "A_1", "A_2", "A_1_1"]);
}

#[test]
fn the_named_form_keeps_data_it_has_no_name_for() {
    for in_template in [true, false] {
        // Beside a named `Data`: one with text and no name, one with an empty name, one with
        // another attribute, and one with nothing to write.
        let evtx = event_data(in_template, |parent, in_template| {
            named_data(parent, in_template, "A", "1");
            el(parent, in_template, "Data", "2");
            named_data(parent, in_template, "", "3");
            parent
                .open_with_attributes("Data", in_template)
                .attribute("Name")
                .text("B")
                .attribute("Type")
                .text("t")
                .close_start()
                .text("4")
                .end_element();
            parent.open("Data", in_template).close_empty();
            named_data(parent, in_template, "Data", "5");
        });
        let [json, separate] = json_and_separate(&evtx);
        assert_eq!(
            json,
            concat!(
                r##"{"Event":{"EventData":{"A":"1","Data":"2","Data_1":"3","##,
                r##""Data_2":{"#attributes":{"Name":"B","Type":"t"},"#text":"4"},"Data_3":"5"}}}"##
            )
        );
        assert_eq!(
            separate,
            concat!(
                r##"{"Event":{"EventData":{"A":"1","Data":"2","Data_1":"3","##,
                r##""Data_2_attributes":{"Name":"B","Type":"t"},"Data_2":"4","Data_3":"5"}}}"##
            )
        );
    }
}

#[test]
fn a_named_data_with_an_empty_attribute_has_a_key_of_its_own() {
    // An attribute with no text isn't written, so the `Data` is one of the named form, whose
    // key an element can have too.
    for in_template in [true, false] {
        let evtx = event_data(in_template, |parent, in_template| {
            parent
                .open_with_attributes("Data", in_template)
                .attribute("Name")
                .text("A")
                .attribute("Type")
                .text("")
                .close_start()
                .text("1")
                .end_element();
            el(parent, in_template, "A", "2");
        });
        for json in json_and_separate(&evtx) {
            assert_eq!(json, r#"{"Event":{"EventData":{"A":"1","A_1":"2"}}}"#);
        }
    }
}

#[test]
fn a_numeric_array_of_one_item_is_a_number_as_the_items_of_longer_ones_are() {
    // `<X>%0</X><Y a="%0"/>` for an array of `count` items of 1, each `size` bytes.
    let record = |value_type: u8, size: usize, count: usize| {
        let evtx = synthetic_evtx(|record| {
            record.fragment_header().template_instance(
                |root| {
                    root.open("Event", true).close_start();
                    root.open("X", true)
                        .close_start()
                        .substitution(0, value_type)
                        .end_element();
                    root.open_with_attributes("Y", true)
                        .attribute("a")
                        .substitution(0, value_type)
                        .close_empty();
                    root.end_element();
                },
                vec![value(value_type, |items| {
                    for _ in 0..count {
                        let mut item = vec![0; size];
                        item[0] = 1;
                        items.raw(&item);
                    }
                })],
            );
            record.eof();
        });
        let [_, json, _, chunk_json] = render_everywhere(&evtx).map(Result::unwrap);
        assert_eq!(chunk_json.trim_end(), json);
        json
    };
    let y = |a: &str| format!(r##"{{"#attributes":{{"a":{a}}}}}"##);
    let one = |item: &str| format!(r#"{{"Event":{{"X":{item},"Y":{}}}}}"#, y(item));
    let two = |item: &str| {
        format!(
            r#"{{"Event":{{"X":{item},"X_1":{item},"Y":{},"Y_1":{}}}}}"#,
            y(item),
            y(item)
        )
    };
    // Int8 to UInt64, then Bool.
    let sizes = [1, 1, 2, 2, 4, 4, 8, 8];
    for (value_type, size) in (0x83..=0x8a).zip(sizes) {
        assert_eq!(record(value_type, size, 1), one("1"));
        assert_eq!(record(value_type, size, 2), two("1"));
    }
    assert_eq!(record(0x8d, 4, 1), one("true"));
    assert_eq!(record(0x8d, 4, 2), two("true"));
    // A HexInt32 is a string, alone or in an array.
    assert_eq!(record(0x94, 4, 1), one(r#""0x1""#));
    assert_eq!(record(0x94, 4, 2), two(r#""0x1""#));
}

fn pair_template(root: &mut BinXml, first_type: u8, second_type: u8) {
    root.open("Event", true).close_start();
    for (id, (name, ty)) in [("A", first_type), ("B", second_type)]
        .into_iter()
        .enumerate()
    {
        root.open(name, true)
            .close_start()
            .substitution(id as u16, ty)
            .end_element();
    }
    root.end_element();
}

/// `<Event><A>%0</A><B>%1</B></Event>` with a value of type `first_type` and bytes `first`,
/// then the UInt32 7.
fn value_then_uint32(first_type: u8, first: &[u8]) -> Vec<u8> {
    synthetic_evtx(|record| {
        record.fragment_header().template_instance(
            |root| pair_template(root, first_type, 0x08),
            vec![
                value(first_type, |v| {
                    v.raw(first);
                }),
                value(0x08, |v| {
                    v.raw(&7u32.to_le_bytes());
                }),
            ],
        );
        record.eof();
    })
}

/// The record's XML and JSON, which the records API and the chunk renderer agree on.
fn xml_and_json(evtx: &[u8]) -> (String, String) {
    let [xml, json, chunk_xml, chunk_json] = render_everywhere(evtx).map(Result::unwrap);
    assert_eq!(chunk_xml.trim_end(), xml.trim_end());
    assert_eq!(chunk_json.trim_end(), json);
    let xml = xml.split_once('\n').unwrap().1;
    (xml.split_whitespace().collect(), json)
}

#[test]
fn repeated_descriptors_still_read_and_check_each_record() {
    // The first three records share both descriptors. The third SID claims a
    // sub-authority beyond its eight bytes. A fourth record changes the first
    // value's type at the same width, then the fifth changes its width.
    let evtx = synthetic_evtx_records(5, |i, record| {
        let first = match i {
            3 | 4 => value(0x01, |v| {
                v.utf16(if i == 3 { "xy" } else { "z" });
            }),
            _ => value(0x08, |v| {
                v.raw(&(i as u32 + 1).to_le_bytes());
            }),
        };
        let sid = value(0x13, |v| {
            v.raw(&[1, u8::from(i == 2), 0, 0, 0, 0, 0, 5]);
        });
        record.fragment_header();
        if i == 0 {
            record.template_instance(|root| pair_template(root, 0x08, 0x13), vec![first, sid]);
        } else {
            record.template_ref(vec![first, sid]);
        }
        record.eof();
    });
    let mut parser = evtx::EvtxParser::from_buffer(evtx).unwrap();
    let xml = parser.chunks_xml_bytes(false).next().unwrap();
    let json = parser.chunks_json_bytes(false).next().unwrap();
    for chunk in [&xml, &json] {
        assert_eq!(chunk.items.len(), 5);
        let evtx::RenderedChunkItem::Failed(err) = &chunk.items[2] else {
            panic!("the short SID must fail its record");
        };
        assert!(causes(err).contains("need 12 bytes, have 8"), "{err}");
    }
    let records: Vec<_> = json
        .records()
        .map(|(id, bytes)| (id, std::str::from_utf8(bytes).unwrap()))
        .collect();
    assert_eq!(
        records,
        [
            (1, r#"{"Event":{"A":1,"B":"S-1-5"}}"#),
            (2, r#"{"Event":{"A":2,"B":"S-1-5"}}"#),
            (4, r#"{"Event":{"A":"xy","B":"S-1-5"}}"#),
            (5, r#"{"Event":{"A":"z","B":"S-1-5"}}"#),
        ]
    );
    let expected: Vec<_> = parser.records().flatten().collect();
    assert_eq!(expected.len(), 4);
    assert!(
        xml.records().eq(expected
            .iter()
            .map(|r| (r.event_record_id, r.data.as_bytes())))
    );
}

#[test]
fn record_iterators_match_full_decoding_after_the_template_is_cached() {
    // The first instance compiles the template. Then a scalar can render
    // directly, a fragment needs the decoder, a short value fails, and the
    // next record can use the cached template again.
    let evtx = synthetic_evtx_records(5, |i, record| {
        let first = match i {
            2 => value(0x21, |v| {
                v.fragment_header().text_element("Nested", "text").eof();
            }),
            3 => value(0x08, |v| {
                v.raw(&[1, 2]);
            }),
            _ => value(0x08, |v| {
                v.raw(&(i as u32 + 1).to_le_bytes());
            }),
        };
        let second = value(0x08, |v| {
            v.raw(&42u32.to_le_bytes());
        });
        record.fragment_header();
        if i == 0 {
            record.template_instance(|root| pair_template(root, 0x08, 0x08), vec![first, second]);
        } else {
            record.template_ref(vec![first, second]);
        }
        record.eof();
    });
    fn comparable<T>(iter: impl Iterator<Item = evtx::err::Result<T>>) -> Vec<Result<T, String>> {
        iter.map(|result| result.map_err(|error| format!("{error:?}")))
            .collect()
    }

    let mut parser = evtx::EvtxParser::from_buffer(evtx).unwrap();
    macro_rules! check {
        ($records:ident, $render:ident) => {{
            let decoded = comparable(parser.serialized_records(|r| r.and_then(|r| r.$render())));
            assert_eq!(decoded.len(), 5);
            assert!(decoded[2].is_ok());
            assert!(decoded[3].is_err());
            assert!(decoded[4].is_ok());
            assert_eq!(comparable(parser.$records()), decoded);
        }};
    }
    check!(records, into_xml);
    check!(records_bytes, into_xml_bytes);
    check!(records_json, into_json);
    check!(records_json_bytes, into_json_bytes);
    check!(records_json_value, into_json_value);
}

#[test]
fn a_repeated_descriptor_with_no_bytes_left_in_the_chunk_fails_the_record() {
    // Both records declare a UInt32 and a UInt64. The second record's UInt64 is written with
    // no bytes, then its descriptor is patched to claim eight. The file ends with that record,
    // so only its EOF token and size trailer, five bytes, follow the UInt32.
    let evtx = synthetic_evtx_records(2, |i, record| {
        let wide = value(0x0a, |v| {
            if i == 0 {
                v.raw(&2u64.to_le_bytes());
            }
        });
        let values = vec![
            value(0x08, |v| {
                v.raw(&1u32.to_le_bytes());
            }),
            wide,
        ];
        record.fragment_header();
        if i == 0 {
            record.template_instance(|root| pair_template(root, 0x08, 0x0a), values);
        } else {
            record.template_ref(values);
        }
        record.eof();
    });
    let mut evtx = evtx;
    let descriptors = [4, 0, 0x08, 0, 0, 0, 0x0a, 0];
    let at = evtx
        .windows(descriptors.len())
        .position(|window| window == descriptors)
        .expect("the second record's descriptors");
    evtx[at + 4] = 8;
    let chunk = EVTX_FILE_HEADER_SIZE;
    let free_space = u32::from_le_bytes(evtx[chunk + 48..chunk + 52].try_into().unwrap());
    evtx.truncate(chunk + free_space as usize);

    let mut parser = evtx::EvtxParser::from_buffer(evtx).unwrap();
    let xml = parser.chunks_xml_bytes(false).next().unwrap();
    let json = parser.chunks_json_bytes(false).next().unwrap();
    for chunk in [&xml, &json] {
        assert_eq!(chunk.items.len(), 2);
        let evtx::RenderedChunkItem::Failed(err) = &chunk.items[1] else {
            panic!("the second record must fail");
        };
        assert!(causes(err).contains("need 8 bytes"), "{}", causes(err));
    }
    let records: Vec<_> = json
        .records()
        .map(|(id, bytes)| (id, std::str::from_utf8(bytes).unwrap()))
        .collect();
    assert_eq!(records, [(1, r#"{"Event":{"A":1,"B":2}}"#)]);
    let expected: Vec<_> = parser.records().collect();
    assert_eq!(expected.len(), 2);
    assert!(expected[1].is_err());
    assert!(
        xml.records()
            .eq([(1, expected[0].as_ref().unwrap().data.as_bytes())])
    );
}

#[test]
fn nested_values_render_wherever_the_template_puts_them() {
    // `<Event><A>%3</A><B>%2</B><C>%4</C><D>%1</D><E>%0</E></Event>`: the BinXML values 1 and 3
    // hold template instances and render in the other order from their descriptors, with a
    // UInt32 and an empty BinXML value between them. Each record defines its own template,
    // and the leading UInt32 of the second record is in a new place.
    let evtx = synthetic_evtx_records(2, |i, record| {
        let nested = |text: &'static str| {
            value(0x21, move |fragment| {
                fragment.fragment_header().template_instance(
                    |inner| {
                        inner
                            .open("In", true)
                            .close_start()
                            .substitution(0, 0x01)
                            .end_element();
                    },
                    vec![value(0x01, move |v| {
                        v.utf16(text);
                    })],
                );
                fragment.eof();
            })
        };
        record.fragment_header().template_instance(
            |root| {
                root.open("Event", true).close_start();
                for (name, id, ty) in [
                    ("A", 3, 0x21),
                    ("B", 2, 0x08),
                    ("C", 4, 0x21),
                    ("D", 1, 0x21),
                    ("E", 0, 0x08),
                ] {
                    root.open(name, true)
                        .close_start()
                        .substitution(id, ty)
                        .end_element();
                }
                root.end_element();
            },
            vec![
                value(0x08, move |v| {
                    v.raw(&(i as u32 + 1).to_le_bytes());
                }),
                nested(if i == 0 { "d" } else { "dd" }),
                value(0x08, |v| {
                    v.raw(&7u32.to_le_bytes());
                }),
                nested("a"),
                value(0x21, |_| {}),
            ],
        );
        record.eof();
    });
    let mut parser = evtx::EvtxParser::from_buffer(evtx).unwrap();
    let xml = parser.chunks_xml_bytes(false).next().unwrap();
    let json = parser.chunks_json_bytes(false).next().unwrap();
    let records: Vec<_> = json
        .records()
        .map(|(id, bytes)| (id, std::str::from_utf8(bytes).unwrap()))
        .collect();
    assert_eq!(
        records,
        [
            (
                1,
                r#"{"Event":{"A":{"In":"a"},"B":7,"C":null,"D":{"In":"d"},"E":1}}"#
            ),
            (
                2,
                r#"{"Event":{"A":{"In":"a"},"B":7,"C":null,"D":{"In":"dd"},"E":2}}"#
            ),
        ]
    );
    let expected_json: Vec<_> = parser.records_json().map(Result::unwrap).collect();
    assert!(
        json.records().eq(expected_json
            .iter()
            .map(|r| (r.event_record_id, r.data.as_bytes())))
    );
    let expected_xml: Vec<_> = parser.records().map(Result::unwrap).collect();
    assert!(
        xml.records().eq(expected_xml
            .iter()
            .map(|r| (r.event_record_id, r.data.as_bytes())))
    );
}

#[test]
fn a_value_that_needs_more_bytes_than_it_has_fails_the_record() {
    // A UInt32 of two bytes would take two of the next value's.
    for rendered in render_everywhere(&value_then_uint32(0x08, &[1, 0])) {
        let err = rendered.unwrap_err();
        assert!(
            err.contains("buffer too small for template value")
                && err.contains("need 4 bytes, have 2"),
            "{err}"
        );
    }
}

#[test]
fn a_value_with_bytes_to_spare_leaves_the_next_where_it_is() {
    let (xml, json) = xml_and_json(&value_then_uint32(0x08, &[1, 0, 0, 0, 9, 9]));
    assert_eq!(xml, "<Event><A>1</A><B>7</B></Event>");
    assert_eq!(json, r#"{"Event":{"A":1,"B":7}}"#);
}

#[test]
fn a_value_with_no_bytes_is_no_value() {
    let (xml, json) = xml_and_json(&value_then_uint32(0x08, &[]));
    assert_eq!(xml, "<Event><A></A><B>7</B></Event>");
    assert_eq!(json, r#"{"Event":{"A":null,"B":7}}"#);
}

#[test]
fn a_string_array_ends_with_its_own_bytes() {
    // `a`, NUL, `b` and no NUL: the last string doesn't run on into the next value.
    let (xml, json) = xml_and_json(&value_then_uint32(0x81, &[b'a', 0, 0, 0, b'b', 0]));
    assert_eq!(xml, "<Event><A>a</A><A>b</A><B>7</B></Event>");
    assert_eq!(json, r#"{"Event":{"A":"a","A_1":"b","B":7}}"#);
}

#[test]
fn xml_has_no_character_it_does_not_allow_wherever_text_is() {
    for in_template in [true, false] {
        let evtx = event(in_template, |root, in_template| {
            root.open("A", in_template)
                .close_start()
                .cdata("a\u{1}b\u{ffff}c\td")
                .char_ref(0x41)
                .char_ref(0x1)
                .char_ref(0xffff)
                .char_ref(0xd800)
                .entity_ref("amp")
                .entity_ref("foo")
                .processing_instruction("p", "x?>y\u{2}z??>")
                .end_element();
        });
        let [xml, json, chunk_xml, chunk_json] = render_everywhere(&evtx).map(Result::unwrap);
        assert_eq!(chunk_xml.trim_end(), xml.trim_end());
        assert_eq!(chunk_json.trim_end(), json);
        assert!(
            xml.contains("<A><![CDATA[a_b_c\td]]>&#65;___&amp;&amp;foo;<?p x? >y_z?? >?></A>"),
            "{xml}"
        );
        // And it parses, to the text and the instruction a reader should see.
        let parsed = roxmltree::Document::parse(&xml).unwrap();
        let a = parsed.descendants().find(|n| n.has_tag_name("A")).unwrap();
        let text: String = a.children().filter_map(|n| n.text()).collect();
        assert_eq!(text, "a_b_c\tdA___&&foo;");
        let pi = a.children().find_map(|n| n.pi()).unwrap();
        assert_eq!((pi.target, pi.value), ("p", Some("x? >y_z?? >")));
        // JSON has escapes for every character, and U+FFFD for a surrogate.
        assert_eq!(
            json,
            "{\"Event\":{\"A\":\"a\\u0001b\u{ffff}c\\tdA\\u0001\u{ffff}\u{fffd}&&foo;\"}}"
        );
    }
}

#[test]
fn a_processing_instruction_named_xml_fails_the_record_in_xml() {
    for target in ["xml", "XmL"] {
        let evtx = event(true, |root, in_template| {
            root.open("A", in_template)
                .close_start()
                .processing_instruction(target, "version=\"1.0\"")
                .end_element();
        });
        let [xml, json, chunk_xml, chunk_json] = render_everywhere(&evtx);
        for xml in [xml, chunk_xml] {
            assert!(xml.unwrap_err().contains("which XML reserves"));
        }
        // JSON has no processing instructions.
        assert_eq!(chunk_json.unwrap().trim_end(), json.unwrap());
    }
}

#[test]
fn a_binxml_value_that_builds_nothing_is_null() {
    // A value of type BinXML that is only the end of its stream, or only fragment headers, is
    // nothing, as one with no bytes is. The compiled XML took it for an element and broke
    // the line for it: `<Outer>\n  </Outer>`, where the tree walker wrote `<Outer></Outer>`.
    let streams: [&[u8]; 6] = [
        &[],
        &[0x00],
        &[0x0f, 1, 1, 0],
        &[0x0f, 1, 1, 0, 0x00],
        &[0x0f, 1, 1, 0, 0x0f, 1, 1, 0],
        &[0x0f, 1, 1, 0, 0x0f, 1, 1, 0, 0x00],
    ];
    // One substitution to a template, so that the template is one the renderers compile.
    let shapes: [(&dyn Fn(&mut BinXml), &str, &str); 4] = [
        (
            &|outer| {
                outer
                    .open("Outer", true)
                    .close_start()
                    .substitution(0, 0x21);
            },
            "<Event>\n  <Outer></Outer>\n</Event>",
            r#"{"Event":{"Outer":null}}"#,
        ),
        (
            &|outer| {
                outer
                    .open("Outer", true)
                    .close_start()
                    .optional_substitution(0, 0x21);
            },
            "<Event>\n  <Outer></Outer>\n</Event>",
            r#"{"Event":{"Outer":null}}"#,
        ),
        // An element that depends on a NULL value is left out.
        (
            &|outer| {
                outer
                    .open_depending("Outer", 0)
                    .close_start()
                    .substitution(0, 0x21);
            },
            "<Event></Event>",
            r#"{"Event":null}"#,
        ),
        // So is one that only depends on it.
        (
            &|outer| {
                outer.open_depending("Outer", 0).close_start().text("x");
            },
            "<Event></Event>",
            r#"{"Event":null}"#,
        ),
    ];
    for stream in streams {
        for (shape, (outer, expected_xml, expected_json)) in shapes.iter().enumerate() {
            let evtx = synthetic_evtx(|record| {
                record.fragment_header();
                record.template_instance(
                    |root| {
                        root.open("Event", true).close_start();
                        outer(root);
                        root.end_element().end_element();
                    },
                    vec![value(0x21, |fragment| {
                        fragment.raw(stream);
                    })],
                );
                record.eof();
            });
            let at = format!("{stream:?} in shape {shape}");
            let [xml, json, chunk_xml, chunk_json] = render_everywhere(&evtx).map(Result::unwrap);
            assert_eq!(
                xml.split_once('\n').unwrap().1.trim_end(),
                *expected_xml,
                "{at}"
            );
            assert_eq!(chunk_xml.trim_end(), xml.trim_end(), "{at}");
            assert_eq!(json, *expected_json, "{at}");
            assert_eq!(chunk_json.trim_end(), json, "{at}");
        }
    }
}

#[test]
fn a_binxml_value_with_an_element_in_an_attribute_fails_the_record() {
    // An attribute can't hold an element. XML output failed the record; JSON output took the
    // value for nothing and wrote `"Outer":null`.
    for nested_instance in [false, true] {
        let evtx = synthetic_evtx(|record| {
            record.fragment_header();
            record.template_instance(
                |root| {
                    root.open("Event", true).close_start();
                    root.open_with_attributes("Outer", true)
                        .attribute("K")
                        .substitution(0, 0x21)
                        .close_start()
                        .end_element();
                    root.end_element();
                },
                vec![value(0x21, |fragment| {
                    fragment.fragment_header();
                    if nested_instance {
                        fragment.template_instance(
                            |inner| {
                                inner.open("In", true).close_empty();
                            },
                            vec![],
                        );
                    } else {
                        fragment.open("In", false).close_empty();
                    }
                    fragment.eof();
                })],
            );
            record.eof();
        });
        for (renderer, rendered) in render_everywhere(&evtx).into_iter().enumerate() {
            let at = format!("renderer {renderer}, nested instance: {nested_instance}");
            let err = rendered.expect_err(&at);
            assert!(
                err.contains("element node inside attribute value"),
                "{at}: {err}"
            );
        }
    }
}

/// A record whose template writes its first value, a string, and has a second value of type
/// BinXML that the template never uses.
fn unused_binxml_value(stream: impl Fn(&mut BinXml)) -> Vec<u8> {
    synthetic_evtx(|record| {
        record.fragment_header();
        record.template_instance(
            |root| {
                root.open("Event", true).close_start();
                root.open("A", true)
                    .close_start()
                    .substitution(0, 0x01)
                    .end_element();
                root.end_element();
            },
            vec![
                value(0x01, |text| {
                    text.raw(&[b'o', 0, b'k', 0]);
                }),
                value(0x21, |fragment| stream(fragment)),
            ],
        );
        record.eof();
    })
}

/// Every renderer fails the record, with one error.
fn fails_alike(evtx: &[u8]) {
    let [first, rest @ ..] = render_everywhere(evtx).map(Result::unwrap_err);
    for err in rest {
        assert_eq!(err, first);
    }
}

#[test]
fn a_binxml_value_the_template_does_not_use_is_still_read() {
    // The records API builds every BinXML value, so one that can't be read fails the record.
    // The chunk renderer read only the values its template writes, and rendered the record.
    let bad: [&[u8]; 3] = [
        // An element whose name is out of the chunk.
        &[
            0x0f, 1, 1, 0, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ],
        // A template instance that is cut off.
        &[0x0f, 1, 1, 0, 0x0c, 0x01],
        // An element that is cut off.
        &[0x01, 0xff],
    ];
    for stream in bad {
        let evtx = unused_binxml_value(|fragment| {
            fragment.raw(stream);
        });
        fails_alike(&evtx);
    }

    // Nor did it read one in an element it left out, here for the NULL the element depends on.
    let evtx = synthetic_evtx(|record| {
        record.fragment_header();
        record.template_instance(
            |root| {
                root.open("Event", true).close_start();
                root.open_depending("Outer", 0)
                    .close_start()
                    .substitution(1, 0x21)
                    .end_element();
                root.end_element();
            },
            vec![
                value(0x00, |_| {}),
                value(0x21, |fragment| {
                    fragment.raw(bad[0]);
                }),
            ],
        );
        record.eof();
    });
    fails_alike(&evtx);

    // One that can be read changes nothing.
    let evtx = unused_binxml_value(|fragment| {
        fragment.fragment_header();
        fragment.open("In", false).close_empty();
        fragment.eof();
    });
    let (xml, json) = xml_and_json(&evtx);
    assert_eq!(xml, "<Event><A>ok</A></Event>");
    assert_eq!(json, r#"{"Event":{"A":"ok"}}"#);
}

/// `<Event><System><tag>%0</tag><B N="%1"/><C>%2</C><G>%3</G></System>%4</Event>`: a UInt32,
/// a UInt8 attribute, a UInt64 element left out when its value is NULL and a GUID, then the
/// event's payload. `tag` makes another template with the same values, and tag `W` wraps the
/// payload in `<Payload>%4</Payload>`.
fn system_template(root: &mut BinXml, tag: &str) {
    root.open("Event", true).close_start();
    root.open("System", true).close_start();
    root.open(tag, true)
        .close_start()
        .substitution(0, 0x08)
        .end_element();
    (root.open_with_attributes("B", true).attribute("N"))
        .substitution(1, 0x04)
        .close_empty();
    root.open_depending("C", 2)
        .close_start()
        .substitution(2, 0x0a)
        .end_element();
    root.open("G", true)
        .close_start()
        .substitution(3, 0x0f)
        .end_element();
    root.end_element();
    if tag == "W" {
        root.open("Payload", true).close_start();
    }
    root.optional_substitution(4, 0x21);
    if tag == "W" {
        root.end_element();
    }
    root.end_element();
}

#[derive(Clone, Copy)]
enum Payload {
    /// An instance of the record's own template, with this UInt32 and no payload.
    Nested(u32),
    Empty,
    /// An element written without a template.
    Plain,
}

/// The values of a `system_template` instance. `t: None` is a UInt32 of two bytes, which fails
/// the record. `c: None` is NULL.
fn system_values(
    t: Option<u32>,
    n: u8,
    c: Option<u64>,
    g: u8,
    payload: Payload,
) -> Vec<Value<'static>> {
    vec![
        value(0x08, move |v| {
            match t {
                Some(t) => v.raw(&t.to_le_bytes()),
                None => v.raw(&[1, 2]),
            };
        }),
        value(0x04, move |v| {
            v.raw(&[n]);
        }),
        match c {
            Some(c) => value(0x0a, move |v| {
                v.raw(&c.to_le_bytes());
            }),
            None => value(0x00, |_| {}),
        },
        value(0x0f, move |v| {
            v.raw(&[g; 16]);
        }),
        match payload {
            Payload::Nested(t) => value(0x21, move |fragment| {
                let values = system_values(Some(t), 1, Some(1), 0, Payload::Empty);
                fragment.fragment_header().template_ref(values).eof();
            }),
            Payload::Empty => value(0x21, |_| {}),
            Payload::Plain => value(0x21, |fragment| {
                fragment
                    .fragment_header()
                    .text_element("Note", "text")
                    .eof();
            }),
        },
    ]
}

/// Each record of `evtx` under `settings`, in XML and in JSON, as the decoded records render
/// it. The record iterators and the chunk renderer, which render a record's start from the
/// record before when they can, must render the same.
fn rendered_alike(
    evtx: &[u8],
    settings: fn() -> evtx::ParserSettings,
) -> [Vec<Result<String, String>>; 2] {
    let parser = || {
        evtx::EvtxParser::from_buffer(evtx.to_vec())
            .unwrap()
            .with_configuration(settings().num_threads(1))
    };
    let text = |record: evtx::err::Result<evtx::SerializedEvtxRecord<String>>| {
        record.map(|r| r.data).map_err(|err| causes(&err))
    };
    [false, true].map(|json| {
        let decoded: Vec<_> = parser()
            .serialized_records(move |r| {
                r.and_then(|r| if json { r.into_json() } else { r.into_xml() })
            })
            .map(text)
            .collect();
        let mut records = parser();
        let iterated: Vec<_> = if json {
            records.records_json().map(text).collect()
        } else {
            records.records().map(text).collect()
        };
        assert_eq!(iterated, decoded, "json: {json}");

        let mut chunks = parser();
        let chunks: Vec<_> = if json {
            chunks.chunks_json_bytes(false).collect()
        } else {
            chunks.chunks_xml_bytes(false).collect()
        };
        let mut rendered = Vec::new();
        for chunk in &chunks {
            // The bytes of each record that rendered, in order; a failed item takes none.
            let mut records = chunk.records();
            for item in &chunk.items {
                rendered.push(match item {
                    evtx::RenderedChunkItem::Record { .. } => {
                        let (_, record) = records.next().unwrap();
                        Some(String::from_utf8(record.to_vec()).unwrap())
                    }
                    evtx::RenderedChunkItem::Failed(_) => None,
                });
            }
            assert!(records.next().is_none());
        }
        let expected: Vec<_> = decoded.iter().map(|r| r.as_ref().ok().cloned()).collect();
        assert_eq!(rendered, expected, "json: {json}");
        decoded
    })
}

#[test]
fn records_that_repeat_their_system_element_render_as_decoded() {
    use Payload::*;
    // (template, T, N, C, G, payload), each record after the one above. The renderers take a
    // record's start from the record before when both have the same template and descriptors
    // and a payload element.
    let records = [
        ("T", Some(1), 7, Some(100), 1, Nested(1)),
        ("T", Some(2), 7, Some(100), 1, Nested(2)),
        ("T", Some(3), 7, Some(100), 1, Nested(3)), // T changes at the same length
        ("T", Some(12345), 200, Some(100), 1, Nested(4)), // T and N change length
        ("T", Some(12345), 200, Some(101), 2, Nested(5)), // C and G change
        ("T", Some(9), 0, None, 2, Nested(6)),      // C is NULL: other descriptors
        ("T", Some(8), 0, None, 2, Nested(7)),
        ("T", Some(7), 0, None, 2, Nested(8)),
        ("T", Some(6), 0, Some(1), 2, Empty), // no payload
        ("T", Some(5), 0, Some(1), 2, Nested(9)),
        ("T", Some(5), 0, Some(1), 2, Nested(10)),
        ("T", Some(5), 0, Some(1), 2, Nested(11)),
        ("T", Some(5), 0, Some(1), 2, Plain), // a payload with no template
        ("T", Some(5), 0, Some(1), 2, Nested(12)),
        ("T", None, 0, Some(1), 2, Nested(13)), // fails
        ("T", Some(4), 0, Some(1), 2, Nested(14)),
        ("T", Some(4), 0, Some(1), 2, Nested(15)),
        ("D", Some(4), 0, Some(1), 2, Nested(16)), // another template, the same descriptors
        ("D", Some(4), 0, Some(1), 2, Nested(17)),
        ("D", Some(1000000), 3, Some(1), 3, Nested(18)),
        ("D", Some(2), 3, Some(1), 3, Nested(19)),
        ("W", Some(4), 0, Some(1), 3, Nested(20)), // the payload in an element
        ("W", Some(4), 0, Some(1), 3, Nested(21)),
        ("W", Some(5), 0, Some(1), 3, Nested(22)),
        ("W", Some(70000), 9, Some(1), 4, Nested(23)), // T and N change length, G changes
        ("W", Some(70000), 9, Some(1), 4, Empty),
        ("W", Some(6), 9, Some(1), 4, Nested(24)),
        ("W", Some(7), 9, Some(1), 4, Nested(25)),
        ("W", Some(8), 9, None, 4, Nested(26)),
        ("W", Some(9), 9, None, 4, Nested(27)),
        ("W", Some(10), 9, None, 4, Plain), // a payload with no template
        ("W", Some(11), 9, None, 4, Nested(28)),
        ("W", Some(12), 9, None, 4, Nested(29)),
    ];
    let evtx = synthetic_evtx_records(records.len(), |i, record| {
        let (tag, t, n, c, g, payload) = records[i];
        let values = system_values(t, n, c, g, payload);
        record.fragment_header();
        if i == 0 || records[i - 1].0 != tag {
            record.template_instance(|root| system_template(root, tag), values);
        } else {
            record.template_ref(values);
        }
        record.eof();
    });
    let [[_, json], ..] = SETTINGS.map(|settings| {
        let rendered = rendered_alike(&evtx, settings);
        for rendered in &rendered {
            let failed: Vec<_> = (rendered.iter().enumerate())
                .filter_map(|(i, r)| r.is_err().then_some(i))
                .collect();
            assert_eq!(failed, [14]);
        }
        rendered
    });
    let json: Vec<_> = json.into_iter().map(Result::unwrap_or_default).collect();
    assert!(json[3].contains(r#""T":12345"#), "{}", json[3]);
    assert!(json[19].contains(r#""D":1000000"#), "{}", json[19]);
    assert_eq!(json[8].matches("System").count(), 1, "{}", json[8]);
    assert!(json[24].contains(r#""W":70000"#), "{}", json[24]);
    assert!(json[24].contains(r#""Payload":{"Event""#), "{}", json[24]);
}

/// The settings that the crafted multi-record tests render under.
const SETTINGS: [fn() -> evtx::ParserSettings; 3] = [
    evtx::ParserSettings::new,
    || evtx::ParserSettings::new().indent(false),
    || evtx::ParserSettings::new().separate_json_attributes(true),
];

/// `<Event><System><S>%0</S><A>%1</A><C>%2</C><X N="%3"/></System>%4</Event>`: a SID, a
/// UInt32, a UInt64 and a UInt8 that is the last value before the event's payload.
fn sid_template(root: &mut BinXml) {
    root.open("Event", true).close_start();
    root.open("System", true).close_start();
    for (i, (tag, ty)) in [("S", 0x13), ("A", 0x08), ("C", 0x0a)]
        .into_iter()
        .enumerate()
    {
        root.open(tag, true)
            .close_start()
            .substitution(i as u16, ty)
            .end_element();
    }
    (root.open_with_attributes("X", true).attribute("N"))
        .substitution(3, 0x04)
        .close_empty();
    root.end_element();
    root.optional_substitution(4, 0x21);
    root.end_element();
}

/// The values of a `sid_template` instance: a SID `S-1-5-` with sub-authorities `subs`, then
/// `a`, `c` and `n`. With `nested`, the payload is another instance with no payload.
fn sid_values(subs: &[u32], a: u32, c: u64, n: u8, nested: bool) -> Vec<Value<'static>> {
    let mut sid = vec![1, subs.len() as u8, 0, 0, 0, 0, 0, 5];
    sid.extend(subs.iter().flat_map(|s| s.to_le_bytes()));
    vec![
        value(0x13, move |v| {
            v.raw(&sid);
        }),
        value(0x08, move |v| {
            v.raw(&a.to_le_bytes());
        }),
        value(0x0a, move |v| {
            v.raw(&c.to_le_bytes());
        }),
        value(0x04, move |v| {
            v.raw(&[n]);
        }),
        if nested {
            value(0x21, |fragment| {
                let values = sid_values(&[18], 1, 1, 1, false);
                fragment.fragment_header().template_ref(values).eof();
            })
        } else {
            value(0x21, |_| {})
        },
    ]
}

/// SIDs and a short value at the end of the values change, change their text's length and stay
/// after each change, and the records render as decoded.
#[test]
fn records_that_repeat_sids_and_trailing_values_render_as_decoded() {
    // (SID sub-authorities, A, C, N), each record after the one above.
    let records: [(&[u32], u32, u64, u8); 10] = [
        (&[18], 1, 1, 7),
        (&[18], 1, 1, 7),
        (&[1000], 1, 1, 7),      // the SID changes and its text grows
        (&[1000], 1, 1, 7),      // and stays
        (&[18], 123456, 1, 200), // A and the last value change length
        (&[18], 123456, 1, 200), // and stay
        (&[18], 2, 5, 9),        // and change back
        (&[21, 7, 8], 2, 5, 9),  // a wider SID: other descriptors
        (&[21, 7, 9], 2, 5, 9),  // its last sub-authority changes
        (&[21, 7, 9], 3, 5, 9),
    ];
    let evtx = synthetic_evtx_records(records.len(), |i, record| {
        let (subs, a, c, n) = records[i];
        let values = sid_values(subs, a, c, n, true);
        record.fragment_header();
        if i == 0 {
            record.template_instance(sid_template, values);
        } else {
            record.template_ref(values);
        }
        record.eof();
    });
    let [[xml, _], ..] = SETTINGS.map(|settings| {
        let rendered = rendered_alike(&evtx, settings);
        for rendered in &rendered {
            assert!(rendered.iter().all(Result::is_ok), "{rendered:?}");
        }
        rendered
    });
    let xml: Vec<_> = xml.into_iter().map(Result::unwrap).collect();
    for (i, expected) in [
        (3, "<S>S-1-5-1000</S>"),
        (5, "<A>123456</A>"),
        (5, r#"N="200""#),
        (6, r#"N="9""#),
        (8, "<S>S-1-5-21-7-9</S>"),
        (9, "<A>3</A>"),
    ] {
        assert!(xml[i].contains(expected), "{i}: {}", xml[i]);
    }
}

/// A nested template's root is numbered when a member before it has its name, whether that
/// is the first of them or the last, and not otherwise.
#[test]
fn a_nested_root_with_the_name_of_a_member_is_numbered() {
    for (name, key) in [("A", "A_1"), ("B", "B_1"), ("C", "C")] {
        let nested = |values: &mut BinXml| {
            values
                .fragment_header()
                .template_instance(|root| el(root, true, name, "nested"), vec![])
                .eof();
        };
        let evtx = synthetic_evtx(|record| {
            record
                .fragment_header()
                .template_instance(
                    |root| {
                        root.open("Event", true).close_start();
                        el(root, true, "A", "a");
                        el(root, true, "B", "b");
                        root.substitution(0, 0x21).end_element();
                    },
                    vec![value(0x21, nested)],
                )
                .eof();
        });
        let [_, json, _, chunk_json] = render_everywhere(&evtx).map(Result::unwrap);
        let expected = format!(r#"{{"Event":{{"A":"a","B":"b","{key}":"nested"}}}}"#);
        assert_eq!(chunk_json.trim_end(), expected);
        assert_eq!(json.trim_end(), expected);
    }
}
