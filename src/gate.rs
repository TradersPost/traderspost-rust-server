//! Stands between the client of this app and TradersPost.
//!
//! To the client it looks like TradersPost: the same sign-in and the same calls, so the client only needs this address in place of the real one.
//! But the tokens of TradersPost stay here. The client gets a token of this server, which opens nothing else. It is sent in a header and never in
//! a cookie, so no other page can use it and there is nothing to forge.
//!
//! What holds a secret here has no `Debug`, so that none can be printed.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use traderspost::oauth::{self, ClientAuthMethod, OAuth, OAuthConfig, Scope, TokenSet, code_challenge, parse_callback};
use traderspost::{Client, reqwest};

/// What the client may call: it can read everything, and open the live stream. Anything else is refused, orders too. Add what your app needs, one
/// line each, such as `("POST", "/v1/connection-accounts/*/orders")`. `*` is one part of the path, and `**` at the end is one or more.
const ALLOWED: &[(&str, &str)] = &[("GET", "/v1/**"), ("POST", "/v1/streaming/sessions")];
/// What the client may ask for. Trading with real money is not in it.
const SCOPES: [Scope; 5] = [
    Scope::ReadAccount,
    Scope::ReadTrading,
    Scope::WriteTradingPaper,
    Scope::StreamMarket,
    Scope::StreamTrading,
];

const SENT_ON: [HeaderName; 3] = [
    header::ACCEPT,
    header::CONTENT_TYPE,
    HeaderName::from_static("idempotency-key"),
];
const SENT_BACK: [HeaderName; 3] = [
    header::CONTENT_TYPE,
    header::RETRY_AFTER,
    HeaderName::from_static("x-request-id"),
];
const SIGN_IN: Duration = Duration::from_secs(600);
const SESSION: Duration = Duration::from_secs(30 * 24 * 3600);
/// TradersPost deletes an app that nobody signed in to for 30 days.
const REGISTERED: Duration = Duration::from_secs(29 * 24 * 3600);
/// A token that ends within this time is renewed first.
const ABOUT_TO_END: Duration = Duration::from_secs(60);

/// An answer that says no, as TradersPost writes it.
#[derive(Debug)]
pub struct Refused {
    status: StatusCode,
    code: &'static str,
    detail: &'static str,
}

impl Refused {
    const fn new(status: StatusCode, code: &'static str, detail: &'static str) -> Self {
        Refused { status, code, detail }
    }

    const fn invalid(detail: &'static str) -> Self {
        Refused::new(StatusCode::BAD_REQUEST, "invalid_request", detail)
    }

    const fn unauthorized(detail: &'static str) -> Self {
        Refused::new(StatusCode::UNAUTHORIZED, "unauthorized", detail)
    }

    const fn failed(status: StatusCode) -> Self {
        Refused::new(status, "traderspost_failed", "TradersPost did not do this.")
    }
}

const ENDED: Refused = Refused::unauthorized("The sign-in has ended. Sign in again.");
const NO_ANSWER: Refused = Refused::new(
    StatusCode::GATEWAY_TIMEOUT,
    "no_answer",
    "TradersPost did not answer. The call may have arrived: look before you repeat it.",
);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let Refused { status, code, detail } = self;
        let problem = json!({ "type": "about:blank", "title": detail, "status": status.as_u16(), "code": code, "detail": detail });

        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            problem.to_string(),
        )
            .into_response()
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.detail)
    }
}

impl std::error::Error for Refused {}

/// TradersPost refused a call of your own, or did not answer.
impl From<traderspost::Error> for Refused {
    fn from(error: traderspost::Error) -> Self {
        // An answer that could not be read has the status of a good one.
        let refused = error.status().filter(|status| *status >= 400);
        let status = refused.and_then(|status| StatusCode::from_u16(status).ok());

        Refused::failed(status.unwrap_or(StatusCode::BAD_GATEWAY))
    }
}

