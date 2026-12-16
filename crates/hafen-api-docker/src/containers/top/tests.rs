//! `docker top`: the `ps` emulation (pure) and the endpoint on the [`FakeRuntime`].

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hafen_core::events::{EventFilter, Window};
use hafen_guest_api::v1::GuestProcess;
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::ps::{Ps, validate};
use super::{ProcessTable, TopResponse, route};
use crate::containers::fake::{FakeRuntime, ScratchDir};
use crate::{Api, ApiRequest, Engine, SystemState};

/// 2026-12-16 10:00:00 UTC.
const NOW: u64 = 1_797_415_200;

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(NOW)
}

fn process(pid: u32, args: &[&str]) -> GuestProcess {
    GuestProcess {
        pid,
        ppid: 0,
        pgid: pid,
        sid: pid,
        tpgid: -1,
        state: "S".to_owned(),
        threads: 1,
        priority: 20,
        comm: args.first().map_or_else(String::new, |arg| {
            arg.rsplit('/').next().unwrap_or(arg).to_owned()
        }),
        args: args.iter().map(|&arg| arg.to_owned()).collect(),
        // Started 10 minutes after boot.
        start_time_ms: 600_000,
        ..GuestProcess::default()
    }
}

/// The guest booted an hour ago.
fn table(processes: Vec<GuestProcess>) -> ProcessTable {
    ProcessTable {
        processes,
        uptime: Duration::from_secs(3600),
        memory_total: 1 << 30,
    }
}

fn top(args: &str, processes: Vec<GuestProcess>) -> Result<TopResponse, String> {
    validate(args)?;
    Ps::parse(args)?.render(&table(processes), now())
}

fn titles(response: &TopResponse) -> Vec<&str> {
    response.titles.iter().map(String::as_str).collect()
}

#[test]
fn validates_ps_args_as_moby() {
    // Moby's TestContainerTopValidatePSArgs.
    for (args, refused) in [
        ("ae -o uid=PID", true),
        ("ae -o \"uid= PID\"", true),
        ("ae -o \"uid=\u{2003}PID\"", false),
        ("ae o uid=PID", true),
        ("aeo uid=PID", true),
        ("ae -O uid=PID", true),
        ("ae -o pid=PID2 -o uid=PID", true),
        ("ae -o pid=PID", false),
        ("ae -o pid=PID -o uid=PIDX", true),
        ("aeo pid=PID", false),
        ("ae", false),
        ("", false),
    ] {
        assert_eq!(validate(args).is_err(), refused, "{args:?}");
    }
    assert_eq!(
        validate("-o uid=PID").unwrap_err(),
        "specifying \"uid=PID\" is not allowed"
    );
}

#[test]
fn default_is_ps_ef() {
    let response = top("-ef", vec![process(1201, &["top"])]).expect("top");
    assert_eq!(
        titles(&response),
        ["UID", "PID", "PPID", "C", "STIME", "TTY", "TIME", "CMD"]
    );
    assert_eq!(
        response.processes,
        [["root", "1201", "0", "0", "09:10", "?", "00:00:00", "top"]]
    );
}

#[test]
fn aux_has_moby_s_eleven_columns_and_sorts() {
    // Moby's TestContainerAPITop: `aux --sort=comm` of `/bin/sh -c "top && true"`.
    let mut shell = process(10, &["/bin/sh", "-c", "top && true"]);
    shell.comm = "sh".to_owned();
    let mut child = process(11, &["top"]);
    child.ppid = 10;
    let response = top("aux --sort=comm", vec![child, shell]).expect("top");
    assert_eq!(
        titles(&response),
        [
            "USER", "PID", "%CPU", "%MEM", "VSZ", "RSS", "TTY", "STAT", "START", "TIME", "COMMAND"
        ]
    );
    assert_eq!(response.processes.len(), 2);
    assert_eq!(response.processes[0][10], "/bin/sh -c top && true");
    assert_eq!(response.processes[1][10], "top");
    assert_eq!(response.processes[0][7], "Ss");
    let descending = top("aux --sort=-comm", top_and_shell()).expect("top");
    assert_eq!(descending.processes[0][10], "top");
    let by_pid = top("aux k -pid", top_and_shell()).expect("top");
    assert_eq!(by_pid.processes[0][1], "11");
}

