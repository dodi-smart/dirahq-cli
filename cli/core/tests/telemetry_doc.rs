//! `docs/TELEMETRY.md` tells people exactly what is sent, so it is compared with
//! the schema of the request (DIRASH-0097).

use dira_contract::analytics::AnalyticsRequest;
use serde_json::Value;
use std::collections::BTreeSet;

const DOC: &str = include_str!("../../../docs/TELEMETRY.md");

/// Every field of `schema`, as `a.b` and `a[].b`.
fn fields(root: &Value, schema: &Value, at: &str, out: &mut BTreeSet<String>) {
    let schema = match schema["$ref"].as_str() {
        Some(r) => root.pointer(r.trim_start_matches('#')).unwrap(),
        None => schema,
    };
    if let Some(items) = schema.get("items") {
        return fields(root, items, &format!("{at}[]"), out);
    }
    let variants = schema["oneOf"].as_array().into_iter().flatten();
    let objects: Vec<&Value> = std::iter::once(schema)
        .chain(variants)
        .filter(|s| s["properties"].is_object())
        .collect();
    if objects.is_empty() {
        out.insert(at.to_string());
    }
    for object in objects {
        for (name, field) in object["properties"].as_object().unwrap() {
            let at = if at.is_empty() {
                name.clone()
            } else {
                format!("{at}.{name}")
            };
            fields(root, field, &at, out);
        }
    }
}

/// The words in backticks.
fn quoted(text: &str) -> BTreeSet<String> {
    let words = text.split('`').skip(1).step_by(2);
    words.map(str::to_string).collect()
}

#[test]
fn the_document_lists_every_field_that_is_sent_and_no_other() {
    let schema = serde_json::to_value(schemars::schema_for!(AnalyticsRequest)).unwrap();
    let mut sent = BTreeSet::new();
    fields(&schema, &schema, "", &mut sent);
    let listed: BTreeSet<String> = DOC
        .lines()
        .filter_map(|l| l.strip_prefix("| `"))
        .map(|l| l.split('`').next().unwrap().to_string())
        .collect();
    assert_eq!(listed, sent);
}

#[test]
fn the_document_lists_every_command_that_counts_and_no_other() {
    let schema = serde_json::to_value(schemars::schema_for!(AnalyticsRequest)).unwrap();
    let sent: BTreeSet<String> = schema["$defs"]["AnalyticsCommand"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let (_, rest) = DOC.split_once("The commands: ").unwrap();
    assert_eq!(quoted(rest.split("\n\n").next().unwrap()), sent);
}

/// The ways out it names are the ones the code reads.
#[test]
fn the_document_names_the_opt_outs_the_code_reads() {
    use dira_core::analytics::{ENV_DO_NOT_TRACK, ENV_ENABLED, NOTICE};
    for word in [ENV_ENABLED, ENV_DO_NOT_TRACK, "analytics.enabled off"] {
        assert!(DOC.contains(word), "{word}");
    }
    assert!(NOTICE.contains("analytics.enabled off") && NOTICE.contains(ENV_DO_NOT_TRACK));
}
