//! The outline of a JSON document, read without building the document.
//!
//! A command's output can be several megabytes of JSON that no formatter knows,
//! such as an array of millions of numbers. Its tree takes many times the room
//! of the text, and the formatters only need a few key names to tell whether
//! the document is theirs.

use std::collections::BTreeSet;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

/// Keys by which the formatters recognize their tool's report.
#[derive(Clone, Copy, Debug)]
pub(super) enum Key {
    Diagnostics,
    Errors,
    Stats,
    Suites,
    NumTotalTests,
    TestResults,
    Issues,
    FilePath,
    Messages,
    Code,
    Filename,
    Location,
}

impl Key {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "diagnostics" => Self::Diagnostics,
            "errors" => Self::Errors,
            "stats" => Self::Stats,
            "suites" => Self::Suites,
            "numTotalTests" => Self::NumTotalTests,
            "testResults" => Self::TestResults,
            "Issues" => Self::Issues,
            "filePath" => Self::FilePath,
            "messages" => Self::Messages,
            "code" => Self::Code,
            "filename" => Self::Filename,
            "location" => Self::Location,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
struct KeySet(u16);

impl KeySet {
    fn set(&mut self, key: Key, present: bool) {
        let bit = 1 << key as u16;
        if present {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }

    fn has_all(self, keys: &[Key]) -> bool {
        keys.iter().all(|key| self.0 & (1 << *key as u16) != 0)
    }
}

/// Which known keys a JSON document has at its top.
#[derive(Debug, Default)]
pub(super) struct JsonShape {
    is_array: bool,
    /// Keys of a top-level object.
    keys: KeySet,
    /// Those of `keys` whose value is an array.
    array_keys: KeySet,
    /// The different sets of keys that the elements of a top-level array have.
    element_keys: BTreeSet<KeySet>,
}

impl JsonShape {
    /// The shape of `text`, or nothing when `serde_json::Value` can't hold it.
    pub(super) fn of(text: &str) -> Option<Self> {
        #[cfg(test)]
        SHAPE_SCANS.with(|count| count.set(count.get() + 1));
        let mut deserializer = serde_json::Deserializer::from_str(text);
        let shape = Look::AtElements.deserialize(&mut deserializer).ok()?;
        deserializer.end().ok()?;
        Some(shape)
    }

    /// Whether the document is an object with all `keys`.
    pub(super) fn has(&self, keys: &[Key]) -> bool {
        self.keys.has_all(keys)
    }

    /// Whether the document is an object with an array under `key`.
    pub(super) fn has_array(&self, key: Key) -> bool {
        self.array_keys.has_all(&[key])
    }

