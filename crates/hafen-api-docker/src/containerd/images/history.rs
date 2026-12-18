//! `docker history` (`GET /images/{name}/history`) as Moby's containerd image service answers
//! it: one entry per history record of the image's configuration, newest first, with the disk
//! usage of each layer's snapshot. Only the newest entry carries the image id and its tags;
//! the others are `<missing>`, as for any image not built by the classic builder.

use hafen_containerd::services::snapshots::v1::UsageRequest;
use tonic::Code;

use super::commit::chain_id;
use super::oci::{self, ImageConfig};
use super::{ContainerdImages, DANGLING_PREFIX, SNAPSHOTTER, image_error, manifests};
use crate::images::{HistoryItem, ImageError, Platform, Reference};

/// The id of every entry below the newest one.
const MISSING: &str = "<missing>";

impl ContainerdImages {
    /// The history of the image `name`, for `platform` if one is given.
    pub(super) async fn history_of(
        &self,
        name: &str,
        platform: Option<&Platform>,
    ) -> Result<Vec<HistoryItem>, ImageError> {
        let found = self.source(name).await?;
        let record = &found[0];
        let id = record.resolved.id.clone();
        let config = match platform {
            None => record.resolved.config.clone(),
            Some(platform) => {
                let target =
                    record.image.target.as_ref().ok_or_else(|| {
                        ImageError::Internal(format!("image {name} has no target"))
                    })?;
                let reached = manifests::walk(&self.containerd, target).await?;
                manifests::choose(&reached, platform)
                    .and_then(|chosen| chosen.config.clone())
                    .ok_or_else(|| {
                        ImageError::NotFound(format!(
                            "image with reference {name} was found but does not provide the specified platform ({})",
                            platform.format()
                        ))
                    })?
            }
        };
        let mut sizes = Vec::with_capacity(config.rootfs.diff_ids.len());
        let mut chain = String::new();
        for diff_id in &config.rootfs.diff_ids {
            chain = chain_id(&chain, diff_id);
            sizes.push(self.layer_usage(&chain).await?);
        }
        let names: Vec<String> = self
            .same_id(&id)
            .await?
            .into_iter()
            .map(|entry| entry.image.name)
            .collect();
        build(&config, &sizes, &id, tags(&names))
    }

    /// The disk usage of the snapshot `chain` alone; 0 if it is not unpacked.
    async fn layer_usage(&self, chain: &str) -> Result<i64, ImageError> {
        let usage = self
            .containerd
            .retry(|c| {
                let key = chain.to_owned();
                async move {
                    c.snapshots()
                        .usage(UsageRequest {
                            snapshotter: SNAPSHOTTER.to_owned(),
                            key,
                        })
                        .await
                }
            })
            .await;
        match usage {
            Ok(usage) => Ok(usage.into_inner().size),
            Err(status) if status.code() == Code::NotFound => Ok(0),
            Err(status) => Err(image_error(&status)),
        }
    }
}

