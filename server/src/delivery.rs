//! Highlights by mail: settings, the donation request shown in the mails, and sending them

use crate::auth::{self, User};
use crate::clippings::{Clipping, dashboard_ctx, random_clippings};
use crate::mail::Mail;
use crate::web::{App, AppError, Ctx, Flash, Level, Staff, error_page, render};
use anyhow::bail;
use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Days, Months, Utc};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;

const SETTINGS: &str = "/en/clippings/email-delivery/";
const DONATION: &str = "/en/clippings/admin-donation/";
const MAX_HIGHLIGHTS_PER_MAIL: i16 = 50;

#[derive(clap::ValueEnum, Clone, Copy)]
pub enum Interval {
    Daily = 1,
    Biweekly = 2,
    Weekly = 3,
}

// ---------- settings ----------

#[derive(sqlx::FromRow)]
struct Settings {
    active: bool,
    interval: i16,
    number_of_highlights: i16,
}

#[derive(sqlx::FromRow)]
struct BookSetting {
    id: i32,
    title: String,
    include_in_email: bool,
}

#[derive(Template)]
#[template(path = "delivery/settings.html")]
struct SettingsPage<'a> {
    ctx: &'a Ctx,
    settings: Settings,
    max_highlights: i16,
    books: Vec<BookSetting>,
}

pub async fn settings_page(
    State(app): State<App>,
    user: User,
    ctx: Ctx,
) -> Result<Response, AppError> {
    // Visiting this page signs up for daily mails, as before
    sqlx::query(
        "INSERT INTO clipping_manager_emaildelivery (user_id, active, interval, number_of_highlights)
         VALUES ($1, true, 1, 1) ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(user.id)
    .execute(&app.db)
    .await?;
    let mut settings: Settings = sqlx::query_as(
        "SELECT active, interval, number_of_highlights FROM clipping_manager_emaildelivery WHERE user_id = $1",
    )
    .bind(user.id)
    .fetch_one(&app.db)
    .await?;
    // Older settings can be higher. The browser would refuse to submit the form with them.
    settings.number_of_highlights = settings.number_of_highlights.min(MAX_HIGHLIGHTS_PER_MAIL);
    let books = sqlx::query_as(
        "SELECT id, title, include_in_email FROM clipping_manager_book
         WHERE user_id = $1 ORDER BY include_in_email DESC, title",
    )
    .bind(user.id)
    .fetch_all(&app.db)
    .await?;
    let ctx = dashboard_ctx(ctx);
    render(
        &ctx,
        &SettingsPage { ctx: &ctx, settings, max_highlights: MAX_HIGHLIGHTS_PER_MAIL, books },
    )
}

pub async fn save_settings(
    State(app): State<App>,
    user: User,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, AppError> {
    if form.contains_key("save_book_settings") {
        let included: Vec<i32> =
            form.keys().filter_map(|name| name.strip_prefix("book_")?.parse().ok()).collect();
        sqlx::query(
            "UPDATE clipping_manager_book SET include_in_email = (id = ANY($2)) WHERE user_id = $1",
        )
        .bind(user.id)
        .bind(included)
        .execute(&app.db)
        .await?;
        return Ok(Flash::new(Level::Success, "Updated book email settings!").redirect(SETTINGS));
    }

    let number = |name| form.get(name).and_then(|value| value.trim().parse::<i16>().ok());
    let (Some(interval @ 1..=3), Some(highlights @ 0..=MAX_HIGHLIGHTS_PER_MAIL)) =
        (number("interval"), number("number_of_highlights"))
    else {
        let text = format!(
            "Please choose an interval and a number of highlights up to {MAX_HIGHLIGHTS_PER_MAIL}."
        );
        return Ok(Flash::new(Level::Error, text).redirect(SETTINGS));
    };
    sqlx::query(
        "INSERT INTO clipping_manager_emaildelivery (user_id, active, interval, number_of_highlights)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (user_id) DO UPDATE SET active = $2, interval = $3, number_of_highlights = $4",
    )
    .bind(user.id)
    .bind(form.contains_key("active"))
    .bind(interval)
    .bind(highlights)
    .execute(&app.db)
    .await?;
    Ok(Flash::new(Level::Success, "Updated your email delivery settings!").redirect(SETTINGS))
}

// ---------- unsubscribe links ----------

#[derive(Template)]
#[template(path = "delivery/unsubscribe.html")]
struct UnsubscribePage<'a> {
    ctx: &'a Ctx,
    done: bool,
}

/// Only asks, because mail scanners open links
pub async fn unsubscribe_page(
    State(app): State<App>,
    Path(token): Path<String>,
    ctx: Ctx,
) -> Result<Response, AppError> {
    if auth::user_id_of_unsubscribe_token(&token, &app.config.secret_key).is_none() {
        return Ok(error_page(ctx, StatusCode::NOT_FOUND, "Not Found"));
    }
    let ctx = ctx.title("Unsubscribe");
    render(&ctx, &UnsubscribePage { ctx: &ctx, done: false })
}

/// Also called by mail providers, without a session (RFC 8058)
pub async fn unsubscribe(
    State(app): State<App>,
    Path(token): Path<String>,
    ctx: Ctx,
) -> Result<Response, AppError> {
    let Some(user_id) = auth::user_id_of_unsubscribe_token(&token, &app.config.secret_key) else {
        return Ok(error_page(ctx, StatusCode::NOT_FOUND, "Not Found"));
    };
    sqlx::query("UPDATE clipping_manager_emaildelivery SET active = false WHERE user_id = $1")
        .bind(user_id)
        .execute(&app.db)
        .await?;
    let ctx = ctx.title("Unsubscribed");
    render(&ctx, &UnsubscribePage { ctx: &ctx, done: true })
}

// ---------- donation request ----------

#[derive(sqlx::FromRow, Default)]
struct Donation {
    email_content: String,
    request_frequency: String,
    goal_amount: String,
    progress_percentage: i16,
    show_above_percentage: i16,
}

impl Donation {
    const FREQUENCIES: [(&str, &str); 4] = [
        ("never", "Never"),
        ("every_email", "Every email"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ];

    async fn load(app: &App) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(
            "SELECT email_content, request_frequency, goal_amount, progress_percentage, show_above_percentage
             FROM clipping_manager_donationconfig WHERE id = 1",
        )
        .fetch_optional(&app.db)
        .await
    }

    fn is_due(&self, last_sent: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        match (self.request_frequency.as_str(), last_sent) {
            ("every_email", _) | ("weekly" | "monthly", None) => true,
            ("weekly", Some(last)) => now >= last + Days::new(7),
            // The same day next month, or its last day if that is shorter
            ("monthly", Some(last)) => now >= last + Months::new(1),
            _ => false,
        }
    }
}

#[derive(Template)]
#[template(path = "delivery/donation.html")]
struct DonationPage<'a> {
    ctx: &'a Ctx,
    donation: Donation,
    frequencies: [(&'a str, &'a str); 4],
}

