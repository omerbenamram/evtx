use anyhow::{Context, Result, bail, format_err};
use clap::{Arg, ArgMatches, Command};
use evtx::wevt_templates::manifest::CrimManifest;
use evtx::wevt_templates::{normalize_guid, render_template_definition_to_xml_with_values};
use evtx::{EvtxParser, ParserSettings, binxml::value_variant::BinXmlValue};
use indoc::indoc;
use serde_json::Value as JsonValue;
use std::fs;
use std::path::{Path, PathBuf};

use super::refuse_input_as_output;

pub fn command() -> Command {
    Command::new("apply-wevt-cache")
        .about("Render a WEVT template using an offline cache + substitution values")
        .long_about(indoc!(r#"
            Render a WEVT template using an offline cache + substitution values.

            Inputs:
            - A cache file (`.wevtcache`) produced by `extract-wevt-templates`.
            - A template selector: either --template-guid, or (provider_guid,event_id,version).
            - Substitution values: either extracted from an EVTX record (--evtx + --record-id),
              or provided as a JSON array (--substitutions / --substitutions-file).
        "#))
        .arg(
            Arg::new("cache")
                .long("cache")
                .required(true)
                .value_name("PATH")
                .help("Path to cache file (`.wevtcache`)."),
        )
        .arg(
            Arg::new("template-guid")
                .long("template-guid")
                .value_name("GUID")
                .help("Template GUID to render."),
        )
        .arg(
            Arg::new("provider-guid")
                .long("provider-guid")
                .value_name("GUID")
                .help("Provider GUID (used to resolve template GUID via the cache index)."),
        )
        .arg(
            Arg::new("event-id")
                .long("event-id")
                .value_parser(clap::value_parser!(u16).range(0..))
                .value_name("ID")
                .help("Event ID (used to resolve template GUID via the cache index)."),
        )
        .arg(
            Arg::new("version")
                .long("version")
                .value_parser(clap::value_parser!(u8).range(0..))
                .value_name("V")
                .help("Event version (used to resolve template GUID via the cache index)."),
        )
        .arg(
            Arg::new("evtx")
                .long("evtx")
                .value_name("PATH")
                .help("EVTX file to extract substitution values from (TemplateInstance)."),
        )
        .arg(
            Arg::new("record-id")
                .long("record-id")
                .value_parser(clap::value_parser!(u64).range(0..))
                .value_name("ID")
                .help("Event record id to extract substitution values from."),
        )
        .arg(
            Arg::new("template-instance-index")
                .long("template-instance-index")
                .value_parser(clap::value_parser!(usize))
                .value_name("N")
                .help("Which of the record's template instances to take the values from, counted from 0 in document order (0 is the one that fills in System). Default: the instance of the template being rendered when the record has one with its GUID, otherwise the second instance (the provider's own template in a Windows event)."),
        )
        .arg(
            Arg::new("substitutions")
                .long("substitutions")
                .value_name("JSON")
                .help("Substitution values as a JSON array (strings/numbers)."),
        )
        .arg(
            Arg::new("substitutions-file")
                .long("substitutions-file")
                .value_name("PATH")
                .help("Path to a JSON file containing a substitution values array."),
        )
        .arg(
            Arg::new("output")
                .long("output")
                .short('o')
                .value_name("PATH")
                .help("Write rendered XML to this path (default: stdout)."),
        )
}

fn load_crim_blobs(path: &Path) -> Result<Vec<Vec<u8>>> {
    let mut crim_blobs = Vec::new();
    evtx::wevt_templates::wevtcache::for_each_crim_blob(path, |bytes| {
        crim_blobs.push(bytes);
        Ok(())
    })?;
    Ok(crim_blobs)
}

fn values_from_json_array<'a>(
    v: &JsonValue,
    bump: &'a bumpalo::Bump,
) -> Result<Vec<BinXmlValue<'a>>> {
    let Some(arr) = v.as_array() else {
        bail!("substitutions JSON must be an array");
    };
    Ok(arr
        .iter()
        .map(|v| match v {
            JsonValue::Null => BinXmlValue::NullType,
            JsonValue::Bool(b) => BinXmlValue::BoolType(*b),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    BinXmlValue::Int64Type(i)
                } else if let Some(u) = n.as_u64() {
                    BinXmlValue::UInt64Type(u)
                } else if let Some(f) = n.as_f64() {
                    BinXmlValue::Real64Type(f)
                } else {
                    BinXmlValue::NullType
                }
            }
            JsonValue::String(s) => BinXmlValue::AnsiStringType(bump.alloc_str(s)),
            other => BinXmlValue::AnsiStringType(bump.alloc_str(&other.to_string())),
        })
        .collect::<Vec<_>>())
}

