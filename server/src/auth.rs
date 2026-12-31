//! Accounts, passwords and sessions, compatible with Django 1.11 / allauth: both apps can read each
//! other's password hashes and sessions.

use crate::mail::Mail;
use crate::web::{App, AppError, Ctx, Flash, Level, SESSION_MAX_AGE, local_path, redirect, render};
use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use base64::Engine;
use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use rand::distr::{Alphanumeric, SampleString};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

const PBKDF2_ITERATIONS: u32 = 600_000;
const PASSWORD_MIN_LENGTH: usize = 6;
const RESET_LINK_VALID: i64 = 3 * 24 * 3600;
pub const SESSION_COOKIE: &str = "sessionid";

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct User {
    pub id: i32,
    pub username: String,
    pub email: String,
    pub is_staff: bool,
    password: String,
    last_login: Option<DateTime<Utc>>,
}

const USER_COLUMNS: &str = "id, username, email, is_staff, password, last_login";

async fn user_by_id(app: &App, id: i32) -> sqlx::Result<Option<User>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM auth_user WHERE id = $1 AND is_active"
    )))
    .bind(id)
    .fetch_optional(&app.db)
    .await
}

async fn user_by_email(app: &App, email: &str) -> sqlx::Result<Option<User>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM auth_user WHERE lower(email) = lower($1) AND is_active ORDER BY id LIMIT 1"
    )))
    .bind(email)
    .fetch_optional(&app.db)
    .await
}

// ---------- passwords ----------

/// Hashing is expensive on purpose. Bound how many cores a flood of logins can occupy.
static HASHING: Semaphore = Semaphore::const_new(2);

fn pbkdf2(password: &str, salt: &str, iterations: u32) -> String {
    let mut key = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt.as_bytes(), iterations, &mut key);
    BASE64_STANDARD.encode(key)
}

pub async fn hash_password(password: String) -> anyhow::Result<String> {
    let _permit = HASHING.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || {
        let salt = random_string(22);
        let key = pbkdf2(&password, &salt, PBKDF2_ITERATIONS);
        format!("pbkdf2_sha256${PBKDF2_ITERATIONS}${salt}${key}")
    })
    .await?)
}

pub async fn verify_password(password: String, encoded: String) -> anyhow::Result<bool> {
    let _permit = HASHING.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || {
        let parts: Vec<&str> = encoded.split('$').collect();
        let ["pbkdf2_sha256", iterations, salt, key] = parts[..] else {
            return false;
        };
        let Ok(iterations) = iterations.parse() else {
            return false;
        };
        pbkdf2(&password, salt, iterations).as_bytes().ct_eq(key.as_bytes()).into()
    })
    .await?)
}

fn needs_rehash(encoded: &str) -> bool {
    !encoded.starts_with(&format!("pbkdf2_sha256${PBKDF2_ITERATIONS}$"))
}

fn random_string(length: usize) -> String {
    Alphanumeric.sample_string(&mut rand::rng(), length)
}

// ---------- sessions ----------

#[derive(serde::Serialize, Deserialize)]
struct SessionData {
    #[serde(rename = "_auth_user_id")]
    user_id: String,
    #[serde(rename = "_auth_user_backend")]
    backend: String,
    #[serde(rename = "_auth_user_hash")]
    auth_hash: String,
    #[serde(rename = "_session_expiry")]
    expiry: Option<i64>,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").unwrap();
        hex
    })
}

/// `django.utils.crypto.salted_hmac(salt, value).hexdigest()`
fn salted_hmac(salt: &str, value: &[u8], secret: &str) -> String {
    let key = Sha1::digest([salt.as_bytes(), secret.as_bytes()].concat());
    let mut mac = Hmac::<Sha1>::new_from_slice(&key).expect("any key length works");
    mac.update(value);
    hex(&mac.finalize().into_bytes())
}

fn unsubscribe_signature(user_id: i32, secret: &str) -> String {
    salted_hmac("clipping_manager.unsubscribe", user_id.to_string().as_bytes(), secret)
}

/// For links in mails. The Django app creates the same tokens, so they work in both apps.
pub fn unsubscribe_token(user_id: i32, secret: &str) -> String {
    format!("{user_id}-{}", unsubscribe_signature(user_id, secret))
}

pub fn user_id_of_unsubscribe_token(token: &str, secret: &str) -> Option<i32> {
    let (user_id, signature) = token.split_once('-')?;
    let user_id = user_id.parse().ok()?;
    let expected = unsubscribe_signature(user_id, secret);
    bool::from(expected.as_bytes().ct_eq(signature.as_bytes())).then_some(user_id)
}

