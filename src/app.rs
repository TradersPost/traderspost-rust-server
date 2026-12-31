use std::env;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use tower_http::cors::{AllowHeaders, Any, CorsLayer};
use traderspost::reqwest;

use crate::gate::{Gate, Refused};

/// A call of your own, made with the SDK for the person who is signed in. Your server starts here.
async fn hello(State(gate): State<Arc<Gate>>, headers: HeaderMap) -> Result<Json<Value>, Refused> {
    let traderspost = gate.traderspost(&headers).await?;
    let account = traderspost.account().get().await?;

    Ok(Json(json!({ "hello": account.name })))
}

pub fn make(gate: Arc<Gate>) -> Router {
    // Any page may ask, as only the client has a token. There are no cookies.
    let any_page = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(AllowHeaders::mirror_request()) // `*` does not include Authorization
        .expose_headers(Any);

    Router::new()
        .route("/hello", get(hello))
        .merge(Gate::routes())
        .with_state(gate)
        .layer(middleware::from_fn(finish))
        .layer(any_page)
}

/// Finishes what was started when the caller gives up: axum would stop in the middle of a sign-in or of an order.
async fn finish(request: Request, next: Next) -> Response {
    tokio::spawn(next.run(request))
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Where a sign-in may go back to: the client of this app, in a browser on this computer and on a phone.
const CLIENT_ADDRESSES: [&str; 3] = [
    "http://localhost/",
    "http://127.0.0.1/",
    // The `scheme` in the app.json of the client.
    "com.example.traderspostrustserver://signed-in",
];

pub fn from_environment() -> reqwest::Result<Arc<Gate>> {
    // With --demo it talks to the pretend TradersPost server that `npm run demo` of the client starts.
    let demo = env::args().any(|argument| argument == "--demo");
    let api = if demo {
        "http://127.0.0.1:8898"
    } else {
        "https://api.traderspost.io"
    };
    let addresses = setting("CLIENT_ADDRESSES", &CLIENT_ADDRESSES.join(" "));

    Ok(Arc::new(Gate::new(
        &setting("TRADERSPOST_BASE_URL", api),
        &setting("ADDRESS", &format!("http://127.0.0.1:{}", port())),
        "traderspost-rust-server",
        addresses.split_whitespace(),
        http(Duration::from_secs(30))?,
    )))
}

/// Sends a call once. By itself reqwest sends one again that an HTTP/2 server turned away, and follows redirects.
/// What is left is that hyper takes a new connection when the old one was closed before anything of the call was written to it.
pub fn http(timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

pub fn port() -> String {
    setting("PORT", "8000")
}

pub fn setting(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}
