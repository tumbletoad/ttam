//! The lines of `ttam query` and `ttam stream`: one JSON object per line.
//! ttam writes `hello`, `snapshot` and `error` lines; a consumer of `ttam
//! query` writes `get` and `end` requests. The field reference is the
//! "Lines" section of docs/json-schema.md, the schema
//! schemas/lines-v8.schema.json.

use crate::model::{Snapshot, UsageMode};
use crate::wire::{MAX_SAFE_INTEGER, SCHEMA_VERSION};
use serde::Serialize;
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

/// The version of the lines and their rules. Until 1.0.0 it rises with every
/// breaking change of them, as `schema_version` does for the snapshot.
pub const QUERY_VERSION: u32 = 2;

/// The longest request line, without its line end.
pub const REQUEST_MAX_BYTES: usize = 64 * 1024;

/// This build of TTAM Core's version, as the hello names it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit this build was made from, when the build knew it.
pub const BUILD: Option<&str> = option_env!("TTAM_BUILD");

/// A request's ID, which its answer repeats: an integer that a JavaScript
/// `Number` holds exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RequestId(i64);

impl RequestId {
    /// The ID a JSON value written as `text` is: a number whose value is an
    /// integer within the safe range, in any notation. The value is read
    /// from the digits as written, so a fraction is never rounded into one.
    fn of(text: &str) -> Option<Self> {
        let (negative, number) = match text.strip_prefix('-') {
            Some(number) => (true, number),
            None => (false, text),
        };
        if !number.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let (mantissa, exponent) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let exponent = exponent
            .strip_prefix('+')
            .unwrap_or(exponent)
            .parse::<i64>()
            .unwrap_or(if exponent.starts_with('-') {
                i64::MIN
            } else {
                i64::MAX
            });
        let digits = format!("{whole}{fraction}");
        let digits = digits.trim_start_matches('0');
        if digits.is_empty() {
            return Some(Self(0));
        }
        // The value is `digits` × 10^`scale`.
        let mut scale = exponent.saturating_sub(fraction.len() as i64);
        let mut digits = digits;
        while scale < 0 {
            digits = digits.strip_suffix('0')?;
            scale += 1;
        }
        let max_digits = MAX_SAFE_INTEGER.to_string().len() as i64;
        if (digits.len() as i64).saturating_add(scale) > max_digits {
            return None;
        }
        let value = digits.parse::<u64>().ok()? * 10_u64.pow(scale as u32);
        let value = i64::try_from(value)
            .ok()
            .filter(|value| value.unsigned_abs() <= MAX_SAFE_INTEGER)?;
        Some(Self(if negative { -value } else { value }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line is not JSON.
    BadJson,
    /// The line is longer than [`REQUEST_MAX_BYTES`]. It is skipped to its end.
    TooLong,
    /// A request of a type ttam does not know.
    UnknownType,
    /// A request of a known type that lacks a field it needs, or has one of
    /// the wrong kind.
    BadRequest,
    /// One request is served and one waits: this one is not taken.
    Busy,
}

/// A `get`: one snapshot from a pass that starts after it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Get {
    pub id: RequestId,
    /// What the consumer permits. `cached` when the request does not say.
    pub usage: UsageMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Get(Get),
    /// The consumer is done. It has no ID and gets no answer.
    End,
}

/// A request that is answered with an error line at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The request's ID, when it has one that can be repeated.
    pub id: Option<RequestId>,
    pub code: ErrorCode,
}

/// What one input line says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// A line of nothing but JSON whitespace, which is ignored.
    Blank,
    Request(Request),
    Refused(Refusal),
}

fn refused(id: Option<RequestId>, code: ErrorCode) -> Received {
    Received::Refused(Refusal { id, code })
}

