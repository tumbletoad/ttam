//! Test-only strict validator for the subset of JSON Schema 2020-12 that
//! `schemas/*.schema.json` and `web/api.schema.json` use. It has no
//! dependencies beyond serde_json and panics on any schema keyword it does
//! not implement, so a schema edit cannot silently skip a constraint.
//! `tests/cli.rs` includes this file too.
//!
//! Strict mode closes the contract's open ends: an object must have exactly
//! its declared properties, and an open enum (`anyOf` of an `enum` and a
//! plain string) accepts only its known values. That catches a field or
//! value added in Rust without a schema update. `tools/schema/validate.py`
//! checks the same documents with the reference `jsonschema` package.
#![allow(dead_code)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const SNAPSHOT: &str = "schemas/snapshot-v8.schema.json";
pub const EXPLAIN: &str = "schemas/explain-v8.schema.json";
pub const USAGE: &str = "schemas/usage-v8.schema.json";
pub const LINES: &str = "schemas/lines-v8.schema.json";
/// What `ttam web` answers its own page beside the snapshot line.
pub const WEB_API: &str = "web/api.schema.json";

/// Canonical decimal u64: 0 to 18446744073709551615 without leading zeros.
pub const DECIMAL_PATTERN: &str = "^(?:0|[1-9][0-9]{0,18}|1(?:[0-7][0-9]{18}|8(?:[0-3][0-9]{17}|4(?:[0-3][0-9]{16}|4(?:[0-5][0-9]{15}|6(?:[0-6][0-9]{14}|7(?:[0-3][0-9]{13}|4(?:[0-3][0-9]{12}|40(?:[0-6][0-9]{10}|7(?:[0-2][0-9]{9}|3(?:[0-6][0-9]{8}|70(?:[0-8][0-9]{6}|9(?:[0-4][0-9]{5}|5(?:[0-4][0-9]{4}|5(?:0[0-9]{3}|1(?:[0-5][0-9]{2}|6(?:0[0-9]|1(?:[0-4]|5))))))))))))))))))$";
/// A newline anywhere; the schema rejects it under `not`.
const NEWLINE_PATTERN: &str = "\n";
/// A word of lowercase letters and underscores, as a refused request's body.
const WORD_PATTERN: &str = "^[a-z][a-z_]{0,63}$";
/// 32 bytes in lowercase hex, as the web run's mark.
const HEX_PATTERN: &str = "^[0-9a-f]{64}$";
const ANNOTATIONS: &[&str] = &[
    "$schema",
    "$id",
    "$defs",
    "$comment",
    "title",
    "description",
    "examples",
];
const ASSERTIONS: &[&str] = &[
    "$ref",
    "anyOf",
    "not",
    "type",
    "const",
    "enum",
    "properties",
    "additionalProperties",
    "required",
    "items",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "pattern",
    "minimum",
    "maximum",
];

pub struct Schemas {
    docs: BTreeMap<&'static str, Value>,
    strict: bool,
}

