//! A container's configuration from the two untrusted sources it is made of: the client's
//! `POST /containers/create` body and the image (its OCI config and its `/etc/passwd` and
//! `/etc/group`). Runs what `Containers::create` and `start` do with them: host config
//! validation, the image merge, the OCI spec, inspect's view of the config, and the process
//! user.
//!
//! Input: `create body JSON \0 image config JSON \0 /etc/passwd \0 /etc/group`.

#![no_main]

use hafen_api_docker::containers::config::CreateBody;
use hafen_api_docker::containers::runtime::ImageConfig;
use hafen_api_docker::containers::{spec, user};
use hafen_api_docker::networks::driver::SandboxPaths;
use hafen_fuzz::split;
use libfuzzer_sys::fuzz_target;

const ID: &str = "4f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

/// The guest kernel's release, as `hafen-init` reports it (seccomp rules depend on it).
const KERNEL: &str = "6.18.68-hafen";

fuzz_target!(|data: &[u8]| {
    let parts = split(data, b"\0", 4);
    let Ok(body) = serde_json::from_slice::<CreateBody>(parts[0]) else {
        return;
    };
    let image = parts
        .get(1)
        .and_then(|json| serde_json::from_slice::<ImageConfig>(json).ok())
        .unwrap_or_default();
    let passwd = parts.get(2).map(|file| String::from_utf8_lossy(file));
    let group = parts.get(3).map(|file| String::from_utf8_lossy(file));

    let CreateBody {
        mut config,
        mut host_config,
        ..
    } = body;
    if host_config.validate_and_default().is_err() {
        return;
    }
    let Ok(command) = config.merge_image(&image) else {
        return;
    };
    let _ = command.display();
    // The sandbox a network driver gives the container; which namespace the spec joins follows
    // the network mode, as `Containers` decides it.
    let paths = SandboxPaths {
        netns: format!("/run/hafen/netns/{ID}"),
        hostname: format!("/run/hafen/containers/{ID}/hostname"),
        hosts: format!("/run/hafen/containers/{ID}/hosts"),
        resolv_conf: format!("/run/hafen/containers/{ID}/resolv.conf"),
    };
    let network = match host_config.network_mode.as_str() {
        "none" => spec::SpecNetwork::Isolated,
        "host" => spec::SpecNetwork::Host(&paths),
        _ => spec::SpecNetwork::Namespace(&paths),
    };
    // Invalid `--security-opt` values are the client's error (400), not a crash.
    let Ok(spec) = spec::build(&spec::SpecInput {
        id: ID,
        config: &config,
        host_config: &host_config,
        path: &command.path,
        args: &command.args,
        kernel: Some(KERNEL),
        network,
    }) else {
        return;
    };
    serde_json::to_vec(&spec).expect("the OCI spec serializes");
    // Inspect returns the stored config as JSON.
    serde_json::to_value(&config).expect("the config serializes");
    serde_json::to_value(&host_config).expect("the host config serializes");

    let group_add: Vec<String> = host_config
        .extra
        .get("GroupAdd")
        .and_then(serde_json::Value::as_array)
        .map_or_else(Vec::new, |groups| {
            groups
                .iter()
                .filter_map(|group| group.as_str().map(str::to_owned))
                .collect()
        });
    let _ = user::resolve(
        &config.user,
        &group_add,
        passwd.as_deref(),
        group.as_deref(),
    );
});
