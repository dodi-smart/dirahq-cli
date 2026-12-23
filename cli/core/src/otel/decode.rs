//! OTLP request body → the few fields dira reads.
//!
//! Only attributes named in [`KEPT`] leave the request buffer. Everything else
//! (prompts, tool input, email, account and organization ids, and any attribute
//! a later harness version adds) is skipped where it lies.

use super::pb::{Fields, Malformed, Value};
use super::Signal;
use serde::de::{Deserializer, Error as _, SeqAccess, Visitor};
use serde::Deserialize;
use std::borrow::Cow;
use std::cell::Cell;

/// `service.name` of the harnesses dira accepts telemetry from.
pub const SERVICES: &[&str] = &["claude-code", "claude-code-desktop"];

/// Every attribute dira reads. Adding one is a decision (DIRASH-0090).
pub const KEPT: &[&str] = &[
    "attempt",
    "cache_creation_1h_tokens",
    "cache_creation_tokens",
    "cache_read_tokens",
    "canonical_model",
    "client_request_id",
    "cost_usd",
    "cost_usd_micros",
    "decision",
    "decision_source",
    "duration_ms",
    "event.name",
    "event.sequence",
    "input_tokens",
    "model",
    "output_tokens",
    "prompt.id",
    "query_source",
    "request_id",
    "request_status",
    "session.id",
    "source",
    "speed",
    "status_code",
    "success",
    "tool_name",
    "tool_use_id",
    "type",
];

/// No kept attribute is longer than this. A longer one is dropped, not cut.
const MAX_TEXT: usize = 200;

/// Resources, scopes, records, points and attributes in one request, together.
/// Claude Code sends at most 512 records, near 20,000 in all.
pub const MAX_ELEMENTS: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Malformed,
    TooMany,
}

impl From<Malformed> for DecodeError {
    fn from(_: Malformed) -> Self {
        DecodeError::Malformed
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    Text(String),
    Int(i64),
    Double(f64),
    Bool(bool),
}

/// The kept attributes of one record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attrs(Vec<(&'static str, Scalar)>);

impl Attrs {
    fn push(&mut self, key: &str, value: Option<Scalar>) {
        let Ok(i) = KEPT.binary_search(&key) else {
            return;
        };
        if let Some(v) = value {
            self.0.push((KEPT[i], v));
        }
    }

    pub fn get(&self, key: &str) -> Option<&Scalar> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Scalar::Text(s) => Some(s),
            _ => None,
        }
    }

    /// A number, however it was written: Claude Code sends some as strings.
    pub fn float(&self, key: &str) -> Option<f64> {
        let v = match self.get(key)? {
            Scalar::Int(n) => *n as f64,
            Scalar::Double(v) => *v,
            Scalar::Text(s) => s.trim().parse().ok()?,
            Scalar::Bool(_) => return None,
        };
        v.is_finite().then_some(v)
    }

    /// A count. Negative and absurd values are not counts.
    pub fn count(&self, key: &str) -> Option<i64> {
        let v = self.float(key)?;
        (0.0..=1e15).contains(&v).then_some(v as i64)
    }

    pub fn truthy(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            Scalar::Bool(b) => Some(*b),
            Scalar::Text(s) if s == "true" => Some(true),
            Scalar::Text(s) if s == "false" => Some(false),
            _ => None,
        }
    }
}

/// One log record or one metric data point.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Record {
    pub time_ns: u64,
    pub start_ns: u64,
    pub attrs: Attrs,
    /// Metrics only: the instrument's name and the point's value.
    pub metric: String,
    pub value: f64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Decoded {
    pub records: Vec<Record>,
    /// Resources from a service dira does not accept. Their records are not read.
    pub foreign_resources: usize,
    /// Resources from a service it does.
    pub known_resources: usize,
    /// Points that are not delta sums. A cumulative total cannot be added up.
    pub not_delta: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Protobuf,
    Json,
}