impl Schemas {
    /// The schemas in strict mode.
    pub fn load() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let docs = [SNAPSHOT, EXPLAIN, USAGE, LINES, WEB_API]
            .into_iter()
            .map(|name| {
                let text = std::fs::read_to_string(root.join(name)).unwrap();
                (name, serde_json::from_str(&text).unwrap())
            })
            .collect();
        Self { docs, strict: true }
    }

    /// The schemas as published, with every open enum open, as a consumer's
    /// validator reads them.
    pub fn published() -> Self {
        Self {
            strict: false,
            ..Self::load()
        }
    }

    /// Violations of `value` against a schema document, or one of its
    /// `$defs` when `def` is given.
    pub fn errors(&self, doc: &'static str, def: Option<&str>, value: &Value) -> Vec<String> {
        let root = &self.docs[doc];
        let schema = match def {
            Some(def) => &root["$defs"][def],
            None => root,
        };
        assert!(schema.is_object(), "no schema {doc} {def:?}");
        let mut errors = Vec::new();
        self.check(doc, schema, value, "$", &mut errors);
        errors
    }

    pub fn assert_valid(&self, doc: &'static str, def: Option<&str>, value: &Value) {
        let errors = self.errors(doc, def, value);
        assert!(
            errors.is_empty(),
            "{doc} {def:?} violations:\n{}",
            errors.join("\n")
        );
    }

    /// Every object schema requires all of its properties: a field is
    /// always present, with `null` for unknown values.
    pub fn assert_every_property_required(&self) {
        fn walk(value: &Value, at: &str) {
            match value {
                Value::Object(map) => {
                    if let Some(props) = map.get("properties").and_then(Value::as_object) {
                        let mut declared: Vec<_> = props.keys().map(String::as_str).collect();
                        let mut required: Vec<_> = map["required"]
                            .as_array()
                            .unwrap_or_else(|| panic!("{at} has no required list"))
                            .iter()
                            .map(|v| v.as_str().unwrap())
                            .collect();
                        declared.sort_unstable();
                        required.sort_unstable();
                        assert_eq!(
                            declared, required,
                            "{at}: required must list every property"
                        );
                    }
                    for (key, child) in map {
                        walk(child, &format!("{at}/{key}"));
                    }
                }
                Value::Array(items) => items.iter().for_each(|v| walk(v, at)),
                _ => {}
            }
        }
        for (name, doc) in &self.docs {
            walk(doc, name);
        }
    }

    fn resolve(&self, doc: &'static str, reference: &str) -> (&'static str, &Value) {
        let (file, pointer) = reference
            .split_once('#')
            .unwrap_or_else(|| panic!("reference without fragment: {reference}"));
        let doc = if file.is_empty() {
            doc
        } else {
            // A reference is relative to the document it is in.
            let mut path: Vec<&str> = doc.split('/').collect();
            path.pop();
            for part in file.split('/') {
                match part {
                    ".." => {
                        path.pop();
                    }
                    "." => {}
                    part => path.push(part),
                }
            }
            let path = path.join("/");
            *self
                .docs
                .keys()
                .find(|name| **name == path)
                .unwrap_or_else(|| panic!("unknown schema document {file} from {doc}"))
        };
        let target = self.docs[doc]
            .pointer(pointer)
            .unwrap_or_else(|| panic!("unresolved reference {reference}"));
        (doc, target)
    }

    fn check(
        &self,
        doc: &'static str,
        schema: &Value,
        value: &Value,
        at: &str,
        errors: &mut Vec<String>,
    ) {
        let map = schema
            .as_object()
            .unwrap_or_else(|| panic!("schema for {at} is not an object"));
        for key in map.keys() {
            assert!(
                ASSERTIONS.contains(&key.as_str()) || ANNOTATIONS.contains(&key.as_str()),
                "unsupported schema keyword {key:?} (for {at})"
            );
        }
        if let Some(reference) = map.get("$ref") {
            let (doc, target) = self.resolve(doc, reference.as_str().unwrap());
            self.check(doc, target, value, at, errors);
        }
        if let Some(branches) = map.get("anyOf") {
            let branches = branches.as_array().unwrap();
            let branches = if self.strict {
                closed(branches)
            } else {
                branches
            };
            let matched = branches.iter().any(|branch| {
                let mut branch_errors = Vec::new();
                self.check(doc, branch, value, at, &mut branch_errors);
                branch_errors.is_empty()
            });
            if !matched {
                errors.push(format!("{at}: {value} matches no allowed alternative"));
            }
        }
        if let Some(negated) = map.get("not") {
            let mut negated_errors = Vec::new();
            self.check(doc, negated, value, at, &mut negated_errors);
            if negated_errors.is_empty() {
                errors.push(format!("{at}: {value} matches a forbidden schema"));
            }
        }
        if let Some(types) = map.get("type") {
            let types: Vec<&str> = match types {
                Value::String(one) => vec![one.as_str()],
                Value::Array(many) => many.iter().map(|t| t.as_str().unwrap()).collect(),
                other => panic!("bad type {other} for {at}"),
            };
            if !types.iter().any(|t| type_matches(t, value)) {
                errors.push(format!("{at}: expected {types:?}, found {value}"));
                return;
            }
        }
        if let Some(expected) = map.get("const")
            && expected != value
        {
            errors.push(format!("{at}: expected {expected}, found {value}"));
        }
        if let Some(allowed) = map.get("enum")
            && !allowed.as_array().unwrap().contains(value)
        {
            errors.push(format!("{at}: {value} is not one of {allowed}"));
        }
        match value {
            Value::Object(object) => {
                let props = map.get("properties").and_then(Value::as_object);
                for name in map
                    .get("required")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let name = name.as_str().unwrap();
                    if !object.contains_key(name) {
                        errors.push(format!("{at}: missing field {name}"));
                    }
                }
                let declared = |key: &String| props.is_some_and(|props| props.contains_key(key));
                match map.get("additionalProperties") {
                    Some(other) => {
                        for (key, child) in object.iter().filter(|(key, _)| !declared(key)) {
                            self.check(doc, other, child, &format!("{at}.{key}"), errors);
                        }
                    }
                    None if props.is_some() => {
                        for key in object.keys().filter(|key| !declared(key)) {
                            errors.push(format!("{at}: undocumented field {key}"));
                        }
                    }
                    None => {}
                }
                for (key, sub) in props.into_iter().flatten() {
                    if let Some(child) = object.get(key) {
                        self.check(doc, sub, child, &format!("{at}.{key}"), errors);
                    }
                }
            }
            Value::Array(items) => {
                let len = items.len() as u64;
                if let Some(min) = map.get("minItems").and_then(Value::as_u64)
                    && len < min
                {
                    errors.push(format!("{at}: {len} items, at least {min} required"));
                }
                if let Some(max) = map.get("maxItems").and_then(Value::as_u64)
                    && len > max
                {
                    errors.push(format!("{at}: {len} items, at most {max} allowed"));
                }
                if let Some(item) = map.get("items") {
                    for (index, child) in items.iter().enumerate() {
                        self.check(doc, item, child, &format!("{at}[{index}]"), errors);
                    }
                }
            }
            Value::String(text) => {
                let len = text.chars().count() as u64;
                if let Some(min) = map.get("minLength").and_then(Value::as_u64)
                    && len < min
                {
                    errors.push(format!("{at}: shorter than {min}"));
                }
                if let Some(max) = map.get("maxLength").and_then(Value::as_u64)
                    && len > max
                {
                    errors.push(format!("{at}: longer than {max}"));
                }
                if let Some(pattern) = map.get("pattern").and_then(Value::as_str) {
                    // No regex engine here: each pattern the schemas use is
                    // checked by its meaning. Others are unsupported.
                    let matches = match pattern {
                        DECIMAL_PATTERN => canonical_decimal(text),
                        NEWLINE_PATTERN => text.contains('\n'),
                        WORD_PATTERN => word(text),
                        HEX_PATTERN => {
                            text.len() == 64
                                && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        }
                        other => panic!("unsupported pattern {other:?} for {at}"),
                    };
                    if !matches {
                        errors.push(format!("{at}: {text:?} does not match {pattern:?}"));
                    }
                }
            }
            Value::Number(number) => {
                if let Some(min) = map.get("minimum")
                    && below(number, min)
                {
                    errors.push(format!("{at}: {number} is below {min}"));
                }
                if let Some(max) = map.get("maximum")
                    && below(max.as_number().unwrap(), &Value::Number(number.clone()))
                {
                    errors.push(format!("{at}: {number} is above {max}"));
                }
            }
            _ => {}
        }
    }
}

