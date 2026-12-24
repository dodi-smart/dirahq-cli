//! Harness telemetry over real sockets: what is refused, what is kept, and
//! where it goes (DIRASH-0090 to DIRASH-0093).
//!
//! The fixtures are exports Claude Code 2.1.357 sent with every content flag on
//! (`OTEL_LOG_USER_PROMPTS`, `OTEL_LOG_TOOL_DETAILS`, `OTEL_LOG_RAW_API_BODIES`).
//! Ids are made up, and every other value is [`SENTINEL`]. The `.pb` files are the
//! same exports written by Google's protobuf library.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use dira_contract::routes;
use dira_core::otel::config::{secret_account, OtelKnobs, Target};
use dira_core::otel::decode::{decode, Encoding};
use dira_core::otel::reduce::{reduce, DecisionSource, Metric, Outcome, Reduced};
use dira_core::otel::Signal;
use dira_core::protocol::{OtelAction, OtelView, Request, Response};
use dira_core::store::OtelCursor;
use dira_core::{Config, Store};
use dirad::state::AppState;
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SENTINEL: &str = "SENTINEL-content-7f3a";
const LOGS_PB: &[u8] = include_bytes!("data/claude-code-2.1.357-logs.pb");
const LOGS_JSON: &[u8] = include_bytes!("data/claude-code-2.1.357-logs.json");
const METRICS_PB: &[u8] = include_bytes!("data/claude-code-2.1.357-metrics.pb");
const METRICS_JSON: &[u8] = include_bytes!("data/claude-code-2.1.357-metrics.json");
const PB: &str = "application/x-protobuf";
const JSON: &str = "application/json";

struct Daemon {
    state: AppState,
    url: String,
    bearer: String,
    http: reqwest::Client,
    dir: tempfile::TempDir,
    _keep: (
        tokio::sync::mpsc::Receiver<()>,
        tokio::sync::mpsc::Receiver<()>,
    ),
}

/// A daemon with its ingress, capture writer and telemetry running.
async fn daemon(knobs: OtelKnobs, cloud: Option<&str>) -> Daemon {
    // Keeps every key and secret out of the machine's keychain.
    std::env::set_var(
        "DIRA_DEVICE_SECRET",
        "ERERERERERERERERERERERERERERERERERERERERERE=",
    );
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        db_path: dir.path().join("dira.db"),
        coalesce_seconds: 0,
        cloud_url: cloud.map(str::to_string),
        otel: knobs,
        ..Config::default()
    };
    let store = Store::open(&config.db_path).await.unwrap();
    let (state, rx, sync_rx, knowledge_rx) = dirad::build_state(store, config).await.unwrap();
    tokio::spawn(dirad::writer::writer_with(rx, state.clone(), |_, _, _| {}));
    dirad::otel::spawn(state.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = dirad::http::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    Daemon {
        bearer: state.bearer.to_string(),
        state,
        url,
        http: client(),
        dir,
        _keep: (sync_rx, knowledge_rx),
    }
}

fn client() -> reqwest::Client {
    dira_core::httpclient::builder().no_proxy().build().unwrap()
}

fn on() -> OtelKnobs {
    OtelKnobs {
        enabled: true,
        targets: BTreeMap::new(),
    }
}

fn with(targets: Vec<(&str, Target)>) -> OtelKnobs {
    OtelKnobs {
        enabled: true,
        targets: targets
            .into_iter()
            .map(|(n, t)| (n.to_string(), t))
            .collect(),
    }
}

fn target(base: &str) -> Target {
    Target {
        logs: Some(format!("{base}/v1/logs")),
        metrics: Some(format!("{base}/v1/metrics")),
        ..Target::default()
    }
}