pub fn decode(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<Decoded, DecodeError> {
    LEFT.set(MAX_ELEMENTS);
    match encoding {
        Encoding::Protobuf => from_protobuf(signal, body),
        Encoding::Json => from_json(signal, body),
    }
}

thread_local! {
    /// What is left of [`MAX_ELEMENTS`] for the request this thread is decoding.
    /// Serde gives a list element no other way to reach a shared count.
    static LEFT: Cell<usize> = const { Cell::new(0) };
}

fn spend() -> Result<(), DecodeError> {
    let left = LEFT.get().checked_sub(1).ok_or(DecodeError::TooMany)?;
    LEFT.set(left);
    Ok(())
}

// --- protobuf -----------------------------------------------------------------

/// The sub-messages in field `number` of `message`.
fn each<'a>(
    message: &'a [u8],
    number: u32,
    mut f: impl FnMut(&'a [u8]) -> Result<(), DecodeError>,
) -> Result<(), DecodeError> {
    for field in Fields::new(message) {
        let (n, v) = field?;
        if n == number {
            spend()?;
            f(v.bytes()?)?;
        }
    }
    Ok(())
}

/// A `KeyValue`, given to `f` as key and scalar. Lists, maps and bytes are `None`.
fn key_value(kv: &[u8]) -> Result<(&str, Option<Scalar>), DecodeError> {
    let (mut key, mut value) = ("", None);
    for field in Fields::new(kv) {
        match field? {
            (1, v) => key = v.text()?,
            (2, v) => value = Some(v.bytes()?),
            _ => {}
        }
    }
    let mut scalar = None;
    // Every value is walked, kept or not, so a damaged body is refused whole.
    for field in Fields::new(value.unwrap_or_default()) {
        scalar = match field? {
            (1, v) => {
                let s = v.text()?;
                (s.len() <= MAX_TEXT).then(|| Scalar::Text(s.to_string()))
            }
            (2, v) => Some(Scalar::Bool(v.varint()? != 0)),
            (3, v) => Some(Scalar::Int(v.varint()? as i64)),
            (4, v) => Some(Scalar::Double(f64::from_bits(v.fixed64()?))),
            _ => None,
        };
    }
    Ok((key, scalar))
}

fn is_known_service(resource: &[u8]) -> Result<bool, DecodeError> {
    let mut known = false;
    each(resource, 1, |kv| {
        if let ("service.name", Some(Scalar::Text(s))) = key_value(kv)? {
            known = SERVICES.contains(&s.as_str());
        }
        Ok(())
    })?;
    Ok(known)
}

fn from_protobuf(signal: Signal, body: &[u8]) -> Result<Decoded, DecodeError> {
    let mut out = Decoded::default();
    each(body, 1, |per_resource| {
        // The resource may follow its records on the wire.
        let mut known = false;
        each(per_resource, 1, |r| {
            known |= is_known_service(r)?;
            Ok(())
        })?;
        if !known {
            out.foreign_resources += 1;
            return Ok(());
        }
        out.known_resources += 1;
        match signal {
            Signal::Logs => each(per_resource, 2, |scope| {
                each(scope, 2, |r| {
                    out.records.push(log_record(r)?);
                    Ok(())
                })
            }),
            Signal::Metrics => each(per_resource, 2, |scope| {
                each(scope, 2, |m| metric(m, &mut out))
            }),
            Signal::Traces => Ok(()),
        }
    })?;
    Ok(out)
}

fn log_record(message: &[u8]) -> Result<Record, DecodeError> {
    let mut r = Record::default();
    for field in Fields::new(message) {
        match field? {
            (1, v) => r.time_ns = v.fixed64()?,
            (11, v) if r.time_ns == 0 => r.time_ns = v.fixed64()?,
            (6, v) => attribute(v, &mut r.attrs)?,
            _ => {}
        }
    }
    Ok(r)
}

fn attribute(v: Value<'_>, attrs: &mut Attrs) -> Result<(), DecodeError> {
    spend()?;
    let (key, value) = key_value(v.bytes()?)?;
    attrs.push(key, value);
    Ok(())
}

fn metric(message: &[u8], out: &mut Decoded) -> Result<(), DecodeError> {
    let (mut name, mut sum) = ("", None);
    for field in Fields::new(message) {
        match field? {
            (1, v) => name = v.text()?,
            (7, v) => sum = Some(v.bytes()?),
            _ => {}
        }
    }
    let Some(sum) = sum.filter(|_| name.len() <= MAX_TEXT) else {
        out.not_delta += 1;
        return Ok(());
    };
    let mut temporality = 0;
    for field in Fields::new(sum) {
        if let (2, v) = field? {
            temporality = v.varint()?;
        }
    }
    if temporality != DELTA {
        out.not_delta += 1;
        return Ok(());
    }
    each(sum, 1, |point| {
        let mut r = Record {
            metric: name.to_string(),
            ..Record::default()
        };
        for field in Fields::new(point) {
            match field? {
                (2, v) => r.start_ns = v.fixed64()?,
                (3, v) => r.time_ns = v.fixed64()?,
                (4, v) => r.value = f64::from_bits(v.fixed64()?),
                (6, v) => r.value = v.fixed64()? as i64 as f64,
                (7, v) => attribute(v, &mut r.attrs)?,
                _ => {}
            }
        }
        out.records.push(r);
        Ok(())
    })
}

/// `AGGREGATION_TEMPORALITY_DELTA`.
pub(super) const DELTA: u64 = 1;

// --- JSON -----------------------------------------------------------------------

/// A list that spends from the shared element budget as it grows.
fn list<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct V<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list")
        }
        fn visit_unit<E>(self) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element()? {
                spend().map_err(|_| A::Error::custom("too many"))?;
                out.push(item);
            }
            Ok(out)
        }
    }
    d.deserialize_any(V(std::marker::PhantomData))
}

