//! Docker's image reference grammar (`images::reference`), containerd name normalization and ID
//! prefixes (`containerd::reference`), and pull progress for the parsed reference.
//!
//! Input: a reference on the first line; every further line is a transfer event
//! `event|media type|digest|progress|total`, as containerd's transfer service reports it.

#![no_main]

use hafen_api_docker::containerd::reference;
use hafen_api_docker::images::reference::is_digest;
use hafen_api_docker::images::{PullProgress, Reference, ReferenceError, TransferEvent};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    let mut lines = input.split('\n');
    let raw = lines.next().unwrap_or_default();

    let normalized = reference::normalize(raw);
    let _ = reference::id_prefix(raw);
    let _ = is_digest(raw);
    let Ok(parsed) = Reference::parse(raw) else {
        assert!(
            normalized.is_none(),
            "normalize accepted what parse refused"
        );
        return;
    };

    // Every rendering of a valid reference parses again to the same reference.
    let full = parsed.to_string();
    let reparsed = Reference::parse(&full).expect("a parsed reference prints as a valid one");
    assert_eq!(reparsed, parsed, "round trip through {full:?}");
    let familiar = parsed.familiar();
    // Docker's familiar form drops `docker.io/`, so a Docker Hub path whose first component
    // looks like a registry (`docker.io/ghcr.io/x`) reads back as that registry. Docker
    // (`reference.FamiliarString`) does the same; Docker Hub has no such namespaces.
    let hub_path_like_a_domain = parsed.domain() == "docker.io"
        && parsed.path().split_once('/').is_some_and(|(first, _)| {
            first.contains(['.', ':']) || first == "localhost" || first != first.to_lowercase()
        });
    // Moby also shortens library/<64 lowercase hex digits> to a bare image ID.
    // ParseNormalizedNamed rejects that exact untagged string as a repository name.
    let bare_id = familiar.len() == 64
        && familiar
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if bare_id {
        assert_eq!(parsed.name(), format!("docker.io/library/{familiar}"));
        assert_eq!(
            Reference::parse(&familiar),
            Err(ReferenceError::HexName(familiar))
        );
    } else if !hub_path_like_a_domain {
        assert_eq!(
            Reference::parse(&familiar).as_ref(),
            Ok(&parsed),
            "familiar form {familiar:?} of {full:?}"
        );
    }
    let _ = (parsed.domain(), parsed.path(), parsed.familiar_name());
    let tagged = parsed.clone().with_default_tag();
    assert!(tagged.tag().is_some() || tagged.digest().is_some());
    assert_eq!(normalized.as_deref(), Some(tagged.to_string().as_str()));
    if let Some(digest) = parsed.digest() {
        assert!(
            is_digest(digest),
            "parsed digest {digest:?} is not a digest"
        );
        let _ = parsed.with_digest(digest);
    }
    if let Some(tag) = parsed.tag() {
        assert_eq!(parsed.with_tag(tag).tag(), Some(tag));
    }

    let mut progress = PullProgress::new(tagged);
    let _ = progress.start().to_line();
    for line in lines {
        let mut fields = line.split('|');
        let mut field = || fields.next().unwrap_or_default();
        let event = TransferEvent {
            event: field().to_owned(),
            media_type: field().to_owned(),
            digest: field().to_owned(),
            progress: field().parse().unwrap_or_default(),
            total: field().parse().unwrap_or_default(),
        };
        for message in progress.event(&event) {
            let _ = message.to_line();
        }
    }
    for message in progress.finish(false) {
        let _ = message.to_line();
    }
});
