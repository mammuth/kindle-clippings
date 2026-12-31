use std::net::SocketAddr;

#[derive(clap::Args, Clone)]
pub struct Config {
    #[arg(long, env, hide_env_values = true)]
    pub database_url: String,

    /// Django's SECRET_KEY. Keeping the old value keeps existing logins valid.
    #[arg(long, env, hide_env_values = true)]
    pub secret_key: String,

    /// smtp://user:password@host:587/?tls=True, or `console:` to only log mails
    #[arg(long, env, hide_env_values = true)]
    pub email_url: String,

    /// Public origin, used for links in mails and the Secure cookie flag
    #[arg(long, env, default_value = "https://reading-notes.com")]
    pub site_url: String,

    #[arg(long, env, default_value = "0.0.0.0:8080")]
    pub bind: SocketAddr,

    /// Staging guard: if set, highlights are only delivered to these addresses
    #[arg(long, env, value_delimiter = ',')]
    pub email_delivery_allowlist: Vec<String>,

    /// Seconds between two highlight mails, to not send them all in one burst
    #[arg(long, env, default_value_t = 3)]
    pub email_delivery_pause: u64,

    #[arg(long, env, hide_env_values = true)]
    pub sentry_dsn: Option<String>,
}