pub fn run(matches: &ArgMatches) -> Result<()> {
    let output = matches.get_one::<String>("output");
    if let Some(output) = output {
        let inputs = ["cache", "evtx", "substitutions-file"]
            .into_iter()
            .filter_map(|option| matches.get_one::<String>(option))
            .map(Path::new);
        refuse_input_as_output(Path::new(output), inputs)?;
    }

    let cache_path = PathBuf::from(matches.get_one::<String>("cache").expect("required"));
    let crim_blobs = load_crim_blobs(&cache_path)?;
    let manifests = crim_blobs
        .iter()
        .map(|bytes| CrimManifest::parse(bytes).context("failed to parse CRIM/WEVT blob"))
        .collect::<Result<Vec<_>>>()?;

    // Build (provider_guid,event_id,version) -> template_guid mapping.
    let mut event_to_template_guid = std::collections::HashMap::new();
    for provider in manifests.iter().flat_map(|m| &m.providers) {
        let provider_guid = normalize_guid(&provider.guid.to_string());
        if let Some(evnt) = provider.wevt.elements.events.as_ref() {
            for ev in &evnt.events {
                let Some(off) = ev.template_offset else {
                    continue;
                };
                let Some(tpl) = provider.template_by_offset(off) else {
                    continue;
                };
                event_to_template_guid.insert(
                    (provider_guid.clone(), ev.identifier, ev.version),
                    normalize_guid(&tpl.guid.to_string()),
                );
            }
        }
    }

    // Resolve substitutions.
    let template_instance_index = matches.get_one::<usize>("template-instance-index").copied();

    let evtx_subs = matches
        .get_one::<String>("evtx")
        .map(PathBuf::from)
        .zip(matches.get_one::<u64>("record-id").copied());

    let json_subs = if evtx_subs.is_some() {
        None
    } else if let Some(s) = matches.get_one::<String>("substitutions") {
        Some(
            serde_json::from_str::<JsonValue>(s)
                .context("failed to parse --substitutions as JSON")?,
        )
    } else if let Some(p) = matches.get_one::<String>("substitutions-file") {
        let text = fs::read_to_string(p)
            .with_context(|| format!("failed to read substitutions file `{p}`"))?;
        Some(
            serde_json::from_str::<JsonValue>(&text)
                .context("failed to parse substitutions file as JSON")?,
        )
    } else {
        None
    };

    if evtx_subs.is_none() && json_subs.is_none() {
        bail!(
            "Must provide substitutions via --evtx+--record-id or --substitutions/--substitutions-file"
        );
    }

    // Resolve template guid.
    let template_guid = if let Some(g) = matches.get_one::<String>("template-guid") {
        normalize_guid(g)
    } else if let (Some(provider_guid), Some(event_id), Some(version)) = (
        matches.get_one::<String>("provider-guid"),
        matches.get_one::<u16>("event-id").copied(),
        matches.get_one::<u8>("version").copied(),
    ) {
        let key = (normalize_guid(provider_guid), event_id, version);
        event_to_template_guid
            .get(&key)
            .cloned()
            .ok_or_else(|| {
                format_err!(
                    "no template_guid found in cache index for provider_guid={provider_guid} event_id={event_id} version={version}"
                )
            })?
    } else {
        bail!("Must provide either --template-guid or (--provider-guid, --event-id, --version)");
    };

    // Locate the template definition in one of the CRIM blobs.
    let tpl = manifests
        .iter()
        .flat_map(|m| m.templates())
        .find(|tpl| normalize_guid(&tpl.guid.to_string()) == template_guid)
        .ok_or_else(|| {
            format_err!(
                "template GUID `{}` not found in cache `{}`",
                template_guid,
                cache_path.display()
            )
        })?;

    let xml = if let Some((evtx_path, record_id)) = evtx_subs {
        'found: {
            let settings = ParserSettings::default();
            let mut parser = EvtxParser::from_path(&evtx_path)
                .with_context(|| format!("Failed to open evtx file at: {}", evtx_path.display()))?
                .with_configuration(settings.clone());

            for chunk_res in parser.chunks() {
                let mut chunk_data = chunk_res?;
                let mut chunk = chunk_data.parse(std::sync::Arc::new(settings.clone()))?;
                for record_res in chunk.iter() {
                    let record = record_res?;
                    if record.event_record_id != record_id {
                        continue;
                    }

                    let instances = record.template_instances()?;
                    let instance = match template_instance_index {
                        Some(index) => instances.get(index).ok_or_else(|| {
                            format_err!(
                                "record {} has no TemplateInstance at index {} (it has {})",
                                record.event_record_id,
                                index,
                                instances.len()
                            )
                        })?,
                        // The log's copy of a template often has another GUID than the
                        // manifest's (they come from different builds), so the GUID picks
                        // the instance only when it can. Otherwise it is the second one: in
                        // a Windows event the first fills in `System`, and the second is the
                        // provider's own template.
                        None => {
                            let same_template = instances.iter().position(|instance| {
                                instance.template_guid.as_ref().is_some_and(|guid| {
                                    normalize_guid(&guid.to_string()) == template_guid
                                })
                            });
                            let index = same_template.unwrap_or(usize::from(instances.len() > 1));
                            let instance = instances.get(index).ok_or_else(|| {
                                format_err!(
                                    "record {} has no TemplateInstance",
                                    record.event_record_id
                                )
                            })?;
                            if same_template.is_none() {
                                eprintln!(
                                    "note: record {} has no instance of template {}; using the values of instance {} of {} (--template-instance-index picks another)",
                                    record.event_record_id,
                                    template_guid,
                                    index,
                                    instances.len()
                                );
                            }
                            instance
                        }
                    };
                    break 'found render_template_definition_to_xml_with_values(
                        tpl,
                        &instance.values,
                        encoding_rs::WINDOWS_1252,
                        &record.chunk.arena,
                    )?;
                }
            }

            bail!("record_id {record_id} not found in {}", evtx_path.display());
        }
    } else {
        let json = json_subs.expect("checked above");
        let bump = bumpalo::Bump::new();
        let values = values_from_json_array(&json, &bump)?;
        render_template_definition_to_xml_with_values(
            tpl,
            &values,
            encoding_rs::WINDOWS_1252,
            &bump,
        )?
    };

    if let Some(out_path) = output {
        fs::write(out_path, xml.as_bytes())
            .with_context(|| format!("failed to write output `{out_path}`"))?;
    } else {
        // Not `print!`, which panics once a reader closes the pipe.
        let mut out = std::io::stdout().lock();
        std::io::Write::write_all(&mut out, xml.as_bytes())?;
        std::io::Write::flush(&mut out)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_guid_strips_braces_and_is_case_insensitive() {
        let braced = "{12345678-1234-1234-1234-123456789ABC}";
        let unbraced = "12345678-1234-1234-1234-123456789abc";

        assert_eq!(normalize_guid(braced), unbraced);
        assert_eq!(normalize_guid(unbraced), unbraced);
    }
}