pub async fn donation_page(
    _: Staff,
    State(app): State<App>,
    ctx: Ctx,
) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    let donation = Donation::load(&app).await?.unwrap_or_default();
    render(&ctx, &DonationPage { ctx: &ctx, donation, frequencies: Donation::FREQUENCIES })
}

#[derive(Deserialize)]
pub struct DonationForm {
    email_content: String,
    request_frequency: String,
    goal_amount: String,
    progress_percentage: i16,
    show_above_percentage: i16,
}

pub async fn save_donation(
    _: Staff,
    State(app): State<App>,
    Form(form): Form<DonationForm>,
) -> Result<Response, AppError> {
    if !Donation::FREQUENCIES.iter().any(|(value, _)| *value == form.request_frequency) {
        return Ok(Flash::new(Level::Error, "Unknown frequency").redirect(DONATION));
    }
    sqlx::query(
        "INSERT INTO clipping_manager_donationconfig
             (id, email_content, request_frequency, goal_amount, progress_percentage, show_above_percentage)
         VALUES (1, $1, $2, $3, $4, $5)
         ON CONFLICT (id) DO UPDATE SET email_content = $1, request_frequency = $2,
                                        goal_amount = $3, progress_percentage = $4,
                                        show_above_percentage = $5",
    )
    .bind(form.email_content)
    .bind(form.request_frequency)
    .bind(form.goal_amount.chars().take(100).collect::<String>())
    .bind(form.progress_percentage.clamp(0, 100))
    .bind(form.show_above_percentage.clamp(0, 100))
    .execute(&app.db)
    .await?;
    Ok(Flash::new(Level::Success, "Updated the donation configuration").redirect(DONATION))
}

// ---------- sending ----------

#[derive(Template)]
#[template(path = "delivery/mail.html")]
struct HighlightsMail<'a> {
    clippings: &'a [Clipping],
    donation: Option<&'a Donation>,
    donation_above: bool,
    unsubscribe_url: &'a str,
}

#[derive(Template)]
#[template(path = "delivery/mail.txt")]
struct HighlightsMailText<'a> {
    clippings: &'a [Clipping],
    donation: Option<&'a Donation>,
    donation_above: bool,
    unsubscribe_url: &'a str,
}

#[derive(sqlx::FromRow)]
struct Delivery {
    id: i32,
    user_id: i32,
    email: String,
    number_of_highlights: i16,
    donation_request_last_sent_at: Option<DateTime<Utc>>,
}

