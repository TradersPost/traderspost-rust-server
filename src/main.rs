//! The entry: it reads the settings and starts the server. The app itself is in `app.rs`.

mod alerts;
mod app;
mod postgres;

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tracing_subscriber::filter::LevelFilter;
use traderspost_relay::CancellationToken;

use crate::app::Settings;
use crate::postgres::Postgres;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_max_level(LevelFilter::WARN)
        .without_time()
        .with_writer(std::io::stderr)
        .init();
    let Settings {
        host,
        port,
        database,
        mut config,
    } = Settings::from_environment();
    if let Some(address) = database {
        let store = Postgres::open(&address).await;
        config.store = Some(Arc::new(
            store.map_err(|error| format!("the database does not work: {error}"))?,
        ));
    }
    let (relay, web) = app::make(config)?;
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    // No access log: an address of a sign-in has a code in it.
    println!("The server listens on http://{host}:{port}");
    let stop = CancellationToken::new();
    let serving = axum::serve(listener, web).with_graceful_shutdown(stop.clone().cancelled_owned());
    let serving = tokio::spawn(serving.into_future());
    told_to_stop().await?;
    stop.cancel();
    // The calls that are under way get their answer. Your own code stops too, so that another process can go on with it at once.
    let ended = async { tokio::join!(serving, relay.stop()) };
    let _ = tokio::time::timeout(Duration::from_secs(30), ended).await;

    Ok(())
}

async fn told_to_stop() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = terminate.recv() => Ok(()),
            pressed = tokio::signal::ctrl_c() => pressed,
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
