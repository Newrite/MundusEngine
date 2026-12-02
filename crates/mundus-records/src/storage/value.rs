use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, de};
use serde_json::{Map, Number, Value, value::RawValue};

use crate::PackageId;

pub(super) fn strict(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    parse(serde_json::from_slice(bytes)?)
}

pub(super) fn optional<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    parse(&raw).map(Some).map_err(de::Error::custom)
}

fn parse(raw: &RawValue) -> Result<Value, serde_json::Error> {
    Body {
        remaining: raw.get(),
    }
    .value(0)
}

pub(super) fn unique_requires<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<PackageId, u32>, D::Error> {
    struct Requirements;

    impl<'de> Visitor<'de> for Requirements {
        type Value = BTreeMap<PackageId, u32>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            out.write_str("a map of distinct package IDs to releases")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Self::Value, A::Error> {
            let mut result = BTreeMap::new();
            while let Some((key, release)) = values.next_entry::<PackageId, u32>()? {
                match result.entry(key) {
                    Entry::Vacant(slot) => {
                        slot.insert(release);
                    }
                    Entry::Occupied(slot) => {
                        return Err(de::Error::custom(format!(
                            "duplicate required package {}",
                            slot.key()
                        )));
                    }
                }
            }
            Ok(result)
        }
    }

    deserializer.deserialize_map(Requirements)
}

/// Traverse a body already validated by RawValue in one scan. This preserves
/// number lexemes without changing serde_json's workspace-wide number parser.
struct Body<'a> {
    remaining: &'a str,
}

impl Body<'_> {
    fn value(&mut self, depth: u8) -> Result<Value, serde_json::Error> {
        self.skip_whitespace();
        match self.remaining.as_bytes().first() {
            Some(b'{' | b'[') if depth >= 127 => {
                Err(de::Error::custom("JSON nesting limit exceeded"))
            }
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b'"') => self.string().map(Value::String),
            Some(b't') => self.take("true").map(|()| Value::Bool(true)),
            Some(b'f') => self.take("false").map(|()| Value::Bool(false)),
            Some(b'n') => self.take("null").map(|()| Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(de::Error::custom("expected JSON value")),
        }
    }

    fn object(&mut self, depth: u8) -> Result<Value, serde_json::Error> {
        self.take("{")?;
        let mut fields = Map::new();
        if self.consume("}") {
            return Ok(Value::Object(fields));
        }
        loop {
            let key = self.string()?;
            if fields.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate JSON field {key:?}")));
            }
            self.take(":")?;
            fields.insert(key, self.value(depth)?);
            if self.consume("}") {
                return Ok(Value::Object(fields));
            }
            self.take(",")?;
        }
    }

    fn array(&mut self, depth: u8) -> Result<Value, serde_json::Error> {
        self.take("[")?;
        let mut elements = Vec::new();
        if self.consume("]") {
            return Ok(Value::Array(elements));
        }
        loop {
            elements.push(self.value(depth)?);
            if self.consume("]") {
                return Ok(Value::Array(elements));
            }
            self.take(",")?;
        }
    }

    fn string(&mut self) -> Result<String, serde_json::Error> {
        self.skip_whitespace();
        let Some(rest) = self.remaining.strip_prefix('"') else {
            return Err(de::Error::custom("expected JSON string"));
        };
        let mut escaped = false;
        for (index, byte) in rest.bytes().enumerate() {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => {
                    // The closing quote is ASCII and therefore a UTF-8 boundary.
                    let (token, rest) = self.remaining.split_at(index + 2);
                    self.remaining = rest;
                    return serde_json::from_str(token);
                }
                _ => {}
            }
        }
        Err(de::Error::custom("unterminated JSON string"))
    }

    fn number(&mut self) -> Result<Value, serde_json::Error> {
        let end = self
            .remaining
            .find(|ch| !matches!(ch, '-' | '+' | '.' | 'e' | 'E' | '0'..='9'))
            .unwrap_or(self.remaining.len());
        let (token, rest) = self.remaining.split_at(end);
        self.remaining = rest;
        // Retain exact integers in the supported ranges. Preserve negative zero
        // and round other decimal tokens directly to the nearest IEEE-754 value.
        if let Ok(value) = token.parse::<u64>() {
            return Ok(value.into());
        }
        if token != "-0"
            && let Ok(value) = token.parse::<i64>()
        {
            return Ok(value.into());
        }
        token
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("expected finite JSON number"))
    }

    fn skip_whitespace(&mut self) {
        self.remaining = self.remaining.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn consume(&mut self, token: &str) -> bool {
        self.skip_whitespace();
        if let Some(remaining) = self.remaining.strip_prefix(token) {
            self.remaining = remaining;
            true
        } else {
            false
        }
    }

    fn take(&mut self, token: &str) -> Result<(), serde_json::Error> {
        if self.consume(token) {
            Ok(())
        } else {
            Err(de::Error::custom(format!(
                "expected {token:?} in JSON body"
            )))
        }
    }
}