fn top_and_shell() -> Vec<GuestProcess> {
    let mut shell = process(10, &["/bin/sh", "-c", "top"]);
    shell.comm = "sh".to_owned();
    vec![shell, process(11, &["top"])]
}

#[test]
fn user_defined_formats() {
    // TestTopMultipleArgs: `-o pid`.
    let response = top("-o pid", top_and_shell()).expect("top");
    assert_eq!(titles(&response), ["PID"]);
    assert_eq!(response.processes, [["10"], ["11"]]);

    let response = top("-o pid,ppid,user,args", top_and_shell()).expect("top");
    assert_eq!(titles(&response), ["PID", "PPID", "USER", "COMMAND"]);
    assert_eq!(response.processes[0], ["10", "0", "root", "/bin/sh -c top"]);

    // Several -o, `o` (BSD), --format and a renamed last column.
    let response = top(
        "-o pid -o comm=NAME o state --format=etime",
        top_and_shell(),
    )
    .expect("top");
    assert_eq!(titles(&response), ["PID", "NAME", "S", "ELAPSED"]);
    assert_eq!(response.processes[1], ["11", "top", "S", "50:00"]);

    // -O preloads PID and the default columns.
    let response = top("-O ppid", top_and_shell()).expect("top");
    assert_eq!(
        titles(&response),
        ["PID", "PPID", "S", "TTY", "TIME", "COMMAND"]
    );

    // Without a PID column, Moby cannot match rows to processes.
    for args in [
        "-o comm",
        "-o pid=",
        "-o pid=ID",
        "aux --no-headers",
        "auxh",
    ] {
        assert_eq!(
            top(args, top_and_shell()).unwrap_err(),
            "Couldn't find PID field in ps output",
            "{args}"
        );
    }
}

#[test]
fn spaces_in_values_follow_moby_s_splitting() {
    // Repeated and other ASCII whitespace collapses into single spaces in the last column; other
    // whitespace stays.
    let response = top(
        "-o pid,args",
        vec![process(5, &["sh", "-c", "echo  a\u{2003}b", "two words"])],
    )
    .expect("top");
    assert_eq!(
        response.processes,
        [["5", "sh -c echo a\u{2003}b two words"]]
    );
    // Control characters print as `?`, so a newline cannot start a row of its own.
    let response = top("-o pid,args", vec![process(6, &["evil\nPID 1"])]).expect("top");
    assert_eq!(response.processes, [["6", "evil?PID 1"]]);
    // A column with spaces before PID shifts it, as it shifts Moby's parsing of `ps`.
    assert!(top("-o args,pid", vec![process(7, &["a", "b"])]).is_err());
    // Moby splits `ps_args` at spaces: `NAME` is an option of its own.
    assert!(top("-o pid,comm=MY NAME", vec![process(8, &["init"])]).is_err());
    // A header with other whitespace is several titles, the fields follow them.
    let response = top("-o pid,comm=MY\tNAME", vec![process(8, &["init"])]).expect("top");
    assert_eq!(titles(&response), ["PID", "MY", "NAME"]);
    assert_eq!(response.processes, [["8", "init", ""]]);
    let response = top("-o pid,comm=A\tB\tC", vec![process(8, &["init"])]);
    assert_eq!(
        response.unwrap_err(),
        "ps output has fewer fields than titles"
    );
}

