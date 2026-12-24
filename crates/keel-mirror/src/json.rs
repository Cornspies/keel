//! Reading what other servers send: only the fields that keel needs, and no
//! longer lists than it needs. So an answer can't take much more memory than
//! its own length, whatever is in it. (As a `serde_json::Value`, one with
//! some megabytes of zeros takes hundreds.)

use std::fmt;
use std::marker::PhantomData;

use serde::de::{Deserialize, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// A field's value, if it's a simple one. Servers send `null` in many
/// places, so something else than expected counts as nothing.
enum Simple {
    Text(String),
    Number(i64),
    Flag(bool),
    Other,
}

impl<'de> Deserialize<'de> for Simple {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Any;
        impl<'de> Visitor<'de> for Any {
            type Value = Simple;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a value")
            }
            fn visit_str<E>(self, text: &str) -> Result<Simple, E> {
                Ok(Simple::Text(text.to_owned()))
            }
            fn visit_string<E>(self, text: String) -> Result<Simple, E> {
                Ok(Simple::Text(text))
            }
            fn visit_i64<E>(self, number: i64) -> Result<Simple, E> {
                Ok(Simple::Number(number))
            }
            fn visit_u64<E>(self, number: u64) -> Result<Simple, E> {
                Ok(i64::try_from(number).map_or(Simple::Other, Simple::Number))
            }
            fn visit_bool<E>(self, flag: bool) -> Result<Simple, E> {
                Ok(Simple::Flag(flag))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Simple, E> {
                Ok(Simple::Other)
            }
            fn visit_unit<E>(self) -> Result<Simple, E> {
                Ok(Simple::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, items: A) -> Result<Simple, A::Error> {
                IgnoredAny.visit_seq(items).map(|_| Simple::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, entries: A) -> Result<Simple, A::Error> {
                IgnoredAny.visit_map(entries).map(|_| Simple::Other)
            }
        }
        deserializer.deserialize_any(Any)
    }
}

/// A text, or an empty one.
pub(crate) fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(match Simple::deserialize(deserializer)? {
        Simple::Text(text) => text,
        _ => String::new(),
    })
}

pub(crate) fn number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    Ok(match Simple::deserialize(deserializer)? {
        Simple::Number(number) => Some(number),
        _ => None,
    })
}

pub(crate) fn flag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(matches!(Simple::deserialize(deserializer)?, Simple::Flag(true)))
}

/// The Unix time of an RFC 3339 timestamp.
pub(crate) fn time<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    let text = text(deserializer)?;
    Ok(OffsetDateTime::parse(&text, &Rfc3339).ok().map(OffsetDateTime::unix_timestamp).filter(|t| *t > 0))
}

/// The first `MAX` entries of a list; none of `null`.
#[derive(Debug)]
pub(crate) struct List<T, const MAX: usize> {
    pub(crate) items: Vec<T>,
    /// There are more.
    pub(crate) cut: bool,
}

impl<T, const MAX: usize> Default for List<T, MAX> {
    fn default() -> Self {
        Self { items: Vec::new(), cut: false }
    }
}

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for List<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct First<T, const MAX: usize>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for First<T, MAX> {
            type Value = List<T, MAX>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list")
            }
            fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
                Ok(List::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while items.len() < MAX {
                    match entries.next_element()? {
                        Some(item) => items.push(item),
                        None => return Ok(List { items, cut: false }),
                    }
                }
                let mut cut = false;
                while entries.next_element::<IgnoredAny>()?.is_some() {
                    cut = true;
                }
                Ok(List { items, cut })
            }
        }
        deserializer.deserialize_any(First(PhantomData))
    }
}

/// Names with texts, such as HTTP headers: the first 50 of them.
pub(crate) fn pairs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<(String, String)>, D::Error> {
    struct Pairs;
    impl<'de> Visitor<'de> for Pairs {
        type Value = Vec<(String, String)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("names with texts")
        }
        fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
            let mut pairs = Vec::new();
            while pairs.len() < 50 {
                match entries.next_entry::<String, Simple>()? {
                    Some((name, Simple::Text(text))) => pairs.push((name, text)),
                    Some(_) => {}
                    None => return Ok(pairs),
                }
            }
            IgnoredAny.visit_map(entries).map(|_| pairs)
        }
    }
    deserializer.deserialize_any(Pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default)]
    struct Thing {
        #[serde(deserialize_with = "text")]
        name: String,
        #[serde(deserialize_with = "number")]
        size: Option<i64>,
        #[serde(deserialize_with = "flag")]
        draft: bool,
        #[serde(deserialize_with = "time")]
        at: Option<i64>,
        parts: List<Thing, 2>,
        #[serde(deserialize_with = "pairs")]
        header: Vec<(String, String)>,
        whose: Option<Box<Thing>>,
    }

    fn read(json: &str) -> Thing {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn only_what_is_needed() {
        let thing = read(
            r#"{ "name": "a\u00e4", "size": 5, "draft": true, "at": "2024-01-02T03:04:05Z", "other": [[{}]],
                 "parts": [{ "name": "b" }, {}, { "name": "d" }], "header": { "X": "1", "Y": 2 }, "whose": { "name": "c" } }"#,
        );
        assert_eq!((thing.name.as_str(), thing.size, thing.draft, thing.at), ("aä", Some(5), true, Some(1_704_164_645)));
        assert_eq!((thing.parts.items.len(), thing.parts.cut, thing.parts.items[0].name.as_str()), (2, true, "b"));
        assert_eq!(thing.header, [("X".to_owned(), "1".to_owned())]);
        assert_eq!(thing.whose.unwrap().name, "c");
    }

    #[test]
    fn other_things_than_expected() {
        for json in [
            "{}",
            r#"{ "name": null, "size": null, "draft": null, "at": null, "parts": null, "header": null, "whose": null }"#,
            r#"{ "name": 1, "size": "5", "draft": 1, "at": "yesterday", "parts": [], "header": {} }"#,
            r#"{ "name": ["a"], "size": 1.5, "draft": {}, "at": { "a": [1] }, "size": null }"#,
            r#"{ "size": 99999999999999999999, "at": "1900-01-01T00:00:00Z" }"#,
        ] {
            match serde_json::from_str::<Thing>(json) {
                Ok(t) => {
                    assert_eq!((t.name.as_str(), t.size, t.draft, t.at), ("", None, false, None), "{json}");
                    assert!(t.parts.items.is_empty() && !t.parts.cut && t.header.is_empty() && t.whose.is_none(), "{json}");
                }
                // Whether a repeated field is fine isn't up to this.
                Err(e) => assert!(e.to_string().contains("duplicate field"), "{json}: {e}"),
            }
        }
        assert_eq!(read(r#"{ "parts": [{}, {}] }"#).parts.items.len(), 2);
        assert!(!read(r#"{ "parts": [{}, {}] }"#).parts.cut, "exactly as many as there may be");
        let many: String = (0..60).map(|n| format!(r#""h{n}": "x","#)).collect();
        assert_eq!(read(&format!(r#"{{ "header": {{ {many} "last": "y" }}, "size": 1 }}"#)).header.len(), 50);
        // A very deep one is refused, or skipped, but doesn't end keel.
        let deep = format!(r#"{{ "name": {}{} }}"#, "[".repeat(1_000_000), "]".repeat(1_000_000));
        let _ = serde_json::from_str::<Thing>(&deep);
        let deep = format!("{}{}", r#"{ "whose": "#.repeat(100_000), "}".repeat(100_000));
        assert!(serde_json::from_str::<Thing>(&deep).is_err());
    }
}