/// TradersPost did not take part in a sign-in.
impl From<oauth::Error> for Refused {
    fn from(_: oauth::Error) -> Self {
        Refused::failed(StatusCode::BAD_GATEWAY)
    }
}

/// This server, as an app that TradersPost knows. Tokens are only renewed by the app they were given to.
struct Registered {
    oauth: OAuth,
    issuer: String,
    ends: Mutex<Instant>,
}

/// What is kept while the person is at TradersPost: what the client asked, and what this server asked for it.
struct SignIn {
    client_address: String,
    client_state: String,
    client_challenge: String,
    traderspost: Arc<Registered>,
    state: String,
    code_verifier: String,
    tokens: Option<TokenSet>,
    ends: Instant,
}

/// Somebody who is signed in.
struct Session {
    oauth: OAuth,
    tokens: tokio::sync::Mutex<TokenSet>,
    ends: Instant,
}

impl Session {
    /// The token for TradersPost, renewed when it is about to end. The renewal goes on when the caller gives up.
    async fn access_token(self: Arc<Self>) -> Result<String, Refused> {
        let renewal = tokio::spawn(async move {
            let mut tokens = self.tokens.lock().await;
            if tokens.expired(ABOUT_TO_END) {
                self.renew(&mut tokens).await?;
            }

            Ok(tokens.access_token.clone())
        });

        renewal.await.expect("a renewal does not panic")
    }

    async fn renew(&self, tokens: &mut TokenSet) -> Result<(), Refused> {
        // Gone before it is sent: sending one twice ends the whole sign-in.
        let refresh_token = tokens.refresh_token.take().ok_or(ENDED)?;
        match self.oauth.refresh(&refresh_token, &[], None).await {
            Ok(renewed) => *tokens = renewed,
            Err(oauth::Error::OAuth(refusal)) if refusal.status == 429 => {
                tokens.refresh_token = Some(refresh_token); // it was refused before it was spent
                return Err(NO_ANSWER);
            }
            Err(oauth::Error::OAuth(_)) => return Err(ENDED),
            Err(_) => return Err(NO_ANSWER),
        }

        Ok(())
    }
}

/// Everything is kept in memory: after a restart people sign in again. To keep it, use a store that encrypts it, and one lock for all processes.
pub struct Gate {
    api: String,
    address: String,
    name: String,
    client_addresses: Vec<String>,
    allowed: &'static [(&'static str, &'static str)],
    http: reqwest::Client,
    sign_ins: Mutex<HashMap<String, SignIn>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    registered: Mutex<Option<Arc<Registered>>>,
}

