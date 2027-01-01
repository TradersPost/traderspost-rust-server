use std::env;
use std::sync::Arc;

use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use traderspost::oauth::Scope;
use traderspost::streaming::{Endpoint, Message, Subscription};
use traderspost_relay::{
    Allow, CancellationToken, Change, Changes, Config, ConfigError, OwnCode, Person, Refused, Relay, async_trait,
};

use crate::alerts::{Alerts, notify};

/// What the client may call: it can read everything, and open the live data. Anything else is refused, orders too. Add what your app needs, one line
/// each, such as `("POST", "/v1/connection-accounts/*/orders")`. `*` is one part of an address, and `**` at the end is one part or more.
const ALLOWED: &[(&str, &str)] = &[("GET", "/v1/**"), ("POST", "/v1/streaming/sessions")];

/// What the client may ask for. Trading with real money is not in it.
const SCOPES: &[Scope] = &[
    Scope::ReadAccount,
    Scope::ReadTrading,
    Scope::WriteTradingPaper,
    Scope::StreamMarket,
    Scope::StreamTrading,
];

/// Your own code. Your server starts here.
#[derive(Default)]
struct App {
    alerts: Alerts,
}

#[async_trait]
impl OwnCode for App {
    /// Called when your code begins for a person: when their app opens live data, or with `ALWAYS_ON` as soon as they signed in and after each restart.
    /// What it subscribes to goes on until they close the app, or with `ALWAYS_ON` for as long as they are signed in.
    async fn start(&self, who: &Person) {
        who.subscribe(Endpoint::Trading, Subscription::orders_and_positions());
        // Prices for a strategy of your own come the same way, from the data of TradersPost or of a broker account:
        //
        //     let bars = Subscription::bars(["AAPL"], BarTimeframe::Variant1m).sources(["traderspost"]);
        //     who.subscribe(Endpoint::Market, bars);
    }

    /// Gets all of it, in order: orders, positions and prices. `who.client()` is the SDK for the person. It must not block.
    async fn happened(&self, who: &Person, message: Message, _stop: &CancellationToken) {
        for alert in self.alerts.of(who.account_id(), &message) {
            notify(who, &alert).await;
        }
    }
}

#[async_trait]
impl Changes for App {
    /// Called before the client changes something, such as an order. Refuse it with a `Refused`, or change its `body`.
    async fn before(&self, _change: &mut Change) -> Result<(), Refused> {
        Ok(())
    }
}

/// A call of your own.
async fn hello(who: Person) -> Json<Value> {
    Json(json!({ "hello": who.name() }))
}

pub fn make(mut config: Config) -> Result<(Relay, Router), ConfigError> {
    let app = Arc::new(App::default());
    config.name = "traderspost-rust-server".to_owned();
    config.allowed = ALLOWED
        .iter()
        .map(|(method, path)| Allow::new(*method, *path))
        .collect();
    config.scopes = SCOPES.to_vec();
    config.own_code = Some(app.clone());
    config.changes = Some(app);
    let relay = Relay::new(config)?;
    let web = relay.router(Router::new().route("/hello", get(hello)));

    Ok((relay, web))
}

/// Where a sign-in may go back to: the client of this app, in a browser on this computer and on a phone.
const CLIENT_ADDRESSES: [&str; 3] = [
    "http://localhost/",
    "http://127.0.0.1/",
    // The `scheme` in the app.json of the client.
    "com.example.traderspostrustserver://signed-in",
];

pub struct Settings {
    pub host: String,
    pub port: String,
    /// Without one sign-ins are in memory, and gone when the server stops.
    pub database: Option<String>,
    pub config: Config,
}

impl Settings {
    pub fn from_environment() -> Self {
        // With --demo it talks to the pretend TradersPost server that `npm run demo` of the client starts.
        let demo = env::args().any(|argument| argument == "--demo");
        let api = if demo {
            "http://127.0.0.1:8898"
        } else {
            "https://api.traderspost.io"
        };
        let port = setting("PORT").unwrap_or_else(|| "8000".to_owned());
        let addresses = setting("CLIENT_ADDRESSES").unwrap_or_else(|| CLIENT_ADDRESSES.join(" "));
        let config = Config {
            api: setting("TRADERSPOST_BASE_URL").unwrap_or_else(|| api.to_owned()),
            address: setting("ADDRESS").unwrap_or_else(|| format!("http://127.0.0.1:{port}")),
            client_addresses: addresses.split_whitespace().map(str::to_owned).collect(),
            secret: setting("SECRET").unwrap_or_default(),
            always_on: setting("ALWAYS_ON").is_some_and(|value| value == "true"),
            ..Config::default()
        };

        Settings {
            host: setting("HOST").unwrap_or_else(|| "127.0.0.1".to_owned()),
            port,
            database: setting("DATABASE_URL"),
            config,
        }
    }
}

fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}