#[test]
fn predefined_formats() {
    let cases: [(&str, &[&str]); 9] = [
        ("", &["PID", "TTY", "TIME", "CMD"]),
        ("-e", &["PID", "TTY", "TIME", "CMD"]),
        ("ax", &["PID", "TTY", "STAT", "TIME", "COMMAND"]),
        (
            "-eF",
            &[
                "UID", "PID", "PPID", "C", "SZ", "RSS", "PSR", "STIME", "TTY", "TIME", "CMD",
            ],
        ),
        (
            "-el",
            &[
                "F", "S", "UID", "PID", "PPID", "C", "PRI", "NI", "ADDR", "SZ", "WCHAN", "TTY",
                "TIME", "CMD",
            ],
        ),
        (
            "-elf",
            &[
                "F", "S", "UID", "PID", "PPID", "C", "PRI", "NI", "ADDR", "SZ", "WCHAN", "STIME",
                "TTY", "TIME", "CMD",
            ],
        ),
        ("-ej", &["PID", "PGID", "SID", "TTY", "TIME", "CMD"]),
        (
            "axj",
            &[
                "PPID", "PID", "PGID", "SID", "TTY", "TPGID", "STAT", "UID", "TIME", "COMMAND",
            ],
        ),
        (
            "axl",
            &[
                "F", "UID", "PID", "PPID", "PRI", "NI", "VSZ", "RSS", "WCHAN", "STAT", "TTY",
                "TIME", "COMMAND",
            ],
        ),
    ];
    for (args, expected) in cases {
        let parsed = Ps::parse(args).expect(args);
        let response = parsed
            .render(&table(vec![process(3, &["top"])]), now())
            .expect(args);
        assert_eq!(titles(&response), expected, "{args:?}");
        assert_eq!(response.processes[0].len(), expected.len(), "{args:?}");
    }
    let long = top("-el", vec![process(3, &["top"])]).expect("top");
    // F, S, UID, PID, PPID, C, PRI 80, NI 0.
    assert_eq!(
        long.processes[0][..8],
        ["0", "S", "0", "3", "0", "0", "80", "0"]
    );
    let pri = top("-o pid,pri,priority", vec![process(3, &["top"])]).expect("top");
    assert_eq!(pri.processes[0], ["3", "19", "20"]);
}

#[test]
fn unsupported_options_fail_like_ps() {
    for args in [
        "-L",
        "m",
        "e",
        "-Z",
        "--forest",
        "-",
        "v",
        "-o nonsense",
        "--sort=nonsense",
    ] {
        let error = top(args, top_and_shell()).unwrap_err();
        assert!(error.starts_with("ps: error: "), "{args}: {error}");
    }
    assert!(
        top("-o", Vec::new())
            .unwrap_err()
            .contains("needs an argument")
    );
    assert!(
        top("-u nobody", Vec::new())
            .unwrap_err()
            .contains("user name")
    );
    assert!(top("-p x", Vec::new()).unwrap_err().contains("list syntax"));
}

#[test]
fn selection_lists_narrow_the_container_s_processes() {
    let mut nobody = process(12, &["sleep", "1"]);
    (nobody.uid, nobody.euid) = (65534, 65534);
    let processes = || {
        let mut all = top_and_shell();
        all.push(nobody.clone());
        all
    };
    let pids = |args: &str| -> Vec<String> {
        top(args, processes())
            .expect(args)
            .processes
            .into_iter()
            .map(|row| row[1].clone())
            .collect()
    };
    assert_eq!(pids("-ef"), ["10", "11", "12"]);
    assert_eq!(pids("-f -p 11,12"), ["11", "12"]);
    assert_eq!(pids("-fq11"), ["11"]);
    assert_eq!(pids("-f -C top"), ["11"]);
    assert_eq!(pids("-f -u 65534"), ["12"]);
    assert_eq!(pids("-f -u root"), ["10", "11"]);
    assert_eq!(pids("-f -C sh -p 12"), ["10", "12"]);
    assert_eq!(pids("-f --ppid 0"), ["10", "11", "12"]);
    // Users without a name stay numeric; `n` makes root numeric, too.
    let users = top("aux", processes()).expect("top");
    assert_eq!(users.processes[2][0], "65534");
    let numeric = top("auxn", processes()).expect("top");
    assert_eq!(numeric.processes[0][0], "0");
    // `r`: running only.
    let mut running = process(13, &["yes"]);
    running.state = "R".to_owned();
    let response = top("axr", vec![running, process(14, &["sleep"])]).expect("top");
    assert_eq!(response.processes.len(), 1);
}

