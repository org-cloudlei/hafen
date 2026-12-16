//! End-to-end tests of the proxy and the sessions against the fake `buildkitd` ([`crate::fake`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::Code;
use tonic::transport::{Channel, Endpoint, Uri};

use crate::control::control_client::ControlClient;
use crate::control::{Exporter as ProtoExporter, InfoRequest, SolveRequest, StatusRequest};
use crate::fake::{FakeBuildkit, Outcome};
use crate::health::health_server::HealthServer;
use crate::proxy::{SolveDone, SolveHook, Upstream};
use crate::session::{LocalSession, Tunnel};
use crate::wire::Exporter;

/// A gRPC channel over one end of `stream` (the other is served by the test).
async fn channel(stream: UnixStream) -> Channel {
    let stream = Arc::new(Mutex::new(Some(stream)));
    Endpoint::from_static("http://test")
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let stream = stream.lock().unwrap().take();
            async move {
                stream
                    .map(TokioIo::new)
                    .ok_or_else(|| std::io::Error::other("one connection only"))
            }
        }))
        .await
        .expect("connect")
}

/// Rewrites `moby` exporters to `image` and records the exporter responses it sees.
#[derive(Default)]
struct Rewrite {
    seen: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

impl SolveHook for Rewrite {
    fn exporters(&self, exporters: &mut Vec<Exporter>) -> Result<Option<SolveDone>, tonic::Status> {
        for exporter in exporters.iter_mut() {
            if exporter.kind == "moby" {
                if exporter.attrs.get("name").is_some_and(|n| n.contains('@')) {
                    return Err(tonic::Status::invalid_argument(
                        "build tag cannot contain a digest",
                    ));
                }
                exporter.kind = "image".into();
                exporter.attrs.insert("unpack".into(), "true".into());
            }
        }
        let seen = Arc::clone(&self.seen);
        Ok(Some(Box::new(move |response| {
            seen.lock().unwrap().push(response.clone());
        })))
    }
}

/// A client of the proxy, which serves the other end with `hook` in front of `fake`.
async fn proxied(fake: &FakeBuildkit, hook: Arc<dyn SolveHook>) -> ControlClient<Channel> {
    let (client, server) = UnixStream::pair().unwrap();
    let upstream = Upstream::handshake(fake.connection().unwrap())
        .await
        .unwrap();
    tokio::spawn(upstream.serve(server, hook));
    ControlClient::new(channel(client).await)
}

fn moby_solve(name: &str) -> SolveRequest {
    SolveRequest {
        r#ref: "ref-1".into(),
        frontend: "dockerfile.v0".into(),
        frontend_attrs: [("target".to_owned(), "app".to_owned())].into(),
        exporters: vec![ProtoExporter {
            r#type: "moby".into(),
            attrs: [("name".to_owned(), name.to_owned())].into(),
        }],
        ..SolveRequest::default()
    }
}

#[tokio::test]
async fn the_proxy_passes_calls_through() {
    let fake = FakeBuildkit::new();
    let mut client = proxied(&fake, Arc::new(crate::proxy::PassThrough)).await;
    let info = client
        .info(InfoRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.buildkit_version.unwrap().version, "v0.35.2-fake");
    // A streaming call with its end (trailers) passes too.
    fake.set_statuses(vec![crate::control::StatusResponse::default(); 3]);
    let solve = tokio::spawn({
        let mut client = client.clone();
        async move { client.solve(moby_solve("app")).await }
    });
    let mut status = client
        .status(StatusRequest {
            r#ref: "ref-1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    let mut count = 0;
    while status.message().await.unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, 3);
    solve.await.unwrap().unwrap();
    // Unchanged without a hook that changes it.
    assert_eq!(fake.solves()[0].request.exporters[0].r#type, "moby");
}

#[tokio::test]
async fn the_proxy_rewrites_exporters_and_reports_results() {
    let fake = FakeBuildkit::new();
    let response: HashMap<String, String> = [
        ("containerimage.digest".to_owned(), "sha256:abc".to_owned()),
        (
            "image.name".to_owned(),
            "docker.io/library/app:latest".to_owned(),
        ),
    ]
    .into();
    fake.set_outcome(Outcome::Succeed(response.clone()));
    let hook = Arc::new(Rewrite::default());
    let mut client = proxied(&fake, hook.clone()).await;
    let answer = client.solve(moby_solve("app")).await.unwrap().into_inner();
    assert_eq!(answer.exporter_response, response);
    let solved = &fake.solves()[0].request;
    assert_eq!(solved.exporters[0].r#type, "image");
    assert_eq!(
        solved.exporters[0].attrs.iter().collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            (&"name".to_owned(), &"app".to_owned()),
            (&"unpack".to_owned(), &"true".to_owned())
        ])
    );
    // Everything else as sent.
    assert_eq!(solved.frontend, "dockerfile.v0");
    assert_eq!(solved.frontend_attrs["target"], "app");
    assert_eq!(*hook.seen.lock().unwrap(), [response]);
}

#[tokio::test]
async fn the_proxy_reports_hook_errors_and_failed_solves() {
    let fake = FakeBuildkit::new();
    let hook = Arc::new(Rewrite::default());
    let mut client = proxied(&fake, hook.clone()).await;
    let error = client
        .solve(moby_solve("app@sha256:0000"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(error.message(), "build tag cannot contain a digest");
    assert!(fake.solves().is_empty(), "a refused solve is not forwarded");

    fake.set_outcome(Outcome::Fail("failed to solve: boom".into()));
    let error = client.solve(moby_solve("app")).await.unwrap_err();
    assert_eq!(error.code(), Code::Unknown);
    assert_eq!(error.message(), "failed to solve: boom");
    assert!(
        hook.seen.lock().unwrap().is_empty(),
        "no result of a failed solve"
    );
}

#[tokio::test]
async fn closing_the_client_connection_cancels_its_solve() {
    let fake = FakeBuildkit::new();
    fake.set_outcome(Outcome::Hang);
    let (client, server) = UnixStream::pair().unwrap();
    let upstream = Upstream::handshake(fake.connection().unwrap())
        .await
        .unwrap();
    let proxy = tokio::spawn(upstream.serve(server, Arc::new(Rewrite::default())));
    let mut control = ControlClient::new(channel(client).await);
    let solve = tokio::spawn(async move { control.solve(moby_solve("app")).await });
    while fake.solves().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    solve.abort();
    let _ = solve.await;
    // The client's channel is gone with its task: the proxy ends and so does the solve.
    tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
        .await
        .expect("the proxy ends with its client")
        .unwrap()
        .ok();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fake.cancelled() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the solve is cancelled");
}

#[tokio::test]
async fn a_client_session_is_tunneled_to_buildkit() {
    let fake = FakeBuildkit::new();
    let buildkit = fake.buildkit();
    // The client's side of the session: a gRPC server on its connection, as buildx runs it.
    let (client, server) = UnixStream::pair().unwrap();
    let routes = tonic::service::Routes::new(HealthServer::new(AlwaysServing));
    tokio::spawn(crate::session::serve(client, routes));
    let metadata = vec![
        ("x-docker-expose-session-uuid".to_owned(), "s1".to_owned()),
        ("x-docker-expose-session-name".to_owned(), "app".to_owned()),
        (
            "x-docker-expose-session-grpc-method".to_owned(),
            "/grpc.health.v1.Health/Check".to_owned(),
        ),
    ];
    let tunnel = Tunnel::open(&buildkit, &metadata).await.unwrap();
    tokio::spawn(tunnel.run(server));
    assert!(fake.check_session("s1").await);
    let seen = fake.session_metadata("s1").await.unwrap();
    assert_eq!(seen["x-docker-expose-session-name"], ["app"]);
}

#[derive(Debug, Clone, Copy)]
struct AlwaysServing;

#[tonic::async_trait]
impl crate::health::health_server::Health for AlwaysServing {
    async fn check(
        &self,
        _: tonic::Request<crate::health::HealthCheckRequest>,
    ) -> Result<tonic::Response<crate::health::HealthCheckResponse>, tonic::Status> {
        Ok(tonic::Response::new(crate::health::HealthCheckResponse {
            status: 1,
        }))
    }
}

#[tokio::test]
async fn a_local_session_serves_its_upload() {
    let fake = FakeBuildkit::new();
    let buildkit = fake.buildkit();
    let session = LocalSession::open(&buildkit, "hafen-build").await.unwrap();
    let (sender, receiver) = tokio::sync::mpsc::channel(4);
    let url = session.add_upload(receiver);
    assert!(url.starts_with("http://buildkit-session/"));
    sender.send(Ok("FROM scratch\n".into())).await.unwrap();
    sender.send(Ok(vec![7u8; 5 << 20].into())).await.unwrap();
    drop(sender);
    let request = SolveRequest {
        r#ref: "r".into(),
        session: session.id().to_owned(),
        frontend: "dockerfile.v0".into(),
        frontend_attrs: [("context".to_owned(), url)].into(),
        ..SolveRequest::default()
    };
    buildkit.control().solve(request).await.unwrap();
    let solved = &fake.solves()[0];
    let context = solved.context.as_ref().expect("the context was downloaded");
    assert_eq!(context.len(), 13 + (5 << 20));
    assert!(context.starts_with(b"FROM scratch\n"));
    assert!(solved.session_healthy);
    let metadata = fake.session_metadata(session.id()).await.unwrap();
    assert_eq!(
        metadata["x-docker-expose-session-grpc-method"],
        [
            "/moby.upload.v1.Upload/Pull",
            "/grpc.health.v1.Health/Check"
        ]
    );
    // A second download of the same upload finds nothing.
    let again = SolveRequest {
        r#ref: "r2".into(),
        ..solved.request.clone()
    };
    let error = buildkit.control().solve(again).await.unwrap_err();
    assert_eq!(error.code(), Code::NotFound);
}
