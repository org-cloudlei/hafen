//! Query strings as Docker clients send them: `application/x-www-form-urlencoded`, booleans and
//! filters as Moby's `httputils` and `filters` packages read them.

use std::collections::BTreeMap;

use serde_json::Value;

/// The parameters of one request, in order; a name may repeat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query(Vec<(String, String)>);

impl Query {
    /// Parses `a=1&b=x%20y`. Invalid escapes are kept as they are.
    #[must_use]
    pub fn parse(query: Option<&str>) -> Self {
        let pairs = query
            .unwrap_or_default()
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(name), decode(value))
            })
            .collect();
        Self(pairs)
    }

    /// Every parameter, in order.
    #[must_use]
    pub fn pairs(&self) -> &[(String, String)] {
        &self.0
    }

    /// The first value of `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// A boolean as Moby's `httputils.BoolValue` reads it: missing, empty, `0`, `no`, `false`
    /// and `none` are false, anything else is true.
    #[must_use]
    pub fn bool(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "no" | "false" | "none"
            )
        })
    }

    /// An integer parameter; `Ok(None)` if missing or empty.
    pub fn int(&self, name: &str) -> Result<Option<i64>, String> {
        match self.get(name) {
            None | Some("") => Ok(None),
            Some(value) => value.parse().map(Some).map_err(|_| {
                format!(
                    "invalid value for {name}: strconv.Atoi: parsing \"{value}\": invalid syntax"
                )
            }),
        }
    }

    /// The `filters` parameter (`{"key": ["value", …]}`, or the older `{"key": {"value": true}}`).
    pub fn filters(&self) -> Result<Filters, String> {
        let raw = match self.get("filters") {
            None | Some("") => return Ok(Filters::default()),
            Some(raw) => raw,
        };
        let parsed: BTreeMap<String, Value> =
            serde_json::from_str(raw).map_err(|error| format!("invalid filter: {error}"))?;
        let mut filters = BTreeMap::new();
        for (key, values) in parsed {
            let values = match values {
                Value::Array(items) => items
                    .into_iter()
                    .map(|item| match item {
                        Value::String(s) => Ok(s),
                        other => Err(format!("invalid filter: {key}={other}")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Value::Object(map) => map
                    .into_iter()
                    .filter(|(_, on)| on.as_bool().unwrap_or(false))
                    .map(|(value, _)| value)
                    .collect(),
                other => return Err(format!("invalid filter: {key}={other}")),
            };
            filters.insert(key, values);
        }
        Ok(Filters(filters))
    }
}

/// Filters by key; values of one key are alternatives, different keys must all match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters(pub BTreeMap<String, Vec<String>>);

impl Filters {
    #[must_use]
    pub fn values(&self, key: &str) -> &[String] {
        self.0.get(key).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// The first key not in `allowed`.
    #[must_use]
    pub fn unknown_key(&self, allowed: &[&str]) -> Option<&str> {
        self.0
            .keys()
            .map(String::as_str)
            .find(|key| !allowed.contains(key))
    }
}

/// Percent-decoding with `+` as space.
fn decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high << 4 | low);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_form_encoding() {
        let query = Query::parse(Some("name=my%2Dapp&cmd=a+b&bad=%zz&end=%4"));
        assert_eq!(query.get("name"), Some("my-app"));
        assert_eq!(query.get("cmd"), Some("a b"));
        assert_eq!(query.get("bad"), Some("%zz"));
        assert_eq!(query.get("end"), Some("%4"));
        assert_eq!(query.get("missing"), None);
        assert_eq!(Query::parse(None), Query::default());
    }

    #[test]
    fn booleans_like_moby() {
        let query = Query::parse(Some("a=1&b=true&c=0&d=false&e=&f=no&g=None&h=yes"));
        for (name, value) in [
            ("a", true),
            ("b", true),
            ("c", false),
            ("d", false),
            ("e", false),
            ("f", false),
            ("g", false),
            ("h", true),
            ("missing", false),
        ] {
            assert_eq!(query.bool(name), value, "{name}");
        }
    }

    #[test]
    fn integers() {
        let query = Query::parse(Some("t=5&neg=-1&empty=&bad=x"));
        assert_eq!(query.int("t"), Ok(Some(5)));
        assert_eq!(query.int("neg"), Ok(Some(-1)));
        assert_eq!(query.int("empty"), Ok(None));
        assert_eq!(query.int("missing"), Ok(None));
        assert!(query.int("bad").is_err());
    }

    #[test]
    fn filters_in_both_formats() {
        let query = Query::parse(Some(
            "filters=%7B%22status%22%3A%5B%22running%22%2C%22exited%22%5D%7D",
        ));
        let filters = query.filters().expect("valid");
        assert_eq!(filters.values("status"), ["running", "exited"]);
        assert_eq!(filters.values("label"), &[] as &[String]);

        let legacy = Query::parse(Some(r#"filters={"label":{"a=b":true,"off":false}}"#));
        assert_eq!(legacy.filters().expect("valid").values("label"), ["a=b"]);

        assert!(Query::parse(Some("filters=nope")).filters().is_err());
        assert!(
            Query::parse(Some(r#"filters={"a":[1]}"#))
                .filters()
                .is_err()
        );
        assert_eq!(
            Query::parse(Some("filters=")).filters(),
            Ok(Filters::default())
        );
    }
}
