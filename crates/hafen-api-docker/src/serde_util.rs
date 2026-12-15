//! Deserialization helpers for JSON as Go clients write it.

use serde::{Deserialize, Deserializer};

/// A field Go clients may send as `null` (nil slices and maps): `null` becomes the default.
pub(crate) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Docker's `StrSlice` (`Cmd`, `Entrypoint`, `Shell`): an array of strings, a single string, or
/// `null`.
pub(crate) fn str_slice<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrSlice {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        Option::<StrSlice>::deserialize(deserializer)?.map(|value| match value {
            StrSlice::One(one) => vec![one],
            StrSlice::Many(many) => many,
        }),
    )
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Fields {
        #[serde(default, deserialize_with = "super::null_default")]
        env: Vec<String>,
        #[serde(default, deserialize_with = "super::str_slice")]
        cmd: Option<Vec<String>>,
    }

    fn parse(json: &str) -> Fields {
        serde_json::from_str(json).expect("valid")
    }

    #[test]
    fn null_becomes_the_default() {
        assert_eq!(parse(r#"{"env": null}"#).env, Vec::<String>::new());
        assert_eq!(parse("{}").env, Vec::<String>::new());
        assert_eq!(parse(r#"{"env": ["A=1"]}"#).env, ["A=1"]);
    }

    #[test]
    fn str_slice_takes_a_string_or_an_array() {
        assert_eq!(
            parse(r#"{"cmd": "ls -l"}"#).cmd,
            Some(vec!["ls -l".to_owned()])
        );
        assert_eq!(
            parse(r#"{"cmd": ["ls", "-l"]}"#).cmd,
            Some(vec!["ls".to_owned(), "-l".to_owned()])
        );
        assert_eq!(parse(r#"{"cmd": null}"#).cmd, None);
        assert_eq!(parse("{}").cmd, None);
        assert_eq!(parse(r#"{"cmd": []}"#).cmd, Some(Vec::new()));
    }
}
