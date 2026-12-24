//! `dira login`: link this device by approving it in the browser (RFC 8628,
//! DIRASH-0078 and DIRASH-0098).
//!
//! The device shows a short code and opens the cloud's approval page. The person
//! signs in there, compares the code and approves. Meanwhile this polls, then
//! proves it holds the key the login was started with and stores what the cloud
//! answers.
//!
//! The device code is a secret: it is in no message, error or URL here.

use crate::device::{self, Rebind};
use crate::Exit;
use anyhow::Result;
use dira_contract::device::{
    DeviceBinding, LoginFinishEnvelope, LoginFinishRequest, LoginPollRequest, LoginPollResponse,
    LoginStartRequest, LoginStartResponse,
};
use dira_contract::{error_codes, routes, ErrorResponse, SCHEMA_VERSION};
use dira_core::signing::{DeviceKey, SigningPurpose};
use dira_core::sync::meta::MetaError;
use dira_core::{Config, Store};
use reqwest::Url;
use std::time::Duration;

/// Not a failure of `dira`: 128 + SIGINT, as shells report it.
const EXIT_CANCELLED: i32 = 130;

/// What the person has to do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Approval {
    /// The approval page, with the code filled in when the cloud offers that.
    pub url: String,
    pub user_code: String,
    /// Of this device's key. The page shows the same.
    pub fingerprint: String,
    pub expires_in: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Linked {
        device_id: String,
        fingerprint: String,
    },
    AlreadyLinked {
        device_id: String,
    },
}

/// Why a login ended without a link. The message is for a person.
#[derive(Debug)]
pub(crate) struct Failure {
    /// Stable, for `--json`.
    pub kind: &'static str,
    pub message: String,
}

impl Failure {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn denied() -> Self {
        Self::new("denied", "the request was denied in the browser")
    }

    fn expired() -> Self {
        Self::new(
            "expired",
            "nobody approved it in time. Run `dira login` to start again",
        )
    }

    fn cancelled() -> Self {
        Self::new("cancelled", "login cancelled")
    }

    fn offline(e: impl std::fmt::Display) -> Self {
        Self::new(
            "offline",
            format!("{e}. Check your connection and try again"),
        )
    }

    /// A local step went wrong.
    fn local(e: impl std::fmt::Display) -> Self {
        Self::new("failed", e.to_string())
    }
}

pub(crate) struct Options {
    pub label: Option<String>,
    /// One second, except in tests.
    pub second: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            label: None,
            second: Duration::from_secs(1),
        }
    }
}

/// `dira login`.
pub(crate) async fn run(
    config: &Config,
    json: bool,
    no_browser: bool,
    opts: Options,
) -> Result<()> {
    let show = |a: &Approval| {
        let opened = !no_browser && crate::browser::open(&a.url);
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "status": "waiting",
                    "url": a.url,
                    "user_code": a.user_code,
                    "fingerprint": a.fingerprint,
                    "expires_in": a.expires_in,
                    "browser_opened": opened,
                })
            );
        } else {
            for line in approval_lines(a, opened) {
                println!("{line}");
            }
        }
    };
    match login(config, &opts, &show, cancelled()).await {
        Ok(outcome) if json => println!("{}", outcome_json(&outcome)),
        Ok(outcome) => {
            for line in outcome_lines(&outcome) {
                println!("{line}");
            }
        }
        Err(f) => {
            if json {
                let line = serde_json::json!({
                    "status": "failed", "error": f.kind, "message": f.message,
                });
                println!("{line}");
            } else {
                eprintln!("{}", f.message);
            }
            let code = if f.kind == "cancelled" {
                EXIT_CANCELLED
            } else {
                1
            };
            return Err(Exit::failed(code).into());
        }
    }
    Ok(())
}

