use std::error::Error;

use downfin::{
    config::Config,
    web::{AppState, router},
};
use tokio::{net::TcpListener, signal};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt().with_ansi(false).init();
    let config = Config::from_env()?;
    let listener = TcpListener::bind(config.listen).await?;
    let state = AppState::new(config).await?;
    tracing::info!(address = %listener.local_addr()?, "Downfin ready");
    let worker = state.jobs.clone();
    let web = axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown());
    tokio::select! {
        result = worker.run() => result?,
        result = web => result?,
    }
    Ok(())
}

async fn shutdown() {
    match signal::unix::signal(signal::unix::SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                result = signal::ctrl_c() => if let Err(error) = result { tracing::warn!(%error, "could not listen for Ctrl-C"); },
                _ = terminate.recv() => (),
            }
        }
        Err(error) => {
            tracing::warn!(%error, "could not listen for termination");
            drop(signal::ctrl_c().await);
        }
    }
}
