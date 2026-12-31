//! Router, middleware and what all pages share: context, flash messages, errors.

use crate::auth::{self, RateLimiter, User};
use crate::config::Config;
use crate::mail::Mailer;
use crate::{clippings, delivery, pages};
use askama::Template;
use axum::extract::{DefaultBodyLimit, FromRequestParts, OriginalUri, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, middleware};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::convert::Infallible;
use std::ops::Deref;
use std::sync::Arc;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

/// 24 weeks
pub const SESSION_MAX_AGE: time::Duration = time::Duration::weeks(24);
const FLASH_COOKIE: &str = "flash";
/// Real "My Clippings.txt" uploads go up to 45 MB
const UPLOAD_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct App(Arc<Inner>);

pub struct Inner {
    pub db: PgPool,
    pub mailer: Mailer,
    pub config: Config,
    pub limiter: RateLimiter,
}

impl Deref for App {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl App {
    pub fn new(db: PgPool, mailer: Mailer, mut config: Config) -> Self {
        config.site_url.truncate(config.site_url.trim_end_matches('/').len());
        // An empty variable is parsed as one empty address
        config.email_delivery_allowlist.retain(|email| !email.trim().is_empty());
        Self(Arc::new(Inner { db, mailer, config, limiter: RateLimiter::default() }))
    }

    pub fn secure_cookies(&self) -> bool {
        self.config.site_url.starts_with("https://")
    }
}

pub fn router(app: App) -> Router {
    let uploads = Router::new()
        .route("/en/clippings/upload/", get(clippings::upload_page).post(clippings::upload))
        .route(
            "/en/clippings/upload-plaintext/",
            get(clippings::plaintext_page).post(clippings::upload_plaintext),
        )
        .layer(DefaultBodyLimit::max(UPLOAD_LIMIT));

    let clippings = Router::new()
        .route("/en/clippings/", get(clippings::dashboard))
        .route("/en/clippings/browse/", get(clippings::browse))
        .route("/en/clippings/delete-clipping/", post(clippings::delete))
        .route("/en/clippings/export/", get(clippings::export))
        .route("/en/clippings/books/", get(clippings::books))
        .route("/en/clippings/statistics/", get(clippings::statistics))
        .route("/en/clippings/random/", get(clippings::random))
        .route("/en/clippings/random-fullscreen/", get(clippings::random_fullscreen))
        .route("/en/clippings/delete-account/", post(clippings::delete_account))
        .route(
            "/en/clippings/email-delivery/",
            get(delivery::settings_page).post(delivery::save_settings),
        )
        .route("/en/clippings/admin-statistics/", get(clippings::admin_statistics))
        .route(
            "/en/clippings/admin-donation/",
            get(delivery::donation_page).post(delivery::save_donation),
        )
        .merge(uploads);

    let accounts = Router::new()
        .route("/accounts/login/", get(auth::login_page).post(auth::login))
        .route("/accounts/signup/", get(auth::signup_page).post(auth::signup))
        .route("/accounts/logout/", get(auth::logout_page).post(auth::logout))
        .route("/accounts/password/reset/", get(auth::reset_page).post(auth::request_reset))
        .route("/accounts/password/reset/done/", get(auth::reset_sent_page))
        .route("/accounts/password/reset/key/done/", get(auth::changed_page))
        .route(
            "/accounts/password/reset/key/{token}/",
            get(auth::change_page).post(auth::change_password),
        );

    Router::new()
        .route("/", get(|| async { redirect("/en/") }))
        .route("/en/", get(pages::home))
        .route("/en/contact/", get(pages::contact))
        .route("/en/support/", get(pages::support))
        .route("/en/privacy-policy/", get(pages::privacy_policy))
        .route("/robots.txt", get(pages::robots))
        .route("/sitemap.xml", get(pages::sitemap))
        .route("/unsubscribe/{token}/", get(delivery::unsubscribe_page).post(delivery::unsubscribe))
        .merge(clippings)
        .merge(accounts)
        .fallback(not_found)
        .layer(from_fn_with_state(app.clone(), load_user))
        .layer(middleware::from_fn(reject_cross_origin))
        .route("/static/{*path}", get(static_file))
        .route("/healthz", get(healthz))
        .layer(header_layer(header::X_FRAME_OPTIONS, "SAMEORIGIN"))
        .layer(header_layer(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(header_layer(header::REFERRER_POLICY, "same-origin"))
        .layer(TraceLayer::new_for_http())
        .with_state(app)
}

fn header_layer(
    name: header::HeaderName,
    value: &'static str,
) -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value))
}

