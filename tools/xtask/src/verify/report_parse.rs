//! Strict Verus root JSON report parsing.

use std::{collections::BTreeMap, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};

#[derive(Debug, Clone, PartialEq)]
pub enum JValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<JValue>),
    Object(BTreeMap<String, JValue>),
}

impl JValue {
    pub fn object(&self) -> Option<&BTreeMap<String, JValue>> {
        match self {
            Self::Object(value) => Some(value),
            _ => None,
        }
    }

    pub fn array(&self) -> Option<&[JValue]> {
        match self {
            Self::Array(value) => Some(value),
            _ => None,
        }
    }

    pub fn string(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn integer(&self) -> Option<i64> {
        match self {
            Self::Number(value) => value.as_i64(),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JValue> {
        self.object()?.get(key)
    }
}

impl fmt::Display for JValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "null"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Number(value) => write!(f, "{value}"),
            Self::String(value) => write!(f, "{value:?}"),
            Self::Array(values) => {
                write!(f, "[")?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{value}")?;
                }
                write!(f, "]")
            }
            Self::Object(values) => write!(f, "{{...{} fields}}", values.len()),
        }
    }
}

impl<'de> Deserialize<'de> for JValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = JValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(JValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(JValue::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(JValue::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(JValue::Number)
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(JValue::String(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(JValue::String(value))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(JValue::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(JValue::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                JValue::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<JValue>()? {
                    values.push(value);
                }
                Ok(JValue::Array(values))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom(format!(
                            "duplicate JSON object field `{key}`"
                        )));
                    }
                    let value = map.next_value::<JValue>()?;
                    values.insert(key, value);
                }
                Ok(JValue::Object(values))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

pub fn parse_root_report(stdout: &str) -> Result<JValue, String> {
    let mut pos = 0;
    while pos < stdout.len() {
        let rest = &stdout[pos..];
        let trimmed = rest.trim_start_matches(char::is_whitespace);
        let consumed = rest.len() - trimmed.len();
        if trimmed.starts_with("verification results::") {
            let Some(newline) = trimmed.find('\n') else {
                return Err("unterminated verification summary".to_string());
            };
            let line = trimmed[..newline].trim();
            let suffix = line
                .strip_prefix("verification results:: ")
                .ok_or_else(|| format!("malformed verification summary `{line}`"))?;
            let Some((verified, errors)) = suffix.split_once(" verified, ") else {
                return Err(format!("malformed verification summary `{line}`"));
            };
            if verified.parse::<usize>().is_err() || errors != "0 errors" {
                return Err(format!(
                    "root verification summary reported errors: `{line}`"
                ));
            }
            pos += consumed + newline + 1;
        } else {
            break;
        }
    }
    let rest = &stdout[pos..];
    if rest.trim().is_empty() {
        return Err("missing Verus JSON root report".to_string());
    }
    let mut deserializer = serde_json::Deserializer::from_str(rest);
    let value = JValue::deserialize(&mut deserializer)
        .map_err(|error| format!("invalid Verus JSON root report: {error}"))?;
    deserializer
        .end()
        .map_err(|error| format!("trailing data after Verus JSON root report: {error}"))?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::verify::manifest::{TARGET, VERUS_COMMIT, VERUS_TOOLCHAIN, VERUS_VERSION};

    #[test]
    fn parser_rejects_duplicate_fields_and_accepts_summaries() {
        let value = parse_root_report(
            "verification results:: 2 verified, 0 errors\n{\"verus\":{},\"verus\":{}}",
        );
        assert!(value.is_err());
        let value = parse_root_report(
            "verification results:: 2 verified, 0 \
             errors\n{\"verus\":{},\"verification-results\":{},\"func-details\":{}}",
        )
        .unwrap();
        assert!(value.get("verus").is_some());
    }

    #[test]
    fn parser_rejects_error_summary() {
        let error =
            parse_root_report("verification results:: 1 verified, 1 errors\n{}").unwrap_err();
        assert!(error.contains("reported errors"));
    }

    #[test]
    fn duplicate_fields_inside_root_report_are_rejected() {
        let json = json!({
            "verus": {
                "version": VERUS_VERSION,
                "commit": VERUS_COMMIT,
                "platform": {"os": "linux", "arch": "x86_64"},
                "profile": "release",
                "toolchain": format!("{VERUS_TOOLCHAIN}-{TARGET}")
            },
            "verification-results": {
                "success": true,
                "errors": 0,
                "verified": 1,
                "encountered-error": false,
                "encountered-vir-error": false,
                "is-verifying-entire-crate": true
            },
            "func-details": {}
        })
        .to_string();
        let broken = json.replacen("\"version\":", "\"version\":\"duplicate\",\"version\":", 1);
        assert!(parse_root_report(&broken).is_err());
    }
}
