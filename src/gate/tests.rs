use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::to_bytes;
use axum::extract::Request;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::ServiceExt;

use super::*;
use crate::app;

const HERE: &str = "http://server.test";
const CLIENT: &str = "com.example.app://signed-in";
const VERIFIER: &str = "vvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvv";

fn account() -> Value {
    json!({ "id": "00000000-0000-4000-b000-000000000001", "name": "Test account", "status": "paid", "timezone": "America/New_York", "is_active": true })
}

/// A call that reached TradersPost.
#[derive(Clone)]
struct Call {
    path: String,
    query: String,
    headers: HeaderMap,
    body: String,
}

/// Answers as TradersPost does. Each sign-in and each renewal gives new tokens, and a refresh token works once.
struct FakeTradersPost {
    at: String,
    calls: Mutex<Vec<Call>>,
    tokens: Mutex<(u32, HashSet<String>)>,
    lasts: Mutex<u32>,
    answers: AtomicBool,
    ended: AtomicBool,
    too_many: AtomicBool,
    /// A renewal waits for one of these.
    renewals: Semaphore,
}

impl FakeTradersPost {
    async fn answer(State(fake): State<Arc<Self>>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        let call = Call {
            path: parts.uri.path().to_owned(),
            query: parts.uri.query().unwrap_or_default().to_owned(),
            headers: parts.headers,
            body: String::from_utf8(body.to_vec()).unwrap(),
        };
        fake.calls.lock().unwrap().push(call.clone());
        let at = &fake.at;
        match call.path.as_str() {
            "/.well-known/oauth-authorization-server" => Json(json!({
                "issuer": at,
                "authorization_endpoint": format!("{at}/oauth/authorize"),
                "token_endpoint": format!("{at}/oauth/token"),
                "registration_endpoint": format!("{at}/oauth/register"),
                "revocation_endpoint": format!("{at}/oauth/revoke"),
            }))
            .into_response(),
            "/oauth/register" => (StatusCode::CREATED, Json(json!({ "client_id": "tp-app" }))).into_response(),
            "/oauth/token" => fake.token(&Fields::read(call.body.as_bytes())).await,
            "/oauth/revoke" => ().into_response(),
            _ if !fake.answers.load(Ordering::SeqCst) => hang_up(),
            _ if fake.ended.load(Ordering::SeqCst) => {
                Refused::new(StatusCode::UNAUTHORIZED, "unauthorized", "Over.").into_response()
            }
            "/v1/account" => Json(account()).into_response(),
            path => Json(json!({ "path": path, "query": call.query })).into_response(),
        }
    }

    async fn token(&self, sent: &Fields) -> Response {
        let refused = |status, code| (status, Json(json!({ "error": code }))).into_response();
        if sent.get("grant_type") == "refresh_token" {
            self.renewals.acquire().await.unwrap().forget();
            if !self.answers.load(Ordering::SeqCst) {
                hang_up();
            }
            if self.too_many.load(Ordering::SeqCst) {
                return refused(StatusCode::TOO_MANY_REQUESTS, "slow_down");
            }
            if !self.tokens.lock().unwrap().1.remove(sent.get("refresh_token")) {
                return refused(StatusCode::BAD_REQUEST, "invalid_grant");
            }
        }
        let (count, refresh_tokens) = &mut *self.tokens.lock().unwrap();
        *count += 1;
        refresh_tokens.insert(format!("refresh-{count}"));

        Json(json!({
            "access_token": format!("access-{count}"),
            "refresh_token": format!("refresh-{count}"),
            "expires_in": *self.lasts.lock().unwrap(),
            "scope": "read:account",
        }))
        .into_response()
    }

    fn to(&self, path: &str) -> Vec<Call> {
        let mut calls = self.calls.lock().unwrap().clone();
        calls.retain(|call| call.path == path);

        calls
    }

    fn tokens_seen(&self, path: &str) -> HashSet<String> {
        let token = |call: Call| call.headers["authorization"].to_str().unwrap().to_owned();

        self.to(path).into_iter().map(token).collect()
    }
}