/// Can run several times a day: everyone gets at most one mail per day (UTC), and the next run
/// retries what failed.
pub async fn deliver(app: &App, interval: Interval) -> anyhow::Result<()> {
    // Also released when the process dies. Keeps overlapping runs from sending everything twice.
    let mut lock = app.db.acquire().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtext('deliver'))")
        .fetch_one(&mut *lock)
        .await?;
    if !locked {
        bail!("another delivery is running");
    }

    let deliveries: Vec<Delivery> = sqlx::query_as(
        "SELECT d.id, d.user_id, u.email, d.number_of_highlights, d.donation_request_last_sent_at
         FROM clipping_manager_emaildelivery d JOIN auth_user u ON u.id = d.user_id
         WHERE d.active AND d.interval = $1 AND u.email <> ''
           AND (d.last_delivery IS NULL
                OR (d.last_delivery AT TIME ZONE 'UTC')::date < (now() AT TIME ZONE 'UTC')::date)
           AND ($2 = '{}' OR lower(u.email) = ANY($2))
         ORDER BY d.id",
    )
    .bind(interval as i16)
    .bind(
        app.config
            .email_delivery_allowlist
            .iter()
            .map(|email| email.trim().to_lowercase())
            .collect::<Vec<_>>(),
    )
    .fetch_all(&app.db)
    .await?;
    let donation = Donation::load(app).await?;

    let (mut sent, mut failed) = (0, 0);
    for delivery in &deliveries {
        match send(app, delivery, donation.as_ref()).await {
            Ok(true) => sent += 1,
            Ok(false) => continue, // nothing to send
            Err(error) => {
                failed += 1;
                tracing::error!("delivery {} failed: {error:#}", delivery.id);
            }
        }
        tokio::time::sleep(Duration::from_secs(app.config.email_delivery_pause)).await;
    }
    tracing::info!("{} due, {sent} sent, {failed} failed", deliveries.len());
    sqlx::query("SELECT pg_advisory_unlock(hashtext('deliver'))").execute(&mut *lock).await?;
    // Retries may be left with nothing but dead addresses. Nobody getting a mail all day is a problem.
    if failed > 0 && sent == 0 {
        let sent_today: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM clipping_manager_emaildelivery
                            WHERE interval = $1 AND (last_delivery AT TIME ZONE 'UTC')::date
                                                    = (now() AT TIME ZONE 'UTC')::date)",
        )
        .bind(interval as i16)
        .fetch_one(&app.db)
        .await?;
        if !sent_today {
            bail!("all {failed} deliveries failed, none sent today");
        }
    }
    Ok(())
}

async fn send(app: &App, delivery: &Delivery, donation: Option<&Donation>) -> anyhow::Result<bool> {
    let limit = delivery.number_of_highlights.clamp(1, MAX_HIGHLIGHTS_PER_MAIL).into();
    let clippings = random_clippings(&app.db, delivery.user_id, limit, true).await?;
    if clippings.is_empty() {
        return Ok(false);
    }
    let now = Utc::now();
    let donation =
        donation.filter(|config| config.is_due(delivery.donation_request_last_sent_at, now));
    let donation_above =
        donation.is_some_and(|config| rand::random_range(0..100) < config.show_above_percentage);
    let token = auth::unsubscribe_token(delivery.user_id, &app.config.secret_key);
    let unsubscribe_url = &format!("{}/unsubscribe/{token}/", app.config.site_url);
    let clippings = &clippings;
    let mail = Mail {
        to: delivery.email.clone(),
        subject: "Your Daily Kindle Highlights".into(),
        text: HighlightsMailText { clippings, donation, donation_above, unsubscribe_url }
            .render()?,
        html: Some(
            HighlightsMail { clippings, donation, donation_above, unsubscribe_url }.render()?,
        ),
        unsubscribe_url: Some(unsubscribe_url.clone()),
    };
    app.mailer.send(mail).await?;
    sqlx::query(
        "UPDATE clipping_manager_emaildelivery
         SET last_delivery = $2,
             donation_request_last_sent_at =
                 CASE WHEN $3 THEN $2 ELSE donation_request_last_sent_at END
         WHERE id = $1",
    )
    .bind(delivery.id)
    .bind(now)
    .bind(donation.is_some())
    .execute(&app.db)
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn donation_frequencies() {
        let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        let due = |frequency: &str, last: Option<&str>, now: &str| {
            let donation = Donation { request_frequency: frequency.into(), ..Default::default() };
            donation.is_due(last.map(at), at(now))
        };
        let now = "2026-03-31T12:00:00Z";
        assert!(!due("never", None, now));
        assert!(due("every_email", Some(now), now));
        assert!(due("weekly", None, now));
        assert!(!due("weekly", Some("2026-03-25T12:00:00Z"), now));
        assert!(due("weekly", Some("2026-03-24T12:00:00Z"), now));
        assert!(due("monthly", Some("2026-01-31T12:00:00Z"), "2026-02-28T12:00:00Z"));
        assert!(!due("monthly", Some("2026-02-28T12:00:00Z"), "2026-03-27T12:00:00Z"));
        assert!(due("monthly", Some("2026-02-28T12:00:00Z"), "2026-03-28T12:00:00Z"));
    }
}