/// Strict mode: an open enum accepts only its documented values. Its open
/// branch is any string, or any string of a pattern.
fn closed(branches: &[Value]) -> &[Value] {
    let any_string = |branch: &Value| {
        branch.get("type") == Some(&Value::from("string"))
            && branch
                .as_object()
                .is_some_and(|map| map.keys().all(|key| key == "type" || key == "pattern"))
    };
    let open = branches.len() == 2 && branches[0].get("enum").is_some() && any_string(&branches[1]);
    if open { &branches[..1] } else { branches }
}

/// Exactly the strings `WORD_PATTERN` matches in ECMA-262.
fn word(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => {
            value.is_u64() || value.is_i64() || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        other => panic!("unsupported type {other}"),
    }
}

/// Whether `number` is below `bound`, exactly for integers.
fn below(number: &serde_json::Number, bound: &Value) -> bool {
    match (number.as_u64(), bound.as_u64()) {
        (Some(n), Some(b)) => n < b,
        _ => match (number.as_i64(), bound.as_i64()) {
            (Some(n), Some(b)) => n < b,
            _ => number.as_f64().unwrap() < bound.as_f64().unwrap(),
        },
    }
}

/// Exactly the strings `DECIMAL_PATTERN` matches in ECMA-262.
fn canonical_decimal(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 20
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
        && text.parse::<u64>().is_ok()
}

/// Every integer anywhere in `value` is within ±(2^53 − 1).
pub fn unsafe_integers(value: &Value, at: &str, found: &mut Vec<String>) {
    const MAX: u64 = (1 << 53) - 1;
    match value {
        Value::Number(n) => {
            let safe = match (n.as_u64(), n.as_i64()) {
                (Some(u), _) => u <= MAX,
                (None, Some(i)) => i.unsigned_abs() <= MAX,
                _ => n.as_f64().is_some_and(f64::is_finite),
            };
            if !safe {
                found.push(format!("{at} = {n}"));
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                unsafe_integers(item, &format!("{at}[{index}]"), found);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                unsafe_integers(item, &format!("{at}.{key}"), found);
            }
        }
        _ => {}
    }
}