/// Closes the connection without an answer. It is a panic that prints nothing.
fn hang_up() -> ! {
    std::panic::resume_unwind(Box::new("no answer"))
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap()
    }

    /// The query of the address it goes to.
    fn query(&self) -> Fields {
        let (_, query) = self.headers["location"].to_str().unwrap().split_once('?').unwrap();

        Fields::read(query.as_bytes())
    }
}

/// The client of the app, with a server of its own.
struct TestClient {
    app: Router,
    gate: Arc<Gate>,
    fake: Arc<FakeTradersPost>,
}

impl TestClient {
    async fn new() -> Self {
        Self::with(ALLOWED).await
    }

    async fn with(allowed: &'static [(&'static str, &'static str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Arc::new(FakeTradersPost {
            at: format!("http://{}", listener.local_addr().unwrap()),
            calls: Mutex::default(),
            tokens: Mutex::default(),
            lasts: Mutex::new(3600),
            answers: AtomicBool::new(true),
            ended: AtomicBool::new(false),
            too_many: AtomicBool::new(false),
            renewals: Semaphore::new(100),
        });
        let traderspost = Router::new().fallback(FakeTradersPost::answer).with_state(fake.clone());
        tokio::spawn(axum::serve(listener, traderspost).into_future());

        let http = app::http(Duration::from_secs(5)).unwrap();
        let mut gate = Gate::new(&fake.at, HERE, "test", [CLIENT, "http://localhost/"], http);
        gate.allowed = allowed;
        let gate = Arc::new(gate);

        TestClient {
            app: app::make(gate.clone()),
            gate,
            fake,
        }
    }

    async fn call(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let answer = self.app.clone().oneshot(request).await.unwrap();
        let (parts, body) = answer.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();

        Answer {
            status: parts.status.as_u16(),
            headers: parts.headers,
            text: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn get(&self, path: &str, token: &str) -> Answer {
        self.call("GET", path, &[("authorization", token)], "").await
    }

    async fn ask(&self, address: &str, scope: &str) -> Answer {
        let query = form(&[
            ("redirect_uri", address),
            ("state", "mine"),
            ("scope", scope),
            ("code_challenge", &code_challenge(VERIFIER)),
            ("code_challenge_method", "S256"),
        ]);

        self.call("GET", &format!("/oauth/authorize?{query}"), &[], "").await
    }

    async fn come_back(&self, answer: (&str, &str)) -> Answer {
        let asked = self.ask(CLIENT, "read:account").await.query();
        let query = form(&[("state", asked.get("state")), ("iss", &self.fake.at), answer]);

        self.call("GET", &format!("/oauth/back?{query}"), &[], "").await
    }

    async fn take(&self, code: &str, verifier: &str) -> Answer {
        let body = form(&[("code", code), ("redirect_uri", CLIENT), ("code_verifier", verifier)]);

        self.call("POST", "/oauth/token", &[], &body).await
    }

    async fn new_code(&self) -> String {
        self.come_back(("code", "tp-code")).await.query().get("code").to_owned()
    }

    /// Signs in, and gives the Authorization header.
    async fn sign_in(&self) -> String {
        let answer = self.take(&self.new_code().await, VERIFIER).await.json();

        format!("Bearer {}", answer["access_token"].as_str().unwrap())
    }

    /// Signs in with a token that is about to end.
    async fn sign_in_for_a_moment(&self) -> String {
        *self.fake.lasts.lock().unwrap() = 30;
        let token = self.sign_in().await;
        *self.fake.lasts.lock().unwrap() = 3600;

        token
    }
}

fn form(fields: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

#[tokio::test]
async fn the_client_gets_a_token_of_this_server_and_never_one_of_traderspost() {
    let client = TestClient::new().await;
    let back = client.come_back(("code", "tp-code")).await;
    assert!(
        back.headers["location"]
            .to_str()
            .unwrap()
            .starts_with(&format!("{CLIENT}?"))
    );
    assert_eq!((back.query().get("state"), back.query().get("iss")), ("mine", HERE));
    let answer = client.take(back.query().get("code"), VERIFIER).await;
    assert!(!answer.text.contains("access-1") && !answer.text.contains("refresh"));

    let token = format!("Bearer {}", answer.json()["access_token"].as_str().unwrap());
    assert_eq!(client.get("/v1/account", &token).await.json(), account());
    assert_eq!(
        client.get("/hello", &token).await.json(),
        json!({ "hello": "Test account" })
    );
    assert_eq!(
        client.fake.tokens_seen("/v1/account"),
        HashSet::from(["Bearer access-1".to_owned()])
    );
}

#[tokio::test]
async fn a_sign_in_only_goes_back_to_the_client() {
    let client = TestClient::new().await;
    for address in [
        "https://evil.test/",
        "com.example.app://other",
        "http://localhost.evil.test/",
        "http://localhost:80@evil.test/",
        "http://localhost/x",
        "",
    ] {
        assert_eq!(client.ask(address, "read:account").await.status, 400, "{address}");
    }
    assert_eq!(client.ask("http://localhost:8081", "read:account").await.status, 302);
}

#[tokio::test]
async fn it_never_asks_for_real_money() {
    let client = TestClient::new().await;
    let asked = client
        .ask(CLIENT, "read:account write:trading:live write:trading:paper")
        .await;
    assert_eq!(asked.query().get("scope"), "read:account write:trading:paper");
}

#[tokio::test]
async fn a_code_works_once_and_only_for_who_asked() {
    let client = TestClient::new().await;
    let code = client.new_code().await;
    let answer = client.take(&code, &"w".repeat(43)).await;
    assert_eq!(answer.json(), json!({ "error": "invalid_grant" }));
    let code = client.new_code().await;
    assert_eq!(client.take(&code, VERIFIER).await.status, 200);
    assert_eq!(client.take(&code, VERIFIER).await.status, 400);
}

#[tokio::test]
async fn the_person_can_say_no() {
    let client = TestClient::new().await;
    let back = client.come_back(("error", "access_denied")).await;
    assert_eq!(back.query().get("error"), "access_denied");
    let invented = client.call("GET", "/oauth/back?state=invented&code=x", &[], "").await;
    assert_eq!(invented.status, 400);
}

#[tokio::test]
async fn only_allowed_calls_are_passed_on() {
    let client = TestClient::new().await;
    assert_eq!(client.call("GET", "/v1/account", &[], "").await.status, 401);
    assert_eq!(client.get("/hello", "Bearer invented").await.status, 401);
    let token = client.sign_in().await;
    let path = "/v1/connection-accounts/abc/positions/BTC%2FUSD";
    let passed = client.get(&format!("{path}?cursor=a%2Fb&limit=5"), &token).await;
    assert_eq!(passed.json(), json!({ "path": path, "query": "cursor=a%2Fb&limit=5" }));
    let before = client.fake.calls.lock().unwrap().len();
    for (method, path) in [
        ("POST", "/v1/connection-accounts/abc/orders"),
        ("POST", "/v1/streaming/sessions/abc"),
        ("DELETE", "/v1/strategies/abc"),
        ("GET", "/v1/%2e%2e/oauth/token"),
        ("GET", "/v1/../oauth/token"),
        ("GET", "/v1//evil"),
    ] {
        let answer = client.call(method, path, &[("authorization", &token)], "").await;
        assert_eq!(answer.status, 403, "{path}");
    }
    assert_eq!(client.fake.calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn a_call_is_sent_once_even_without_an_answer() {
    let client = TestClient::with(&[("GET", "/v1/**"), ("POST", "/v1/accounts/*/orders")]).await;
    let token = client.sign_in().await;
    // The connection is one that was used before: this is where some HTTP clients send a call again.
    assert_eq!(client.get("/v1/account", &token).await.status, 200);
    client.fake.answers.store(false, Ordering::SeqCst);
    let headers = [("authorization", token.as_str()), ("idempotency-key", "one")];
    let answer = client
        .call("POST", "/v1/accounts/abc/orders", &headers, r#"{"symbol":"AAPL"}"#)
        .await;
    assert_eq!((answer.status, &answer.json()["code"]), (504, &json!("no_answer")));
    let sent = client.fake.to("/v1/accounts/abc/orders");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers["idempotency-key"], "one");
    assert_eq!(sent[0].body, r#"{"symbol":"AAPL"}"#);
}

#[tokio::test]
async fn calls_that_come_together_share_one_renewal() {
    let client = TestClient::new().await;
    let token = client.sign_in_for_a_moment().await;
    let call = || client.get("/v1/account", &token);
    let answers = tokio::join!(call(), call(), call(), call(), call());
    let answers = [answers.0, answers.1, answers.2, answers.3, answers.4];
    assert!(answers.iter().all(|answer| answer.status == 200));
    assert_eq!(client.fake.to("/oauth/token").len(), 2);
    assert_eq!(
        client.fake.tokens_seen("/v1/account"),
        HashSet::from(["Bearer access-2".to_owned()])
    );
}

#[tokio::test]
async fn a_renewal_goes_on_when_the_caller_gives_up() {
    let client = TestClient::new().await;
    let token = client.sign_in_for_a_moment().await;
    client.fake.renewals.forget_permits(100);
    let given_up = async {
        while client.fake.to("/oauth/token").len() < 2 {
            tokio::task::yield_now().await;
        }
    };
    let session = client.gate.sessions.lock().unwrap().values().next().unwrap().clone();
    tokio::select! {
        biased;
        () = given_up => {}
        _ = session.access_token() => panic!("the renewal waits"),
    }
    client.fake.renewals.add_permits(1);
    assert_eq!(client.get("/v1/account", &token).await.status, 200);
    assert_eq!(client.fake.to("/oauth/token").len(), 2);
}

#[tokio::test]
async fn a_refresh_token_is_never_sent_twice() {
    let client = TestClient::new().await;
    let token = client.sign_in_for_a_moment().await;
    client.fake.answers.store(false, Ordering::SeqCst);
    assert_eq!(client.get("/v1/account", &token).await.status, 504);
    client.fake.answers.store(true, Ordering::SeqCst);
    assert_eq!(client.get("/v1/account", &token).await.status, 401);
    assert_eq!(client.get("/hello", &token).await.status, 401);
    assert_eq!(client.fake.to("/oauth/token").len(), 2);
}

#[tokio::test]
async fn a_refresh_token_that_was_not_spent_is_kept() {
    let client = TestClient::new().await;
    let token = client.sign_in_for_a_moment().await;
    client.fake.too_many.store(true, Ordering::SeqCst);
    assert_eq!(client.get("/v1/account", &token).await.status, 504);
    client.fake.too_many.store(false, Ordering::SeqCst);
    assert_eq!(client.get("/v1/account", &token).await.status, 200);
}

#[tokio::test]
async fn signing_out_ends_it_at_traderspost_too() {
    let client = TestClient::new().await;
    let token = client.sign_in().await;
    let body = form(&[("token", token.trim_start_matches("Bearer "))]);
    client.call("POST", "/oauth/revoke", &[], &body).await;
    assert!(client.fake.to("/oauth/revoke")[0].body.contains("refresh-1"));
    assert_eq!(client.get("/v1/account", &token).await.status, 401);
}

#[tokio::test]
async fn what_traderspost_refuses_is_refused_here_too() {
    let client = TestClient::new().await;
    let token = client.sign_in().await;
    client.fake.ended.store(true, Ordering::SeqCst);
    for path in ["/hello", "/v1/account"] {
        let answer = client.get(path, &token).await;
        assert_eq!(answer.status, 401, "{path}");
        assert_eq!(answer.headers["content-type"], "application/problem+json", "{path}");
    }
}

#[tokio::test]
async fn it_registers_again_before_traderspost_forgets_it() {
    let client = TestClient::new().await;
    client.sign_in().await;
    client.sign_in().await;
    assert_eq!(client.fake.to("/oauth/register").len(), 1);
    let registered = client.gate.registered.lock().unwrap().clone().unwrap();
    *registered.ends.lock().unwrap() = Instant::now();
    client.sign_in().await;
    client.sign_in().await;
    assert_eq!(client.fake.to("/oauth/register").len(), 2);
}