/// A protobuf JSON number: a number, or a string holding one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Num {
    #[default]
    None,
    Int(i64),
    Double(f64),
}

impl Num {
    fn nanos(self) -> u64 {
        match self {
            Num::Int(n) => n.max(0) as u64,
            Num::Double(v) => v as u64,
            Num::None => 0,
        }
    }

    fn float(self) -> f64 {
        match self {
            Num::Int(n) => n as f64,
            Num::Double(v) => v,
            Num::None => 0.0,
        }
    }
}

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Num;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a number")
            }
            fn visit_unit<E>(self) -> Result<Num, E> {
                Ok(Num::None)
            }
            fn visit_i64<E>(self, n: i64) -> Result<Num, E> {
                Ok(Num::Int(n))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Num, E> {
                Ok(i64::try_from(n).map_or(Num::Double(n as f64), Num::Int))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Num, E> {
                Ok(Num::Double(v))
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Num, E> {
                if let Ok(n) = s.parse() {
                    return Ok(Num::Int(n));
                }
                s.parse().map(Num::Double).map_err(|_| E::custom("number"))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Deserialize)]
struct JRequest<'a> {
    #[serde(
        borrow,
        default,
        deserialize_with = "list",
        alias = "resourceLogs",
        alias = "resourceMetrics",
        alias = "resourceSpans"
    )]
    resources: Vec<JResource<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JResource<'a> {
    #[serde(borrow, default)]
    resource: Option<JAttributes<'a>>,
    #[serde(
        borrow,
        default,
        deserialize_with = "list",
        alias = "scopeLogs",
        alias = "scopeMetrics"
    )]
    scopes: Vec<JScope<'a>>,
}

#[derive(Deserialize)]
struct JAttributes<'a> {
    #[serde(borrow, default, deserialize_with = "list")]
    attributes: Vec<JKeyValue<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JScope<'a> {
    #[serde(borrow, default, deserialize_with = "list")]
    log_records: Vec<JPoint<'a>>,
    #[serde(borrow, default, deserialize_with = "list")]
    metrics: Vec<JMetric<'a>>,
}

#[derive(Deserialize)]
struct JMetric<'a> {
    #[serde(borrow, default)]
    name: Cow<'a, str>,
    #[serde(borrow, default)]
    sum: Option<JSum<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JSum<'a> {
    #[serde(default)]
    aggregation_temporality: Option<Temporality>,
    #[serde(borrow, default, deserialize_with = "list")]
    data_points: Vec<JPoint<'a>>,
}

/// The number, or protobuf JSON's name for it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Temporality {
    Number(u64),
    Name(String),
}

/// A log record or a number data point: their fields do not clash.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JPoint<'a> {
    #[serde(default)]
    time_unix_nano: Num,
    #[serde(default)]
    observed_time_unix_nano: Num,
    #[serde(default)]
    start_time_unix_nano: Num,
    #[serde(default)]
    as_double: Num,
    #[serde(default)]
    as_int: Num,
    #[serde(borrow, default, deserialize_with = "list")]
    attributes: Vec<JKeyValue<'a>>,
}

#[derive(Deserialize)]
struct JKeyValue<'a> {
    #[serde(borrow, default)]
    key: Cow<'a, str>,
    #[serde(borrow, default)]
    value: Option<JValue<'a>>,
}

/// Borrows from the body where it can, which `Option<Cow>` alone would not.
#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JValue<'a> {
    #[serde(borrow, default)]
    string_value: Option<Text<'a>>,
    #[serde(default)]
    bool_value: Option<bool>,
    #[serde(default)]
    int_value: Num,
    #[serde(default)]
    double_value: Num,
}

impl JValue<'_> {
    fn scalar(&self) -> Option<Scalar> {
        if let Some(Text(s)) = &self.string_value {
            return (s.len() <= MAX_TEXT).then(|| Scalar::Text(s.to_string()));
        }
        if let Some(b) = self.bool_value {
            return Some(Scalar::Bool(b));
        }
        match (self.int_value, self.double_value) {
            (Num::Int(n), _) => Some(Scalar::Int(n)),
            (_, Num::None) => None,
            (_, v) => Some(Scalar::Double(v.float())),
        }
    }
}