#[test]
fn process_columns() {
    let mut busy = process(20, &["worker"]);
    busy.tty = (136 << 8) | 2;
    busy.tpgid = 20;
    busy.nice = 5;
    busy.threads = 4;
    busy.user_time_ms = 1_500_000;
    busy.system_time_ms = 300_000;
    busy.resident_bytes = 256 << 20;
    busy.virtual_bytes = 1 << 30;
    busy.flags = 0x40;
    let response = top(
        "-o pid,tty,stat,time,bsdtime,etime,c,pcpu,pmem,vsz,rss,sz,ni,f,nlwp,lstart,stime",
        vec![busy],
    )
    .expect("top");
    assert_eq!(
        response.processes[0],
        [
            "20",
            "pts/2",
            "SNsl+",
            "00:30:00",
            "30:00",
            "50:00",
            "60",
            "60.0",
            "25.0",
            "1048576",
            "262144",
            "262144",
            "5",
            "1",
            "4",
            // lstart is several words: Moby's splitting moves all but the first into the last
            // column.
            "Wed",
            "Dec 16 09:10:00 2026 09:10"
        ]
    );
    let mut zombie = process(21, &[]);
    zombie.comm = "sh".to_owned();
    zombie.state = "Z".to_owned();
    let response = top("-o pid,comm,args", vec![zombie]).expect("top");
    // `<defunct>` is a word of its own: Moby's splitting moves it into the last column.
    assert_eq!(
        response.processes[0],
        ["21", "sh", "<defunct> [sh] <defunct>"]
    );
}

#[test]
fn dates_and_durations() {
    let mut old = process(30, &["daemon"]);
    // Started 1 day, 1 hour and 1 second after boot; the guest has run 1000 days.
    old.start_time_ms = 90_001_000;
    old.user_time_ms = 90_061_000;
    let table = ProcessTable {
        processes: vec![old],
        uptime: Duration::from_hours(24_000),
        memory_total: 0,
    };
    let response = Ps::parse("-o pid,stime,etime,time,pmem")
        .expect("parse")
        .render(&table, now())
        .expect("render");
    assert_eq!(
        response.processes[0],
        ["30", "2024", "998-22:59:59", "1-01:01:01", "0.0"]
    );
}

#[test]
fn routes_only_get_top() {
    assert_eq!(route(&Method::GET, "/containers/web/top"), Some("web"));
    assert_eq!(route(&Method::POST, "/containers/web/top"), None);
    assert_eq!(route(&Method::GET, "/containers//top"), None);
    assert_eq!(route(&Method::GET, "/containers/a/b/top"), None);
    assert_eq!(route(&Method::GET, "/containers/web/topx"), None);
}

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

struct Harness {
    api: Api<Running, FakeRuntime>,
    runtime: FakeRuntime,
    _dir: ScratchDir,
}

impl Harness {
    fn new() -> Self {
        let runtime = FakeRuntime::default();
        let dir = ScratchDir::new();
        Self {
            api: Api::new(hafen_core::host::Host::detect(), Running, runtime.clone())
                .with_containers_dir(dir.path().to_owned()),
            runtime,
            _dir: dir,
        }
    }