/// The fields of a request object that ttam reads, each as written. Every
/// other field is skipped without being built, so neither its numbers nor
/// its depth can change the answer. Of a field given twice, the last counts.
#[derive(Default)]
struct Fields<'a> {
    id: Option<&'a RawValue>,
    kind: Option<&'a RawValue>,
    usage: Option<&'a RawValue>,
}

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a request object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Fields<'de>, M::Error> {
                let mut fields = Fields::default();
                // Read raw, as a name can be a string that spells no text.
                while let Some(key) = map.next_key::<&'de RawValue>()? {
                    let field = match Spelled::of(Some(key)) {
                        Spelled::Text(name) if name == "id" => &mut fields.id,
                        Spelled::Text(name) if name == "type" => &mut fields.kind,
                        Spelled::Text(name) if name == "usage" => &mut fields.usage,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *field = Some(map.next_value()?);
                }
                Ok(fields)
            }
        }
        deserializer.deserialize_map(Object)
    }
}

/// What a request writes as a field name, `type` or `usage`, each of which
/// means the text its escapes spell.
#[derive(Debug, PartialEq, Eq)]
enum Spelled {
    Absent,
    /// A JSON value that is no string.
    NotString,
    Text(String),
    /// A JSON string whose escapes spell no Unicode text, such as a lone
    /// surrogate `"\ud800"`: still a string, but none ttam knows.
    NoText,
}

impl Spelled {
    /// `raw` is valid JSON, so a string that is no Rust string holds a
    /// surrogate escape without its pair.
    fn of(raw: Option<&RawValue>) -> Self {
        match raw.map(RawValue::get) {
            None => Self::Absent,
            Some(raw) if !raw.starts_with('"') => Self::NotString,
            Some(raw) => serde_json::from_str(raw).map_or(Self::NoText, Self::Text),
        }
    }

    fn is(&self, text: &str) -> bool {
        matches!(self, Self::Text(spelled) if spelled == text)
    }
}

/// What RFC 8259 counts as whitespace. Rust's ASCII whitespace also holds the
/// form feed, which is no JSON.
const JSON_WHITESPACE: [char; 4] = [' ', '\t', '\n', '\r'];

/// One request line, without its line end. Unknown fields of a known request
/// are ignored.
pub fn parse(line: &[u8]) -> Received {
    if line
        .iter()
        .all(|&byte| JSON_WHITESPACE.contains(&char::from(byte)))
    {
        return Received::Blank;
    }
    let Ok(text) = std::str::from_utf8(line) else {
        return refused(None, ErrorCode::BadJson);
    };
    if !text.trim_start_matches(JSON_WHITESPACE).starts_with('{') {
        return match serde_json::from_str::<IgnoredAny>(text) {
            Ok(_) => refused(None, ErrorCode::BadRequest),
            Err(_) => refused(None, ErrorCode::BadJson),
        };
    }
    let Ok(request) = serde_json::from_str::<Fields>(text) else {
        return refused(None, ErrorCode::BadJson);
    };
    let id = request.id.and_then(|raw| RequestId::of(raw.get()));
    let kind = Spelled::of(request.kind);
    if kind.is("end") {
        return Received::Request(Request::End);
    }
    if !kind.is("get") {
        return match kind {
            Spelled::Absent | Spelled::NotString => refused(id, ErrorCode::BadRequest),
            Spelled::Text(_) | Spelled::NoText => refused(id, ErrorCode::UnknownType),
        };
    }
    let Some(id) = id else {
        return refused(None, ErrorCode::BadRequest);
    };
    let usage = match Spelled::of(request.usage) {
        Spelled::Absent => UsageMode::Cached,
        usage if usage.is("cached") => UsageMode::Cached,
        usage if usage.is("live") => UsageMode::Live,
        _ => return refused(Some(id), ErrorCode::BadRequest),
    };
    Received::Request(Request::Get(Get { id, usage }))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Hello,
    Snapshot,
    Waiting,
    Error,
}

/// What a build is, which needs no collection: the first line, and part of
/// `ttam web`'s setup.
#[derive(Serialize)]
pub struct Hello<'a> {
    #[serde(rename = "type")]
    kind: Kind,
    version: &'static str,
    build: Option<&'a str>,
    schema_version: u32,
    query_version: u32,
}