impl Gate {
    /// `address` is that of this server, and `client_addresses` are the only ones a sign-in goes back to: a scheme of the app or a page.
    pub fn new<'a>(
        api: &str,
        address: &str,
        name: &str,
        client_addresses: impl IntoIterator<Item = &'a str>,
        http: reqwest::Client,
    ) -> Self {
        Gate {
            api: api.trim_end_matches('/').to_owned(),
            address: address.trim_end_matches('/').to_owned(),
            name: name.to_owned(),
            client_addresses: client_addresses.into_iter().map(without_port).collect(),
            allowed: ALLOWED,
            http,
            sign_ins: Mutex::default(),
            sessions: Mutex::default(),
            registered: Mutex::default(),
        }
    }

    pub fn routes() -> Router<Arc<Gate>> {
        let pass_on = get(pass_on).post(pass_on).put(pass_on).patch(pass_on).delete(pass_on);

        Router::new()
            .route("/.well-known/oauth-authorization-server", get(about))
            .route("/oauth/register", post(register))
            .route("/oauth/authorize", get(authorize))
            .route("/oauth/back", get(back))
            .route("/oauth/token", post(token))
            .route("/oauth/revoke", post(revoke))
            .route("/v1/{*path}", pass_on)
    }

    /// For your own calls: the SDK for the person who sent the request. It is a 401 when nobody is signed in, or when the sign-in has ended.
    pub async fn traderspost(&self, headers: &HeaderMap) -> Result<Client, Refused> {
        let session = self.session(headers)?;
        session.clone().access_token().await?;

        Ok(Client::builder()
            .token_provider(move || session.clone().access_token())
            .base_url(&self.api)
            .http_client(self.http.clone())
            .build()?)
    }

    fn session(&self, headers: &HeaderMap) -> Result<Arc<Session>, Refused> {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .and_then(|(_, token)| self.sessions.lock().unwrap().get(&hash(token)).cloned())
            .filter(|session| session.ends > Instant::now())
            .ok_or(Refused::unauthorized("Sign in first."))
    }

    /// Makes this server known to TradersPost, at the first sign-in.
    async fn register(&self) -> Result<Arc<Registered>, Refused> {
        let known = self.registered.lock().unwrap().clone();
        if let Some(known) = known.filter(|known| *known.ends.lock().unwrap() > Instant::now()) {
            return Ok(known);
        }
        let config = |client_id: &str| {
            OAuthConfig::new(client_id)
                .base_url(&self.api)
                .http_client(self.http.clone())
        };
        let nobody = OAuth::new(config(""))?;
        let metadata = nobody.discover().await?;
        let back = format!("{}/oauth/back", self.address);
        let app = nobody.register(&self.name, &[&back], ClientAuthMethod::None).await?;
        let registered = Arc::new(Registered {
            oauth: OAuth::new(config(&app.client_id).with_metadata(&metadata))?,
            issuer: metadata.issuer,
            ends: Mutex::new(Instant::now() + REGISTERED),
        });
        *self.registered.lock().unwrap() = Some(registered.clone());

        Ok(registered)
    }

    fn forget_old(&self) {
        let now = Instant::now();
        self.sign_ins.lock().unwrap().retain(|_, one| one.ends > now);
        self.sessions.lock().unwrap().retain(|_, one| one.ends > now);
    }
}

type Shared = State<Arc<Gate>>;

// --- The sign-in, as the client sees it ---------------------------------------------------------------------------------------------------