    /// Whether the document is an array and one of its elements is an object
    /// with all `keys`.
    pub(super) fn an_element_has(&self, keys: &[Key]) -> bool {
        self.element_keys
            .iter()
            .any(|element| element.has_all(keys))
    }
}

#[cfg(test)]
thread_local! {
    /// Documents read for their shape on this thread.
    pub(super) static SHAPE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How closely to look at a value while reading past it.
///
/// Every value is read with `deserialize_any`, as `serde_json::Value` reads it.
/// `serde::de::IgnoredAny` would be quicker, but it lets through numbers out of
/// range, broken surrogate pairs and any depth of nesting. A document with one
/// of those has no tree, so no formatter may claim it.
#[derive(Clone, Copy)]
enum Look {
    /// Note the keys, and those of the elements when it is an array.
    AtElements,
    /// Note the keys.
    AtKeys,
    /// Note only whether it is an array.
    Past,
}

impl<'de> DeserializeSeed<'de> for Look {
    type Value = JsonShape;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<JsonShape, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Look {
    type Value = JsonShape;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_unit<E>(self) -> Result<JsonShape, E> {
        Ok(JsonShape::default())
    }

    fn visit_bool<E>(self, _: bool) -> Result<JsonShape, E> {
        Ok(JsonShape::default())
    }

    fn visit_i64<E>(self, _: i64) -> Result<JsonShape, E> {
        Ok(JsonShape::default())
    }

    fn visit_u64<E>(self, _: u64) -> Result<JsonShape, E> {
        Ok(JsonShape::default())
    }

    fn visit_f64<E>(self, _: f64) -> Result<JsonShape, E> {
        Ok(JsonShape::default())
    }

    fn visit_str<E>(self, _: &str) -> Result<JsonShape, E> {
        Ok(JsonShape::default())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut elements: A) -> Result<JsonShape, A::Error> {
        let mut shape = JsonShape {
            is_array: true,
            ..JsonShape::default()
        };
        let look = match self {
            Self::AtElements => Self::AtKeys,
            Self::AtKeys | Self::Past => Self::Past,
        };
        while let Some(element) = elements.next_element_seed(look)? {
            if element.keys != KeySet::default() {
                shape.element_keys.insert(element.keys);
            }
        }
        Ok(shape)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<JsonShape, A::Error> {
        let mut shape = JsonShape::default();
        while let Some(key) = entries.next_key_seed(KeyName)? {
            let value = entries.next_value_seed(Self::Past)?;
            if let (Self::AtElements | Self::AtKeys, Some(key)) = (self, key) {
                shape.keys.set(key, true);
                // The last of two equal keys counts, as in a tree.
                shape.array_keys.set(key, value.is_array);
            }
        }
        Ok(shape)
    }
}

/// Reads an object's key, which may be written with escapes.
struct KeyName;

impl<'de> DeserializeSeed<'de> for KeyName {
    type Value = Option<Key>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Option<Key>, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for KeyName {
    type Value = Option<Key>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E>(self, name: &str) -> Result<Option<Key>, E> {
        Ok(Key::named(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Texts at the edges of what a tree accepts, and documents whose known
    /// keys stand in different places.
    fn documents() -> Vec<String> {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let mut documents: Vec<String> = [
            "{}",
            "[]",
            "[1,-2,3.5,1e3,true,false,null,\"text\",{},[]]",
            "[1,]",
            "[1 2]",
            "{\"a\":1,}",
            "{\"a\"}",
            "{1:2}",
            "[01]",
            "[-]",
            "[1e999]",
            "[-0,18446744073709551616]",
            r#"["\ud800"]"#,
            r#"["\ud83d\ude00"]"#,
            r#"["\x"]"#,
            "[\"tab\there\"]",
            r#"{"\ud800":1}"#,
            "[] x",
            "[][]",
            "[nul]",
            "[\"open",
            r#"{"diagnostics":null}"#,
            r#"{"errors":[]}"#,
            r#"{"\u0065rrors":[1]}"#,
            r#"{"stats":{},"suites":[]}"#,
            r#"{"stats":{"suites":[]}}"#,
            r#"{"numTotalTests":1,"testResults":[]}"#,
            r#"{"Issues":[]}"#,
            r#"{"Issues":null}"#,
            r#"{"Issues":[],"Issues":null}"#,
            r#"{"Issues":null,"Issues":[]}"#,
            r#"{"data":{"Issues":[]}}"#,
            r#"[{"Issues":[]}]"#,
            r#"[{"filePath":"a.js","messages":[]}]"#,
            r#"[1,{"filePath":"a.js"},{"messages":[]}]"#,
            r#"[1,{"filePath":"a.js"},{"messages":[],"filePath":1}]"#,
            r#"[[{"filePath":"a.js","messages":[]}]]"#,
            r#"{"filePath":"a.js","messages":[]}"#,
            r#"[{"code":1,"filename":2,"location":null}]"#,
            r#"[{"code":1,"filename":2},{"location":null}]"#,
            r#"[{"filePath":1e999,"messages":[]}]"#,
        ]
        .map(String::from)
        .into();
        documents.extend([126, 127, 128, 129, 200].map(nested));
        documents
    }

    #[test]
    fn a_shape_tells_what_the_tree_tells() {
        let (mut trees, mut refused) = (0, 0);
        for text in documents() {
            let tree = serde_json::from_str::<Value>(&text).ok();
            let shape = JsonShape::of(&text);
            assert_eq!(shape.is_some(), tree.is_some(), "{text}");
            let (Some(tree), Some(shape)) = (tree, shape) else {
                refused += 1;
                continue;
            };
            trees += 1;
            for (key, name) in [
                (Key::Diagnostics, "diagnostics"),
                (Key::Errors, "errors"),
                (Key::Stats, "stats"),
                (Key::Suites, "suites"),
                (Key::NumTotalTests, "numTotalTests"),
                (Key::TestResults, "testResults"),
                (Key::Issues, "Issues"),
                (Key::FilePath, "filePath"),
                (Key::Messages, "messages"),
                (Key::Code, "code"),
                (Key::Filename, "filename"),
                (Key::Location, "location"),
            ] {
                let value = tree.get(name);
                assert_eq!(shape.has(&[key]), value.is_some(), "{name} in {text}");
                assert_eq!(
                    shape.has_array(key),
                    value.is_some_and(Value::is_array),
                    "array {name} in {text}"
                );
            }
            let an_element_has = |names: &[&str]| {
                tree.as_array().is_some_and(|elements| {
                    elements
                        .iter()
                        .any(|element| names.iter().all(|name| element.get(name).is_some()))
                })
            };
            assert_eq!(
                shape.an_element_has(&[Key::FilePath, Key::Messages]),
                an_element_has(&["filePath", "messages"]),
                "{text}"
            );
            assert_eq!(
                shape.an_element_has(&[Key::Code, Key::Filename, Key::Location]),
                an_element_has(&["code", "filename", "location"]),
                "{text}"
            );
        }
        assert!(
            trees > 15 && refused > 10,
            "{trees} trees, {refused} refused"
        );
    }
}