impl Daemon {
    fn post(
        &self,
        path: &str,
        kind: &str,
        body: impl Into<reqwest::Body>,
    ) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.url))
            .bearer_auth(&self.bearer)
            .header("content-type", kind)
            .body(body)
    }

    async fn status_of(&self, r: reqwest::RequestBuilder) -> u16 {
        r.send().await.unwrap().status().as_u16()
    }

    /// Capture works: a hook is taken at once and its event reaches the store.
    async fn hook_lands(&self, session: &str) {
        let body = format!(
            r#"{{"hook_event_name":"UserPromptSubmit","session_id":"{session}","cwd":"/w"}}"#
        );
        let started = Instant::now();
        assert_eq!(
            self.status_of(self.post("/hooks/claude", JSON, body)).await,
            200
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        until("the hook's event", || async {
            self.state.store.session_event_count(session).await.unwrap() == 1
        })
        .await;
    }

    async fn view(&self) -> OtelView {
        let r = dirad::control::dispatch(
            &self.state,
            Request::Otel {
                action: OtelAction::Status,
            },
        )
        .await;
        match r {
            Response::Otel(v) => *v,
            other => panic!("{other:?}"),
        }
    }

    async fn stored(&self) -> (usize, usize, usize) {
        let s = &self.state.store;
        let (_, requests, tools) = s
            .otel_events_after(OtelCursor::default(), 1000)
            .await
            .unwrap();
        let points = s.otel_points_after(0, 1000).await.unwrap();
        (requests.len(), tools.len(), points.len())
    }
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn gzip(body: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(body).unwrap();
    e.finish().unwrap()
}

/// The logs fixture as if it had been recorded just now.
fn fresh_logs() -> String {
    fn redate(v: &mut serde_json::Value, now: &str) {
        match v {
            serde_json::Value::Object(m) => {
                for (k, v) in m {
                    if k == "timeUnixNano" {
                        *v = now.into();
                    } else {
                        redate(v, now);
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|v| redate(v, now)),
            _ => {}
        }
    }
    let mut v = serde_json::from_slice(LOGS_JSON).unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    redate(&mut v, &now.to_string());
    v.to_string()
}

/// A collector that keeps what it gets and answers from a script, then 200.
#[derive(Clone, Default)]
struct Collector {
    got: Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>,
    answers: Arc<Mutex<VecDeque<StatusCode>>>,
    /// Sent with every answer.
    extra: Arc<Mutex<HeaderMap>>,
    /// Answer 413 to anything larger.
    max_body: Arc<Mutex<Option<usize>>>,
}

impl Collector {
    async fn start(answers: &[u16]) -> (Self, String) {
        let c = Collector::default();
        c.answers
            .lock()
            .unwrap()
            .extend(answers.iter().map(|s| StatusCode::from_u16(*s).unwrap()));
        async fn take(
            State(c): State<Collector>,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> (StatusCode, HeaderMap) {
            let extra = c.extra.lock().unwrap().clone();
            if c.max_body.lock().unwrap().is_some_and(|m| body.len() > m) {
                return (StatusCode::PAYLOAD_TOO_LARGE, extra);
            }
            c.got
                .lock()
                .unwrap()
                .push((uri.path().to_string(), headers, body));
            let answer = c.answers.lock().unwrap().pop_front();
            (answer.unwrap_or(StatusCode::OK), extra)
        }
        let app = axum::Router::new().fallback(take).with_state(c.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (c, url)
    }

    fn bodies(&self, path: &str) -> Vec<Bytes> {
        let got = self.got.lock().unwrap();
        got.iter()
            .filter(|g| g.0 == path)
            .map(|g| g.2.clone())
            .collect()
    }

    fn reduced(&self, signal: Signal) -> Vec<Reduced> {
        let now = time::OffsetDateTime::now_utc();
        self.bodies(signal.path())
            .iter()
            .map(|b| reduce(&decode(signal, Encoding::Protobuf, b).unwrap(), now))
            .collect()
    }
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.path().is_dir() {
            out.extend(all_bytes(&entry.path()));
        } else {
            out.extend(std::fs::read(entry.path()).unwrap());
        }
    }
    out
}

/// Everything the daemon logs in this process, at the most detailed level.
fn captured_log() -> Arc<Mutex<Vec<u8>>> {
    static LOG: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    LOG.get_or_init(|| {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(log.clone());
        let _ = tracing_subscriber::fmt()
            .with_env_filter("trace")
            .with_writer(move || sink.clone())
            .try_init();
        log
    })
    .clone()
}

#[test]
fn both_encodings_of_a_real_export_reduce_to_the_same_rows() {
    let now = time::OffsetDateTime::from_unix_timestamp(1_798_066_000).unwrap();
    let read = |s, e, b| reduce(&decode(s, e, b).unwrap(), now);
    let logs = read(Signal::Logs, Encoding::Protobuf, LOGS_PB);
    assert_eq!(logs, read(Signal::Logs, Encoding::Json, LOGS_JSON));
    assert_eq!((logs.requests.len(), logs.tools.len()), (3, 2));
    let first = &logs.requests[0];
    assert_eq!(first.model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(
        (first.output, first.cache_create_1h),
        (Some(74), Some(9212))
    );
    assert_eq!(first.cost_usd, Some(0.00203752));
    let metrics = read(Signal::Metrics, Encoding::Protobuf, METRICS_PB);
    assert_eq!(metrics, read(Signal::Metrics, Encoding::Json, METRICS_JSON));
    let tokens = metrics.points.iter().filter(|p| p.metric == Metric::Tokens);
    assert_eq!(tokens.count(), 4);
}

/// The done-when of DIRASH-0090: with every content flag on, nothing but the
/// kept fields reaches the disk, the log, an answer, a reduced target or the
/// cloud. A damaged body, whose parse error would quote it, included.
#[tokio::test]
async fn no_telemetry_content_leaves_the_receiver() {
    let log = captured_log();
    let (collector, base) = Collector::start(&[]).await;
    let cloud = dira_testkit::MockCloud::start(&[routes::INGEST, routes::PRESENCE]).await;
    let d = daemon(with(vec![("mine", target(&base))]), Some(cloud.base_url())).await;
    dira_core::identity::bind_device(&d.state.store, "01TESTDEVICE", dira_testkit::GENERATION)
        .await
        .unwrap();

    let mut answers = Vec::new();
    let broken = [&LOGS_JSON[..LOGS_JSON.len() / 2], b"}"].concat();
    let wrong_type = format!(r#"{{"resourceLogs":"{SENTINEL}"}}"#);
    for (path, kind, body) in [
        ("/v1/logs", PB, LOGS_PB.to_vec()),
        ("/v1/metrics", JSON, METRICS_JSON.to_vec()),
        ("/v1/logs", JSON, broken),
        ("/v1/logs", JSON, wrong_type.into_bytes()),
        ("/v1/logs", PB, LOGS_JSON.to_vec()),
        ("/v1/traces", PB, LOGS_PB.to_vec()),
    ] {
        let r = d.post(path, kind, body).header("x-other", SENTINEL);
        let r = r.send().await.unwrap();
        answers.extend(format!("{:?}", r.headers()).into_bytes());
        answers.extend(r.bytes().await.unwrap());
    }
    until("both exports stored", || async {
        let (r, t, p) = d.stored().await;
        (r, t) == (3, 2) && p > 0
    })
    .await;
    until("both exports forwarded", || async {
        !collector.bodies("/v1/logs").is_empty() && !collector.bodies("/v1/metrics").is_empty()
    })
    .await;

    // Then everything there is to send goes to the cloud.
    d.hook_lands("captured").await;
    let (handle, rx) = dirad::sync::channel();
    dirad::sync::spawn(d.state.clone(), rx);
    handle.trigger.try_send(()).unwrap();
    until("a sync", || async {
        !cloud.requests(routes::INGEST).is_empty()
    })
    .await;
    let sent = cloud.requests(routes::INGEST).join("\n");
    for telemetry in ["session_1", "req_1", "prompt_1", "otel", SENTINEL] {
        assert!(!sent.contains(telemetry), "{telemetry} went to the cloud");
    }

    d.state.store.wal_checkpoint_truncate().await.unwrap();
    let disk = all_bytes(d.dir.path());
    assert!(
        contains(&disk, "req_1"),
        "the search below can find a value"
    );
    assert!(!contains(&disk, SENTINEL), "content reached the disk");
    assert!(!contains(&answers, SENTINEL), "content is in an answer");
    for (_, headers, body) in collector.got.lock().unwrap().iter() {
        assert!(!contains(body, SENTINEL) && !contains(body, "2.1.357"));
        assert!(!format!("{headers:?}").contains(SENTINEL));
    }
    let log = log.lock().unwrap();
    assert!(contains(&log, "refused a telemetry export"));
    assert!(!contains(&log, SENTINEL), "content is in the log");
}

#[tokio::test]
async fn a_bad_request_is_refused_and_capture_goes_on() {
    let d = daemon(on(), None).await;
    let url = format!("{}/v1/logs", d.url);
    let plain = |r: reqwest::RequestBuilder| r.header("content-type", PB).body(LOGS_PB);
    let bomb = gzip(&vec![0u8; 64 * 1024 * 1024]);
    assert!(bomb.len() < 100_000);

    for (what, want, request) in [
        ("no bearer", 401, plain(d.http.post(&url))),
        (
            "a wrong bearer",
            401,
            plain(d.http.post(&url).bearer_auth("nope")),
        ),
        (
            "another host name",
            403,
            d.post("/v1/logs", PB, LOGS_PB)
                .header("host", "attacker.example"),
        ),
        (
            "a web page",
            403,
            d.post("/v1/logs", PB, LOGS_PB)
                .header("origin", "https://attacker.example"),
        ),
        (
            "another content type",
            415,
            d.post("/v1/logs", "text/plain", LOGS_PB),
        ),
        (
            "another compression",
            415,
            d.post("/v1/logs", PB, LOGS_PB)
                .header("content-encoding", "zstd"),
        ),
        (
            "stacked compression",
            415,
            d.post("/v1/logs", PB, LOGS_PB)
                .header("content-encoding", "gzip, gzip"),
        ),
        ("garbage", 400, d.post("/v1/logs", PB, &b"\xff\xff\xff"[..])),
        (
            "half a document",
            400,
            d.post("/v1/logs", JSON, &LOGS_JSON[..900]),
        ),
        (
            "gzip that is not",
            400,
            d.post("/v1/logs", PB, LOGS_PB)
                .header("content-encoding", "gzip"),
        ),
        (
            "a compression bomb",
            413,
            d.post("/v1/logs", PB, bomb)
                .header("content-encoding", "gzip"),
        ),
        (
            "too many bytes",
            413,
            d.post("/v1/logs", PB, vec![0u8; 9 * 1024 * 1024]),
        ),
    ] {
        // A refusal before the body is read may close the socket mid-send.
        match request.send().await {
            Ok(r) => assert_eq!(r.status().as_u16(), want, "{what}"),
            Err(e) => assert!(want == 413 && e.is_request(), "{what}: {e}"),
        }
    }
    assert_eq!(d.stored().await, (0, 0, 0));
    assert_eq!(d.status_of(d.http.get(&url)).await, 405);

    // Without a declared length the limit still holds.
    let mut s = tokio::net::TcpStream::connect(d.url.trim_start_matches("http://"))
        .await
        .unwrap();
    let head = format!(
        "POST /v1/logs HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\n\
         content-type: {PB}\r\ntransfer-encoding: chunked\r\n\r\n",
        d.bearer
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let chunk = [b"100000\r\n".as_slice(), &vec![0u8; 0x100000], b"\r\n"].concat();
    for _ in 0..10 {
        if s.write_all(&chunk).await.is_err() {
            break;
        }
    }
    let mut answer = vec![0u8; 12];
    if s.read_exact(&mut answer).await.is_ok() {
        assert_eq!(&answer, b"HTTP/1.1 413");
    }

    d.hook_lands("after").await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    until("the good export", || async { d.stored().await.0 == 3 }).await;
}

/// Four senders that never finish their body take every place there is. The
/// next is told to come back, hooks are not affected, and the places free up.
#[tokio::test]
async fn slow_senders_fill_the_receiver_and_never_the_hooks() {
    let d = daemon(on(), None).await;
    let mut slow = Vec::new();
    for _ in 0..dirad::otel::receive::MAX_INFLIGHT {
        let mut s = tokio::net::TcpStream::connect(d.url.trim_start_matches("http://"))
            .await
            .unwrap();
        let head = format!(
            "POST /v1/logs HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {}\r\n\
             content-type: {PB}\r\ncontent-length: 100\r\n\r\nabc",
            d.bearer
        );
        s.write_all(head.as_bytes()).await.unwrap();
        slow.push(s);
    }
    until("a full receiver", || async {
        d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await == 503
    })
    .await;
    let r = d.post("/v1/logs", PB, LOGS_PB).send().await.unwrap();
    assert_eq!(r.headers()["retry-after"], "5");
    d.hook_lands("meanwhile").await;

    let mut answer = vec![0u8; 12];
    slow[0].read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 408");
    until("a free place", || async {
        d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await == 200
    })
    .await;
}

#[tokio::test]
async fn telemetry_is_off_until_turned_on_and_off_again_after() {
    let d = daemon(OtelKnobs::default(), None).await;
    let send = || d.status_of(d.post("/v1/logs", PB, LOGS_PB));
    assert_eq!(send().await, 404);
    assert!(dirad::otel::status(&d.state).await.is_none());
    dirad::otel::apply(&d.state, on()).await;
    assert_eq!(send().await, 200);
    assert!(d.view().await.last_received_at.is_some());
    dirad::otel::apply(&d.state, OtelKnobs::default()).await;
    assert_eq!(send().await, 404);
}

#[tokio::test]
async fn a_resent_export_is_stored_once_and_knows_who_allowed_each_call() {
    let d = daemon(on(), None).await;
    for body in [gzip(LOGS_PB), gzip(LOGS_PB)] {
        let r = d
            .post("/v1/logs", PB, body)
            .header("content-encoding", "gzip");
        let r = r.send().await.unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(r.headers()["content-type"], PB);
        assert!(r.bytes().await.unwrap().is_empty());
    }
    for _ in 0..2 {
        let r = d.post(
            "/v1/metrics",
            "application/json; charset=utf-8",
            METRICS_JSON,
        );
        assert_eq!(r.send().await.unwrap().text().await.unwrap(), "{}");
    }
    let expected = reduce(
        &decode(Signal::Metrics, Encoding::Json, METRICS_JSON).unwrap(),
        time::OffsetDateTime::now_utc(),
    );
    until("the metrics", || async {
        d.stored().await.2 == expected.points.len()
    })
    .await;
    // Let a second copy land, if one were going to.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(d.stored().await, (3, 2, expected.points.len()));

    let read = d.state.store.otel_events_after(OtelCursor::default(), 10);
    let (_, _, tools) = read.await.unwrap();
    let ran = tools.iter().find(|t| t.outcome == Outcome::Ok).unwrap();
    // `tool_result` does not say. The `tool_decision` before it did.
    assert_eq!(ran.decision_source, Some(DecisionSource::Config));
}

#[tokio::test]
async fn telemetry_from_another_service_is_ignored() {
    let (collector, base) = Collector::start(&[]).await;
    let mut all = target(&base);
    all.original = true;
    let d = daemon(with(vec![("raw", all)]), None).await;
    let other = String::from_utf8_lossy(LOGS_JSON).replace("\"claude-code\"", "\"my-own-app\"");
    assert_eq!(d.status_of(d.post("/v1/logs", JSON, other)).await, 200);
    let desktop =
        String::from_utf8_lossy(LOGS_JSON).replace("\"claude-code\"", "\"claude-code-desktop\"");
    assert_eq!(
        d.status_of(d.post("/v1/logs", JSON, desktop.clone())).await,
        200
    );
    until("the desktop export", || async { d.stored().await.0 == 3 }).await;
    until("its original", || async {
        !collector.bodies("/v1/logs").is_empty()
    })
    .await;
    assert_eq!(collector.bodies("/v1/logs"), [Bytes::from(desktop)]);
}

/// One collector is down and one is up. The one that is up gets the reduced
/// data with its header, capture is not held up, and no secret shows anywhere.
#[tokio::test]
async fn a_dead_collector_holds_up_nothing_and_no_header_shows() {
    let log = captured_log();
    let (up, up_url) = Collector::start(&[]).await;
    // Accepts connections and never answers.
    let hole = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hole_url = format!("http://{}", hole.local_addr().unwrap());
    let (_denied, denied_url) = Collector::start(&[401; 50]).await;
    let key = Target {
        headers: vec!["x-api-key".into()],
        ..target(&up_url)
    };
    let nowhere = Target {
        original: true,
        ..target(&hole_url)
    };
    let d = daemon(on(), None).await;
    let secret = r#"{"x-api-key":"hunter2-secret"}"#;
    let store = &d.state.store;
    dira_core::identity::named_secret_set(store, &secret_account("up"), secret)
        .await
        .unwrap();
    let no_secret = Target {
        headers: vec!["x-api-key".into()],
        ..target(&up_url)
    };
    let knobs = with(vec![
        ("denied", target(&denied_url)),
        ("hole", nowhere),
        ("no-secret", no_secret),
        ("up", key),
    ]);
    dirad::otel::apply(&d.state, knobs).await;

    for _ in 0..20 {
        let started = Instant::now();
        assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    d.hook_lands("meanwhile").await;
    until("the live collector", || async {
        let got = up.reduced(Signal::Logs);
        let count = |f: fn(&Reduced) -> usize| got.iter().map(f).sum::<usize>();
        (count(|r| r.requests.len()), count(|r| r.tools.len())) == (3, 2)
    })
    .await;
    {
        let got = up.got.lock().unwrap();
        assert!(got.iter().all(|g| g.1["x-api-key"] == "hunter2-secret"));
    }
    // A collector has the data a moment before the lane has its answer.
    until("every lane's outcome", || async {
        let view = d.view().await;
        let settled = |name: &str| {
            let t = view.targets.iter().find(|t| t.name == name).unwrap();
            let logs = t.signals.iter().find(|l| l.signal == Signal::Logs);
            logs.is_some_and(|l| l.error.is_some() || (l.sent > 0 && l.waiting == 0))
        };
        ["up", "denied", "no-secret"].into_iter().all(settled)
    })
    .await;

    let view = d.view().await;
    let lane = |name: &str| {
        let t = view.targets.iter().find(|t| t.name == name).unwrap();
        t.signals
            .iter()
            .find(|l| l.signal == Signal::Logs)
            .unwrap()
            .clone()
    };
    assert_eq!((lane("up").waiting, lane("up").error), (0, None));
    assert_eq!(lane("denied").error.as_deref(), Some("http 401"));
    assert_eq!(
        (lane("denied").waiting, lane("denied").dropped),
        (5, 0),
        "kept for later"
    );
    assert_eq!(lane("hole").waiting, 20, "originals wait in memory");
    let no_secret = lane("no-secret").error.unwrap();
    assert!(no_secret.contains("not in the keychain"), "{no_secret}");
    assert_eq!(lane("up").host, "127.0.0.1");

    let shown = serde_json::to_string(&view).unwrap();
    assert!(!shown.contains("hunter2"));
    let log = log.lock().unwrap();
    assert!(contains(&log, "telemetry forward failed"));
    assert!(!contains(&log, "hunter2"), "a header is in the log");
}

/// Each target remembers how far it got, and a new one starts from now.
#[tokio::test]
async fn a_target_resumes_where_it_stopped_and_never_gets_history() {
    // Sessions in arrival order.
    let sessions = |c: &Collector| -> Vec<String> {
        let mut out: Vec<String> = c
            .reduced(Signal::Logs)
            .iter()
            .flat_map(|r| r.requests.iter().map(|q| q.session_id.clone()))
            .collect();
        assert_eq!(out.len() % 3, 0, "each of the three requests, once");
        out.dedup();
        out
    };
    let (first, first_url) = Collector::start(&[]).await;
    let d = daemon(with(vec![("first", target(&first_url))]), None).await;
    let again = |n: usize| {
        String::from_utf8_lossy(LOGS_JSON).replace("\"session_1\"", &format!("\"session_{n}\""))
    };
    assert_eq!(d.status_of(d.post("/v1/logs", JSON, again(2))).await, 200);
    until("the first export", || async { sessions(&first).len() == 1 }).await;
    until("its cursor", || async {
        d.view().await.targets[0].signals[0].waiting == 0
    })
    .await;

    // Off, as in a restart: rows arrive and are not sent.
    dirad::otel::apply(&d.state, on()).await;
    assert_eq!(d.status_of(d.post("/v1/logs", JSON, again(3))).await, 200);
    until("the second export", || async { d.stored().await.0 == 6 }).await;

    let (second, second_url) = Collector::start(&[]).await;
    let both = with(vec![
        ("first", target(&first_url)),
        ("second", target(&second_url)),
    ]);
    dirad::otel::apply(&d.state, both).await;
    until("the missed export", || async {
        sessions(&first).len() == 2
    })
    .await;
    assert_eq!(d.status_of(d.post("/v1/logs", JSON, again(4))).await, 200);
    until("the third export", || async {
        sessions(&first).len() == 3 && !sessions(&second).is_empty()
    })
    .await;
    assert_eq!(sessions(&first), ["session_2", "session_3", "session_4"]);
    assert_eq!(sessions(&second), ["session_4"]);
}

/// A busy collector gets the same data again. One that calls the data bad does
/// not, and the next export still goes through.
#[tokio::test]
async fn a_busy_collector_is_retried_and_a_refusal_is_counted() {
    let (busy, busy_url) = Collector::start(&[503]).await;
    let (strict, strict_url) = Collector::start(&[400]).await;
    let only_logs = |url: &str| Target {
        metrics: None,
        ..target(url)
    };
    let knobs = with(vec![
        ("busy", only_logs(&busy_url)),
        ("strict", only_logs(&strict_url)),
    ]);
    let d = daemon(knobs, None).await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    until("a retry", || async { busy.bodies("/v1/logs").len() == 2 }).await;
    let sent = busy.bodies("/v1/logs");
    assert_eq!(sent[0], sent[1]);
    until("the count", || async {
        d.view().await.targets[1].signals[0].dropped > 0
    })
    .await;
    let view = d.view().await;
    assert_eq!(view.targets[1].name, "strict");
    assert_eq!(view.targets[1].signals[0].dropped, 5);
    assert_eq!(strict.bodies("/v1/logs").len(), 1);
}

/// A corrected key is used at once, not after a backoff of minutes.
#[tokio::test]
async fn a_corrected_header_is_tried_at_once() {
    let (c, url) = Collector::start(&[401]).await;
    let keyed = Target {
        headers: vec!["x-api-key".into()],
        metrics: None,
        ..target(&url)
    };
    let d = daemon(OtelKnobs::default(), None).await;
    let set = |v: &'static str| {
        let json = format!(r#"{{"x-api-key":"{v}"}}"#);
        let store = d.state.store.clone();
        async move {
            dira_core::identity::named_secret_set(&store, &secret_account("c"), &json)
                .await
                .unwrap()
        }
    };
    set("wrong").await;
    let knobs = with(vec![("c", keyed)]);
    dirad::otel::apply(&d.state, knobs.clone()).await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    until("the refusal", || async {
        d.view().await.failing().count() == 1
    })
    .await;
    set("right").await;
    let fixed_at = Instant::now();
    dirad::otel::apply(&d.state, knobs).await;
    until("a delivery", || async {
        d.view().await.failing().count() == 0
    })
    .await;
    // The first backoff is five seconds, less a tenth.
    assert!(fixed_at.elapsed() < Duration::from_secs(4));
    let got = c.got.lock().unwrap();
    assert_eq!(got.last().unwrap().1["x-api-key"], "right");
}

/// The dira cloud and a user's collector have nothing to do with each other.
#[tokio::test]
async fn forwarding_goes_on_while_the_dira_cloud_is_away() {
    let (c, url) = Collector::start(&[]).await;
    let cloud = dira_testkit::MockCloud::start(&[routes::INGEST]).await;
    cloud.set_meta(dira_testkit::MockResp::status(404, ""));
    let d = daemon(with(vec![("c", target(&url))]), Some(cloud.base_url())).await;
    dira_core::identity::bind_device(&d.state.store, "01TESTDEVICE", dira_testkit::GENERATION)
        .await
        .unwrap();
    d.hook_lands("s").await;
    let (handle, rx) = dirad::sync::channel();
    dirad::sync::spawn(d.state.clone(), rx);
    handle.trigger.try_send(()).unwrap();
    until("sync to look for its cloud", || async {
        cloud.meta_reads() > 0
    })
    .await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    until("the collector", || async {
        c.reduced(Signal::Logs).len() == 1
    })
    .await;
    assert!(cloud.requests(routes::INGEST).is_empty(), "sync is paused");
}

/// Each read can raise a system dialog, so a retry does not read again.
#[tokio::test]
async fn a_missing_header_is_asked_for_once_until_a_reload() {
    let (c, url) = Collector::start(&[]).await;
    let keyed = Target {
        headers: vec!["x-api-key".into()],
        metrics: None,
        ..target(&url)
    };
    let knobs = with(vec![("c", keyed)]);
    let d = daemon(knobs.clone(), None).await;
    until("the failure", || async {
        d.view().await.failing().count() == 1
    })
    .await;
    let secret = r#"{"x-api-key":"k"}"#;
    dira_core::identity::named_secret_set(&d.state.store, &secret_account("c"), secret)
        .await
        .unwrap();
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    // Past the first retry, which comes within 5.5 seconds.
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert!(c.bodies("/v1/logs").is_empty());
    dirad::otel::apply(&d.state, knobs).await;
    until("a delivery", || async { !c.bodies("/v1/logs").is_empty() }).await;
}

/// Headers go to the host the user named and nowhere else.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let (elsewhere, elsewhere_url) = Collector::start(&[]).await;
    let (c, url) = Collector::start(&[307; 9]).await;
    let location = format!("{elsewhere_url}/v1/logs").parse().unwrap();
    c.extra.lock().unwrap().insert("location", location);
    let d = daemon(with(vec![("c", target(&url))]), None).await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    until("the redirect", || async {
        d.view().await.failing().count() == 1
    })
    .await;
    let view = d.view().await;
    let (_, lane) = view.failing().next().unwrap();
    assert_eq!(lane.error.as_deref(), Some("http 307"));
    assert!(elsewhere.got.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_page_too_large_for_the_collector_is_sent_in_parts() {
    let (c, url) = Collector::start(&[]).await;
    *c.max_body.lock().unwrap() = Some(1200);
    let d = daemon(with(vec![("c", target(&url))]), None).await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    until("every part", || async {
        let got = c.reduced(Signal::Logs);
        got.iter().map(|r| r.requests.len()).sum::<usize>() == 3
            && got.iter().map(|r| r.tools.len()).sum::<usize>() == 2
    })
    .await;
    assert!(c.bodies("/v1/logs").len() > 1);
    assert_eq!(d.view().await.targets[0].signals[0].dropped, 0);
}

#[tokio::test]
async fn a_collector_says_when_to_come_back() {
    let (c, url) = Collector::start(&[429]).await;
    c.extra
        .lock()
        .unwrap()
        .insert("retry-after", "1".parse().unwrap());
    let d = daemon(with(vec![("c", target(&url))]), None).await;
    assert_eq!(d.status_of(d.post("/v1/logs", PB, LOGS_PB)).await, 200);
    let sent = Instant::now();
    until("the second try", || async {
        c.bodies("/v1/logs").len() == 2
    })
    .await;
    // dira's own first wait is five seconds.
    assert!(sent.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn telemetry_is_pruned_with_the_raw_events() {
    let d = daemon(on(), None).await;
    assert_eq!(
        d.status_of(d.post("/v1/logs", JSON, fresh_logs())).await,
        200
    );
    until("the export", || async { d.stored().await.0 == 3 }).await;
    let mut old = reduce(
        &decode(Signal::Logs, Encoding::Json, fresh_logs().as_bytes()).unwrap(),
        time::OffsetDateTime::now_utc(),
    );
    for r in &mut old.requests {
        r.id.push_str("-old");
        r.at -= d.state.config.retention() + time::Duration::days(1);
    }
    old.tools.clear();
    d.state.store.record_otel(&old).await.unwrap();
    assert_eq!(d.stored().await.0, 6);
    dirad::maintenance_sweep(&d.state, 1, &mut false).await;
    assert_eq!(d.stored().await, (3, 2, 0));
    d.state.store.nuke().await.unwrap();
    assert_eq!(d.stored().await, (0, 0, 0));
}

/// An original goes out byte for byte, and never touches the disk.
#[tokio::test]
async fn an_original_is_passed_on_unchanged_and_never_written_down() {
    let (c, url) = Collector::start(&[]).await;
    let raw = Target {
        original: true,
        traces: Some(format!("{url}/v1/traces")),
        ..target(&url)
    };
    let d = daemon(with(vec![("raw", raw)]), None).await;
    let packed = gzip(LOGS_PB);
    let r = d
        .post("/v1/logs", PB, packed.clone())
        .header("content-encoding", "gzip");
    assert_eq!(d.status_of(r).await, 200);
    // Logs and spans share the envelope, so this stands in for a trace.
    assert_eq!(d.status_of(d.post("/v1/traces", PB, LOGS_PB)).await, 200);
    until("both originals", || async {
        !c.bodies("/v1/logs").is_empty() && !c.bodies("/v1/traces").is_empty()
    })
    .await;
    assert_eq!(c.bodies("/v1/logs"), [Bytes::from(packed)]);
    assert_eq!(c.bodies("/v1/traces"), [Bytes::from_static(LOGS_PB)]);
    {
        let got = c.got.lock().unwrap();
        let logs = got.iter().find(|g| g.0 == "/v1/logs").unwrap();
        assert_eq!(logs.1["content-encoding"], "gzip");
        // dira's own bearer is for dira.
        assert!(got.iter().all(|g| !g.1.contains_key("authorization")));
    }
    until("the reduced rows", || async { d.stored().await.0 == 3 }).await;
    d.state.store.wal_checkpoint_truncate().await.unwrap();
    assert!(!contains(&all_bytes(d.dir.path()), SENTINEL));
}

#[tokio::test]
async fn dira_signals_go_only_where_they_were_asked_for() {
    let (with_them, with_url) = Collector::start(&[]).await;
    let (without, without_url) = Collector::start(&[]).await;
    let d = daemon(on(), None).await;
    d.hook_lands("s").await;
    assert_eq!(
        d.status_of(d.post("/v1/metrics", PB, METRICS_PB)).await,
        200
    );
    assert_eq!(
        d.status_of(d.post("/v1/logs", JSON, fresh_logs())).await,
        200
    );
    until("the tool calls", || async { d.stored().await.1 == 2 }).await;
    let asked = Target {
        dira_signals: true,
        ..target(&with_url)
    };
    let knobs = with(vec![("asked", asked), ("not", target(&without_url))]);
    dirad::otel::apply(&d.state, knobs).await;
    until("dira's metrics", || async {
        !with_them.bodies("/v1/metrics").is_empty()
    })
    .await;
    let body = &with_them.bodies("/v1/metrics")[0];
    // One tool call ran today, and the config allowed it.
    assert!(contains(body, "dira.autonomy.unasked_ratio"));
    assert!(
        !contains(body, "claude_code."),
        "never under the harness's name"
    );
    assert!(without.bodies("/v1/metrics").is_empty());
}

#[tokio::test]
async fn compare_joins_telemetry_and_transcript() {
    let d = daemon(on(), None).await;
    assert_eq!(
        d.status_of(d.post("/v1/logs", JSON, fresh_logs())).await,
        200
    );
    until("the export", || async { d.stored().await.0 == 3 }).await;
    let read = d.state.store.otel_events_after(OtelCursor::default(), 1);
    let first = read.await.unwrap().1.remove(0);
    let n = |v: Option<i64>| v.unwrap() as u64;
    let turn = dira_core::tokens::TokenTurn {
        id: "line".into(),
        request_id: first.request_id.clone(),
        at: dira_core::stored_at::StoredAt(first.at).text().unwrap(),
        model: first.model.clone().unwrap(),
        input: n(first.input),
        output: n(first.output),
        cache_read: n(first.cache_read),
        cache_create: n(first.cache_create),
        cache_create_1h: 0,
        cwd: None,
    };
    d.state
        .store
        .upsert_token_usage(&turn, &first.session_id, None)
        .await
        .unwrap();
    let r = dirad::control::dispatch(
        &d.state,
        Request::Otel {
            action: OtelAction::Compare {
                week: true,
                session: Some(first.session_id.clone()),
            },
        },
    )
    .await;
    let Response::OtelCompare(c) = r else {
        panic!("{r:?}")
    };
    assert_eq!((c.telemetry.requests, c.transcript.requests), (3, 1));
    assert_eq!((c.matched, c.identical), (1, 1));
}