/// Part of every session, so changing the password ends all of them
fn session_auth_hash(password_hash: &str, secret: &str) -> String {
    const SALT: &str = "django.contrib.auth.models.AbstractBaseUser.get_session_auth_hash";
    salted_hmac(SALT, password_hash.as_bytes(), secret)
}

const SESSION_SALT: &str = "django.contrib.sessionsSessionStore";

fn encode_session(data: &SessionData, secret: &str) -> anyhow::Result<String> {
    let json = serde_json::to_string(data)?;
    let mac = salted_hmac(SESSION_SALT, json.as_bytes(), secret);
    Ok(BASE64_STANDARD.encode(format!("{mac}:{json}")))
}

fn decode_session(encoded: &str, secret: &str) -> Option<SessionData> {
    let decoded = BASE64_STANDARD.decode(encoded).ok()?;
    let colon = decoded.iter().position(|b| *b == b':')?;
    let (mac, json) = (&decoded[..colon], &decoded[colon + 1..]);
    let expected = salted_hmac(SESSION_SALT, json, secret);
    if !bool::from(expected.as_bytes().ct_eq(mac)) {
        return None;
    }
    serde_json::from_slice(json).ok()
}

pub async fn user_of_session(app: &App, key: &str) -> anyhow::Result<Option<User>> {
    let data: Option<String> = sqlx::query_scalar(
        "SELECT session_data FROM django_session WHERE session_key = $1 AND expire_date > now()",
    )
    .bind(key)
    .fetch_optional(&app.db)
    .await?;
    let Some(session) = data.and_then(|data| decode_session(&data, &app.config.secret_key)) else {
        return Ok(None);
    };
    let Ok(user_id) = session.user_id.parse() else {
        return Ok(None);
    };
    Ok(user_by_id(app, user_id).await?.filter(|user| {
        let expected = session_auth_hash(&user.password, &app.config.secret_key);
        expected.as_bytes().ct_eq(session.auth_hash.as_bytes()).into()
    }))
}

/// Creates a session and returns its cookie
pub async fn log_in(app: &App, user: &User) -> anyhow::Result<Cookie<'static>> {
    let key = random_string(32).to_lowercase();
    let data = SessionData {
        user_id: user.id.to_string(),
        backend: "allauth.account.auth_backends.AuthenticationBackend".into(),
        auth_hash: session_auth_hash(&user.password, &app.config.secret_key),
        expiry: Some(SESSION_MAX_AGE.whole_seconds()),
    };
    sqlx::query("DELETE FROM django_session WHERE expire_date < now()").execute(&app.db).await?;
    sqlx::query(
        "INSERT INTO django_session (session_key, session_data, expire_date) VALUES ($1, $2, $3)",
    )
    .bind(&key)
    .bind(encode_session(&data, &app.config.secret_key)?)
    .bind(Utc::now() + chrono::Duration::seconds(SESSION_MAX_AGE.whole_seconds()))
    .execute(&app.db)
    .await?;
    sqlx::query("UPDATE auth_user SET last_login = now() WHERE id = $1")
        .bind(user.id)
        .execute(&app.db)
        .await?;
    Ok(Cookie::build((SESSION_COOKIE, key))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(app.secure_cookies())
        .max_age(SESSION_MAX_AGE)
        .build())
}

pub fn removal_cookie() -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE, "")).path("/").max_age(Default::default()).build()
}

pub async fn end_session(app: &App, jar: &CookieJar) -> sqlx::Result<()> {
    if let Some(cookie) = jar.get(SESSION_COOKIE) {
        sqlx::query("DELETE FROM django_session WHERE session_key = $1")
            .bind(cookie.value())
            .execute(&app.db)
            .await?;
    }
    Ok(())
}

// ---------- rate limit ----------

/// Counts attempts per key in fixed windows
#[derive(Default)]
pub struct RateLimiter(Mutex<HashMap<String, (u32, Instant)>>);

impl RateLimiter {
    const LIMIT: u32 = 10;
    const WINDOW: Duration = Duration::from_secs(300);

    fn allow(&self, action: &str, email: &str) -> bool {
        let mut attempts = self.0.lock().unwrap();
        attempts.retain(|_, (_, start)| start.elapsed() < Self::WINDOW);
        let key = format!("{action}:{}", email.to_lowercase());
        let (count, _) = attempts.entry(key).or_insert((0, Instant::now()));
        *count += 1;
        *count <= Self::LIMIT
    }