/// Resolves on Ctrl-C. Never, where it cannot be watched for.
pub(crate) async fn cancelled() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub(crate) fn approval_lines(a: &Approval, opened: bool) -> Vec<String> {
    let first = if opened {
        "Approve this device in the browser that just opened. If none did, open:"
    } else {
        "To link this device, open this page in a browser, on any machine:"
    };
    vec![
        first.into(),
        format!("  {}", a.url),
        String::new(),
        format!("  code  {}", a.user_code),
        format!("  key   {}", a.fingerprint),
        String::new(),
        "Approve it only if the page shows the same code. Waiting, Ctrl-C to cancel.".into(),
    ]
}

pub(crate) fn outcome_lines(outcome: &Outcome) -> Vec<String> {
    match outcome {
        Outcome::Linked { device_id, .. } => vec![
            format!("linked as {device_id}"),
            "sync starts with the next event, no restart needed".into(),
        ],
        Outcome::AlreadyLinked { device_id } => vec![
            format!("device already linked as {device_id}"),
            "(to link again, run `dira device unlink` first)".into(),
        ],
    }
}

fn outcome_json(outcome: &Outcome) -> serde_json::Value {
    match outcome {
        Outcome::Linked {
            device_id,
            fingerprint,
        } => serde_json::json!({
            "status": "linked", "device_id": device_id, "fingerprint": fingerprint,
        }),
        Outcome::AlreadyLinked { device_id } => serde_json::json!({
            "status": "already_linked", "device_id": device_id,
        }),
    }
}

/// Link this device through the browser.
///
/// `show` tells the person what to do. `cancel` ends the wait for them. Once
/// they have approved, the rest takes a moment and is not interrupted: a device
/// the cloud made and this one forgot would only be in the way.
pub(crate) async fn login(
    config: &Config,
    opts: &Options,
    show: &dyn Fn(&Approval),
    cancel: impl std::future::Future<Output = ()>,
) -> Result<Outcome, Failure> {
    let base = device::cloud_url(config).map_err(Failure::local)?;
    let store = Store::open(&config.db_path).await.map_err(Failure::local)?;
    let rebind = device::rebind(&store).await.map_err(Failure::local)?;
    if let Rebind::Linked(device_id) = rebind {
        return Ok(Outcome::AlreadyLinked { device_id });
    }
    let client = device::http_client().map_err(Failure::local)?;
    let meta = device::usable_cloud(&client, &base).await.map_err(|e| {
        match e.downcast_ref::<MetaError>() {
            Some(MetaError::Unreachable { message, .. }) => Failure::offline(message),
            Some(MetaError::NotACloud(m)) => Failure::new(
                "wrong_cloud",
                format!("{m}. `dira config get cloud_url` shows where dira looks"),
            ),
            None => Failure::new("outdated", e.to_string()),
        }
    })?;
    let mut key = dira_core::identity::load_or_create_unlinked(&store)
        .await
        .map_err(Failure::local)?;
    let session = Session {
        client: &client,
        base: &base,
        opts,
    };

    tokio::pin!(cancel);
    let mut replaced = false;
    let binding = loop {
        let approved = tokio::select! {
            r = session.approval(&key, show) => r,
            () = &mut cancel => return Err(Failure::cancelled()),
        };
        let refused = match approved {
            Ok(approved) => match session.finish(&key, &approved).await {
                Ok(binding) => break binding,
                Err(e) => e,
            },
            Err(e) => e,
        };
        // Another login on this machine finished meanwhile. Its key is the one
        // that is in use, and must stay.
        if let Rebind::Linked(device_id) = device::rebind(&store).await.map_err(Failure::local)? {
            return Ok(Outcome::AlreadyLinked { device_id });
        }
        if refused.kind != error_codes::KEY_IN_USE
            || replaced
            || dira_core::identity::env_identity()
        {
            return Err(refused);
        }
        key = device::replace_key(&store).await.map_err(Failure::local)?;
        replaced = true;
    };

    if binding.generation != meta.generation {
        return Err(Failure::new(
            "wrong_cloud",
            format!("{base} changed while linking. Nothing was saved; run `dira login` again"),
        ));
    }
    if let Rebind::Linked(device_id) = device::rebind(&store).await.map_err(Failure::local)? {
        return Ok(Outcome::AlreadyLinked { device_id });
    }
    device::save_binding(&store, &binding)
        .await
        .map_err(Failure::local)?;
    Ok(Outcome::Linked {
        device_id: binding.device_id,
        fingerprint: key.short_fingerprint(),
    })
}

