mod auth;
mod clippings;
mod config;
mod delivery;
mod mail;
mod pages;
mod parser;
#[cfg(test)]
mod tests;
mod web;

use clap::{Parser, Subcommand};
use config::Config;
use sentry::integrations::tracing::ErrorLayer;
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{EnvFilter, prelude::*};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(flatten)]
    config: Config,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web server
    Serve,
    /// Send all active email deliveries of one interval which were not sent yet today
    Deliver { interval: delivery::Interval },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Must be initialised before the async runtime spawns threads
    let dsn = cli.config.sentry_dsn.clone().filter(|dsn| !dsn.is_empty());
    let _sentry = sentry::init((dsn, sentry_options()));
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into()))
        .with(tracing_subscriber::fmt::layer())
        .with(ErrorLayer::new().with_filter(LevelFilter::ERROR))
        .init();

    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run(cli))
}

fn sentry_options() -> sentry::ClientOptions {
    let mut options = sentry::ClientOptions::default();
    options.release = sentry::release_name!();
    options
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let db = PgPoolOptions::new().max_connections(10).connect(&cli.config.database_url).await?;
    sqlx::migrate!().run(&db).await?;
    let mailer = mail::Mailer::from_url(&cli.config.email_url)?;
    let bind = cli.config.bind;
    let app = web::App::new(db, mailer, cli.config);

    match cli.command {
        Command::Serve => {
            let listener = tokio::net::TcpListener::bind(bind).await?;
            tracing::info!("listening on {bind}");
            axum::serve(listener, web::router(app)).with_graceful_shutdown(shutdown()).await?;
        }
        Command::Deliver { interval } => delivery::deliver(&app, interval).await?,
    }
    Ok(())
}

async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
