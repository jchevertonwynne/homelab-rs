//! `homelab::account`, against a stand-in for the accounts service's internal
//! API that answers in the shapes its README gives.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use homelab::account::{Accounts, Config, Manifest, Role};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use url::Url;

/// What the stand-in was sent, and whether its one session still stands.
#[derive(Default)]
struct Api {
    calls: Vec<(String, Value)>,
    ended: bool,
    broken: bool,
}

type Shared = Arc<Mutex<Api>>;

fn caller() -> Value {
    json!({
        "account": {"id": "coach", "name": "Alex"},
        "owner": false,
        "settings": {"unit": "kg"},
        "people": [{"id": "sam", "name": "Sam"}],
        "access": [{"account": {"id": "sam", "name": "Sam"}, "role": "coach", "can": ["entries:read"]}],
        "expires_at": 4_000_000_000_i64,
    })
}

async fn api(State(api): State<Shared>, req: Request) -> Response {
    assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer app-token");
    let path = req.uri().path().to_string();
    let body = req.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut api = api.lock().unwrap();
    api.calls.push((path.clone(), body.clone()));
    if api.broken {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let reply = |status: StatusCode, v: Value| (status, v.to_string()).into_response();
    match path.as_str() {
        "/v1/token" if body["code"] == "good" => {
            reply(StatusCode::OK, json!({"token": "sess", "caller": caller()}))
        }
        "/v1/token" => reply(StatusCode::BAD_REQUEST, json!({"error": "not valid"})),
        "/v1/caller" if body["token"] == "sess" && !api.ended => reply(StatusCode::OK, caller()),
        "/v1/caller" => reply(StatusCode::NOT_FOUND, json!({"error": "no such session"})),
        "/v1/allows" => reply(
            StatusCode::OK,
            json!({"allowed": body["account"] == "coach" && body["owner"] == "sam"}),
        ),
        "/v1/owns" if body["token"] == "sess" => {
            reply(StatusCode::OK, json!({"emails": [body["emails"][0]]}))
        }
        "/v1/deleted" => reply(StatusCode::OK, json!({"accounts": ["gone", "coach"]})),
        "/v1/sharing" if body["token"] == "sess" => reply(
            StatusCode::OK,
            json!({"roles": [], "people": [], "sharing": []}),
        ),
        "/v1/sharing" => reply(StatusCode::NOT_FOUND, json!({"error": "no such session"})),
        "/v1/sharing/accept" if body["id"] == "stale" => {
            reply(StatusCode::CONFLICT, json!({"error": "changed"}))
        }
        "/v1/sign-out" => {
            api.ended = true;
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn start() -> (Shared, Accounts) {
    let shared = Shared::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(api).with_state(Arc::clone(&shared));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let accounts = Accounts::new(Config {
        app: "weight".into(),
        app_url: "https://weight.test".parse().unwrap(),
        accounts_url: "https://accounts.test".parse().unwrap(),
        api_url: url.parse().unwrap(),
        token: "app-token".into(),
    })
    .unwrap();
    (shared, accounts)
}

async fn send(accounts: &Accounts, req: axum::http::request::Builder) -> Response {
    let app: Router = accounts.routes();
    app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
}

fn location(res: &Response) -> &str {
    res.headers()[header::LOCATION].to_str().unwrap()
}

/// `name=value` of every cookie set, after checking its attributes.
fn cookies(res: &Response) -> Vec<String> {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|c| {
            let c = c.to_str().unwrap();
            assert!(c.starts_with("__Host-weight-"), "{c}");
            assert!(c.ends_with("; HttpOnly; SameSite=Lax; Secure"), "{c}");
            c.split(';').next().unwrap().to_string()
        })
        .collect()
}

fn with_cookie(cookie: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, cookie.parse().unwrap());
    headers
}

fn signed_in() -> HeaderMap {
    with_cookie("other=1; __Host-weight-session=sess")
}

fn calls(api: &Shared, path: &str) -> usize {
    let api = api.lock().unwrap();
    api.calls.iter().filter(|(p, _)| p == path).count()
}

#[tokio::test]
async fn signs_in_and_returns_to_the_page() {
    let (api, accounts) = start().await;
    let login = Accounts::login_path("/u/sam?tab=log");
    let res = send(&accounts, Request::builder().uri(login)).await;
    let url = Url::parse(location(&res)).unwrap();
    assert!(url.as_str().starts_with("https://accounts.test/authorize?"));
    let q: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["app"], "weight");
    assert_eq!(q["redirect_uri"], "https://weight.test/auth/callback");
    assert_eq!(q["code_challenge"].len(), 43);
    let pending = cookies(&res).remove(0);

    let back = |code: &str, state: &str, cookie: &str| {
        Request::builder()
            .uri(format!("/auth/callback?code={code}&state={state}"))
            .header(header::COOKIE, cookie)
    };
    // Not in a browser that did not start it, or for a state it did not send.
    for req in [
        back("good", &q["state"], "x=1"),
        back("good", "other", &pending),
    ] {
        assert_eq!(send(&accounts, req).await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        calls(&api, "/v1/token"),
        0,
        "a code was spent on a stranger"
    );
    let res = send(&accounts, back("bad", &q["state"], &pending)).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res = send(&accounts, back("good", &q["state"], &pending)).await;
    assert_eq!(location(&res), "/u/sam?tab=log");
    assert_eq!(
        cookies(&res),
        [
            "__Host-weight-signin=",
            "__Host-weight-session=sess",
            "__Host-weight-signed-out="
        ]
    );
    let api = api.lock().unwrap();
    let sent = &api.calls.last().unwrap().1;
    assert_eq!(sent["redirect_uri"], "https://weight.test/auth/callback");
}

#[tokio::test]
async fn asks_once_and_then_remembers() {
    let (api, accounts) = start().await;
    assert_eq!(accounts.caller(&HeaderMap::new()).await.unwrap(), None);
    assert_eq!(calls(&api, "/v1/caller"), 0);
    for _ in 0..3 {
        let caller = accounts.caller(&signed_in()).await.unwrap().unwrap();
        assert!(caller.can("entries:read", "sam"));
    }
    assert_eq!(calls(&api, "/v1/caller"), 1);

    // A made-up session is nobody, whoever else is remembered.
    let forged = with_cookie("__Host-weight-session=forged");
    assert_eq!(accounts.caller(&forged).await.unwrap(), None);
    // And only this app's own cookie counts.
    let other = with_cookie("session=sess; weight-session=sess");
    assert_eq!(accounts.caller(&other).await.unwrap(), None);

    // New settings are seen at once.
    let settings = json!({"unit": "lb"});
    let settings = settings.as_object().unwrap();
    assert!(accounts.put_settings(&signed_in(), settings).await.unwrap());
    accounts.caller(&signed_in()).await.unwrap();
    assert_eq!(calls(&api, "/v1/caller"), 3);
}

#[tokio::test]
async fn not_knowing_is_an_error_and_not_signed_out() {
    let (api, accounts) = start().await;
    let old = ["a@x.com", "b@x.com"].map(String::from);
    let owns = async |headers| accounts.owns(&headers, &old).await.unwrap();
    assert_eq!(owns(signed_in()).await, ["a@x.com"]);
    assert_eq!(owns(HeaderMap::new()).await, [] as [String; 0]);
    assert!(accounts.allows("coach", "x", "sam").await.unwrap());
    assert!(!accounts.allows("sam", "x", "coach").await.unwrap());
    api.lock().unwrap().broken = true;
    assert!(accounts.caller(&signed_in()).await.is_err());
    assert!(accounts.allows("coach", "x", "sam").await.is_err());
}

#[tokio::test]
async fn signs_out_only_from_its_own_pages() {
    let (api, accounts) = start().await;
    accounts.caller(&signed_in()).await.unwrap().unwrap();
    let post = |name: &str, value: &str| {
        Request::builder()
            .method("POST")
            .uri("/auth/logout")
            .header(header::COOKIE, "__Host-weight-session=sess")
            .header(name, value)
    };
    for (name, value) in [
        ("sec-fetch-site", "same-site"),
        ("origin", "https://accounts.test"),
        ("x-neither", ""),
    ] {
        let res = send(&accounts, post(name, value)).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    let res = send(&accounts, post("origin", "https://weight.test")).await;
    assert_eq!(
        cookies(&res),
        ["__Host-weight-session=", "__Host-weight-signed-out=1"]
    );
    assert_eq!(calls(&api, "/v1/sign-out"), 1);
    // Not remembered past it.
    assert_eq!(accounts.caller(&signed_in()).await.unwrap(), None);
}

#[tokio::test]
async fn declares_itself_until_it_is_heard() {
    let (api, accounts) = start().await;
    api.lock().unwrap().broken = true;
    let coach = Role {
        label: "Coach".into(),
        can: ["entries:read".to_string()].into(),
    };
    accounts.declare(Manifest {
        label: "Weight".into(),
        roles: [("coach".to_string(), coach)].into(),
        ..Default::default()
    });
    let wait = async |n: usize| {
        for _ in 0..300 {
            if calls(&api, "/v1/manifest") >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("never declared");
    };
    wait(1).await;
    api.lock().unwrap().broken = false;
    wait(2).await;
    let sent = api.lock().unwrap().calls[1].1.clone();
    assert_eq!(
        sent,
        json!({"label": "Weight", "roles": {"coach": {"label": "Coach", "can": ["entries:read"]}}, "settings": {}})
    );
}

#[tokio::test]
async fn deleted_accounts_are_forgotten() {
    let (_api, accounts) = start().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    accounts.on_deleted(move |ids| {
        let tx = tx.clone();
        async move {
            tx.send(ids)?;
            Ok(())
        }
    });
    let wait = std::time::Duration::from_secs(3);
    let ids = tokio::time::timeout(wait, rx.recv()).await.unwrap();
    assert_eq!(ids.unwrap(), ["gone", "coach"]);
}

#[tokio::test]
async fn sharing_is_asked_for_as_whoever_is_signed_in() {
    let (api, accounts) = start().await;
    let get = |cookie: &str| {
        Request::builder()
            .uri("/auth/sharing")
            .header(header::COOKIE, cookie)
    };
    let mine = "__Host-weight-session=sess";
    for cookie in ["x=1", "__Host-weight-session=ended"] {
        let status = send(&accounts, get(cookie)).await.status();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let res = send(&accounts, get(mine)).await;
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["site"], "https://accounts.test/");

    let post = async |how: &str, origin: &str, body: Value| {
        let app: Router = accounts.routes();
        let req = Request::post(format!("/auth/sharing/{how}"))
            .header(header::COOKIE, mine)
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        app.oneshot(req).await.unwrap().status()
    };
    let here = "https://weight.test";
    accounts.caller(&signed_in()).await.unwrap();
    // Whoever the page says it is, it is the session that counts.
    let ask = json!({"token": "someone else", "account": "sam", "role": "coach", "give": true});
    assert_eq!(post("ask", here, ask.clone()).await, StatusCode::NO_CONTENT);
    let sent = api.lock().unwrap().calls.last().unwrap().clone();
    assert_eq!(sent.0, "/v1/sharing/ask");
    assert_eq!(
        (&sent.1["token"], &sent.1["give"]),
        (&json!("sess"), &json!(true))
    );
    // What the caller may do is asked anew.
    accounts.caller(&signed_in()).await.unwrap();
    assert_eq!(calls(&api, "/v1/caller"), 2);

    let elsewhere = "https://accounts.test";
    assert_eq!(post("ask", elsewhere, ask).await, StatusCode::FORBIDDEN);
    let stale = json!({"id": "stale"});
    assert_eq!(post("accept", here, stale).await, StatusCode::CONFLICT);
    let other = post("manifest", here, json!({})).await;
    assert_eq!(other, StatusCode::NOT_FOUND);
    assert_eq!(calls(&api, "/v1/sharing/ask"), 1);
}

#[tokio::test]
async fn someone_signed_in_to_accounts_is_signed_in_without_asking() {
    let (_, accounts) = start().await;
    let hint = "accounts-signed-in=1";
    // A stranger is left alone.
    assert!(accounts.sign_in_quietly(&HeaderMap::new(), "/").is_none());

    let res = accounts
        .sign_in_quietly(&with_cookie(hint), "/plan?x=1")
        .unwrap();
    let to: Url = location(&res).parse().unwrap();
    assert!(to.query_pairs().any(|(k, v)| k == "quiet" && v == "true"));
    let (_, state) = to.query_pairs().find(|(k, _)| k == "state").unwrap();
    let pending = cookies(&res).remove(0);
    let back = |query: &str| {
        Request::builder()
            .uri(format!("/auth/callback?state={state}&{query}"))
            .header(header::COOKIE, &pending)
    };

    // Signed in there, and so here.
    let res = send(&accounts, back("code=good")).await;
    assert_eq!(location(&res), "/plan?x=1");
    assert!(cookies(&res).contains(&"__Host-weight-session=sess".to_string()));
    assert!(cookies(&res).contains(&"__Host-weight-signed-out=".to_string()));

    // Not after all: back to the page, and not round again.
    let res = send(&accounts, back("error=signed_out")).await;
    assert_eq!(location(&res), "/plan?x=1");
    let out = "__Host-weight-signed-out=1";
    assert!(cookies(&res).contains(&out.to_string()));
    let both = with_cookie(&format!("{hint}; {out}"));
    assert!(accounts.sign_in_quietly(&both, "/").is_none());

    // An error is only believed of a sign-in this browser started.
    let other = Request::builder().uri("/auth/callback?state=x&error=signed_out");
    assert_eq!(
        send(&accounts, other).await.status(),
        StatusCode::BAD_REQUEST
    );

    // Signing out is meant.
    let out_of_it = Request::builder()
        .method("POST")
        .uri("/auth/logout")
        .header("sec-fetch-site", "same-origin")
        .header(header::COOKIE, "__Host-weight-session=sess");
    assert!(cookies(&send(&accounts, out_of_it).await).contains(&out.to_string()));
}