struct Session<'a> {
    client: &'a reqwest::Client,
    base: &'a str,
    opts: &'a Options,
}

struct Approved {
    device_code: String,
    challenge: String,
}

/// An answer that is not a result.
enum Bad {
    /// No answer, or one that names no cause.
    Later {
        message: String,
        wait: Option<u64>,
    },
    /// Too slow to answer (RFC 8628 section 3.5).
    TimedOut,
    Refused(ErrorResponse),
}

impl Bad {
    fn into_failure(self) -> Failure {
        match self {
            Bad::Later { message, .. } => Failure::offline(message),
            Bad::TimedOut => Failure::offline("the cloud did not answer in time"),
            Bad::Refused(e) => match e.error.as_str() {
                error_codes::KEY_IN_USE => Failure::new(
                    error_codes::KEY_IN_USE,
                    "this device's key already belongs to another device",
                ),
                error_codes::INVALID_CODE => Failure::expired(),
                error_codes::CODE_USED => Failure::new(
                    "failed",
                    "this login was already used. Run `dira login` to start again",
                ),
                error_codes::RATE_LIMITED => Failure::new(
                    "rate_limited",
                    "too many logins from here. Wait a minute and try again",
                ),
                error_codes::UNSUPPORTED_SCHEMA_VERSION => Failure::new(
                    "outdated",
                    "the cloud does not accept this version of dira. Run `dira update` and try again",
                ),
                _ => {
                    let why = e.message.unwrap_or(e.error);
                    Failure::new("failed", format!("the cloud refused the login: {}", plain(&why)))
                }
            },
        }
    }
}

