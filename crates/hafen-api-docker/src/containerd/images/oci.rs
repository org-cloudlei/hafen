//! The OCI (and Docker v2) JSON documents the image endpoints read beyond what
//! [`resolve_target`](super::super::image) needs: the manifest's sizes and a typed view of the
//! image configuration. Pure; the blobs come from containerd's content store.

use serde::Deserialize;

/// A content descriptor inside a JSON document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Descriptor {
    pub(crate) media_type: String,
    pub(crate) digest: String,
    pub(crate) size: i64,
}

/// An image manifest: configuration and layers.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    /// Empty in old Docker manifests, which say it only in the descriptor.
    pub(crate) media_type: String,
    pub(crate) config: Descriptor,
    pub(crate) layers: Vec<Descriptor>,
}

/// An image configuration (OCI `application/vnd.oci.image.config.v1+json`, Docker's is a
/// superset).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct ImageConfig {
    pub(crate) created: String,
    pub(crate) author: String,
    pub(crate) architecture: String,
    pub(crate) os: String,
    pub(crate) variant: String,
    #[serde(rename = "os.version")]
    pub(crate) os_version: String,
    /// The container defaults (`Env`, `Cmd`, `Labels`, ...), kept as JSON.
    pub(crate) config: Option<serde_json::Value>,
    pub(crate) rootfs: RootFs,
    pub(crate) comment: String,
    pub(crate) docker_version: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct RootFs {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) diff_ids: Vec<String>,
}

impl ImageConfig {
    /// `config.Labels`, if any.
    pub(crate) fn labels(&self) -> std::collections::BTreeMap<String, String> {
        self.config
            .as_ref()
            .and_then(|c| c.get("Labels"))
            .and_then(|l| l.as_object())
            .map_or_else(Default::default, |labels| {
                labels
                    .iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                    .collect()
            })
    }
}

/// Seconds since the Unix epoch of an RFC 3339 time (`2024-01-02T03:04:05.123Z`,
/// `…+02:00`); `None` if it is not one.
pub(crate) fn unix_seconds(time: &str) -> Option<i64> {
    let parse = |s: &str| s.parse::<i64>().ok();
    let (date, rest) = time.split_once(['T', 't', ' '])?;
    let mut date = date.splitn(3, '-');
    let (year, month, day) = (
        parse(date.next()?)?,
        parse(date.next()?)?,
        parse(date.next()?)?,
    );
    let (clock, offset) = rest.split_at(rest.find(['Z', 'z', '+', '-'])?);
    let mut clock = clock.split(':');
    let (hour, minute) = (parse(clock.next()?)?, parse(clock.next()?)?);
    let second = parse(clock.next()?.split('.').next()?)?;
    let offset = match offset {
        "Z" | "z" => 0,
        _ => {
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let (h, m) = offset[1..].split_once(':')?;
            sign * (parse(h)? * 3600 + parse(m)? * 60)
        }
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_manifest_sizes() {
        let manifest: Manifest = serde_json::from_str(
            r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
                "config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:c","size":5},
                "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"sha256:l","size":7}]}"#,
        )
        .expect("valid manifest");
        assert_eq!(
            manifest.media_type,
            "application/vnd.oci.image.manifest.v1+json"
        );
        assert_eq!((manifest.config.size, manifest.layers[0].size), (5, 7));
    }

    #[test]
    fn reads_a_docker_config() {
        let config: ImageConfig = serde_json::from_str(
            r#"{"architecture":"arm64","os":"linux","variant":"v8","created":"2024-01-27T00:30:56Z",
                "docker_version":"20.10.23","config":{"Cmd":["/bin/sh"],"Labels":{"a":"b","n":null}},
                "rootfs":{"type":"layers","diff_ids":["sha256:d1"]},"history":[]}"#,
        )
        .expect("valid config");
        assert_eq!(config.rootfs.diff_ids, ["sha256:d1"]);
        assert_eq!(
            config.labels().into_iter().collect::<Vec<_>>(),
            [("a".into(), "b".into())]
        );
        assert_eq!(config.docker_version, "20.10.23");
    }

    #[test]
    fn rfc3339_times() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2024-01-27T00:30:56Z"), Some(1_706_315_456));
        assert_eq!(
            unix_seconds("2024-01-27T00:30:56.123456789Z"),
            Some(1_706_315_456)
        );
        assert_eq!(
            unix_seconds("2024-01-27T02:30:56+02:00"),
            Some(1_706_315_456)
        );
        assert_eq!(unix_seconds("2000-02-29T12:00:00-01:30"), Some(951_831_000));
        assert_eq!(unix_seconds(""), None);
        assert_eq!(unix_seconds("2024-13-01T00:00:00Z"), None);
        assert_eq!(unix_seconds("yesterday"), None);
    }
}
