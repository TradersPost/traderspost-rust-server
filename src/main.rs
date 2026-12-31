mod app;
mod gate;

use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (host, port) = (app::setting("HOST", "127.0.0.1"), app::port());
    let server = app::make(app::from_environment()?);
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    // The only line it prints: an address of a sign-in has a code in it.
    println!("The server listens on http://{host}:{port}");
    axum::serve(listener, server)
        .with_graceful_shutdown(told_to_stop())
        .await?;

    Ok(())
}

/// Calls that are under way are finished first.
async fn told_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