impl<'a> Hello<'a> {
    /// The hello of a build made from `build`.
    pub fn of(build: Option<&'a str>) -> Self {
        Self {
            kind: Kind::Hello,
            version: VERSION,
            build,
            schema_version: SCHEMA_VERSION,
            query_version: QUERY_VERSION,
        }
    }
}

/// The first line.
pub fn hello() -> String {
    hello_of(BUILD)
}

/// [`hello`] of a build made from `build`.
pub(crate) fn hello_of(build: Option<&str>) -> String {
    line(&Hello::of(build))
}

/// One snapshot: the answer to `id`, or with no ID in `ttam stream`.
/// `settling` says it may be incomplete and is worth asking again; `usage`
/// is the permission the pass applied.
pub fn snapshot(
    id: Option<RequestId>,
    settling: bool,
    usage: UsageMode,
    snapshot: &Snapshot,
) -> String {
    #[derive(Serialize)]
    struct Answer<'a> {
        id: Option<RequestId>,
        #[serde(rename = "type")]
        kind: Kind,
        settling: bool,
        usage: UsageMode,
        snapshot: &'a Snapshot,
    }
    line(&Answer {
        id,
        kind: Kind::Snapshot,
        settling,
        usage,
        snapshot,
    })
}

/// What the pass for `id`, or a pass of `ttam stream` with no ID, waits
/// for: a read that has stood still since `stall.since_ms`.
pub fn waiting(id: Option<RequestId>, stall: &crate::watch::Stall) -> String {
    #[derive(Serialize)]
    struct Waiting<'a> {
        id: Option<RequestId>,
        #[serde(rename = "type")]
        kind: Kind,
        subject: &'a str,
        since_ms: u64,
    }
    line(&Waiting {
        id,
        kind: Kind::Waiting,
        subject: &stall.subject,
        since_ms: stall.since_ms,
    })
}

pub fn error(refusal: Refusal) -> String {
    #[derive(Serialize)]
    struct Error {
        id: Option<RequestId>,
        #[serde(rename = "type")]
        kind: Kind,
        code: ErrorCode,
    }
    line(&Error {
        id: refusal.id,
        kind: Kind::Error,
        code: refusal.code,
    })
}

/// Compact JSON and a line end. These types always serialize.
fn line(value: &impl Serialize) -> String {
    let mut text = serde_json::to_string(value).expect("a line serializes");
    text.push('\n');
    text
}

/// The answer docs/json-schema.md gives a request object, written from its
/// sentences, for tests that build requests and know what they wrote.
#[cfg(test)]
pub(crate) mod reference {
    use super::*;

    /// What a request writes for `type` or `usage`.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Written {
        Absent,
        NotString,
        Text(&'static str),
        /// A string that spells no Unicode text.
        NoText,
    }

