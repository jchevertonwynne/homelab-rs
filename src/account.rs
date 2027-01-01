//! Signing people in with the accounts service, for an app that anyone may
//! open and some people have an account on.
//!
//! Like [`crate::access`], it says who is calling and refuses nobody: what a
//! signed-out visitor or a coach may do belongs in the app, next to the route
//! it protects. An app uses one of the two modules, never both. On a hostname
//! with no Access application, the header `access` reads is whatever the
//! visitor sent.
//!
//! An app makes one [`Accounts`], calls [`Accounts::declare`] and
//! [`Accounts::on_deleted`] at startup,
//! merges [`Accounts::routes`] into its router, and asks
//! [`Accounts::caller`] who each request is from.
//!
//! The session is a cookie of the app's own. Accounts is asked who it belongs
//! to at most once a minute, so a removed coach, or someone who signed out
//! everywhere, is gone from the app within that.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, ensure};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use url::Url;

/// The cookie accounts sets for the whole domain while somebody is signed in to
/// it. It is not for anything but deciding whether to ask.
const SIGNED_IN_HINT: &str = "accounts-signed-in";
/// The cookie that says not to sign them in without being asked to.
const STAY_OUT: &str = "signed-out";
/// As long as a browser will keep one.
const STAY_OUT_SECONDS: i64 = 400 * 24 * 60 * 60;
/// How long an answer about a session is believed.
const FRESH: Duration = Duration::from_secs(60);
/// Remembered sessions, past which stale ones are dropped. Only real sessions
/// are remembered, so a visitor inventing cookies cannot fill this.
const REMEMBERED: usize = 1000;
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REPLY: usize = 1 << 20;
/// How often to ask which accounts have been deleted.
const DELETED_EVERY: Duration = Duration::from_secs(5 * 60);
/// Long enough to find a password and a second factor.
const SIGN_IN_SECONDS: i64 = 15 * 60;

const LOGIN: &str = "/auth/login";
const CALLBACK: &str = "/auth/callback";
const LOGOUT: &str = "/auth/logout";
const SHARING: &str = "/auth/sharing";
/// Of a request to share something.
const MAX_ASK: usize = 4 << 10;

/// Where everything is.
#[derive(Clone)]
pub struct Config {
    /// The app's name in the accounts service's apps file.
    pub app: String,
    /// Where the app itself is reached, `https://weight.example.com`. The
    /// apps file must list this with `/auth/callback` on the end.
    pub app_url: Url,
    /// The accounts service's public site, which browsers are sent to.
    pub accounts_url: Url,
    /// Its internal API, `http://accounts.apps.svc.cluster.local:8099`.
    pub api_url: Url,
    /// What the app proves itself to that API with.
    pub token: String,
}

/// What the app tells the accounts service about itself: the roles its users
/// can give each other, and the settings it keeps on an account.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Manifest {
    pub label: String,
    pub roles: BTreeMap<String, Role>,
    pub settings: BTreeMap<String, Setting>,
    /// What [`Accounts::notify`] can be about, for people to choose from.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub notices: BTreeMap<String, Notice>,
}

/// A kind of notification. Nobody gets one until they choose to.
#[derive(Clone, Debug, Serialize)]
pub struct Notice {
    /// What they would be told: "When a client hasn't weighed in for 3 days".
    pub label: String,
    /// The permission it takes over somebody's data to be told about them. None
    /// for something people are told about themselves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Role {
    /// Shown to both people, so it should say what it allows: "Coach (read
    /// only)".
    pub label: String,
    /// What the app will ask [`Caller::can`] about.
    pub can: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Setting {
    #[serde(rename = "type")]
    pub kind: Kind,
    /// The only values allowed, if not every one of its type.
    #[serde(rename = "enum", skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    String,
    Integer,
    Number,
    Boolean,
}

/// Who a request is from.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Caller {
    pub account: Person,
    /// Runs the accounts service. For deciding who data from before the app
    /// had accounts belongs to; it is no right to anybody else's.
    pub owner: bool,
    pub settings: Map<String, Value>,
    /// Everyone they are connected with at accounts, by name. It opens
    /// nothing by itself: it is for an app to offer when the caller picks who
    /// to share one thing with, such as a single list.
    #[serde(default)]
    pub people: Vec<Person>,
    /// The other people whose data in this app the caller may use.
    pub access: Vec<Access>,
    /// Unix seconds.
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Person {
    /// Permanent, and what to file someone's data under. A name is neither
    /// unique nor fixed.
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Access {
    pub account: Person,
    pub role: String,
    pub can: BTreeSet<String>,
}

impl Caller {
    /// Whether the caller may do `permission` to the data of the account
    /// `id`. Anyone may do anything to their own.
    pub fn can(&self, permission: &str, id: &str) -> bool {
        self.account.id == id
            || self
                .access
                .iter()
                .any(|a| a.account.id == id && a.can.contains(permission))
    }
}

/// The accounts service, as one app uses it. Cheap to clone.
#[derive(Clone)]
pub struct Accounts(Arc<Inner>);

struct Inner {
    config: Config,
    authorization: HeaderValue,
    http: Client<HttpConnector, Full<Bytes>>,
    /// By the hash of the session, so that a heap dump holds no cookies.
    known: Mutex<HashMap<[u8; 32], (Instant, Caller)>>,
}

impl fmt::Debug for Accounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Accounts")
            .field("app", &self.0.config.app)
            .finish_non_exhaustive()
    }
}