async fn healthz(State(app): State<App>) -> Result<&'static str, AppError> {
    sqlx::query("SELECT 1").execute(&app.db).await?;
    Ok("ok")
}

#[derive(rust_embed::RustEmbed)]
#[folder = "static/"]
struct Static;

async fn static_file(Path(path): Path<String>, headers: HeaderMap) -> Response {
    let Some(file) = Static::get(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = format!("\"{}\"", BASE64_URL_SAFE_NO_PAD.encode(file.metadata.sha256_hash()));
    let caching = [(header::CACHE_CONTROL, "public, max-age=3600"), (header::ETAG, &etag)];
    if headers.get(header::IF_NONE_MATCH).is_some_and(|value| value.as_bytes() == etag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, caching).into_response();
    }
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    (caching, [(header::CONTENT_TYPE, mime.as_ref())], file.data).into_response()
}

// ---------- middleware ----------

async fn load_user(
    State(app): State<App>,
    jar: CookieJar,
    mut request: Request,
    next: Next,
) -> Result<Response, AppError> {
    if let Some(cookie) = jar.get(auth::SESSION_COOKIE)
        && let Some(user) = auth::user_of_session(&app, cookie.value()).await?
    {
        request.extensions_mut().insert(user);
    }
    let mut response = next.run(request).await;
    // Every page depends on who is signed in
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("private, no-cache"));
    Ok(response)
}

/// CSRF protection without tokens: browsers say where an unsafe request comes from. Requests with
/// neither header aren't sent by browsers, so there are no ambient cookies to abuse.
async fn reject_cross_origin(request: Request, next: Next) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        || is_same_origin(request.headers())
    {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, "Cross-origin request rejected").into_response()
    }
}

fn is_same_origin(headers: &HeaderMap) -> bool {
    let value = |name| headers.get(name).map(|value| value.to_str().unwrap_or("invalid"));
    if let Some(site) = value(header::HeaderName::from_static("sec-fetch-site")) {
        return matches!(site, "same-origin" | "none");
    }
    match value(header::ORIGIN) {
        Some(origin) => origin.split_once("://").map(|(_, host)| host) == value(header::HOST),
        None => true,
    }
}

// ---------- signed-in user ----------

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        parts.extensions.get::<User>().cloned().ok_or_else(|| {
            let uri = parts.extensions.get::<OriginalUri>().map_or(&parts.uri, |uri| &uri.0);
            redirect(&login_url(uri))
        })
    }
}

fn login_url(uri: &Uri) -> String {
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.');
    let target = uri.path_and_query().map_or("/", |target| target.as_str());
    format!("/accounts/login/?next={}", utf8_percent_encode(target, KEEP))
}

/// A signed-in user with access to the admin pages
pub struct Staff;

impl<S: Send + Sync> FromRequestParts<S> for Staff {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        if User::from_request_parts(parts, state).await?.is_staff {
            Ok(Self)
        } else {
            Err((StatusCode::FORBIDDEN, "Staff only").into_response())
        }
    }
}

// ---------- flash messages ----------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum Level {
    Success,
    Warning,
    Error,
}

/// A message for the next page, kept in a cookie
#[derive(Serialize, Deserialize, Clone)]
pub struct Flash {
    level: Level,
    pub text: String,
}

impl Flash {
    pub fn new(level: Level, text: impl Into<String>) -> Self {
        Self { level, text: text.into() }
    }

