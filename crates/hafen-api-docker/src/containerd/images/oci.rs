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

impl Manifest {
    /// Bytes of the image's content: the manifest itself (`manifest_len`), its configuration and
    /// its layers. The sizes come from the registry, so the sum saturates instead of overflowing
    /// and a negative size counts as 0.
    pub(crate) fn content_size(&self, manifest_len: i64) -> i64 {
        std::iter::once(&self.config)
            .chain(&self.layers)
            .fold(manifest_len.max(0), |sum, descriptor| {
                sum.saturating_add(descriptor.size.max(0))
            })
    }
}

/// An image configuration (OCI `application/vnd.oci.image.config.v1+json`, Docker's is a
/// superset).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct ImageConfig {
    #[serde(deserialize_with = "crate::serde_util::null_default")]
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
    pub(crate) history: Vec<History>,
}

/// One entry of an image's history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct History {
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub(crate) created: String,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub(crate) created_by: String,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub(crate) comment: String,
    /// The step changed no file: no layer of the image belongs to it.
    pub(crate) empty_layer: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct RootFs {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    pub(crate) diff_ids: Vec<String>,
}

impl ImageConfig {
    /// The image's comment as Moby's `docker inspect` reports it: the config's own, else that of
    /// the last history entry (where `docker import --message` and `docker commit` put it).
    pub(crate) fn comment(&self) -> &str {
        if self.comment.is_empty() {
            self.history
                .last()
                .map_or("", |entry| entry.comment.as_str())
        } else {
            &self.comment
        }
    }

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
/// `…+02:00`); `None` if it is not one. Every field must be in its RFC 3339 range (years
/// 0000–9999), so a hostile `created` cannot overflow the arithmetic.
pub(crate) fn unix_seconds(time: &str) -> Option<i64> {
    let field = |s: &str, max: i64| s.parse::<i64>().ok().filter(|n| (0..=max).contains(n));
    let (date, rest) = time.split_once(['T', 't', ' '])?;
    let mut date = date.splitn(3, '-');
    let (year, month, day) = (
        field(date.next()?, 9999)?,
        field(date.next()?, 12)?,
        field(date.next()?, 31)?,
    );
    let (clock, offset) = rest.split_at(rest.find(['Z', 'z', '+', '-'])?);
    let mut clock = clock.split(':');
    let (hour, minute) = (field(clock.next()?, 23)?, field(clock.next()?, 59)?);
    // 60: a leap second.
    let second = field(clock.next()?.split('.').next()?, 60)?;
    let offset = match offset {
        "Z" | "z" => 0,
        _ => {
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let (h, m) = offset[1..].split_once(':')?;
            sign * (field(h, 23)? * 3600 + field(m, 59)? * 60)
        }
    };
    if month == 0 || day == 0 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// Nanoseconds since the Unix epoch of an RFC 3339 time, with its fraction (up to nine digits);
/// `None` where [`unix_seconds`] has none.
pub(crate) fn unix_nanos(time: &str) -> Option<i128> {
    let seconds = unix_seconds(time)?;
    let (_, clock) = time.split_once(['T', 't', ' '])?;
    let nanos = clock.split_once('.').map_or(0, |(_, fraction)| {
        let digits: String = fraction
            .chars()
            .take_while(char::is_ascii_digit)
            .take(9)
            .collect();
        format!("{digits:0<9}").parse::<i128>().unwrap_or(0)
    });
    Some(i128::from(seconds) * 1_000_000_000 + nanos)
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

/// Fuzzing hook (`fuzz/`, `--cfg fuzzing`): the parsers a registry's documents reach.
#[cfg(fuzzing)]
pub(crate) fn fuzz(data: &[u8]) {
    if let Ok(manifest) = serde_json::from_slice::<Manifest>(data) {
        let _ = manifest.content_size(i64::try_from(data.len()).unwrap_or(i64::MAX));
    }
    if let Ok(config) = serde_json::from_slice::<ImageConfig>(data) {
        let _ = config.labels();
        let _ = unix_seconds(&config.created);
        let _ = unix_nanos(&config.created);
    }
    if let Ok(time) = std::str::from_utf8(data) {
        let _ = unix_seconds(time);
    }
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
    fn content_size_saturates_on_hostile_sizes() {
        let manifest: Manifest = serde_json::from_str(&format!(
            r#"{{"config":{{"size":{max}}},"layers":[{{"size":{max}}},{{"size":-5}}]}}"#,
            max = i64::MAX
        ))
        .expect("valid manifest");
        assert_eq!(manifest.content_size(100), i64::MAX);
        let small: Manifest =
            serde_json::from_str(r#"{"config":{"size":5},"layers":[{"size":7},{"size":-3}]}"#)
                .expect("valid manifest");
        assert_eq!(small.content_size(10), 22);
    }

    #[test]
    fn scratch_builds_can_have_a_null_timestamp_and_no_layers() {
        let config: ImageConfig =
            serde_json::from_str(r#"{"created":null,"rootfs":{"type":"layers","diff_ids":null}}"#)
                .expect("metadata-only BuildKit image");
        assert_eq!(config.created, "");
        assert_eq!(config.rootfs.diff_ids, Vec::<String>::new());
        assert!(serde_json::from_str::<ImageConfig>(r#"{"created":42}"#).is_err());
        assert!(serde_json::from_str::<ImageConfig>(r#"{"rootfs":{"diff_ids":{}}}"#).is_err());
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
        assert_eq!(config.comment(), "");
    }

    #[test]
    fn the_comment_falls_back_to_the_history() {
        let config: ImageConfig = serde_json::from_str(
            r#"{"history":[{"created_by":"x"},{"comment":"Imported from -"}]}"#,
        )
        .expect("valid config");
        assert_eq!(config.comment(), "Imported from -");
        let config: ImageConfig =
            serde_json::from_str(r#"{"comment":"own","history":[{"comment":"h"}]}"#)
                .expect("valid config");
        assert_eq!(config.comment(), "own");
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

    #[test]
    fn nanoseconds_keep_the_fraction() {
        assert_eq!(
            unix_nanos("2023-11-14T22:13:20.123456789Z"),
            Some(1_700_000_000_123_456_789)
        );
        assert_eq!(
            unix_nanos("2023-11-15T00:13:20.5+02:00"),
            Some(1_700_000_000_500_000_000)
        );
        assert_eq!(
            unix_nanos("2023-11-14T22:13:20.1234567891Z"),
            Some(1_700_000_000_123_456_789)
        );
        assert_eq!(
            unix_nanos("2023-11-14T22:13:20Z"),
            Some(1_700_000_000_000_000_000)
        );
        assert_eq!(unix_nanos(""), None);
    }

    #[test]
    fn rfc3339_fields_out_of_range_are_no_time() {
        // Found by the `image_manifest` fuzz target: these overflowed the arithmetic.
        assert_eq!(
            unix_seconds("0224-01-3T02:30:5.6+7000000000000000003:0"),
            None
        );
        assert_eq!(unix_seconds("99999999999999-01-01T00:00:00Z"), None);
        assert_eq!(unix_seconds("2024-01-01T9223372036854775807:00:00Z"), None);
        assert_eq!(unix_seconds("2024-01-01T24:00:00Z"), None);
        assert_eq!(unix_seconds("2024-01-01T00:00:00+24:00"), None);
        assert_eq!(unix_seconds("2024-01-01T00:00:-1Z"), None);
        assert_eq!(unix_seconds("2016-12-31T23:59:60Z"), Some(1_483_228_800));
        assert_eq!(
            unix_seconds("9999-12-31T23:59:59-23:59"),
            Some(253_402_387_139)
        );
    }
}
