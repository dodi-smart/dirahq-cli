//! Test helpers `dira`, `dirad` and `dira-core` share: a mock cloud, a mock OS
//! keychain and a dira 0.x store. Only ever a dev-dependency.

mod old_store;
pub use old_store::{create_old_store, store_files, StoreFiles};

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use dira_contract::routes;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// One canned HTTP response.
#[derive(Clone)]
pub struct MockResp {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl MockResp {
    pub fn ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            headers: vec![],
        }
    }

    pub fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            headers: vec![],
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// The generation [`MockCloud`] has, and the one tests link their device to.
pub const GENERATION: &str = "g1";

/// The answer to an accepted batch. `$BATCH` becomes the batch id of the request
/// it answers, as the contract asks.
pub const ACK: &str = r#"{"batchId":"$BATCH","recordsMissing":0}"#;

/// What `GET /api/device/v1/meta` answers for a cloud of this `generation`.
pub fn meta(generation: &str) -> MockResp {
    MockResp::ok(format!(
        r#"{{"generation":"{generation}","schemaVersion":"1.0.0","minSchemaVersion":"1.0.0"}}"#
    ))
}

type Queue = Arc<Mutex<VecDeque<MockResp>>>;

/// One request the mock cloud took and has not answered yet, from
/// [`MockCloud::hold_next`]: what a test does meanwhile happens in the middle of
/// a send.
#[derive(Clone, Default)]
pub struct Held {
    arrived: Arc<tokio::sync::Notify>,
    answer: Arc<tokio::sync::Notify>,
}

impl Held {
    /// Wait until the request is there.
    pub async fn arrived(&self) {
        self.arrived.notified().await;
    }

    /// Let the answer go out.
    pub fn answer(&self) {
        self.answer.notify_one();
    }
}

/// A minimal mock cloud bound to an OS-assigned loopback port. Recorded
/// request bodies are kept per-path so a test can assert on what was sent
/// (e.g. that a retry reused the identical rotation envelope). Each registered
/// path serves a FIFO queue of canned responses. Once a queue drains it falls
/// back to a well-behaved cloud: [`ACK`] for a batch, `200 {}` for the rest.
///
/// Ingest keeps what it answered with a success, readable or not, and refuses
/// another payload under a `batchId` it has: 422 `batch_id_reused`, as the cloud
/// does. An answer that gets lost is a success with an unreadable body.
///
/// The meta route is always there. It answers [`GENERATION`] until
/// [`MockCloud::set_meta`] says otherwise. A path nobody registered is a 404.
pub struct MockCloud {
    base_url: String,
    routes: HashMap<&'static str, Queue>,
    recorded: HashMap<&'static str, Arc<Mutex<Vec<String>>>>,
    held: Arc<Mutex<HashMap<&'static str, Held>>>,
    meta: Arc<Mutex<MockResp>>,
    meta_reads: Arc<std::sync::atomic::AtomicUsize>,
}

/// The `payload.batchId` of a request body, if it has one.
fn batch_id(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    Some(v["payload"]["batchId"].as_str()?.to_string())
}

/// Keep the payload of a request under its batch id. `false` when another
/// payload already has that id.
fn store(stored: &mut HashMap<String, serde_json::Value>, id: &str, body: &[u8]) -> bool {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let payload = &v["payload"];
    stored.entry(id.to_string()).or_insert(payload.clone()) == payload
}

fn respond(resp: MockResp, batch: Option<String>) -> Response {
    let mut builder = Response::builder().status(StatusCode::from_u16(resp.status).unwrap());
    for (k, v) in &resp.headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    let body = resp.body.replace("$BATCH", &batch.unwrap_or_default());
    builder.body(axum::body::Body::from(body)).unwrap()
}