/// The familiar names of the records `names` (all of one image), as Moby's `getImageTags`:
/// records without a name are left out.
fn tags(names: &[String]) -> Vec<String> {
    let mut tags: Vec<String> = names
        .iter()
        .filter(|name| !name.starts_with(DANGLING_PREFIX))
        .filter_map(|name| Reference::parse(name).ok())
        .map(|reference| reference.familiar())
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// The entries of `config`'s history, newest first. `sizes` holds the usage of each layer in
/// `rootfs` order; a record that is not an empty layer takes the next one.
fn build(
    config: &ImageConfig,
    sizes: &[i64],
    id: &str,
    tags: Vec<String>,
) -> Result<Vec<HistoryItem>, ImageError> {
    let mut sizes = sizes.iter();
    let mut items = Vec::with_capacity(config.history.len());
    for record in &config.history {
        let size = if record.empty_layer {
            0
        } else {
            *sizes.next().ok_or_else(|| {
                ImageError::Internal("unable to find the size of the layer".to_owned())
            })?
        };
        items.push(HistoryItem {
            id: MISSING.to_owned(),
            created: oci::unix_seconds(&record.created).unwrap_or(0),
            created_by: record.created_by.clone(),
            tags: None,
            size,
            comment: record.comment.clone(),
        });
    }
    items.reverse();
    if let Some(newest) = items.first_mut() {
        id.clone_into(&mut newest.id);
        newest.tags = (!tags.is_empty()).then_some(tags);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Row<'a> = (&'a str, i64, i64, &'a str, Option<Vec<String>>);

    fn config(history: &serde_json::Value, layers: usize) -> ImageConfig {
        serde_json::from_value(serde_json::json!({
            "architecture": "arm64",
            "os": "linux",
            "rootfs": {
                "type": "layers",
                "diff_ids": (0..layers).map(|i| format!("sha256:{i:064}")).collect::<Vec<_>>(),
            },
            "history": history,
        }))
        .unwrap()
    }

    #[test]
    fn newest_first_with_the_id_and_tags_on_top_only() {
        let config = config(
            &serde_json::json!([
                {"created": "2024-01-01T00:00:00Z", "created_by": "ADD rootfs.tar /"},
                {"created": "2024-01-02T00:00:00Z", "created_by": "CMD [\"sh\"]", "empty_layer": true},
                {"created": "2024-01-03T00:00:00Z", "created_by": "RUN touch /x", "comment": "buildkit.dockerfile.v0"},
            ]),
            2,
        );
        let items = build(
            &config,
            &[4096, 12],
            "sha256:abc",
            vec!["busybox:latest".to_owned()],
        )
        .unwrap();
        let summary: Vec<Row<'_>> = items
            .iter()
            .map(|i| {
                (
                    i.id.as_str(),
                    i.created,
                    i.size,
                    i.created_by.as_str(),
                    i.tags.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "sha256:abc",
                    1_704_240_000,
                    12,
                    "RUN touch /x",
                    Some(vec!["busybox:latest".to_owned()])
                ),
                ("<missing>", 1_704_153_600, 0, "CMD [\"sh\"]", None),
                ("<missing>", 1_704_067_200, 4096, "ADD rootfs.tar /", None),
            ]
        );
        assert_eq!(items[0].comment, "buildkit.dockerfile.v0");
    }

    #[test]
    fn a_layer_without_history_does_not_invent_an_entry() {
        let config: ImageConfig = serde_json::from_value(serde_json::json!({
            "architecture": "arm64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": ["sha256:abc"]},
        }))
        .unwrap();
        let items = build(&config, &[4096], "sha256:abc", Vec::new()).unwrap();
        assert_eq!(items, Vec::<HistoryItem>::new());
    }

    #[test]
    fn an_image_without_tags_has_null_tags() {
        let config = config(&serde_json::json!([{"created_by": "x"}]), 1);
        let items = build(&config, &[1], "sha256:abc", Vec::new()).unwrap();
        assert_eq!(items[0].tags, None);
        assert_eq!(items[0].created, 0);
    }

    #[test]
    fn more_layer_records_than_layers_fails() {
        let config = config(&serde_json::json!([{}, {}]), 1);
        assert!(build(&config, &[1], "sha256:abc", Vec::new()).is_err());
    }

    #[test]
    fn tags_are_familiar_and_leave_out_dangling_records() {
        let names = [
            "docker.io/library/busybox:latest".to_owned(),
            "docker.io/library/busybox:glibc".to_owned(),
            "moby-dangling@sha256:3333333333333333333333333333333333333333333333333333333333333333"
                .to_owned(),
            "ghcr.io/o/a:1".to_owned(),
        ];
        assert_eq!(
            tags(&names),
            ["busybox:glibc", "busybox:latest", "ghcr.io/o/a:1"]
        );
    }
}