    async fn call(
        &self,
        method: Method,
        target: &str,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut request = ApiRequest::new(method, target);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = self.api.handle(request).await;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("infallible")
            .to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, body)
    }

    async fn run(&self, name: &str, cmd: &[&str]) -> String {
        let (status, created) = self
            .call(
                Method::POST,
                &format!("/v1.51/containers/create?name={name}"),
                Some(&json!({"Image": "busybox", "Cmd": cmd})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/v1.51/containers/{name}/start"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        created["Id"].as_str().expect("Id").to_owned()
    }

    fn top_events(&self) -> Vec<String> {
        let (events, _) = self.api.events().subscribe(
            EventFilter::default(),
            Window {
                since: Some(0),
                until: None,
            },
        );
        events
            .into_iter()
            .filter(|event| event.action == "top")
            .map(|event| event.actor_id)
            .collect()
    }
}

#[tokio::test]
async fn lists_a_running_container_and_publishes_top() {
    let h = Harness::new();
    let id = h.run("web", &["top", "-b"]).await;
    let (status, body) = h.call(Method::GET, "/v1.51/containers/web/top", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["Titles"],
        json!(["UID", "PID", "PPID", "C", "STIME", "TTY", "TIME", "CMD"])
    );
    assert_eq!(body["Processes"][0][7], "top -b");
    assert_eq!(h.top_events(), std::slice::from_ref(&id));

    let (status, body) = h
        .call(
            Method::GET,
            "/v1.51/containers/web/top?ps_args=-o+pid,comm",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Titles"], json!(["PID", "COMMAND"]));
    assert_eq!(body["Processes"][0][1], "top");
    // Without a version prefix, too.
    let (status, _) = h.call(Method::GET, "/containers/web/top", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.top_events().len(), 3);
}

#[tokio::test]
async fn shows_only_what_the_runtime_reports_for_the_container() {
    let h = Harness::new();
    let id = h.run("app", &["/bin/sh", "-c", "top && true"]).await;
    let mut shell = process(40, &["/bin/sh", "-c", "top && true"]);
    shell.comm = "sh".to_owned();
    let mut child = process(41, &["top"]);
    child.ppid = 40;
    h.runtime.set_processes(&id, table(vec![child, shell]));
    let (status, body) = h
        .call(
            Method::GET,
            "/v1.51/containers/app/top?ps_args=aux%20--sort%3Dcomm",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Titles"].as_array().map(Vec::len), Some(11));
    assert_eq!(body["Processes"][0][10], "/bin/sh -c top && true");
    assert_eq!(body["Processes"][1][10], "top");
}

#[tokio::test]
async fn refuses_what_moby_refuses() {
    let h = Harness::new();
    let id = h.run("web", &["sleep", "60"]).await;
    let (status, body) = h.call(Method::GET, "/containers/nope/top", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["message"], "No such container: nope");

    let (status, body) = h
        .call(
            Method::GET,
            "/containers/web/top?ps_args=-o%20uid%3DPID",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], "specifying \"uid=PID\" is not allowed");

    let (status, body) = h
        .call(Method::GET, "/containers/web/top?ps_args=-L", None)
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("ps: error: "))
    );

    let (status, _) = h.call(Method::POST, "/containers/web/top", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The task is gone although the container still counts as running.
    h.runtime.lose(&id);
    let (status, body) = h.call(Method::GET, "/containers/web/top", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["message"], format!("container {id} is not running"));

    let (status, body) = h
        .call(
            Method::POST,
            "/containers/create?name=idle",
            Some(&json!({"Image": "busybox"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let idle = body["Id"].as_str().expect("Id").to_owned();
    let (status, body) = h.call(Method::GET, "/containers/idle/top", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["message"], format!("container {idle} is not running"));
    assert_eq!(h.top_events(), Vec::<String>::new());
}

#[tokio::test]
async fn a_cancelled_request_changes_nothing() {
    let h = Harness::new();
    h.run("web", &["sleep", "60"]).await;
    let gate = h.runtime.hold_processes();
    let request = h.call(Method::GET, "/containers/web/top", None);
    tokio::select! {
        _ = request => panic!("the runtime holds the request"),
        () = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    // The request was dropped while it waited for the runtime: no event, and the next one works.
    assert_eq!(h.top_events(), Vec::<String>::new());
    gate.notify_one();
    let (status, _) = h.call(Method::GET, "/containers/web/top", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.top_events().len(), 1);
}
