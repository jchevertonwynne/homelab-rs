//! The smallest app with accounts: a public page that greets whoever is
//! signed in, and lists whose data they may read.
//!
//! Run `make run` in the accounts repo, which knows this app as `example`,
//! then `cargo run --example account --features account` and open
//! <http://localhost:8080>.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use homelab::account::{Accounts, Config, Kind, Manifest, Role, Setting};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let tracing = homelab::init("example", "")?;
    let accounts = Accounts::new(Config {
        app: "example".into(),
        app_url: "http://localhost:8080".parse()?,
        accounts_url: "http://localhost:8098".parse()?,
        api_url: "http://127.0.0.1:8099".parse()?,
        token: "example-dev-token".into(),
    })?;
    accounts.declare(Manifest {
        label: "Example".into(),
        roles: [(
            "reader".to_string(),
            Role {
                label: "Reader".into(),
                can: ["things:read".to_string()].into(),
            },
        )]
        .into(),
        settings: [(
            "unit".to_string(),
            Setting {
                kind: Kind::String,
                options: Some(vec!["kg".into(), "lb".into()]),
                default: Some("kg".into()),
            },
        )]
        .into(),
        ..Default::default()
    });
    let app = Router::new()
        .route("/", get(index))
        .with_state(accounts.clone())
        .merge(accounts.routes());
    homelab::serve::run("127.0.0.1:8080".parse()?, homelab::http::instrument(app)).await?;
    tracing.shutdown().await;
    Ok(())
}

async fn index(State(accounts): State<Accounts>, headers: HeaderMap) -> Response {
    let caller = match accounts.caller(&headers).await {
        Ok(caller) => caller,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "who is calling");
            return homelab::http::error(StatusCode::SERVICE_UNAVAILABLE, "try again shortly");
        }
    };
    let Some(caller) = caller else {
        let login = Accounts::login_path("/");
        return Html(format!("<a href=\"{login}\">Sign in</a>")).into_response();
    };
    // Ids only: a name is somebody's own text, and needs a template that
    // escapes it.
    let readable: Vec<_> = caller
        .access
        .iter()
        .map(|a| a.account.id.as_str())
        .filter(|id| caller.can("things:read", id))
        .collect();
    Html(format!(
        "<p id=me>{}</p><p id=readable>{}</p>\
         <form method=post action=/auth/logout><button>Sign out</button></form>",
        caller.account.id,
        readable.join(" ")
    ))
    .into_response()
}
