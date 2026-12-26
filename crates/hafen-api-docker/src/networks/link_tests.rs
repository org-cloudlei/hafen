//! Legacy links (`--link` on the default bridge network) end to end through [`Api::handle`],
//! on the fake runtime and the fake network driver. Each test follows the Moby integration test
//! it names.

use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::api_tests::{Harness, harness, sleep};
use crate::ApiRequest;

impl Harness {
    async fn delete(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::DELETE, target)).await
    }

    /// The names of every container, by its own name.
    async fn names(&self, query: &str) -> Vec<Vec<String>> {
        let (status, list) = self.get(&format!("/containers/json?all=1{query}")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let mut names: Vec<Vec<String>> = list
            .as_array()
            .expect("list")
            .iter()
            .map(|entry| serde_json::from_value(entry["Names"].clone()).expect("Names"))
            .collect();
        names.sort();
        names
    }

    async fn links(&self, reference: &str) -> Value {
        self.inspect(reference).await["HostConfig"]["Links"].clone()
    }

    fn hosts(&self, id: &str) -> String {
        self.net.sandbox(id).expect("sandbox").hosts
    }

    fn address(&self, id: &str) -> String {
        self.net.sandbox(id).expect("sandbox").endpoints[0]
            .address
            .to_string()
    }

    async fn stop(&self, reference: &str) {
        let (status, body) = self
            .post(&format!("/containers/{reference}/stop?t=0"), &Value::Null)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    async fn rename(&self, reference: &str, name: &str) {
        let (status, body) = self
            .post(
                &format!("/containers/{reference}/rename?name={name}"),
                &Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
}

fn linked(links: &[&str]) -> Value {
    sleep(json!({"HostConfig": {"Links": links}}))
}

/// `TestLinkShortDefinition`, `TestLinksInspectLinksStopped`, `TestLinksContainerNames` and
/// `TestPsNotShowLinknamesOfDeletedContainer`.
#[tokio::test]
async fn links_name_the_child_for_the_parent() {
    let h = harness();
    let (status, _) = h.create("aaa", sleep(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, created) = h.create("bbb", linked(&["aaa"])).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    // No warning: links work.
    assert_eq!(created["Warnings"], json!([]));

    assert_eq!(h.names("").await, [vec!["/aaa", "/bbb/aaa"], vec!["/bbb"]]);
    assert_eq!(h.links("bbb").await, json!(["/aaa:/bbb/aaa"]));
    assert_eq!(h.links("aaa").await, Value::Null);
    // The link's name finds the child, and the `name` filter matches it.
    assert_eq!(h.inspect("bbb/aaa").await["Name"], "/aaa");
    assert_eq!(
        h.names("&filters={\"name\":[\"bbb\"]}").await,
        [vec!["/aaa", "/bbb/aaa"], vec!["/bbb"]]
    );
    assert_eq!(
        h.names("&filters={\"name\":[\"^/aaa$\"]}").await,
        [vec!["/aaa", "/bbb/aaa"]]
    );

    // Removing the parent takes the link's name along.
    let (status, body) = h.delete("/containers/bbb").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(h.names("").await, [vec!["/aaa"]]);
    let (status, _) = h.get("/containers/bbb/aaa/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Two aliases; the links of a stopped container are shown as well.
    h.run("container2", sleep(json!({}))).await;
    let (status, _) = h
        .create(
            "testinspectlink",
            linked(&["aaa:alias1", "container2:alias2"]),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        h.links("testinspectlink").await,
        json!([
            "/aaa:/testinspectlink/alias1",
            "/container2:/testinspectlink/alias2"
        ])
    );
}

/// `TestLinksEnvs`, `TestRunLinksContainerWithContainerID`, `TestLinksPingLinkedContainers`,
/// `TestRunContainerWithReadonlyEtcHostsAndLinkedContainer` and `TestExecEnvLinksHost`.
#[tokio::test]
async fn a_started_parent_gets_hosts_lines_and_variables() {
    let h = harness();
    let first = h
        .run(
            "first",
            sleep(json!({
                "Env": ["e1=", "e2=v2", "e3=v3=v3"],
                "ExposedPorts": {"80/tcp": {}},
            })),
        )
        .await;
    let ip = h.address(&first);
    // By ID, with an alias; `--read-only` makes no difference to `/etc/hosts`.
    let second = h
        .run(
            "second",
            sleep(json!({
                "Hostname": "myhost",
                "Env": ["OWN=1"],
                "HostConfig": {"Links": [format!("{first}:db")], "ReadonlyRootfs": true},
            })),
        )
        .await;

    let hosts = h.hosts(&second);
    let own = h.address(&second);
    assert!(
        hosts.ends_with(&format!("{own}\tmyhost\n{ip}\tdb {} first\n", &first[..12])),
        "{hosts}"
    );

    let env = h
        .runtime
        .start_env(&second)
        .expect("the start's environment");
    let position = |var: &str| {
        env.iter()
            .position(|v| v == var)
            .unwrap_or_else(|| panic!("{var} in {env:?}"))
    };
    for var in [
        format!("DB_PORT=tcp://{ip}:80"),
        format!("DB_PORT_80_TCP=tcp://{ip}:80"),
        format!("DB_PORT_80_TCP_ADDR={ip}"),
        "DB_PORT_80_TCP_PORT=80".to_owned(),
        "DB_PORT_80_TCP_PROTO=tcp".to_owned(),
        "DB_NAME=/second/db".to_owned(),
        "DB_ENV_e1=".to_owned(),
        "DB_ENV_e2=v2".to_owned(),
        "DB_ENV_e3=v3=v3".to_owned(),
    ] {
        position(&var);
    }
    // Moby's `CreateDaemonEnvironment`: the links' variables, then the container's own.
    assert!(position("HOSTNAME=myhost") < position("DB_NAME=/second/db"));
    assert!(position("DB_ENV_e3=v3=v3") < position("OWN=1"));
    // A container without links starts with the spec's environment.
    assert_eq!(h.runtime.start_env(&first), None);

    // `docker exec second env`.
    let (status, exec) = h
        .post(
            "/containers/second/exec",
            &json!({"Cmd": ["env"], "Env": ["X=1"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{exec}");
    let exec_id = exec["Id"].as_str().expect("Id");
    let (status, body) = h
        .post(&format!("/exec/{exec_id}/start"), &json!({"Detach": true}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let process = h.runtime.exec_process(exec_id).expect("exec ran");
    for var in ["HOSTNAME=myhost", "DB_NAME=/second/db", "OWN=1", "X=1"] {
        assert!(process.env.iter().any(|v| v == var), "{var}: {process:?}");
    }
}

/// `TestLinksMultipleWithSameName`: of two links with one alias the first wins, as Moby
/// ignores the name conflict of the second.
#[tokio::test]
async fn the_first_of_two_links_with_one_alias_wins() {
    let h = harness();
    let a = h.run("upstream-a", sleep(json!({}))).await;
    h.run("upstream-b", sleep(json!({}))).await;
    let parent = h
        .run(
            "parent",
            linked(&["upstream-a:upstream", "upstream-b:upstream"]),
        )
        .await;
    assert_eq!(
        h.links("parent").await,
        json!(["/upstream-a:/parent/upstream"])
    );
    let line = format!("{}\tupstream {} upstream-a\n", h.address(&a), &a[..12]);
    assert!(h.hosts(&parent).ends_with(&line), "{}", h.hosts(&parent));
}

/// `TestStartMultipleContainers` and `TestStartAttachReturnsOnError`.
#[tokio::test]
async fn a_parent_does_not_start_while_its_child_is_stopped() {
    let h = harness();
    h.run("parent", sleep(json!({}))).await;
    for child in ["child_first", "child_second"] {
        let (status, _) = h.create(child, linked(&["parent:parent"])).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    h.stop("parent").await;

    let (status, body) = h.start("child_first").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["message"],
        "Cannot link to a non running container: /parent AS /child_first/parent"
    );
    let state = h.inspect("child_first").await["State"].clone();
    assert_eq!(state["Running"], false);
    assert_eq!(state["Error"], body["message"]);
    // Nothing was allocated for the failed start.
    let id = h.inspect("child_first").await["Id"].clone();
    assert_eq!(h.net.sandbox(id.as_str().expect("Id")), None);

    let (status, body) = h.start("parent").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = h.start("child_second").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(h.inspect("child_second").await["State"]["Running"], true);

    // An exec in a running parent fails the same way once the child stopped.
    h.stop("parent").await;
    let (status, exec) = h
        .post("/containers/child_second/exec", &json!({"Cmd": ["env"]}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{exec}");
    let (status, body) = h
        .post(
            &format!("/exec/{}/start", exec["Id"].as_str().expect("Id")),
            &json!({"Detach": true}),
        )
        .await;
    assert_ne!(status, StatusCode::OK);
    assert!(
        body["message"]
            .as_str()
            .expect("message")
            .contains("Cannot link to a non running container: /parent AS /child_second/parent"),
        "{body}"
    );
}

/// Moby's `addLegacyLinks` for the parents of a started container: a child that comes back
/// with another address is updated in the `/etc/hosts` of running parents.
#[tokio::test]
async fn a_restarted_child_updates_its_parents() {
    let h = harness();
    let child = h.run("db", sleep(json!({}))).await;
    let parent = h.run("web", linked(&["db:store"])).await;
    let before = h.address(&child);
    assert!(h.hosts(&parent).contains(&format!("{before}\tstore ")));

    h.stop("db").await;
    // Another container takes the address in the meantime.
    h.run("squatter", sleep(json!({}))).await;
    // The stale line stays, as in Moby.
    assert!(h.hosts(&parent).contains(&format!("{before}\tstore ")));
    let (status, body) = h.start("db").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let after = h.address(&child);
    assert_ne!(after, before);
    let hosts = h.hosts(&parent);
    assert!(
        hosts.ends_with(&format!("{after}\tstore {} db\n", &child[..12])),
        "{hosts}"
    );
    assert!(!hosts.contains(&format!("{before}\tstore ")), "{hosts}");
}

/// `TestContainerAPIDeleteRemoveLinks`.
#[tokio::test]
async fn removing_a_link_keeps_both_containers() {
    let h = harness();
    let child = h.run("tlink1", sleep(json!({}))).await;
    let parent = h.run("tlink2", linked(&["tlink1:tlink1"])).await;
    assert_eq!(h.links(&parent).await, json!(["/tlink1:/tlink2/tlink1"]));
    assert!(h.hosts(&parent).contains("\ttlink1 "));

    // The default name is not a link.
    let (status, body) = h.delete("/containers/tlink1?link=1").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["message"],
        "Conflict, cannot remove the default link name of the container"
    );
    let (status, body) = h.delete("/containers/tlink2/nolink?link=1").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = h.delete("/containers/tlink2/tlink1?link=1").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(h.links(&parent).await, Value::Null);
    assert_eq!(h.names("").await, [vec!["/tlink1"], vec!["/tlink2"]]);
    assert_eq!(h.inspect(&child).await["State"]["Running"], true);
    assert_eq!(h.inspect(&parent).await["State"]["Running"], true);
    assert!(!h.hosts(&parent).contains("tlink1"), "{}", h.hosts(&parent));

    // Without `link`, a link's name removes the child itself, as any of its names does.
    let (status, _) = h.create("tlink3", linked(&["tlink1:other"])).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = h.delete("/containers/tlink3/other?force=1").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = h.get(&format!("/containers/{child}/json")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The parent keeps the link to the removed child (Moby's link index) and cannot start.
    assert_eq!(h.links("tlink3").await, json!(["/tlink1:/tlink3/other"]));
    let (status, body) = h.start("tlink3").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["message"],
        "Cannot link to a non running container: /tlink1 AS /tlink3/other"
    );
}

/// `TestRenameLinkedContainer`, `TestLinksPingLinkedContainersOnRename` and
/// `TestLinksPingLinkedContainersAfterRename`.
#[tokio::test]
async fn renames_keep_links() {
    let h = harness();
    let a = h.run("a0", sleep(json!({}))).await;
    let b = h.run("b0", linked(&["a0"])).await;
    let line = format!("{}\ta0 {}\n", h.address(&a), &a[..12]);
    assert!(h.hosts(&b).ends_with(&line), "{}", h.hosts(&b));

    // The child: its new name shows in the parent's links; the alias still resolves.
    h.rename("a0", "a1").await;
    assert_eq!(h.links("b0").await, json!(["/a1:/b0/a0"]));
    assert_eq!(h.names("").await, [vec!["/a1", "/b0/a0"], vec!["/b0"]]);
    assert!(h.hosts(&b).ends_with(&line), "{}", h.hosts(&b));

    // The parent: the link's name follows.
    h.rename("b0", "b1").await;
    assert_eq!(h.links("b1").await, json!(["/a1:/b1/a0"]));
    assert_eq!(h.names("").await, [vec!["/a1", "/b1/a0"], vec!["/b1"]]);
    let (status, _) = h.get("/containers/b0/a0/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The old name is free for a new container, which a new parent links to.
    h.run("a0", sleep(json!({}))).await;
    let (status, body) = h.delete("/containers/b1?force=1").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    h.run("b0", linked(&["a0"])).await;
    assert_eq!(h.links("b0").await, json!(["/a0:/b0/a0"]));

    // A link made after a rename names the container by its new name.
    let late = h.run("late", linked(&["a1:alias1"])).await;
    let hosts = h.hosts(&late);
    assert!(
        hosts.ends_with(&format!("{}\talias1 {} a1\n", h.address(&a), &a[..12])),
        "{hosts}"
    );
}

/// Moby's `registerLinks` and `setupLinkedContainers`: links need the default bridge network on
/// both sides.
#[tokio::test]
async fn links_need_the_default_bridge_network() {
    let h = harness();
    h.network("app", json!({})).await;
    h.run("db", sleep(json!({}))).await;
    h.run(
        "on-app",
        sleep(json!({"HostConfig": {"NetworkMode": "app"}})),
    )
    .await;

    // On a user-defined network a link is no legacy link: no name, no line, no variables.
    let user = h
        .run(
            "user",
            sleep(json!({"HostConfig": {"NetworkMode": "app", "Links": ["on-app:alias"]}})),
        )
        .await;
    assert_eq!(h.links("user").await, Value::Null);
    assert_eq!(h.inspect("on-app").await["Name"], "/on-app");
    assert!(
        !h.names("")
            .await
            .concat()
            .contains(&"/user/alias".to_owned())
    );
    assert!(!h.hosts(&user).contains("alias"));
    assert_eq!(h.runtime.start_env(&user), None);

    // A child that is only on a user-defined network cannot be linked to from the bridge.
    let (status, _) = h.create("cross", linked(&["on-app:alias"])).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = h.start("cross").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["message"],
        "Cannot link to /on-app, as it does not belong to the default network"
    );

    // Without networking of its own (`--network none`) the parent keeps the name only.
    let none = h
        .run(
            "none",
            sleep(json!({"HostConfig": {"NetworkMode": "none", "Links": ["db:db"]}})),
        )
        .await;
    assert_eq!(h.links("none").await, json!(["/db:/none/db"]));
    assert!(!h.hosts(&none).contains("db"));
}