fn from_json(signal: Signal, body: &[u8]) -> Result<Decoded, DecodeError> {
    let request: JRequest = serde_json::from_slice(body).map_err(|_| {
        // The serde error quotes the body, so it goes no further.
        match LEFT.get() {
            0 => DecodeError::TooMany,
            _ => DecodeError::Malformed,
        }
    })?;
    let mut out = Decoded::default();
    let record = |p: &JPoint, metric: &str| {
        let mut attrs = Attrs::default();
        for kv in &p.attributes {
            if KEPT.binary_search(&kv.key.as_ref()).is_ok() {
                attrs.push(&kv.key, kv.value.as_ref().and_then(JValue::scalar));
            }
        }
        Record {
            time_ns: match p.time_unix_nano.nanos() {
                0 => p.observed_time_unix_nano.nanos(),
                n => n,
            },
            start_ns: p.start_time_unix_nano.nanos(),
            attrs,
            metric: metric.to_string(),
            value: match p.as_double {
                Num::None => p.as_int.float(),
                v => v.float(),
            },
        }
    };
    for r in &request.resources {
        let known = r.resource.iter().flat_map(|a| &a.attributes).any(|kv| {
            kv.key == "service.name"
                && kv
                    .value
                    .as_ref()
                    .and_then(|v| v.string_value.as_ref())
                    .is_some_and(|Text(s)| SERVICES.contains(&s.as_ref()))
        });
        if !known {
            out.foreign_resources += 1;
            continue;
        }
        out.known_resources += 1;
        for scope in &r.scopes {
            match signal {
                Signal::Logs => out
                    .records
                    .extend(scope.log_records.iter().map(|p| record(p, ""))),
                Signal::Metrics => {
                    for m in &scope.metrics {
                        let delta = m.sum.as_ref().filter(|s| {
                            m.name.len() <= MAX_TEXT
                                && match &s.aggregation_temporality {
                                    Some(Temporality::Number(n)) => *n == DELTA,
                                    Some(Temporality::Name(n)) => {
                                        n == "AGGREGATION_TEMPORALITY_DELTA"
                                    }
                                    None => false,
                                }
                        });
                        match delta {
                            Some(s) => out
                                .records
                                .extend(s.data_points.iter().map(|p| record(p, &m.name))),
                            None => out.not_delta += 1,
                        }
                    }
                }
                Signal::Traces => {}
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kept_list_is_sorted_for_its_binary_search() {
        assert!(KEPT.windows(2).all(|w| w[0] < w[1]));
    }

    /// A few bytes per element must not become unbounded memory.
    #[test]
    fn a_body_of_empty_records_is_refused_in_both_encodings() {
        let service =
            r#"{"attributes":[{"key":"service.name","value":{"stringValue":"claude-code"}}]}"#;
        let records = vec!["{}"; MAX_ELEMENTS + 1].join(",");
        let json = format!(
            r#"{{"resourceLogs":[{{"resource":{service},"scopeLogs":[{{"logRecords":[{records}]}}]}}]}}"#
        );
        assert_eq!(
            decode(Signal::Logs, Encoding::Json, json.as_bytes()),
            Err(DecodeError::TooMany)
        );
        let empty: Vec<u8> = [0x12, 0x00].repeat(MAX_ELEMENTS + 1);
        let mut w = super::super::pb::Writer::default();
        w.message(1, |r| {
            r.message(1, |res| {
                res.message(1, |kv| {
                    kv.text(1, "service.name");
                    kv.message(2, |v| v.text(1, "claude-code"));
                })
            });
            // `text` writes the same bytes a sub-message would have.
            r.text(2, std::str::from_utf8(&empty).unwrap());
        });
        assert_eq!(
            decode(Signal::Logs, Encoding::Protobuf, &w.finish()),
            Err(DecodeError::TooMany)
        );
    }

    #[test]
    fn json_nulls_and_string_numbers_are_read() {
        let body = br#"{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"claude-code-desktop"}}]},
            "scopeLogs":[{"logRecords":[{"timeUnixNano":"1798064796240000000","attributes":[
              {"key":"input_tokens","value":{"intValue":"12"}},{"key":"cost_usd","value":{"doubleValue":"0.5"}},
              {"key":"duration_ms","value":{"stringValue":"37"}},{"key":"model","value":null}]},{"attributes":null}]}]}]}"#;
        let d = decode(Signal::Logs, Encoding::Json, body).unwrap();
        assert_eq!(d.records.len(), 2);
        let r = &d.records[0];
        assert_eq!(r.time_ns, 1_798_064_796_240_000_000);
        assert_eq!(r.attrs.count("input_tokens"), Some(12));
        assert_eq!(r.attrs.float("cost_usd"), Some(0.5));
        assert_eq!(r.attrs.count("duration_ms"), Some(37));
        assert_eq!(r.attrs.get("model"), None);
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..600)) {
            for s in Signal::ALL {
                let _ = decode(s, Encoding::Protobuf, &bytes);
                let _ = decode(s, Encoding::Json, &bytes);
            }
        }
    }
}