impl MockCloud {
    /// Start the mock server with POST handlers for each of `paths`.
    pub async fn start(paths: &[&'static str]) -> Self {
        let mut routes = HashMap::new();
        let mut recorded = HashMap::new();
        let held: Arc<Mutex<HashMap<&'static str, Held>>> = Default::default();
        let meta = Arc::new(Mutex::new(meta(GENERATION)));
        let meta_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (m, reads) = (meta.clone(), meta_reads.clone());
        let mut router = Router::new().route(
            routes::META,
            get(move || async move {
                reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                respond(m.lock().unwrap().clone(), None)
            }),
        );
        for &path in paths {
            let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
            let rec: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            routes.insert(path, q.clone());
            recorded.insert(path, rec.clone());
            let stored = Arc::new(Mutex::new(HashMap::new()));
            let holds = held.clone();
            router = router.route(
                path,
                post(move |body: Bytes| {
                    let q = q.clone();
                    let rec = rec.clone();
                    let stored = stored.clone();
                    let hold = holds.lock().unwrap().remove(path);
                    async move {
                        rec.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).to_string());
                        let batch = batch_id(&body);
                        let mut resp = q.lock().unwrap().pop_front().unwrap_or_else(|| {
                            MockResp::ok(if batch.is_some() { ACK } else { "{}" })
                        });
                        if let (routes::INGEST, 200, Some(id)) = (path, resp.status, &batch) {
                            if !store(&mut stored.lock().unwrap(), id, &body) {
                                resp = MockResp::status(422, r#"{"error":"batch_id_reused"}"#);
                            }
                        }
                        if let Some(hold) = hold {
                            hold.arrived.notify_one();
                            hold.answer.notified().await;
                        }
                        respond(resp, batch)
                    }
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock cloud");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            base_url: format!("http://{addr}"),
            routes,
            recorded,
            held,
            meta,
            meta_reads,
        }
    }

    /// Take the next request to `path` as usual, and keep its answer back until
    /// [`Held::answer`].
    pub fn hold_next(&self, path: &'static str) -> Held {
        let hold = Held::default();
        self.held.lock().unwrap().insert(path, hold.clone());
        hold
    }

    /// Change what the meta route answers from now on: another cloud, or none.
    pub fn set_meta(&self, resp: MockResp) {
        *self.meta.lock().unwrap() = resp;
    }

    /// How often the meta was read.
    pub fn meta_reads(&self) -> usize {
        self.meta_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Queue one response to be served on the NEXT request to `path`.
    pub fn push(&self, path: &'static str, resp: MockResp) {
        self.routes
            .get(path)
            .unwrap_or_else(|| panic!("mock cloud: unregistered path {path}"))
            .lock()
            .unwrap()
            .push_back(resp);
    }

    /// All request bodies received on `path` so far, in order.
    pub fn requests(&self, path: &'static str) -> Vec<String> {
        self.recorded
            .get(path)
            .unwrap_or_else(|| panic!("mock cloud: unregistered path {path}"))
            .lock()
            .unwrap()
            .clone()
    }
}

/// Install a fresh, empty keyring-core mock store as the process-global
/// default, so `dira_core::identity`'s keychain-first pending/active key
/// resolution never touches (or blocks on) the real OS keychain. Mirrors
/// `dira_core::identity::tests::use_mock_keychain` (see its doc comment for why
/// the one-time platform-store primer + per-test reset are both needed).
///
/// The mock store is process-global, so every test that calls this MUST also
/// hold [`keychain_lock`] for the duration of its keychain-touching work.
pub fn use_mock_keychain() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = keyring::Entry::store_status();
    });
    keyring_core::set_default_store(keyring_core::mock::Store::new().unwrap());
}

/// A keychain that does not answer until [`BlockedKeychain::answer`]: the system
/// dialog nobody has clicked. Install it with [`block_keychain`].
#[derive(Debug)]
pub struct BlockedKeychain {
    open: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl BlockedKeychain {
    /// The person clicks "Always Allow".
    pub fn answer(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
}

/// Dropped by a test that ends early: let the waiting threads go.
impl Drop for BlockedKeychain {
    fn drop(&mut self) {
        self.answer();
    }
}

struct Gated {
    inner: Arc<keyring_core::CredentialStore>,
    open: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl keyring_core::api::CredentialStoreApi for Gated {
    fn vendor(&self) -> String {
        "dira-testkit".into()
    }
    fn id(&self) -> String {
        "gated".into()
    }
    /// Every operation builds its entry first, so waiting here blocks them all.
    fn build(
        &self,
        service: &str,
        user: &str,
        modifiers: Option<&HashMap<&str, &str>>,
    ) -> keyring_core::Result<keyring_core::Entry> {
        let (open, changed) = &*self.open;
        let mut open = open.lock().unwrap();
        while !*open {
            open = changed.wait(open).unwrap();
        }
        self.inner.build(service, user, modifiers)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Make the current mock keychain wait for a person. Call it after
/// [`use_mock_keychain`] and with [`keychain_lock`] held.
pub fn block_keychain() -> BlockedKeychain {
    let inner = keyring_core::get_default_store().expect("use_mock_keychain first");
    let open = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    keyring_core::set_default_store(Arc::new(Gated {
        inner,
        open: open.clone(),
    }));
    BlockedKeychain { open }
}

/// Serializes every test that touches the shared mock keychain (see
/// [`use_mock_keychain`]'s doc comment). Acquire this BEFORE calling
/// `use_mock_keychain()` and hold the guard for the rest of the test.
static KEYCHAIN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Acquire [`KEYCHAIN_LOCK`]. A tokio mutex (not `std`) so the guard can be
/// held across `.await` points without tripping `await_holding_lock`, and it
/// never poisons on a failed assert in another test.
pub async fn keychain_lock() -> tokio::sync::MutexGuard<'static, ()> {
    KEYCHAIN_LOCK.lock().await
}
