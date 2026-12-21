use anyhow::Result;
use axum::serve;
use njalla_webhook::{
    webhook::{handlers::WebhookHandler, routes},
    Config, NjallaClient,
};
use std::sync::Arc;
use tokio::{net::TcpListener, signal};
use tracing_subscriber::{
    filter::{filter_fn, FilterExt},
    fmt,
    prelude::*,
    EnvFilter,
};

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    tracing_subscriber::registry()
        .with(
            fmt::layer().with_filter(
                EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| EnvFilter::new("info"))
                    .and(filter_fn(|metadata| {
                        metadata.target().starts_with("njalla_webhook::")
                    })),
            ),
        )
        .init();

    let client = NjallaClient::from_config(&config)?;
    let webhook = TcpListener::bind(config.webhook_addr).await?;
    let health = match config.health_addr {
        Some(addr) => Some(TcpListener::bind(addr).await?),
        None => None,
    };
    let probes = health
        .as_ref()
        .map(|_| routes::health_routes(client.clone()));
    let handler = Arc::new(WebhookHandler::new(client, config));
    let app = routes::webhook_routes(handler.clone());
    let (shutdown, stopped) = tokio::sync::watch::channel(false);
    let wait = |mut stopped: tokio::sync::watch::Receiver<bool>| async move {
        let _ = stopped.wait_for(|stopped| *stopped).await;
    };

    #[cfg(unix)]
    let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    let stop = async move {
        #[cfg(unix)]
        tokio::select! {
            result = signal::ctrl_c() => { result?; }
            _ = terminate.recv() => {}
        }
        #[cfg(not(unix))]
        signal::ctrl_c().await?;
        let _ = shutdown.send(true);
        Ok::<(), std::io::Error>(())
    };

    tracing::info!(target: "njalla_webhook::server", "Webhook listener ready");
    tokio::try_join!(
        stop,
        async {
            serve(webhook, app)
                .with_graceful_shutdown(wait(stopped.clone()))
                .await
        },
        async {
            if let Some((health, probes)) = health.zip(probes) {
                serve(health, probes)
                    .with_graceful_shutdown(wait(stopped.clone()))
                    .await?;
            }
            Ok(())
        },
    )?;
    handler.wait_for_reconciliation().await;
    Ok(())
}