/// Server text on one line, without anything a terminal would act on.
fn plain(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

impl Session<'_> {
    async fn sleep(&self, seconds: u64) {
        tokio::time::sleep(self.opts.second * seconds as u32).await;
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        route: &str,
        body: &impl serde::Serialize,
    ) -> Result<T, Bad> {
        let later = |message: String| Bad::Later {
            message,
            wait: None,
        };
        let unreachable = |e: reqwest::Error| {
            if e.is_timeout() {
                Bad::TimedOut
            } else {
                // Without the URL, and never with the body.
                later(format!("cannot reach {}: {}", self.base, e.without_url()))
            }
        };
        let resp = self
            .client
            .post(format!("{}{route}", self.base))
            .json(body)
            .send()
            .await
            .map_err(unreachable)?;
        let status = resp.status();
        let wait = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(dira_core::sync::parse_retry_after_secs);
        let text = resp.text().await.map_err(unreachable)?;
        if status.is_success() {
            return serde_json::from_str(&text)
                .map_err(|_| later(format!("{} gave an answer dira cannot read", self.base)));
        }
        match serde_json::from_str::<ErrorResponse>(&text) {
            Ok(e) if status.is_client_error() => Err(match e.error.as_str() {
                error_codes::RATE_LIMITED if wait.is_some() => Bad::Later {
                    message: "too many requests".into(),
                    wait,
                },
                _ => Bad::Refused(e),
            }),
            _ => Err(Bad::Later {
                message: format!("{} answered {status}", self.base),
                wait,
            }),
        }
    }

    /// Start a login, show it, and wait until somebody approves it.
    async fn approval(
        &self,
        key: &DeviceKey,
        show: &dyn Fn(&Approval),
    ) -> Result<Approved, Failure> {
        let request = LoginStartRequest {
            schema_version: SCHEMA_VERSION.to_string(),
            public_key: key.public_key(),
            label: self.opts.label.clone().or_else(device::default_label),
            client: Some(dira_core::sync::client_info()),
        };
        let started: LoginStartResponse = self
            .post(routes::LOGIN_START, &request)
            .await
            .map_err(Bad::into_failure)?;
        let approval = Approval {
            url: self.page(&started)?,
            user_code: user_code(&started.user_code)?,
            fingerprint: key.short_fingerprint(),
            // At most 15 minutes, whatever the answer says.
            expires_in: u64::from(started.expires_in).min(900),
        };
        let deadline = tokio::time::Instant::now() + self.opts.second * approval.expires_in as u32;
        show(&approval);

        let poll = LoginPollRequest {
            schema_version: SCHEMA_VERSION.to_string(),
            device_code: started.device_code,
        };
        let mut interval = u64::from(started.interval).clamp(1, 60);
        loop {
            self.sleep(interval).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(Failure::expired());
            }
            match self.post(routes::LOGIN_POLL, &poll).await {
                Ok(LoginPollResponse::Pending) => {}
                Ok(LoginPollResponse::SlowDown) | Err(Bad::TimedOut) => interval += 5,
                Ok(LoginPollResponse::Denied) => return Err(Failure::denied()),
                Ok(LoginPollResponse::Expired) => return Err(Failure::expired()),
                Ok(LoginPollResponse::Approved { challenge }) => {
                    return Ok(Approved {
                        device_code: poll.device_code,
                        challenge,
                    })
                }
                // A dropped connection does not lose the login.
                Err(Bad::Later { wait, .. }) => self.sleep(wait.unwrap_or(0).min(60)).await,
                Err(refused) => return Err(refused.into_failure()),
            }
        }
    }

    /// Prove the key and collect the identity. The same request can be sent
    /// again after a lost answer.
    async fn finish(&self, key: &DeviceKey, approved: &Approved) -> Result<DeviceBinding, Failure> {
        let payload = LoginFinishRequest {
            device_code: approved.device_code.clone(),
            challenge: approved.challenge.clone(),
            public_key: key.public_key(),
        };
        let sig = key
            .sign_payload(SigningPurpose::LoginFinish, &payload)
            .map_err(|e| Failure::local(format!("sign the login: {e}")))?;
        let request = LoginFinishEnvelope {
            schema_version: SCHEMA_VERSION.to_string(),
            payload,
            sig,
        };
        let mut tries = 0;
        loop {
            tries += 1;
            match self
                .post::<DeviceBinding>(routes::LOGIN_FINISH, &request)
                .await
            {
                Ok(b) if !b.device_id.is_empty() && !b.generation.is_empty() => return Ok(b),
                Ok(_) if tries >= 4 => {
                    return Err(Failure::new("failed", "the cloud returned no device"))
                }
                Err(e @ Bad::Refused(_)) => return Err(e.into_failure()),
                Err(e) if tries >= 4 => return Err(e.into_failure()),
                _ => self.sleep(2 * tries).await,
            }
        }
    }

    /// The page to open, only if it is on the cloud the person chose.
    fn page(&self, started: &LoginStartResponse) -> Result<String, Failure> {
        let home = Url::parse(self.base)
            .map_err(|e| Failure::local(format!("cloud_url is not a URL: {e}")))?;
        let parse = |raw: &str| {
            Url::parse(raw)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
        };
        let complete = started.verification_uri_complete.as_deref().and_then(parse);
        let plain = parse(&started.verification_uri);
        for page in [complete, plain.clone()].into_iter().flatten() {
            if page.origin() == home.origin() && page.username().is_empty() {
                return Ok(page.into());
            }
        }
        let elsewhere = plain.map_or("nowhere".into(), |u| u.origin().ascii_serialization());
        Err(Failure::new(
            "wrong_cloud",
            format!(
                "dira is set to {}, but the approval page it names is on {elsewhere}, so it was \
                 not opened. If that is your cloud, run `dira config set cloud_url {elsewhere}`",
                home.origin().ascii_serialization()
            ),
        ))
    }
}