impl Accounts {
    /// Refuses a configuration that could not work or would not be safe. It
    /// does not contact the service.
    pub fn new(config: Config) -> Result<Accounts> {
        for (name, url) in [
            ("app_url", &config.app_url),
            ("accounts_url", &config.accounts_url),
        ] {
            let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            ensure!(
                url.scheme() == "https" || (url.scheme() == "http" && loopback),
                "{name} must be https"
            );
        }
        ensure!(
            config.api_url.scheme() == "http",
            "api_url must be http: it is inside the cluster"
        );
        // It becomes part of a cookie's name.
        ensure!(
            !config.app.is_empty()
                && config
                    .app
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "app is not a name the accounts service accepts"
        );
        ensure!(
            !config.token.is_empty(),
            "no token for the accounts service"
        );
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", config.token))
            .map_err(|_| anyhow!("the token for the accounts service is not a header value"))?;
        authorization.set_sensitive(true);
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CALL_TIMEOUT));
        Ok(Accounts(Arc::new(Inner {
            config,
            authorization,
            http: Client::builder(TokioExecutor::new()).build(connector),
            known: Mutex::default(),
        })))
    }

    /// Tells the accounts service what this app is, in the background: an app
    /// must start whether or not accounts is up. Repeated every hour, in case
    /// accounts was restored from a backup that predates it.
    pub fn declare(&self, manifest: Manifest) {
        let accounts = self.clone();
        tokio::spawn(async move {
            let body = json!(manifest);
            let mut wait = Duration::from_secs(1);
            loop {
                match accounts.call(Method::PUT, "/v1/manifest", &body).await {
                    Ok((StatusCode::NO_CONTENT, _)) => {
                        wait = Duration::from_secs(1);
                        tokio::time::sleep(Duration::from_secs(60 * 60)).await;
                        continue;
                    }
                    // Trying again would send the same thing.
                    Ok((StatusCode::UNPROCESSABLE_ENTITY, reply)) => {
                        tracing::error!(error = reason(&reply), "accounts refused the manifest");
                        return;
                    }
                    Ok((status, reply)) => tracing::warn!(
                        status = status.as_u16(),
                        error = reason(&reply),
                        "declaring this app to accounts"
                    ),
                    Err(err) => {
                        tracing::warn!(error = format!("{err:#}"), "declaring this app to accounts")
                    }
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        });
    }

    /// Has `forget` delete everything the app holds of the accounts it is
    /// given, which have been deleted. An app that keeps anything under an
    /// account's id must call this at startup.
    ///
    /// It runs in the background, now and every few minutes, with every
    /// account ever deleted rather than the new ones: an app that was down
    /// catches up, and one restored from an old backup deletes the data again.
    /// So `forget` must be cheap when there is nothing left to delete. If it
    /// fails, that is logged and it is called again.
    pub fn on_deleted<F, Fut>(&self, forget: F)
    where
        F: Fn(Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send,
    {
        let accounts = self.clone();
        tokio::spawn(async move {
            loop {
                let done = async {
                    let ids = accounts.deleted().await?;
                    if ids.is_empty() {
                        return Ok(());
                    }
                    accounts
                        .known()
                        .retain(|_, (_, caller)| !ids.contains(&caller.account.id));
                    forget(ids).await.context("delete their data")
                };
                if let Err(err) = done.await {
                    tracing::warn!(error = format!("{err:#}"), "forgetting deleted accounts");
                }
                tokio::time::sleep(DELETED_EVERY).await;
            }
        });
    }

    async fn deleted(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Reply {
            accounts: Vec<String>,
        }
        let (status, reply) = self.call(Method::GET, "/v1/deleted", &Value::Null).await?;
        match status {
            StatusCode::OK => {
                let reply: Reply =
                    serde_json::from_slice(&reply).context("parse accounts' answer")?;
                Ok(reply.accounts)
            }
            _ => Err(refused(status, &reply)),
        }
    }

    /// `GET /auth/login?next=/path`, `GET /auth/callback` and `POST
    /// /auth/logout`. They must be reachable signed out, so merge them outside
    /// whatever refuses a request with no caller.
    ///
    /// Also what the page needs to let people share what they have in this app:
    /// `GET /auth/sharing.js`, which makes the element `<account-sharing>`
    /// work, and the routes under `/auth/sharing` that it calls. An app that
    /// declares roles puts that element on its settings page, and one with the
    /// attribute `requests` wherever people will see it, since that is how they
    /// find out they have been asked.
    ///
    /// Signing out ends the session with this app. The person is still signed
    /// in to accounts, so signing in again asks them nothing, but it takes them
    /// pressing the button: see [`sign_in_quietly`](Accounts::sign_in_quietly).
    pub fn routes<S: Clone + Send + Sync + 'static>(&self) -> Router<S> {
        Router::new()
            .route(LOGIN, get(login))
            .route(CALLBACK, get(callback))
            .route(LOGOUT, post(logout))
            .route("/auth/sharing.js", get(sharing_script))
            .route(SHARING, get(sharing))
            .route(
                &format!("{SHARING}/{{how}}"),
                post(share).layer(DefaultBodyLimit::max(MAX_ASK)),
            )
            .with_state(self.clone())
    }

    /// Where to link or redirect someone to sign in, and then return to
    /// `next`, a path on this site.
    pub fn login_path(next: &str) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("next", next)
            .finish();
        format!("{LOGIN}?{query}")
    }

    /// For someone the front page would welcome as a stranger, when
    /// [`caller`](Accounts::caller) gives None: if they are signed in to
    /// accounts, the redirect that signs them in here as well and brings them
    /// back to `next`, asking nothing. If it turns out that they are not, they
    /// come back just the same, and this gives None.
    ///
    /// It goes by a cookie that accounts sets for the whole domain, which says
    /// that somebody is signed in and nothing about who. So a visitor who has
    /// never had an account is sent nowhere. Nor is anyone who signed out of
    /// this app, until they sign in to it again.
    pub fn sign_in_quietly(&self, headers: &HeaderMap, next: &str) -> Option<Response> {
        let signed_in = any_cookie(headers, SIGNED_IN_HINT).is_some();
        let stay_out = self.get_cookie(headers, STAY_OUT).is_some();
        (signed_in && !stay_out).then(|| begin(self, next, true))
    }

    /// Who the request is from; None if nobody is signed in.
    ///
    /// An error means accounts could not be asked. A public page can treat
    /// that as signed out; anything holding someone's data must not be served
    /// on it.
    pub async fn caller(&self, headers: &HeaderMap) -> Result<Option<Caller>> {
        let Some(session) = self.session(headers) else {
            return Ok(None);
        };
        let key = Sha256::digest(&session).into();
        let remembered = self.known().get(&key).cloned();
        if let Some((asked, caller)) = remembered
            && asked.elapsed() < FRESH
            && caller.expires_at > now()
        {
            return Ok(Some(caller));
        }
        let asked = Instant::now();
        let (status, reply) = self
            .call(Method::POST, "/v1/caller", &json!({ "token": session }))
            .await?;
        match status {
            StatusCode::OK => {
                let caller: Caller =
                    serde_json::from_slice(&reply).context("parse accounts' answer")?;
                self.remember(key, asked, caller.clone());
                Ok(Some(caller))
            }
            // Its answer for a session that has ended.
            StatusCode::NOT_FOUND => {
                self.known().remove(&key);
                Ok(None)
            }
            _ => Err(refused(status, &reply)),
        }
    }

    /// Whether the account `id` may do `permission` to the data of `owner`,
    /// asked with no request to go by: for a reminder sent to a coach, say,
    /// who may have been removed since asking for it. Not remembered, so do
    /// not ask it on every request; [`Caller::can`] is for those.
    pub async fn allows(&self, id: &str, permission: &str, owner: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Reply {
            allowed: bool,
        }
        let body = json!({ "account": id, "permission": permission, "owner": owner });
        let (status, reply) = self.call(Method::POST, "/v1/allows", &body).await?;
        match status {
            StatusCode::OK => {
                let reply: Reply =
                    serde_json::from_slice(&reply).context("parse accounts' answer")?;
                Ok(reply.allowed)
            }
            _ => Err(refused(status, &reply)),
        }
    }

    /// Notifies people about `about`, an account: everyone who has the permission
    /// the notice `kind` needs over their data, or if it needs none, them. Only
    /// those who have chosen to be told. `{name}` in either text is replaced by
    /// the name of the one it is about, and `path` is where tapping it goes in
    /// this app.
    ///
    /// Ok means accounts has it to send, not that anyone was reached.
    pub async fn notify(
        &self,
        kind: &str,
        about: &str,
        title: &str,
        body: &str,
        path: &str,
    ) -> Result<()> {
        let message =
            json!({ "kind": kind, "about": about, "title": title, "body": body, "path": path });
        let (status, reply) = self.call(Method::POST, "/v1/notify", &message).await?;
        match status {
            StatusCode::NO_CONTENT => Ok(()),
            _ => Err(refused(status, &reply)),
        }
    }

    /// Which of `emails` the person the request is from signs in with: none if
    /// nobody is signed in. For an app that filed things under addresses before
    /// it had accounts, to find whose they are. It has to hold the address
    /// already, as accounts never gives one out.
    pub async fn owns(&self, headers: &HeaderMap, emails: &[String]) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Reply {
            emails: Vec<String>,
        }
        let Some(session) = self.session(headers) else {
            return Ok(vec![]);
        };
        let body = json!({ "token": session, "emails": emails });
        let (status, reply) = self.call(Method::POST, "/v1/owns", &body).await?;
        match status {
            StatusCode::OK => {
                let reply: Reply =
                    serde_json::from_slice(&reply).context("parse accounts' answer")?;
                Ok(reply.emails)
            }
            _ => Err(refused(status, &reply)),
        }
    }

    /// Replaces the settings this app keeps on the account the request is
    /// from. False if nobody is signed in. The values must be ones the
    /// manifest allows; anything else is an error.
    pub async fn put_settings(
        &self,
        headers: &HeaderMap,
        settings: &Map<String, Value>,
    ) -> Result<bool> {
        let Some(session) = self.session(headers) else {
            return Ok(false);
        };
        let body = json!({ "token": session, "settings": settings });
        let (status, reply) = self.call(Method::PUT, "/v1/settings", &body).await?;
        // The next request must see the new ones.
        self.forget(&session);
        match status {
            StatusCode::NO_CONTENT => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(refused(status, &reply)),
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], (Instant, Caller)>> {
        self.0.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn remember(&self, key: [u8; 32], asked: Instant, caller: Caller) {
        let mut known = self.known();
        if known.len() >= REMEMBERED {
            known.retain(|_, (asked, _)| asked.elapsed() < FRESH);
        }
        known.insert(key, (asked, caller));
    }

    fn forget(&self, session: &str) {
        let key: [u8; 32] = Sha256::digest(session).into();
        self.known().remove(&key);
    }

    /// One call to the internal API, with the answer's status and body.
    #[tracing::instrument(name = "accounts.Call", skip_all, fields(url.path = path))]
    async fn call(&self, method: Method, path: &str, body: &Value) -> Result<(StatusCode, Bytes)> {
        let url = self.0.config.api_url.join(path)?;
        let mut req = Request::builder()
            .method(method)
            .uri(url.as_str())
            .header(header::AUTHORIZATION, self.0.authorization.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(match body {
                Value::Null => Bytes::new(),
                body => Bytes::from(body.to_string()),
            }))?;
        // So that accounts' side of it is in the same trace.
        let context = tracing::Span::current().context();
        opentelemetry::global::get_text_map_propagator(|p| {
            p.inject_context(&context, &mut Headers(req.headers_mut()));
        });
        let call = async {
            let res = self.0.http.request(req).await?;
            let status = res.status();
            let body = Limited::new(res.into_body(), MAX_REPLY)
                .collect()
                .await
                .map_err(|e| anyhow!(e))?
                .to_bytes();
            anyhow::Ok((status, body))
        };
        tokio::time::timeout(CALL_TIMEOUT, call)
            .await
            .map_err(|_| anyhow!("no answer in {CALL_TIMEOUT:?}"))
            .and_then(|r| r)
            .with_context(|| format!("ask accounts for {path}"))
    }

    /// The app's name is in it because cookies on localhost are shared by
    /// every port, accounts' own included. __Host- makes the browser refuse a
    /// cookie that is not Secure and for exactly this hostname, so another app
    /// on the domain cannot plant one; over plain http it could not be set.
    fn cookie(&self, base: &str) -> String {
        let prefix = if self.secure() { "__Host-" } else { "" };
        format!("{prefix}{}-{base}", self.0.config.app)
    }

    fn secure(&self) -> bool {
        self.0.config.app_url.scheme() == "https"
    }

    fn session(&self, headers: &HeaderMap) -> Option<String> {
        self.get_cookie(headers, "session")
    }

    fn get_cookie(&self, headers: &HeaderMap, base: &str) -> Option<String> {
        any_cookie(headers, &self.cookie(base))
    }

    /// `value` must be base64url: nothing here escapes it.
    fn set_cookie(&self, res: &mut Response, base: &str, value: &str, max_age: i64) {
        let secure = if self.secure() { "; Secure" } else { "" };
        let cookie = format!(
            "{}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}",
            self.cookie(base)
        );
        match HeaderValue::from_str(&cookie) {
            Ok(cookie) => {
                res.headers_mut().append(header::SET_COOKIE, cookie);
            }
            Err(_) => tracing::error!("a cookie that is not a header value"),
        }
    }

    fn redirect_uri(&self) -> Result<String> {
        Ok(self.0.config.app_url.join(CALLBACK)?.into())
    }
}

fn any_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(n, v)| *n == name && !v.is_empty())
        .map(|(_, v)| v.to_string())
}