    /// What a request writes for `id`: an ID ("a JSON number whose value is
    /// an integer in that range"), or something else.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum WrittenId {
        Absent,
        Id(i64),
        NoId,
    }

    /// `text` as a JSON string.
    pub(crate) fn quoted(text: &str) -> String {
        format!("\"{text}\"")
    }

    /// `text` as a JSON string with its character at `at` written as a
    /// `\u` escape, which spells the same text.
    pub(crate) fn escaped(text: &str, at: usize) -> String {
        let spelled: String = text
            .chars()
            .enumerate()
            .map(|(index, c)| {
                if index == at {
                    format!("\\u{:04x}", u32::from(c))
                } else {
                    c.to_string()
                }
            })
            .collect();
        quoted(&spelled)
    }

    pub(crate) fn answer(id: WrittenId, kind: Written, usage: Written) -> Received {
        use ErrorCode::*;
        // "An error repeats the request's ID whenever a line within the
        // bound is a JSON object with an ID."
        let id = match id {
            WrittenId::Id(id) => Some(RequestId(id)),
            WrittenId::Absent | WrittenId::NoId => None,
        };
        let get = |usage| match id {
            Some(id) => Received::Request(Request::Get(Get { id, usage })),
            None => refused(None, BadRequest),
        };
        match kind {
            // "end: type end. No ID, no answer."
            Written::Text("end") => Received::Request(Request::End),
            // "usage: cached (the default) or live"; "bad_request (... a
            // get without an ID or with an unknown usage)".
            Written::Text("get") => match usage {
                Written::Absent | Written::Text("cached") => get(UsageMode::Cached),
                Written::Text("live") => get(UsageMode::Live),
                Written::NotString | Written::Text(_) | Written::NoText => refused(id, BadRequest),
            },
            // A string that names no request, also one that spells no text.
            Written::Text(_) | Written::NoText => refused(id, UnknownType),
            // "bad_request (a request that ... has no type string ...)".
            Written::Absent | Written::NotString => refused(id, BadRequest),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::reference::{Written, WrittenId, escaped, quoted};
    use super::*;
    use serde_json::Value;

    fn get(id: i64, usage: UsageMode) -> Received {
        Received::Request(Request::Get(Get {
            id: RequestId(id),
            usage,
        }))
    }

    fn refusal(id: Option<i64>, code: ErrorCode) -> Received {
        refused(id.map(RequestId), code)
    }

    /// Every kind of `type`, `usage` and `id` against every other, each in
    /// several spellings, answered as [`reference::answer`] says.
    #[test]
    fn every_kind_of_type_usage_and_id_gets_the_answer_of_the_reference() {
        let max = MAX_SAFE_INTEGER as i64;
        let texts = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
        let ids: Vec<(WrittenId, Vec<String>)> = vec![
            (WrittenId::Absent, vec![]),
            (WrittenId::Id(7), texts(&["7", "7.0", "70e-1", "0.7E+1"])),
            (WrittenId::Id(-7), texts(&["-7"])),
            (WrittenId::Id(0), texts(&["-0"])),
            (WrittenId::Id(max), vec![max.to_string()]),
            (
                WrittenId::NoId,
                texts(&[
                    "1.5",
                    &(max + 1).to_string(),
                    "1e400",
                    r#""7""#,
                    r#""\ud800""#,
                    "null",
                    "[7]",
                    "true",
                ]),
            ),
        ];
        let field = |name: &str| -> Vec<(Written, Vec<String>)> {
            let (no_text, other) = if name == "type" {
                (r#""\ud800""#, "nope")
            } else {
                (r#""\udc00x""#, "sometimes")
            };
            vec![
                (Written::Absent, vec![]),
                (
                    Written::NotString,
                    texts(&["1", "null", r#"["get"]"#, r#"{"live":1}"#]),
                ),
                (Written::Text("get"), vec![quoted("get"), escaped("get", 0)]),
                (Written::Text("end"), vec![quoted("end")]),
                (Written::Text("cached"), vec![quoted("cached")]),
                (
                    Written::Text("live"),
                    vec![quoted("live"), escaped("live", 1)],
                ),
                (Written::Text(other), vec![quoted(other), quoted("GET")]),
                (Written::Text(""), vec![quoted("")]),
                (Written::NoText, texts(&[no_text, r#""\udfff\ud800""#])),
            ]
        };
        let (kinds, usages) = (field("type"), field("usage"));
        let spellings = |texts: &[String]| -> Vec<Option<String>> {
            if texts.is_empty() {
                vec![None]
            } else {
                texts.iter().cloned().map(Some).collect()
            }
        };
        let mut cells = 0;
        for (id, id_texts) in &ids {
            for (kind, kind_texts) in &kinds {
                for (usage, usage_texts) in &usages {
                    let expected = reference::answer(*id, *kind, *usage);
                    for id_text in spellings(id_texts) {
                        for kind_text in spellings(kind_texts) {
                            for usage_text in spellings(usage_texts) {
                                let members: Vec<String> = [
                                    ("usage", &usage_text),
                                    ("id", &id_text),
                                    ("type", &kind_text),
                                ]
                                .into_iter()
                                .filter_map(|(name, text)| {
                                    text.as_ref().map(|text| format!(r#""{name}":{text}"#))
                                })
                                .collect();
                                let line = format!("{{{}}}", members.join(","));
                                assert_eq!(parse(line.as_bytes()), expected, "{line}");
                                cells += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(cells > 2_000, "{cells}");
    }

    #[test]
    fn requests_are_read_as_the_reference_says() {
        use ErrorCode::*;
        use UsageMode::*;
        let max = MAX_SAFE_INTEGER as i64;
        let largest = format!(r#"{{"id":{max},"type":"get"}}"#);
        let too_large = format!(r#"{{"id":{},"type":"get"}}"#, max + 1);
        for (line, expected) in [
            (r#"{"id":1,"type":"get","usage":"cached"}"#, get(1, Cached)),
            (r#"{"id":2,"type":"get","usage":"live"}"#, get(2, Live)),
            (r#"{"id":3,"type":"get"}"#, get(3, Cached)),
            (r#"{"type":"get","id":-4,"extra":[1]}"#, get(-4, Cached)),
            (largest.as_str(), get(max, Cached)),
            (r#"{"type":"end"}"#, Received::Request(Request::End)),
            (r#"{"type":"end","id":9}"#, Received::Request(Request::End)),
            (
                r#"{"id":9,"type":"end","usage":"live"}"#,
                Received::Request(Request::End),
            ),
            (
                r#"{"id":"9","type":"end","usage":"sometimes"}"#,
                Received::Request(Request::End),
            ),
            ("", Received::Blank),
            (" \t\r", Received::Blank),
            ("\x0c", refusal(None, BadJson)),
            (" \x0b ", refusal(None, BadJson)),
            (
                "\u{feff}{\"id\":1,\"type\":\"nope\"}",
                refusal(None, BadJson),
            ),
            (r#"{"id":6,"type":"nope"}"#, refusal(Some(6), UnknownType)),
            (r#"{"id":"6","type":"nope"}"#, refusal(None, UnknownType)),
            (r#"{"type":"get"}"#, refusal(None, BadRequest)),
            (r#"{"id":1.5,"type":"get"}"#, refusal(None, BadRequest)),
            (r#"{"id":"7","type":"get"}"#, refusal(None, BadRequest)),
            (too_large.as_str(), refusal(None, BadRequest)),
            (
                r#"{"id":7,"type":"get","usage":"sometimes"}"#,
                refusal(Some(7), BadRequest),
            ),
            (
                r#"{"id":7,"type":"get","usage":null}"#,
                refusal(Some(7), BadRequest),
            ),
            (r#"{"id":8}"#, refusal(Some(8), BadRequest)),
            (r#"{"id":8,"type":1}"#, refusal(Some(8), BadRequest)),
            (r#"{"id":7,"type":"\ud800"}"#, refusal(Some(7), UnknownType)),
            (
                r#"{"id":7,"type":"get","usage":"\ud800"}"#,
                refusal(Some(7), BadRequest),
            ),
            ("[1,2]", refusal(None, BadRequest)),
            ("42", refusal(None, BadRequest)),
            ("not json", refusal(None, BadJson)),
            (r#"{"id":1,"type":"get""#, refusal(None, BadJson)),
        ] {
            assert_eq!(parse(line.as_bytes()), expected, "{line:?}");
        }
        assert_eq!(parse(&[0xff, 0xfe]), refusal(None, BadJson), "not UTF-8");
    }

    /// The rule of docs/json-schema.md: a number whose value is an integer
    /// in the safe range, in any notation, is an ID.
    #[test]
    fn an_id_is_any_integral_number_in_the_safe_range() {
        let max = MAX_SAFE_INTEGER as i64;
        for (text, id) in [
            ("0", Some(0)),
            ("-0", Some(0)),
            ("0.0", Some(0)),
            ("-0.0e5", Some(0)),
            ("0e99999999999999999999", Some(0)),
            ("1e0", Some(1)),
            ("1E+0", Some(1)),
            ("10e-1", Some(1)),
            ("1.50e1", Some(15)),
            ("-7", Some(-7)),
            ("9007199254740991", Some(max)),
            ("9.007199254740991e15", Some(max)),
            ("-9007199254740991", Some(-max)),
            ("9007199254740992", None),
            ("1e16", None),
            ("1e300", None),
            ("1.5", None),
            ("1.0000000000000001", None),
            ("1e-1", None),
            ("1e-99999999999999999999", None),
            ("\"7\"", None),
            ("null", None),
            ("[7]", None),
        ] {
            let line = format!(r#"{{"id":{text},"type":"nope"}}"#);
            assert_eq!(
                parse(line.as_bytes()),
                refusal(id, ErrorCode::UnknownType),
                "{text}"
            );
        }
    }

    /// A field ttam does not read cannot change the answer, however it is
    /// written.
    #[test]
    fn an_ignored_field_is_skipped_whatever_its_numbers_or_depth() {
        let deep = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        for extra in [
            "1e1000".to_owned(),
            "-1e-1000".to_owned(),
            deep(140),
            deep(20_000),
        ] {
            let line = format!(r#"{{"id":4,"type":"get","extra":{extra}}}"#);
            assert_eq!(parse(line.as_bytes()), get(4, UsageMode::Cached));
            let line = format!(r#"{{"extra":{{"a":{extra}}},"id":5,"type":"nope"}}"#);
            assert_eq!(
                parse(line.as_bytes()),
                refusal(Some(5), ErrorCode::UnknownType)
            );
        }
        let line = format!(r#"{{"id":6,"type":{}}}"#, deep(20_000));
        assert_eq!(
            parse(line.as_bytes()),
            refusal(Some(6), ErrorCode::BadRequest)
        );
        assert_eq!(
            parse(deep(20_000).as_bytes()),
            refusal(None, ErrorCode::BadRequest)
        );
        assert_eq!(
            parse(br#"{"id":1,"id":2,"type":"nope"}"#),
            refusal(Some(2), ErrorCode::UnknownType),
            "the last of a field given twice counts"
        );
        assert_eq!(
            parse(br#"{"\u0069d":3,"type":"n\u006fpe"}"#),
            refusal(Some(3), ErrorCode::UnknownType),
            "names and strings are read unescaped"
        );
        assert_eq!(
            parse(br#"{"\ud800":1,"\udc00x":[2],"id":11,"type":"nope"}"#),
            refusal(Some(11), ErrorCode::UnknownType),
            "a name that is no Unicode text is another field"
        );
        assert_eq!(
            parse(br#"{"\u0074ype":"get","\u0069\u0064":12,"us\u0061ge":"live"}"#),
            get(12, UsageMode::Live),
        );
        assert_eq!(
            parse(br#"{"\x":1,"id":13,"type":"nope"}"#),
            refusal(None, ErrorCode::BadJson),
            "a name with an escape JSON does not have is not JSON"
        );
    }

    #[test]
    fn lines_are_one_compact_object_each_in_the_documented_order() {
        let hello = hello();
        assert!(hello.ends_with('\n') && hello.matches('\n').count() == 1);
        assert!(
            hello.starts_with(r#"{"type":"hello","version":"#),
            "{hello}"
        );
        let value: Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(value["schema_version"], SCHEMA_VERSION);
        assert_eq!(value["query_version"], QUERY_VERSION);
        let busy = error(Refusal {
            id: Some(RequestId(5)),
            code: ErrorCode::Busy,
        });
        assert_eq!(busy, "{\"id\":5,\"type\":\"error\",\"code\":\"busy\"}\n");
        let line = snapshot(None, true, UsageMode::Live, &Snapshot::empty());
        assert!(
            line.starts_with(r#"{"id":null,"type":"snapshot","settling":true,"usage":"live","snapshot":{"schema_version":"#),
            "{line}"
        );
        assert_eq!(line.matches('\n').count(), 1);
    }
}