    pub fn class(&self) -> &'static str {
        match self.level {
            Level::Success => "alert-success",
            Level::Warning => "alert-warning",
            Level::Error => "alert-danger",
        }
    }

    pub fn redirect(&self, to: &str) -> Response {
        let json = serde_json::to_vec(self).expect("serialisable");
        let cookie = Cookie::build((FLASH_COOKIE, BASE64_URL_SAFE_NO_PAD.encode(json)))
            .path("/")
            .http_only(true)
            .same_site(SameSite::Lax);
        (CookieJar::new().add(cookie), redirect(to)).into_response()
    }

    fn from_cookies(jar: &CookieJar) -> Option<Self> {
        let json = BASE64_URL_SAFE_NO_PAD.decode(jar.get(FLASH_COOKIE)?.value()).ok()?;
        serde_json::from_slice(&json).ok()
    }
}

// ---------- pages ----------

#[derive(Clone, Copy, PartialEq)]
pub enum Nav {
    None,
    Home,
    Dashboard,
    Browse,
    Contact,
    Support,
}

/// What the base template needs
pub struct Ctx {
    pub title: &'static str,
    pub nav: Nav,
    pub user: Option<User>,
    pub flash: Option<Flash>,
}

impl Ctx {
    pub fn title(mut self, title: &'static str) -> Self {
        self.title = title;
        self
    }

    pub fn nav(mut self, nav: Nav) -> Self {
        self.nav = nav;
        self
    }

    pub fn is_active(&self, nav: Nav) -> bool {
        self.nav == nav
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Ctx {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self {
            title: "",
            nav: Nav::None,
            user: parts.extensions.get().cloned(),
            flash: Flash::from_cookies(&CookieJar::from_headers(&parts.headers)),
        })
    }
}

pub fn render(ctx: &Ctx, page: &impl Template) -> Result<Response, AppError> {
    let html = Html(page.render()?);
    if ctx.flash.is_none() {
        return Ok(html.into_response());
    }
    let shown = Cookie::build((FLASH_COOKIE, "")).path("/").max_age(time::Duration::ZERO);
    Ok((CookieJar::new().add(shown), html).into_response())
}

pub fn redirect(to: &str) -> Response {
    match HeaderValue::from_str(to) {
        Ok(location) => (StatusCode::FOUND, [(header::LOCATION, location)]).into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

/// `target` if it is a path on this site. Browsers treat "//host" and "/\\host" as other sites.
pub fn local_path(target: &str) -> Option<&str> {
    let local = target.starts_with('/')
        && !target.starts_with("//")
        && !target.contains(|c: char| c == '\\' || c.is_control());
    local.then_some(target)
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage<'a> {
    ctx: &'a Ctx,
    text: &'a str,
}

/// Like Django's APPEND_SLASH: the documented new tab URL comes without a trailing slash
async fn not_found(ctx: Ctx, method: Method, uri: Uri) -> Response {
    let path = uri.path();
    if method == Method::GET && !path.ends_with('/') && local_path(path).is_some() {
        let query = uri.query().map(|query| format!("?{query}")).unwrap_or_default();
        let location = format!("{path}/{query}");
        return (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, location)]).into_response();
    }
    error_page(ctx, StatusCode::NOT_FOUND, "Not Found")
}

pub fn error_page(ctx: Ctx, status: StatusCode, title: &'static str) -> Response {
    let ctx = ctx.title(title);
    let text = match status {
        StatusCode::NOT_FOUND => "The requested resource was not found on this server.",
        _ => "Something went wrong. Please try again later.",
    };
    match render(&ctx, &ErrorPage { ctx: &ctx, text }) {
        Ok(page) => (status, page).into_response(),
        Err(_) => (status, text).into_response(),
    }
}

pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!("{:#}", self.0);
        let ctx = Ctx { title: "", nav: Nav::None, user: None, flash: None };
        error_page(ctx, StatusCode::INTERNAL_SERVER_ERROR, "Server Error")
    }
}