    fn reset(&self, action: &str, email: &str) {
        self.0.lock().unwrap().remove(&format!("{action}:{}", email.to_lowercase()));
    }
}

// ---------- pages ----------

#[derive(Deserialize, Default)]
pub struct Next {
    #[serde(default)]
    next: String,
}

fn after_login(next: &str) -> &str {
    local_path(next).unwrap_or("/en/clippings/")
}

#[derive(Template)]
#[template(path = "account/login.html")]
struct LoginPage<'a> {
    ctx: &'a Ctx,
    email: &'a str,
    next: &'a str,
    error: Option<&'a str>,
}

pub async fn login_page(ctx: Ctx, Query(query): Query<Next>) -> Result<Response, AppError> {
    if ctx.user.is_some() {
        return Ok(redirect(after_login(&query.next)));
    }
    let ctx = ctx.title("Sign In");
    render(&ctx, &LoginPage { ctx: &ctx, email: "", next: &query.next, error: None })
}

#[derive(Deserialize)]
pub struct LoginForm {
    login: String,
    password: String,
    #[serde(default)]
    next: String,
}

pub async fn login(
    State(app): State<App>,
    ctx: Ctx,
    Form(form): Form<LoginForm>,
) -> Result<Response, AppError> {
    let email = form.login.trim();
    let ctx = ctx.title("Sign In");
    let fail =
        |error| render(&ctx, &LoginPage { ctx: &ctx, email, next: &form.next, error: Some(error) });

    if !app.limiter.allow("login", email) {
        return fail("Too many failed login attempts. Try again later.");
    }
    let user = match user_by_email(&app, email).await? {
        Some(user) if verify_password(form.password.clone(), user.password.clone()).await? => user,
        _ => return fail("The e-mail address and/or password you specified are not correct."),
    };
    app.limiter.reset("login", email);
    let user = if needs_rehash(&user.password) {
        set_password(&app, user, form.password.clone()).await?
    } else {
        user
    };
    let cookie = log_in(&app, &user).await?;
    let welcome =
        Flash::new(Level::Success, format!("Successfully signed in as {}.", user.username));
    Ok((CookieJar::new().add(cookie), welcome.redirect(after_login(&form.next))).into_response())
}

async fn set_password(app: &App, mut user: User, password: String) -> anyhow::Result<User> {
    user.password = hash_password(password).await?;
    sqlx::query("UPDATE auth_user SET password = $1 WHERE id = $2")
        .bind(&user.password)
        .bind(user.id)
        .execute(&app.db)
        .await?;
    Ok(user)
}

#[derive(Template)]
#[template(path = "account/signup.html")]
struct SignupPage<'a> {
    ctx: &'a Ctx,
    email: &'a str,
    next: &'a str,
    email_error: Option<&'a str>,
    password_error: Option<&'a str>,
}

pub async fn signup_page(ctx: Ctx, Query(query): Query<Next>) -> Result<Response, AppError> {
    if ctx.user.is_some() {
        return Ok(redirect(after_login(&query.next)));
    }
    let ctx = ctx.title("Sign Up");
    let page = SignupPage {
        ctx: &ctx,
        email: "",
        next: &query.next,
        email_error: None,
        password_error: None,
    };
    render(&ctx, &page)
}

#[derive(Deserialize)]
pub struct SignupForm {
    email: String,
    password1: String,
    #[serde(default)]
    next: String,
}

const EMAIL_TAKEN: &str = "A user is already registered with this e-mail address.";

fn password_error(password: &str) -> Option<&'static str> {
    (password.chars().count() < PASSWORD_MIN_LENGTH)
        .then_some("Password must be a minimum of 6 characters.")
}

pub async fn signup(
    State(app): State<App>,
    ctx: Ctx,
    Form(form): Form<SignupForm>,
) -> Result<Response, AppError> {
    let email = form.email.trim();
    let mut email_error = if email.len() > 254 || email.parse::<lettre::Address>().is_err() {
        Some("Enter a valid email address.")
    } else if email_taken(&app, email).await? {
        Some(EMAIL_TAKEN)
    } else {
        None
    };
    let password_error = password_error(&form.password1);

    if email_error.is_none() && password_error.is_none() {
        let password = hash_password(form.password1.clone()).await?;
        if let Some(user) = create_user(&app, email, &password).await? {
            let cookie = log_in(&app, &user).await?;
            let welcome =
                Flash::new(Level::Success, format!("Successfully signed in as {}.", user.username));
            let response = welcome.redirect(after_login(&form.next));
            return Ok((CookieJar::new().add(cookie), response).into_response());
        }
        email_error = Some(EMAIL_TAKEN);
    }
    let ctx = ctx.title("Sign Up");
    render(&ctx, &SignupPage { ctx: &ctx, email, next: &form.next, email_error, password_error })
}