/// The code as it is shown: nothing but letters, digits and dashes.
fn user_code(raw: &str) -> Result<String, Failure> {
    let ok = (4..=16).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(raw.to_string())
    } else {
        Err(Failure::new("failed", "the cloud returned no usable code"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_core::identity;
    use dira_testkit::{MockCloud, MockResp, GENERATION};
    use std::sync::Mutex;

    const LOGIN: &[&str] = &[
        routes::LOGIN_START,
        routes::LOGIN_POLL,
        routes::LOGIN_FINISH,
    ];
    const SECRET: &str = "device-code-secret";

    struct T {
        cloud: MockCloud,
        config: Config,
        shown: Mutex<Vec<Approval>>,
        _dir: tempfile::TempDir,
        _keychain: tokio::sync::MutexGuard<'static, ()>,
    }

    async fn setup() -> T {
        let keychain = dira_testkit::keychain_lock().await;
        dira_testkit::use_mock_keychain();
        let dir = tempfile::tempdir().unwrap();
        let cloud = MockCloud::start(LOGIN).await;
        let config = Config {
            cloud_url: Some(cloud.base_url().to_string()),
            db_path: dir.path().join("dira.db"),
            ..Config::default()
        };
        T {
            cloud,
            config,
            shown: Mutex::default(),
            _dir: dir,
            _keychain: keychain,
        }
    }

    impl T {
        fn start_with(&self, page: &str, expires_in: u32) {
            self.cloud.push(
                routes::LOGIN_START,
                MockResp::ok(
                    serde_json::json!({
                        "deviceCode": SECRET,
                        "userCode": "WDJB-MJHT",
                        "verificationUri": format!("{page}/device"),
                        "verificationUriComplete": format!("{page}/device?code=WDJB-MJHT"),
                        "expiresIn": expires_in,
                        "interval": 1,
                    })
                    .to_string(),
                ),
            );
        }

        fn start(&self) {
            self.start_with(self.cloud.base_url(), 900);
        }

        fn poll(&self, states: &[&str]) {
            for s in states {
                let body = match *s {
                    "approved" => r#"{"status":"approved","challenge":"c1"}"#.to_string(),
                    s => format!(r#"{{"status":"{s}"}}"#),
                };
                self.cloud.push(routes::LOGIN_POLL, MockResp::ok(body));
            }
        }

        fn finish(&self, device: &str, generation: &str) {
            self.cloud.push(
                routes::LOGIN_FINISH,
                MockResp::ok(format!(
                    r#"{{"deviceId":"{device}","generation":"{generation}"}}"#
                )),
            );
        }

        fn refuse(&self, route: &'static str, status: u16, error: &str) {
            self.cloud.push(
                route,
                MockResp::status(status, format!(r#"{{"error":"{error}"}}"#)),
            );
        }

        async fn login(&self) -> Result<Outcome, Failure> {
            self.login_until(std::future::pending()).await
        }

        async fn login_until(
            &self,
            cancel: impl std::future::Future<Output = ()>,
        ) -> Result<Outcome, Failure> {
            let opts = Options {
                label: Some("laptop".into()),
                second: Duration::from_millis(2),
            };
            let show = |a: &Approval| self.shown.lock().unwrap().push(a.clone());
            let r = login(&self.config, &opts, &show, cancel).await;
            if let Err(f) = &r {
                assert!(!f.message.contains(SECRET), "{f:?}");
            }
            r
        }

        async fn device(&self) -> Option<String> {
            let store = Store::open(&self.config.db_path).await.unwrap();
            identity::device_id(&store).await.unwrap()
        }

        async fn refused(&self, kind: &str) -> String {
            let f = self.login().await.unwrap_err();
            assert_eq!(f.kind, kind, "{f:?}");
            assert_eq!(self.device().await, None, "nothing is linked");
            f.message
        }
    }

    #[tokio::test]
    async fn an_approved_login_links_the_device() {
        let t = setup().await;
        t.start();
        t.poll(&["pending", "slow_down", "approved"]);
        t.finish("D1", GENERATION);
        let Outcome::Linked {
            device_id,
            fingerprint,
        } = t.login().await.unwrap()
        else {
            panic!("not linked");
        };
        assert_eq!(device_id, "D1");
        assert_eq!(t.device().await.as_deref(), Some("D1"));

        let shown = t.shown.lock().unwrap().clone();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].fingerprint, fingerprint);
        assert_eq!(
            shown[0].url,
            format!("{}/device?code=WDJB-MJHT", t.cloud.base_url())
        );
        for line in approval_lines(&shown[0], true) {
            assert!(!line.contains(SECRET));
        }

        // The finish is signed for this purpose by the key from the start.
        let start: LoginStartRequest =
            serde_json::from_str(&t.cloud.requests(routes::LOGIN_START)[0]).unwrap();
        let finish: LoginFinishEnvelope =
            serde_json::from_str(&t.cloud.requests(routes::LOGIN_FINISH)[0]).unwrap();
        assert_eq!(finish.payload.public_key, start.public_key);
        assert_eq!(finish.payload.challenge, "c1");
        assert!(dira_core::signing::verify_payload(
            SigningPurpose::LoginFinish,
            &finish.payload.public_key.key,
            &finish.sig,
            &finish.payload
        )
        .unwrap());
    }

    #[tokio::test]
    async fn a_second_login_changes_nothing_and_asks_nobody() {
        let t = setup().await;
        t.start();
        t.poll(&["approved"]);
        t.finish("D1", GENERATION);
        t.login().await.unwrap();
        let again = t.login().await.unwrap();
        assert_eq!(
            again,
            Outcome::AlreadyLinked {
                device_id: "D1".into()
            }
        );
        assert_eq!(t.cloud.requests(routes::LOGIN_START).len(), 1);
    }

    #[tokio::test]
    async fn a_denied_login_says_so() {
        let t = setup().await;
        t.start();
        t.poll(&["pending", "denied"]);
        assert!(t.refused("denied").await.contains("denied"));
        assert!(t.cloud.requests(routes::LOGIN_FINISH).is_empty());
    }

    #[tokio::test]
    async fn an_expired_login_ends_by_the_clouds_word_or_by_the_clock() {
        let t = setup().await;
        t.start();
        t.poll(&["expired"]);
        t.refused("expired").await;
        // A cloud that would say "pending" for ever.
        t.start_with(t.cloud.base_url(), 5);
        t.poll(&["pending"; 20]);
        t.refused("expired").await;
        assert!(t.cloud.requests(routes::LOGIN_POLL).len() < 10);
    }

    #[tokio::test]
    async fn offline_before_the_start_names_the_connection() {
        let mut t = setup().await;
        t.config.cloud_url = Some("http://127.0.0.1:9".into());
        assert!(t.refused("offline").await.contains("connection"));
    }

    /// A wait survives a cloud that is away for a moment, and so does the finish.
    #[tokio::test]
    async fn a_cloud_that_is_away_for_a_moment_does_not_lose_the_login() {
        let t = setup().await;
        t.start();
        for bad in [
            MockResp::status(502, "<html>"),
            MockResp::status(404, "gone"),
            MockResp::ok("<html>sign in</html>"),
        ] {
            t.cloud.push(routes::LOGIN_POLL, bad);
        }
        t.poll(&["approved"]);
        t.cloud
            .push(routes::LOGIN_FINISH, MockResp::status(503, ""));
        t.cloud.push(routes::LOGIN_FINISH, MockResp::ok("{}"));
        t.finish("D1", GENERATION);
        t.login().await.unwrap();
        let sent = t.cloud.requests(routes::LOGIN_FINISH);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], sent[2], "the same finish again");
    }

    #[tokio::test]
    async fn a_cloud_that_is_not_one_is_refused_before_a_login_starts() {
        let t = setup().await;
        t.cloud.set_meta(MockResp::status(404, "not found"));
        assert!(t.refused("wrong_cloud").await.contains("dira 1.x cloud"));
        assert!(t.cloud.requests(routes::LOGIN_START).is_empty());
    }

    /// Only a page on the chosen cloud is ever shown or opened.
    #[tokio::test]
    async fn an_approval_page_somewhere_else_is_never_shown() {
        for page in [
            "https://evil.example",
            "file:///etc",
            "javascript:alert(1)//",
            "http://127.0.0.1:1",
        ] {
            let t = setup().await;
            t.start_with(page, 900);
            t.refused("wrong_cloud").await;
            assert!(t.shown.lock().unwrap().is_empty(), "{page}");
            assert!(t.cloud.requests(routes::LOGIN_POLL).is_empty());
        }
    }

    #[tokio::test]
    async fn a_code_that_could_drive_the_terminal_is_refused() {
        for bad in ["\u{1b}[2J", "", "WDJB MJHT", "wdjb-mjht\n"] {
            assert!(user_code(bad).is_err(), "{bad:?}");
        }
        assert_eq!(user_code("WDJB-MJHT").unwrap(), "WDJB-MJHT");
        assert_eq!(plain("no\u{1b}[31m\n"), "no[31m");
    }

    #[tokio::test]
    async fn another_generation_at_the_finish_saves_nothing() {
        let t = setup().await;
        t.start();
        t.poll(&["approved"]);
        t.finish("D1", "g2");
        t.refused("wrong_cloud").await;
    }

    #[tokio::test]
    async fn a_key_of_another_device_is_replaced_once() {
        let t = setup().await;
        t.refuse(routes::LOGIN_START, 409, error_codes::KEY_IN_USE);
        t.start();
        t.poll(&["approved"]);
        t.finish("D1", GENERATION);
        t.login().await.unwrap();
        let keys: Vec<_> = t
            .cloud
            .requests(routes::LOGIN_START)
            .iter()
            .map(|b| {
                serde_json::from_str::<LoginStartRequest>(b)
                    .unwrap()
                    .public_key
                    .key
            })
            .collect();
        assert_ne!(keys[0], keys[1]);

        let t = {
            drop(t);
            setup().await
        };
        for _ in 0..3 {
            t.refuse(routes::LOGIN_START, 409, error_codes::KEY_IN_USE);
        }
        t.refused(error_codes::KEY_IN_USE).await;
        assert_eq!(t.cloud.requests(routes::LOGIN_START).len(), 2);
    }

    /// Two logins at once: the one that finishes second must not replace the key
    /// the first one linked with.
    #[tokio::test]
    async fn a_login_that_lost_a_race_keeps_the_winners_link() {
        let t = setup().await;
        t.start();
        t.poll(&["approved"]);
        t.refuse(routes::LOGIN_FINISH, 409, error_codes::KEY_IN_USE);
        let db = t.config.db_path.clone();
        let opts = Options {
            label: None,
            second: Duration::from_millis(2),
        };
        // The other login finishes while this one waits.
        let show = move |_: &Approval| {
            let db = db.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let store = Store::open(&db).await.unwrap();
                        identity::bind_device(&store, "WINNER", GENERATION)
                            .await
                            .unwrap();
                    })
            })
            .join()
            .unwrap();
        };
        let store = Store::open(&t.config.db_path).await.unwrap();
        let key = identity::load_or_create_unlinked(&store).await.unwrap();
        let got = login(&t.config, &opts, &show, std::future::pending())
            .await
            .unwrap();
        assert_eq!(
            got,
            Outcome::AlreadyLinked {
                device_id: "WINNER".into()
            }
        );
        let now = identity::load_key(&store).await.unwrap().unwrap();
        assert_eq!(now.public_base64(), key.public_base64());
    }

    #[tokio::test]
    async fn cancelling_leaves_the_device_unlinked_and_the_next_login_works() {
        let t = setup().await;
        t.start_with(t.cloud.base_url(), 900);
        t.poll(&["pending"; 3]);
        let f = t
            .login_until(tokio::time::sleep(Duration::from_millis(200)))
            .await;
        // The queue ran dry, so the poll reads `{}` until it is cancelled.
        assert_eq!(f.unwrap_err().kind, "cancelled");
        assert_eq!(t.device().await, None);
        t.start();
        t.poll(&["approved"]);
        t.finish("D1", GENERATION);
        t.login().await.unwrap();
    }
}