async fn about(State(gate): Shared) -> Json<Value> {
    let at = format!("{}/oauth", gate.address);

    Json(json!({
        "issuer": gate.address,
        "authorization_endpoint": format!("{at}/authorize"),
        "token_endpoint": format!("{at}/token"),
        "registration_endpoint": format!("{at}/register"),
        "revocation_endpoint": format!("{at}/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "authorization_response_iss_parameter_supported": true,
    }))
}

/// There is one client, this app's own.
async fn register() -> impl IntoResponse {
    let client = json!({ "client_id": "client", "token_endpoint_auth_method": "none" });

    (StatusCode::CREATED, Json(client))
}

/// Sends the person on to TradersPost. The client proves with its challenge that it is the one that asked.
async fn authorize(State(gate): Shared, uri: Uri) -> Result<Response, Refused> {
    let asked = Fields::read(uri.query().unwrap_or_default().as_bytes());
    let address = asked.get("redirect_uri");
    if !gate.client_addresses.contains(&without_port(address)) {
        return Err(Refused::invalid("This address is not one of the client of this app."));
    }
    if asked.get("code_challenge_method") != "S256" || asked.get("code_challenge").is_empty() {
        return Err(Refused::invalid("A sign-in needs a code challenge."));
    }
    let traderspost = gate.register().await?;
    let wanted: Vec<&str> = asked.get("scope").split_whitespace().collect();
    let mut scopes = SCOPES.to_vec();
    scopes.retain(|scope| wanted.contains(&scope.as_str()));
    if scopes.is_empty() {
        scopes.push(Scope::ReadAccount);
    }
    let back = format!("{}/oauth/back", gate.address);
    let ours = traderspost
        .oauth
        .new_authorization_request(&back, &scopes, None, None)?;
    let sign_in = SignIn {
        client_address: address.to_owned(),
        client_state: asked.get("state").to_owned(),
        client_challenge: asked.get("code_challenge").to_owned(),
        traderspost,
        state: ours.state.clone(),
        code_verifier: ours.code_verifier,
        tokens: None,
        ends: Instant::now() + SIGN_IN,
    };
    gate.forget_old();
    gate.sign_ins.lock().unwrap().insert(ours.state, sign_in);

    Ok(go_to(ours.url))
}

/// TradersPost sends the person here. The tokens stay, and the client gets a code of this server.
async fn back(State(gate): Shared, uri: Uri) -> Result<Response, Refused> {
    gate.forget_old();
    let query = uri.query().unwrap_or_default();
    let state = Fields::read(query.as_bytes()).get("state").to_owned();
    let sign_in = gate.sign_ins.lock().unwrap().remove(&state);
    let mut sign_in = sign_in.ok_or(Refused::invalid("This sign-in is over. Start it again."))?;
    let client_address = sign_in.client_address.clone();
    let client_state = sign_in.client_state.clone();

    let (name, value) = match exchange(&gate, &sign_in, query).await {
        Ok(tokens) => {
            *sign_in.traderspost.ends.lock().unwrap() = Instant::now() + REGISTERED;
            sign_in.tokens = Some(tokens);
            let code = new_secret()?;
            gate.sign_ins.lock().unwrap().insert(hash(&code), sign_in);
            ("code", code)
        }
        Err(oauth::Error::OAuth(error)) if error.code == "access_denied" => ("error", error.code),
        Err(_) => ("error", "server_error".to_owned()),
    };
    let answer = form_urlencoded::Serializer::new(String::new())
        .extend_pairs([("state", &client_state), ("iss", &gate.address), (name, &value)])
        .finish();
    let mark = if client_address.contains('?') { '&' } else { '?' };

    Ok(go_to(format!("{client_address}{mark}{answer}")))
}

async fn exchange(gate: &Gate, sign_in: &SignIn, query: &str) -> oauth::Result<TokenSet> {
    let back = format!("{}/oauth/back", gate.address);
    let Registered { oauth, issuer, .. } = &*sign_in.traderspost;
    let code = parse_callback(&format!("{back}?{query}"), &sign_in.state, issuer)?;

    oauth.exchange(&code, &back, &sign_in.code_verifier, None).await
}

/// Takes the code, once, for a token of this server.
async fn token(State(gate): Shared, body: Bytes) -> Result<Response, Refused> {
    gate.forget_old();
    let sent = Fields::read(&body);
    let sign_in = gate.sign_ins.lock().unwrap().remove(&hash(sent.get("code")));
    let proven = sign_in.filter(|sign_in| {
        sent.get("redirect_uri") == sign_in.client_address
            && code_challenge(sent.get("code_verifier")) == sign_in.client_challenge
    });
    let Some((oauth, tokens)) = proven.and_then(|sign_in| Some((sign_in.traderspost.oauth.clone(), sign_in.tokens?)))
    else {
        return Ok((StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response());
    };
    let token = new_secret()?;
    let scopes: Vec<&str> = tokens.scopes.iter().map(Scope::as_str).collect();
    let answer = json!({
        "access_token": token,
        "token_type": "Bearer",
        "expires_in": SESSION.as_secs(),
        "scope": scopes.join(" "),
    });
    let session = Session {
        oauth,
        tokens: tokens.into(),
        ends: Instant::now() + SESSION,
    };
    gate.sessions.lock().unwrap().insert(hash(&token), Arc::new(session));

    Ok(([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response())
}

/// Signs out: here, and at TradersPost.
async fn revoke(State(gate): Shared, body: Bytes) -> Result<(), Refused> {
    let session = gate
        .sessions
        .lock()
        .unwrap()
        .remove(&hash(Fields::read(&body).get("token")));
    if let Some(session) = session {
        let tokens = session.tokens.lock().await;
        let last = tokens.refresh_token.as_ref().unwrap_or(&tokens.access_token);
        session.oauth.revoke(last).await?;
    }

    Ok(())
}

// --- The calls ----------------------------------------------------------------------------------------------------------------------------

/// Sends an allowed call to TradersPost, once. It is never repeated: an order without an answer may have reached the broker.
async fn pass_on(
    State(gate): Shared,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Refused> {
    let session = gate.session(&headers)?;
    let path = uri.path();
    let allowed = |&(verb, pattern): &(&str, &str)| method.as_str() == verb && fits(path, pattern);
    if !is_plain(path) || !gate.allowed.iter().any(allowed) {
        return Err(Refused::new(
            StatusCode::FORBIDDEN,
            "not_allowed_here",
            "The server of this app does not pass on this call.",
        ));
    }
    let query = uri.query().map(|query| format!("?{query}")).unwrap_or_default();
    let access_token = session.access_token().await?;
    let send = async {
        let answer = gate
            .http
            .request(method, format!("{}{path}{query}", gate.api))
            .headers(only(&SENT_ON, &headers))
            .bearer_auth(access_token)
            .body(body)
            .send()
            .await?;

        Ok((
            answer.status(),
            only(&SENT_BACK, answer.headers()),
            answer.bytes().await?,
        ))
    };
    let (status, headers, body) = send.await.map_err(|_: reqwest::Error| NO_ANSWER)?;

    let mut answer = Response::new(Body::from(body));
    *answer.status_mut() = status;
    *answer.headers_mut() = headers;

    Ok(answer)
}

fn only(names: &[HeaderName], headers: &HeaderMap) -> HeaderMap {
    let known = |name: &HeaderName| Some((name.clone(), headers.get(name)?.clone()));

    names.iter().filter_map(known).collect()
}

/// Whether nothing in the path can mean another one at TradersPost: no empty part, no `..` and nothing unusual.
fn is_plain(path: &str) -> bool {
    let usual = |byte: u8| byte.is_ascii_alphanumeric() || b"%._~:=!-".contains(&byte);

    !path.to_ascii_lowercase().contains("%2e")
        && path.split('/').skip(1).all(|part| {
            part.starts_with(|first: char| first.is_ascii_alphanumeric() || first == '%') && part.bytes().all(usual)
        })
}

fn fits(path: &str, pattern: &str) -> bool {
    let mut parts = path.split('/');
    for wanted in pattern.split('/') {
        match parts.next() {
            Some(_) if wanted == "**" => return true,
            Some(part) if wanted == "*" || wanted == part => {}
            _ => return false,
        }
    }

    parts.next().is_none()
}

// --- Small things -------------------------------------------------------------------------------------------------------------------------

/// The fields of a form or of a query. One that is not there is empty.
struct Fields(HashMap<String, String>);

impl Fields {
    fn read(text: &[u8]) -> Self {
        Fields(form_urlencoded::parse(text).into_owned().collect())
    }

    fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }
}

fn go_to(address: String) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, address)]).into_response()
}

/// 32 random bytes, as text.
fn new_secret() -> oauth::Result<String> {
    oauth::new_code_verifier()
}

/// The SHA-256, as text: secrets of the client are not kept as they are.
fn hash(secret: &str) -> String {
    code_challenge(secret)
}

/// On this computer the port can change, so it does not count there.
fn without_port(address: &str) -> String {
    for here in ["http://localhost", "http://127.0.0.1"] {
        if let Some(rest) = address.strip_prefix(here) {
            let rest = rest.strip_suffix('/').unwrap_or(rest);
            let is_number = |port: &str| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
            if rest.is_empty() || rest.strip_prefix(':').is_some_and(is_number) {
                return format!("{here}/");
            }
        }
    }

    address.to_owned()
}

#[cfg(test)]
mod tests;