async fn email_taken(app: &App, email: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth_user WHERE lower(email) = lower($1))
             OR EXISTS (SELECT 1 FROM account_emailaddress WHERE lower(email) = lower($1))",
    )
    .bind(email)
    .fetch_one(&app.db)
    .await
}

/// Returns `None` if the address was registered in the meantime
pub async fn create_user(app: &App, email: &str, password: &str) -> anyhow::Result<Option<User>> {
    let mut tx = app.db.begin().await?;
    // Serialises signups for one address, there is no case-insensitive unique index
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(lower($1)))")
        .bind(email)
        .execute(&mut *tx)
        .await?;
    if email_taken(app, email).await? {
        return Ok(None);
    }

    // The username is only displayed, people sign in with their address
    let (local, _) = email.rsplit_once('@').unwrap_or((email, ""));
    let base: String = local
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || "_+.-".contains(*c))
        .take(100)
        .collect();
    let base = if base.is_empty() { "user".into() } else { base };
    let mut username = base.clone();
    let user: User = loop {
        let user = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO auth_user (password, is_superuser, username, first_name, last_name, email,
                                    is_staff, is_active, date_joined)
             VALUES ($1, false, $2, '', '', $3, false, true, now())
             ON CONFLICT (username) DO NOTHING RETURNING {USER_COLUMNS}"
        )))
        .bind(password)
        .bind(&username)
        .bind(email)
        .fetch_optional(&mut *tx)
        .await?;
        match user {
            Some(user) => break user,
            None => username = format!("{base}{}", rand::random_range(2..1_000_000)),
        }
    };
    sqlx::query(
        r#"INSERT INTO account_emailaddress (email, verified, "primary", user_id)
           VALUES ($1, false, true, $2)"#,
    )
    .bind(email)
    .bind(user.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(user))
}

#[derive(Template)]
#[template(path = "account/logout.html")]
struct LogoutPage<'a> {
    ctx: &'a Ctx,
}

pub async fn logout_page(ctx: Ctx) -> Result<Response, AppError> {
    if ctx.user.is_none() {
        return Ok(redirect("/"));
    }
    let ctx = ctx.title("Sign Out");
    render(&ctx, &LogoutPage { ctx: &ctx })
}

pub async fn logout(State(app): State<App>, jar: CookieJar) -> Result<Response, AppError> {
    end_session(&app, &jar).await?;
    let bye = Flash::new(Level::Success, "You have signed out.");
    Ok((CookieJar::new().add(removal_cookie()), bye.redirect("/")).into_response())
}

// ---------- password reset ----------

/// The signature covers the password hash and the last login, so a link works only once
fn reset_signature(user: &User, issued: i64, secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length works");
    let last_login = user.last_login.map(|at| at.timestamp_micros()).unwrap_or_default();
    mac.update(
        format!("password-reset|{}|{issued}|{last_login}|{}", user.id, user.password).as_bytes(),
    );
    BASE64_URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

pub fn reset_token(user: &User, issued: i64, secret: &str) -> String {
    format!("{}.{issued}.{}", user.id, reset_signature(user, issued, secret))
}

async fn user_of_reset_token(app: &App, token: &str) -> sqlx::Result<Option<User>> {
    let parts: Vec<&str> = token.split('.').collect();
    let [id, issued, signature] = parts[..] else { return Ok(None) };
    let (Ok(id), Ok(issued)) = (id.parse(), issued.parse::<i64>()) else { return Ok(None) };
    if !(0..RESET_LINK_VALID).contains(&Utc::now().timestamp().saturating_sub(issued)) {
        return Ok(None);
    }
    Ok(user_by_id(app, id).await?.filter(|user| {
        let expected = reset_signature(user, issued, &app.config.secret_key);
        expected.as_bytes().ct_eq(signature.as_bytes()).into()
    }))
}

#[derive(Template)]
#[template(path = "account/password_reset.html")]
struct ResetPage<'a> {
    ctx: &'a Ctx,
    sent: bool,
}