/// Carries a trace onto an outgoing request.
struct Headers<'a>(&'a mut HeaderMap);

impl opentelemetry::propagation::Injector for Headers<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(key), HeaderValue::try_from(value)) {
            self.0.insert(name, value);
        }
    }
}

/// The `error` in one of the API's refusals.
fn reason(reply: &[u8]) -> String {
    serde_json::from_slice::<Value>(reply)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn refused(status: StatusCode, reply: &[u8]) -> anyhow::Error {
    anyhow!("accounts answered {status}: {}", reason(reply))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn random() -> String {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).expect("the system has randomness");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `next` if it is a path on this site. "//evil.test" and "/\evil.test" are
/// other sites to a browser.
fn local(next: &str) -> &str {
    let ok = next.starts_with('/')
        && !next[1..].starts_with(['/', '\\'])
        && next.bytes().all(|b| b.is_ascii_graphic());
    if ok { next } else { "/" }
}

/// A sign-in that is at accounts, kept in the browser that started it so that
/// no other can finish it.
#[derive(Serialize, Deserialize)]
struct Pending {
    state: String,
    verifier: String,
    next: String,
}

#[derive(Deserialize)]
struct Login {
    #[serde(default)]
    next: String,
}

async fn login(State(accounts): State<Accounts>, Query(q): Query<Login>) -> Response {
    begin(&accounts, &q.next, false)
}

/// Sends the browser to accounts. `quiet` has it sent straight back if nobody
/// is signed in there, and not asked to.
fn begin(accounts: &Accounts, next: &str, quiet: bool) -> Response {
    let pending = Pending {
        state: random(),
        verifier: random(),
        next: local(next).to_string(),
    };
    let config = &accounts.0.config;
    let (Ok(mut url), Ok(redirect_uri)) = (
        config.accounts_url.join("/authorize"),
        accounts.redirect_uri(),
    ) else {
        return failed(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&pending.verifier));
    url.query_pairs_mut()
        .append_pair("app", &config.app)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("state", &pending.state)
        .append_pair("code_challenge", &challenge);
    if quiet {
        url.query_pairs_mut().append_pair("quiet", "true");
    }
    let value = URL_SAFE_NO_PAD.encode(json!(pending).to_string());
    let mut res = no_store(Redirect::to(url.as_str()));
    accounts.set_cookie(&mut res, "signin", &value, SIGN_IN_SECONDS);
    res
}

#[derive(Deserialize)]
struct Callback {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    /// Instead of a code, when a quiet sign-in found nobody.
    #[serde(default)]
    error: String,
}

async fn callback(
    State(accounts): State<Accounts>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Response {
    let pending = accounts
        .get_cookie(&headers, "signin")
        .and_then(|v| URL_SAFE_NO_PAD.decode(v).ok())
        .and_then(|v| serde_json::from_slice::<Pending>(&v).ok())
        // Otherwise a link could sign someone in as whoever made it.
        .filter(|p| p.state == q.state);
    let Some(pending) = pending else {
        return failed(StatusCode::BAD_REQUEST);
    };
    if !q.error.is_empty() {
        let mut res = no_store(Redirect::to(local(&pending.next)));
        accounts.set_cookie(&mut res, "signin", "", 0);
        // accounts has taken its cookie back, but were it still there this
        // would go round for ever.
        accounts.set_cookie(&mut res, STAY_OUT, "1", 60);
        return res;
    }
    let (token, caller) = match accounts.redeem(&q.code, &pending.verifier).await {
        Ok(Some(session)) => session,
        Ok(None) => return failed(StatusCode::BAD_REQUEST),
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "finishing a sign-in");
            return failed(StatusCode::BAD_GATEWAY);
        }
    };
    let mut res = no_store(Redirect::to(local(&pending.next)));
    accounts.set_cookie(&mut res, "signin", "", 0);
    accounts.set_cookie(&mut res, "session", &token, caller.expires_at - now());
    accounts.set_cookie(&mut res, STAY_OUT, "", 0);
    res
}

impl Accounts {
    /// Trades a code for a session. None if accounts would not have it.
    async fn redeem(&self, code: &str, verifier: &str) -> Result<Option<(String, Caller)>> {
        #[derive(Deserialize)]
        struct Reply {
            token: String,
            caller: Caller,
        }
        let body = json!({
            "code": code,
            "code_verifier": verifier,
            "redirect_uri": self.redirect_uri()?,
        });
        let (status, reply) = self.call(Method::POST, "/v1/token", &body).await?;
        match status {
            StatusCode::OK => {
                let reply: Reply =
                    serde_json::from_slice(&reply).context("parse accounts' answer")?;
                Ok(Some((reply.token, reply.caller)))
            }
            StatusCode::BAD_REQUEST => Ok(None),
            _ => Err(refused(status, &reply)),
        }
    }
}

async fn logout(State(accounts): State<Accounts>, headers: HeaderMap) -> Response {
    if !same_origin(&headers, &accounts.0.config.app_url) {
        tracing::warn!("refusing a cross-origin sign-out");
        return crate::http::error(StatusCode::FORBIDDEN, "cross-origin request refused");
    }
    if let Some(session) = accounts.session(&headers) {
        accounts.forget(&session);
        let body = json!({ "token": session });
        // The browser forgets the session either way.
        match accounts.call(Method::POST, "/v1/sign-out", &body).await {
            Ok((StatusCode::NO_CONTENT, _)) => {}
            Ok((status, reply)) => {
                tracing::error!(error = %refused(status, &reply), "ending a session");
            }
            Err(err) => tracing::error!(error = format!("{err:#}"), "ending a session"),
        }
    }
    let mut res = no_store(Redirect::to("/"));
    accounts.set_cookie(&mut res, "session", "", 0);
    // They meant it, though they are still signed in to accounts.
    accounts.set_cookie(&mut res, STAY_OUT, "1", STAY_OUT_SECONDS);
    res
}

async fn sharing_script(headers: HeaderMap) -> Response {
    let file = include_bytes!("sharing.js");
    let kind = "text/javascript; charset=utf-8";
    crate::etag::serve_bytes(&headers, kind, file, &crate::etag::of(file))
}

/// What the caller shares in this app, and is waiting to: accounts' answer,
/// with where to connect with more people.
async fn sharing(State(accounts): State<Accounts>, headers: HeaderMap) -> Response {
    let Some(session) = accounts.session(&headers) else {
        return signed_out();
    };
    let body = json!({ "token": session });
    let reply = match accounts.call(Method::POST, "/v1/sharing", &body).await {
        Ok((StatusCode::OK, reply)) => reply,
        Ok((StatusCode::NOT_FOUND, _)) => return signed_out(),
        Ok((status, reply)) => return unavailable(refused(status, &reply)),
        Err(err) => return unavailable(err),
    };
    match serde_json::from_slice::<Map<String, Value>>(&reply) {
        Ok(mut reply) => {
            let site = accounts.0.config.accounts_url.as_str();
            reply.insert("site".into(), site.into());
            no_store(Json(reply))
        }
        Err(err) => unavailable(err.into()),
    }
}

/// Asks someone, or accepts or ends one line of what `sharing` gave.
async fn share(
    State(accounts): State<Accounts>,
    Path(how): Path<String>,
    headers: HeaderMap,
    Json(mut body): Json<Map<String, Value>>,
) -> Response {
    if !["ask", "accept", "end", "seen"].contains(&&*how) {
        return no_store(StatusCode::NOT_FOUND);
    }
    if !same_origin(&headers, &accounts.0.config.app_url) {
        tracing::warn!("refusing a cross-origin request to share");
        return crate::http::error(StatusCode::FORBIDDEN, "cross-origin request refused");
    }
    let Some(session) = accounts.session(&headers) else {
        return signed_out();
    };
    // Over anything the page sent: this is what says who is asking.
    body.insert("token".into(), session.clone().into());
    let path = format!("/v1/sharing/{how}");
    match accounts.call(Method::POST, &path, &body.into()).await {
        Ok((StatusCode::NO_CONTENT, _)) => {
            // What they may do has changed. It takes the other one up to a
            // minute to notice.
            accounts.forget(&session);
            no_store(StatusCode::NO_CONTENT)
        }
        Ok((StatusCode::NOT_FOUND, _)) => signed_out(),
        Ok((status @ (StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY), reply)) => {
            no_store((status, reason(&reply)))
        }
        Ok((status, reply)) => unavailable(refused(status, &reply)),
        Err(err) => unavailable(err),
    }
}

fn signed_out() -> Response {
    no_store(crate::http::error(StatusCode::UNAUTHORIZED, "signed out"))
}

fn unavailable(err: anyhow::Error) -> Response {
    tracing::error!(error = format!("{err:#}"), "sharing");
    no_store(crate::http::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "accounts can't be reached",
    ))
}

