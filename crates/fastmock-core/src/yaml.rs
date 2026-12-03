//! YAML documents read into JSON values with a budget of values. The parser replays an anchored
//! node for every alias, so a small document with nested aliases could otherwise expand into
//! billions of values.

use std::cell::Cell;
use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Values (scalars, sequences and mappings, aliases counted at every use) one document may have.
pub const MAX_YAML_VALUES: usize = 2_000_000;

/// Parses a YAML document into a JSON value, failing once it would hold more than `max_values`
/// values.
pub fn from_str_bounded(text: &str, max_values: usize) -> anyhow::Result<Value> {
    let budget = Cell::new(max_values);
    Node(&budget)
        .deserialize(serde_yaml_ng::Deserializer::from_str(text))
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[derive(Clone, Copy)]
struct Node<'a>(&'a Cell<usize>);

impl Node<'_> {
    fn take<E: de::Error>(&self) -> Result<(), E> {
        match self.0.get() {
            0 => Err(E::custom(
                "the YAML document expands into too many values (check its aliases)",
            )),
            n => {
                self.0.set(n - 1);
                Ok(())
            }
        }
    }

    fn number<E: de::Error>(&self, f: f64) -> Result<Value, E> {
        self.take()?;
        Ok(Number::from_f64(f).map_or(Value::Null, Value::Number))
    }
}

impl<'de> DeserializeSeed<'de> for Node<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a YAML value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        self.take()?;
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        self.take()?;
        Ok(Value::from(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        self.take()?;
        Ok(Value::from(v))
    }

    fn visit_i128<E: de::Error>(self, v: i128) -> Result<Value, E> {
        match i64::try_from(v) {
            Ok(i) => self.visit_i64(i),
            Err(_) => match u64::try_from(v) {
                Ok(u) => self.visit_u64(u),
                Err(_) => self.number(v as f64),
            },
        }
    }

    fn visit_u128<E: de::Error>(self, v: u128) -> Result<Value, E> {
        match u64::try_from(v) {
            Ok(u) => self.visit_u64(u),
            Err(_) => self.number(v as f64),
        }
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        self.number(v)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        self.take()?;
        Ok(Value::String(v.to_string()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        self.take()?;
        Ok(Value::String(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        self.take()?;
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        self.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        self.take()?;
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(self)? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        self.take()?;
        let mut out = Map::new();
        while let Some(k) = map.next_key_seed(Key(self.0))? {
            let v = map.next_value_seed(self)?;
            out.insert(k, v);
        }
        Ok(Value::Object(out))
    }
}

/// A mapping key as text; scalar keys such as `200:` or `true:` become strings.
struct Key<'a>(&'a Cell<usize>);

impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<String, D::Error> {
        d.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Key<'_> {
    type Value = String;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a scalar mapping key")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<String, E> {
        Node(self.0).take()?;
        Ok(v.to_string())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<String, E> {
        Node(self.0).take()?;
        Ok(v)
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<String, E> {
        self.visit_string(v.to_string())
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<String, E> {
        self.visit_string(v.to_string())
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<String, E> {
        self.visit_string(v.to_string())
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<String, E> {
        self.visit_string(v.to_string())
    }

    fn visit_unit<E: de::Error>(self) -> Result<String, E> {
        self.visit_string("null".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_read_like_serde_yaml() {
        let text = "openapi: 3.0.3\npaths:\n  /a:\n    get:\n      responses:\n        200: {description: ok}\n        1.0: {description: f}\n        default: &d {description: d, x: [1, 2.5, true, null, ~]}\n        404: *d\nbig: 18446744073709551615\n";
        let want: Value = serde_yaml_ng::from_str(text).unwrap();
        assert_eq!(from_str_bounded(text, MAX_YAML_VALUES).unwrap(), want);
    }

    #[test]
    fn alias_bombs_stop_at_the_budget() {
        let n = 2000;
        let text = format!(
            "a: &a [{}]\nb: [{}]\n",
            vec!["0"; n].join(","),
            vec!["*a"; n].join(",")
        );
        assert!(text.len() < 20_000);
        let started = std::time::Instant::now();
        let e = from_str_bounded(&text, MAX_YAML_VALUES)
            .unwrap_err()
            .to_string();
        assert!(e.contains("too many values"), "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert!(from_str_bounded("a: [1, 2]\n", 5).is_ok());
        assert!(from_str_bounded("a: [1, 2]\n", 4).is_err());
    }
}