pub async fn reset_page(ctx: Ctx) -> Result<Response, AppError> {
    let ctx = ctx.title("Password Reset");
    render(&ctx, &ResetPage { ctx: &ctx, sent: false })
}

pub async fn reset_sent_page(ctx: Ctx) -> Result<Response, AppError> {
    let ctx = ctx.title("Password Reset");
    render(&ctx, &ResetPage { ctx: &ctx, sent: true })
}

#[derive(Deserialize)]
pub struct ResetForm {
    email: String,
}

#[derive(Template)]
#[template(path = "account/password_reset_mail.txt")]
struct ResetMail<'a> {
    url: &'a str,
}

pub async fn request_reset(
    State(app): State<App>,
    Form(form): Form<ResetForm>,
) -> Result<Response, AppError> {
    let email = form.email.trim();
    if app.limiter.allow("reset", email)
        && let Some(user) = user_by_email(&app, email).await?
    {
        let token = reset_token(&user, Utc::now().timestamp(), &app.config.secret_key);
        let url = format!("{}/accounts/password/reset/key/{token}/", app.config.site_url);
        let mail = Mail {
            to: user.email,
            subject: "Password Reset E-mail".into(),
            text: ResetMail { url: &url }.render()?,
            ..Default::default()
        };
        app.mailer.send(mail).await?;
    }
    // Same answer whether or not the address is known
    Ok(redirect("/accounts/password/reset/done/"))
}

#[derive(Template)]
#[template(path = "account/password_change.html")]
struct ChangePage<'a> {
    ctx: &'a Ctx,
    state: ChangeState,
    error: Option<&'a str>,
}

#[derive(PartialEq)]
enum ChangeState {
    Form,
    BadToken,
    Done,
}

pub async fn change_page(
    State(app): State<App>,
    ctx: Ctx,
    Path(token): Path<String>,
) -> Result<Response, AppError> {
    let state = match user_of_reset_token(&app, &token).await? {
        Some(_) => ChangeState::Form,
        None => ChangeState::BadToken,
    };
    let ctx = ctx.title("Change Password");
    render(&ctx, &ChangePage { ctx: &ctx, state, error: None })
}

#[derive(Deserialize)]
pub struct ChangeForm {
    password1: String,
    password2: String,
}

pub async fn change_password(
    State(app): State<App>,
    ctx: Ctx,
    Path(token): Path<String>,
    Form(form): Form<ChangeForm>,
) -> Result<Response, AppError> {
    let ctx = ctx.title("Change Password");
    let Some(user) = user_of_reset_token(&app, &token).await? else {
        return render(&ctx, &ChangePage { ctx: &ctx, state: ChangeState::BadToken, error: None });
    };
    let error = if form.password1 != form.password2 {
        Some("You must type the same password each time.")
    } else {
        password_error(&form.password1)
    };
    if error.is_some() {
        return render(&ctx, &ChangePage { ctx: &ctx, state: ChangeState::Form, error });
    }
    app.limiter.reset("login", &user.email);
    set_password(&app, user, form.password1).await?;
    Ok(redirect("/accounts/password/reset/key/done/"))
}

pub async fn changed_page(ctx: Ctx) -> Result<Response, AppError> {
    let ctx = ctx.title("Change Password");
    render(&ctx, &ChangePage { ctx: &ctx, state: ChangeState::Done, error: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verifies_django_password_hashes() {
        // django.contrib.auth.hashers.make_password('lètmein', 'seasalt', 'pbkdf2_sha256'), 1.11 test suite
        let encoded = "pbkdf2_sha256$36000$seasalt$mEUPPFJkT/xtwDU8rB7Q+puHRZnR07WRjerTkt/3HI0=";
        assert!(verify_password("lètmein".into(), encoded.into()).await.unwrap());
        assert!(!verify_password("letmein".into(), encoded.into()).await.unwrap());
        assert!(!verify_password(String::new(), "!unusable".into()).await.unwrap());
        assert!(needs_rehash(encoded));
    }

    #[test]
    fn session_round_trip_rejects_tampering() {
        let data = SessionData {
            user_id: "7".into(),
            backend: "b".into(),
            auth_hash: "h".into(),
            expiry: None,
        };
        let encoded = encode_session(&data, "secret").unwrap();
        assert_eq!(decode_session(&encoded, "secret").unwrap().user_id, "7");
        assert!(decode_session(&encoded, "other").is_none());
        assert!(decode_session("garbage", "secret").is_none());
    }
}