/// Whether the request says it came from this app's own pages. SameSite=Lax
/// does not settle it: the other apps on the domain are the same site. Every
/// browser sends one of these headers with a POST.
fn same_origin(headers: &HeaderMap, app_url: &Url) -> bool {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    match get("sec-fetch-site") {
        Some(site) => site == "same-origin",
        None => get("origin") == Some(&app_url.origin().ascii_serialization()),
    }
}

fn failed(status: StatusCode) -> Response {
    no_store(crate::http::error(
        status,
        "That sign-in didn't work. Go back to the app and try again.",
    ))
}

fn no_store(res: impl IntoResponse) -> Response {
    let mut res = res.into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_returns_to_this_site() {
        assert_eq!(local("/u/1?tab=log"), "/u/1?tab=log");
        for next in [
            "",
            "https://evil.test/",
            "//evil.test",
            "/\\evil.test",
            "/\t/evil.test",
        ] {
            assert_eq!(local(next), "/", "{next:?}");
        }
    }

    #[test]
    fn a_role_opens_only_what_it_says_for_only_that_person() {
        let person = |id: &str| Person {
            id: id.into(),
            name: "x".into(),
        };
        let coach = Caller {
            account: person("coach"),
            owner: true,
            settings: Map::new(),
            people: vec![],
            access: vec![Access {
                account: person("sam"),
                role: "coach".into(),
                can: ["entries:read".to_string()].into(),
            }],
            expires_at: 0,
        };
        assert!(coach.can("entries:write", "coach"));
        assert!(coach.can("entries:read", "sam"));
        assert!(!coach.can("entries:write", "sam"));
        assert!(!coach.can("entries:read", "alex"));
    }

    #[test]
    fn refuses_an_unsafe_configuration() {
        let config = |app_url: &str, api_url: &str, token: &str| {
            Accounts::new(Config {
                app: "weight".into(),
                app_url: app_url.parse().unwrap(),
                accounts_url: "https://accounts.test".parse().unwrap(),
                api_url: api_url.parse().unwrap(),
                token: token.into(),
            })
            .is_ok()
        };
        assert!(config("https://a.test", "http://accounts:8099", "t"));
        assert!(config("http://localhost:1", "http://accounts:8099", "t"));
        assert!(!config("http://a.test", "http://accounts:8099", "t"));
        assert!(!config("https://a.test", "https://accounts:8099", "t"));
        assert!(!config("https://a.test", "http://accounts:8099", ""));
    }
}
