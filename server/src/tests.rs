//! Drives the whole router against a real Postgres. `sqlx::test` creates a database per test.

use crate::auth::{self, User};
use crate::clippings::{Imported, NewBook, import, random_clippings};
use crate::config::Config;
use crate::delivery::{Interval, deliver};
use crate::mail::{Mail, Mailer};
use crate::parser;
use crate::web::{App, router};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use sqlx::PgPool;
use std::collections::HashMap;
use tower::ServiceExt;

fn app(db: PgPool) -> App {
    let config = Config {
        database_url: String::new(),
        secret_key: "test-secret".into(),
        email_url: String::new(),
        site_url: "https://notes.test/".into(),
        bind: ([127, 0, 0, 1], 0).into(),
        email_delivery_allowlist: vec![String::new()], // EMAIL_DELIVERY_ALLOWLIST=""
        email_delivery_pause: 0,
        sentry_dsn: None,
    };
    App::new(db, Mailer::Memory(Default::default()), config)
}

fn app_with_allowlist(db: PgPool, email: &str) -> App {
    let mut config = app(db.clone()).config.clone();
    config.email_delivery_allowlist = vec![email.into()];
    App::new(db, Mailer::Memory(Default::default()), config)
}

fn mails(app: &App) -> Vec<Mail> {
    let Mailer::Memory(mails) = &app.mailer else { unreachable!() };
    mails.lock().unwrap().clone()
}

/// Recipient, subject and HTML, or the text if there is no HTML
fn outbox(app: &App) -> Vec<(String, String, String)> {
    let content = |mail: Mail| (mail.to, mail.subject, mail.html.unwrap_or(mail.text));
    mails(app).into_iter().map(content).collect()
}

struct Page {
    status: StatusCode,
    location: String,
    body: String,
}

/// A browser: keeps cookies, doesn't follow redirects
struct Browser {
    app: App,
    cookies: HashMap<String, String>,
}

impl Browser {
    fn new(app: &App) -> Self {
        Self { app: app.clone(), cookies: HashMap::new() }
    }

    async fn signed_up(app: &App, email: &str) -> (Self, User) {
        let mut browser = Self::new(app);
        let page =
            browser.post("/accounts/signup/", &[("email", email), ("password1", "secret-1")]).await;
        assert_eq!((page.status, page.location.as_str()), (StatusCode::FOUND, "/en/clippings/"));
        let user =
            auth::user_of_session(app, &browser.cookies["sessionid"]).await.unwrap().unwrap();
        (browser, user)
    }

    async fn send(&mut self, request: axum::http::request::Builder, body: Body) -> Page {
        let cookies: Vec<String> = self.cookies.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let request = request
            .header(header::HOST, "notes.test")
            .header(header::COOKIE, cookies.join("; "))
            .body(body)
            .unwrap();
        let response = router(self.app.clone()).oneshot(request).await.unwrap();
        for cookie in response.headers().get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            if value.is_empty() {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.into(), value.into());
            }
        }
        let location = response.headers().get(header::LOCATION);
        Page {
            status: response.status(),
            location: location.map_or(String::new(), |value| value.to_str().unwrap().into()),
            body: String::from_utf8_lossy(
                &response.into_body().collect().await.unwrap().to_bytes(),
            )
            .into(),
        }
    }

    async fn get(&mut self, path: &str) -> Page {
        self.send(Request::get(path), Body::empty()).await
    }

    async fn post(&mut self, path: &str, form: &[(&str, &str)]) -> Page {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "same-origin");
        self.send(request, serde_urlencoded::to_string(form).unwrap().into()).await
    }

    async fn upload(&mut self, path: &str, file: &[u8], fields: &[(&str, &str)]) -> Page {
        let mut body = b"--X\r\nContent-Disposition: form-data; name=\"clippings_file\"; filename=\"a.txt\"\r\n\r\n".to_vec();
        body.extend(file);
        for (name, value) in fields {
            body.extend(
                format!(
                    "\r\n--X\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}"
                )
                .bytes(),
            );
        }
        body.extend(b"\r\n--X--\r\n");
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=X")
            .header(header::ORIGIN, "https://notes.test");
        self.send(request, body.into()).await
    }
}

async fn count(db: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(db)
        .await
        .unwrap()
}

async fn clipping_id(db: &PgPool, content: &str) -> i32 {
    sqlx::query_scalar("SELECT id FROM clipping_manager_clipping WHERE content = $1")
        .bind(content)
        .fetch_one(db)
        .await
        .unwrap()
}

fn book(title: &str, clippings: &[&str]) -> (Option<NewBook>, Vec<String>) {
    let book = NewBook { title: title.into(), author: String::new() };
    (Some(book), clippings.iter().map(|c| c.to_string()).collect())
}

// ---------- accounts ----------

#[sqlx::test]
async fn sign_up_sign_out_sign_in(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "Reader@Example.com").await;
    assert_eq!(user.username, "reader");
    assert!(browser.get("/en/clippings/").await.body.contains("Successfully signed in as reader."));
    // Flash messages are shown once
    assert!(!browser.get("/en/clippings/").await.body.contains("Successfully signed in"));

    assert_eq!(browser.post("/accounts/logout/", &[]).await.location, "/");
    assert_eq!(count(&db, "django_session").await, 0);
    assert_eq!(
        browser.get("/en/clippings/").await.location,
        "/accounts/login/?next=/en/clippings/"
    );

    let wrong = browser
        .post("/accounts/login/", &[("login", "reader@example.com"), ("password", "x")])
        .await;
    assert!(wrong.body.contains("not correct"));
    let form = [
        ("login", "reader@example.com"),
        ("password", "secret-1"),
        ("next", "/en/clippings/books/"),
    ];
    assert_eq!(browser.post("/accounts/login/", &form).await.location, "/en/clippings/books/");
    assert_eq!(browser.get("/en/clippings/books/").await.status, StatusCode::OK);
}

#[sqlx::test]
async fn sign_up_validates(db: PgPool) {
    let app = app(db.clone());
    Browser::signed_up(&app, "reader@example.com").await;
    let mut browser = Browser::new(&app);
    let mut sign_up = async |email, password| {
        browser.post("/accounts/signup/", &[("email", email), ("password1", password)]).await.body
    };
    assert!(sign_up("READER@example.com", "secret-1").await.contains("already registered"));
    assert!(sign_up("nonsense", "secret-1").await.contains("valid email"));
    assert!(sign_up("new@example.com", "short").await.contains("minimum of 6"));
    assert_eq!(count(&db, "auth_user").await, 1);

    // Same local part, so the username is taken
    let (_, other) = Browser::signed_up(&app, "reader@example.org").await;
    assert!(other.username.starts_with("reader") && other.username != "reader");
}

#[sqlx::test]
async fn login_is_rate_limited_and_rejects_foreign_redirects(db: PgPool) {
    let app = app(db);
    Browser::signed_up(&app, "reader@example.com").await;
    let mut browser = Browser::new(&app);
    for next in ["//evil.test", "https://evil.test", "/\\evil.test"] {
        let form = [("login", "reader@example.com"), ("password", "secret-1"), ("next", next)];
        assert_eq!(browser.post("/accounts/login/", &form).await.location, "/en/clippings/");
    }
    for _ in 0..10 {
        browser
            .post("/accounts/login/", &[("login", "victim@example.com"), ("password", "x")])
            .await;
    }
    let page = browser
        .post("/accounts/login/", &[("login", "Victim@example.com"), ("password", "x")])
        .await;
    assert!(page.body.contains("Too many failed login attempts"));
}

#[sqlx::test]
async fn old_password_hashes_are_upgraded(db: PgPool) {
    let app = app(db.clone());
    let hash = "pbkdf2_sha256$36000$seasalt$mEUPPFJkT/xtwDU8rB7Q+puHRZnR07WRjerTkt/3HI0=";
    auth::create_user(&app, "reader@example.com", hash).await.unwrap().unwrap();
    let mut browser = Browser::new(&app);
    let form = [("login", "reader@example.com"), ("password", "lètmein")];
    for _ in 0..2 {
        assert_eq!(browser.post("/accounts/login/", &form).await.status, StatusCode::FOUND);
        assert_eq!(browser.get("/en/clippings/").await.status, StatusCode::OK);
    }
    let stored: String =
        sqlx::query_scalar("SELECT password FROM auth_user").fetch_one(&db).await.unwrap();
    assert!(stored.starts_with("pbkdf2_sha256$600000$"));
}

#[sqlx::test]
async fn password_reset_link_works_once(db: PgPool) {
    let app = app(db);
    let (mut signed_in, user) = Browser::signed_up(&app, "reader@example.com").await;
    let mut browser = Browser::new(&app);
    for email in ["unknown@example.com", "READER@example.com"] {
        let page = browser.post("/accounts/password/reset/", &[("email", email)]).await;
        assert_eq!(page.location, "/accounts/password/reset/done/");
    }
    let mails = outbox(&app);
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].0, "reader@example.com");
    let link = mails[0].2.lines().find_map(|line| line.strip_prefix("https://notes.test")).unwrap();

    assert!(browser.get(link).await.body.contains("New Password"));
    let mismatch = browser.post(link, &[("password1", "new-secret"), ("password2", "other")]).await;
    assert!(mismatch.body.contains("same password"));
    let form = [("password1", "new-secret"), ("password2", "new-secret")];
    assert_eq!(browser.post(link, &form).await.location, "/accounts/password/reset/key/done/");
    assert!(browser.get("/accounts/password/reset/key/done/").await.body.contains("now changed"));
    assert!(browser.post(link, &form).await.body.contains("Bad Token"));

    // Ends all sessions
    assert_eq!(signed_in.get("/en/clippings/").await.status, StatusCode::FOUND);
    let login = [("login", "reader@example.com"), ("password", "new-secret")];
    assert_eq!(browser.post("/accounts/login/", &login).await.status, StatusCode::FOUND);

    let expired =
        auth::reset_token(&user, chrono::Utc::now().timestamp() - 3 * 24 * 3600 - 1, "test-secret");
    let path = format!("/accounts/password/reset/key/{expired}/");
    assert!(browser.get(&path).await.body.contains("Bad Token"));
}

#[sqlx::test]
async fn delete_account_removes_all_data_of_that_user(db: PgPool) {
    let app = app(db.clone());
    let (mut leaving, _) = Browser::signed_up(&app, "leaving@example.com").await;
    let (_, staying) = Browser::signed_up(&app, "staying@example.com").await;
    leaving
        .upload(
            "/en/clippings/upload/",
            include_bytes!("../tests/data/myclippings_mixed_books_lf.txt"),
            &[],
        )
        .await;
    leaving.get("/en/clippings/email-delivery/").await;
    import(&db, &staying, vec![book("Kept", &["kept"])]).await.unwrap();

    assert_eq!(leaving.post("/en/clippings/delete-account/", &[]).await.location, "/");
    assert!(leaving.get("/en/").await.body.contains("have been deleted"));
    for table in
        ["auth_user", "account_emailaddress", "clipping_manager_book", "clipping_manager_clipping"]
    {
        assert_eq!(count(&db, table).await, 1, "{table}");
    }
    assert_eq!(count(&db, "clipping_manager_emaildelivery").await, 0);
}

#[sqlx::test]
async fn cross_origin_posts_are_rejected(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, _) = Browser::signed_up(&app, "reader@example.com").await;
    for (name, value) in [
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-site", "same-site"),
        ("origin", "https://evil.test"),
        ("origin", "null"),
    ] {
        let request = Request::post("/en/clippings/delete-account/").header(name, value);
        assert_eq!(browser.send(request, Body::empty()).await.status, StatusCode::FORBIDDEN);
    }
    assert_eq!(count(&db, "auth_user").await, 1);
}

// ---------- clippings ----------

#[test]
fn kindle_parser_matrix() {
    let parse = |file: &str| {
        let books = parser::kindle(file);
        (books.len(), books.iter().map(|(_, clippings)| clippings.len()).sum::<usize>())
    };
    assert_eq!(parse(include_str!("../tests/data/myclippings_koreader_lf.txt")), (1, 3));
    assert_eq!(parse(include_str!("../tests/data/myclippings_kindle_location_lf.txt")), (1, 2));
    assert_eq!(parse(include_str!("../tests/data/myclippings_mixed_books_lf.txt")), (2, 3));
}

#[test]
fn kindle_parser_details() {
    let file = "\u{feff}Book (Author)\r\n- Your Highlight on Location 1-2 | Added on X\r\n\r\n first \u{2028} second\r\n==========\r\n\
                \u{feff}Book (Author)\r\n- Your Highlight on page 7\r\n\r\nthird\r\n==========\r\n\
                Bookmark\r\n- Your Bookmark on Location 5-6\r\n\r\n\r\n==========\r\n\
                No position\r\n- Added on X\r\n\r\ntext\r\n==========\r\n";
    let expected =
        vec![("Book (Author)".to_owned(), vec!["first\nsecond".to_owned(), "third".to_owned()])];
    assert_eq!(parser::kindle(file), expected);
    assert_eq!(parser::decode(b"a\xff\0b\xc3\xa4"), "abä");
}

#[test]
fn kindle_parser_knows_highlights_without_a_position_it_understands() {
    let clippings = |position: &str| {
        parser::kindle(&format!("Book\n{position} | Added on X\n\ntext\n==========\n")).len()
    };
    for position in [
        "- Je highlight op pagina 40",
        "- La subrayado en la página 9",
        "- Your Highlight on Location 7",
        "- Seu destaque na página xii",
        "- 您在第 5 页的标注",
    ] {
        assert_eq!(clippings(position), 1, "{position}");
    }
    for position in ["- Your Note on Location 7", "- Je notitie op pagina 4", "my highlight"] {
        assert_eq!(clippings(position), 0, "{position}");
    }
}

#[test]
fn plaintext_parser_splits_at_blank_lines() {
    let expected = vec!["one\ntwo".to_owned(), "three".to_owned()];
    assert_eq!(parser::plaintext("\none\ntwo\n\n \n\nthree\n"), expected);
    assert_eq!(parser::plaintext("one\r\n\r\ntwo\r\n"), ["one", "two"]);
    assert!(parser::plaintext(" \n\n").is_empty());
}

#[sqlx::test]
async fn upload_browse_and_export(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, _) = Browser::signed_up(&app, "reader@example.com").await;
    let file = include_bytes!("../tests/data/myclippings_mixed_books_lf.txt");
    browser.get("/en/clippings/").await;
    assert_eq!(browser.upload("/en/clippings/upload/", file, &[]).await.location, "/en/clippings/");
    assert!(
        browser.get("/en/clippings/").await.body.contains("imported 3 new clippings from 2 books")
    );
    browser.upload("/en/clippings/upload/", file, &[]).await;
    assert!(
        browser.get("/en/clippings/").await.body.contains("imported 0 new clippings from 0 books")
    );
    assert_eq!(count(&db, "clipping_manager_myclippingsfile").await, 2);
    browser.upload("/en/clippings/upload/", b"", &[]).await;
    assert!(browser.get("/en/clippings/upload/").await.body.contains("file is empty"));

    let page = "/en/clippings/upload-plaintext/";
    let fields = [("book_title", "<i>Mine</i>"), ("author", "Me")];
    assert_eq!(
        browser.upload(page, "50% off\n\nfive_six".as_bytes(), &fields).await.location,
        page
    );
    browser.upload(page, b"no book", &[]).await;

    for (query, matching) in [
        ("", 6),
        ("content=OFF", 1),
        ("content=0%25", 1),
        ("content=e_s", 1),
        ("content=%25", 1),
        ("content=x_y", 0),
    ] {
        let body = browser.get(&format!("/en/clippings/browse/?{query}")).await.body;
        assert!(body.contains(&format!("Export ({matching})")), "{query}");
        assert!(!body.contains("<i>Mine"));
    }
    let export = browser.get("/en/clippings/export/?content=five").await;
    assert_eq!(
        export.body,
        "# Quotes Collection\n\n## Book: *<i>Mine</i>*\n\n> \"five_six\"— Me\n"
    );
    assert!(
        browser
            .get("/en/clippings/export/")
            .await
            .body
            .ends_with("## Miscellaneous\n\n> \"no book\"\n")
    );

    // Can't break out of the attribute
    let body = browser.get("/en/clippings/browse/?content=%27)%3Balert(1)%2F%2F%22%3E").await.body;
    assert!(body.contains("data-highlight=\"&#39;);alert(1)//&#34;&#62;\""));
    assert_eq!(browser.get("/en/clippings/statistics/").await.status, StatusCode::OK);
}

#[sqlx::test]
async fn browse_paginates(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    let clippings: Vec<String> = (0..31).map(|i| format!("clipping {i}")).collect();
    let clippings: Vec<&str> = clippings.iter().map(String::as_str).collect();
    import(&db, &user, vec![book("Book", &clippings)]).await.unwrap();
    let body = browser.get("/en/clippings/browse/?content=clip&page=2").await.body;
    assert!(body.contains("Page 2 of 3"));
    assert!(body.contains("?content=clip&#38;page=3"));
    // The old app produced such links
    assert!(browser.get("/en/clippings/browse/?page=2&page=3").await.body.contains("Page 3 of 3"));
    for page in ["0", "4", "x"] {
        let path = format!("/en/clippings/browse/?page={page}");
        assert_eq!(browser.get(&path).await.status, StatusCode::NOT_FOUND);
    }
}

#[sqlx::test]
async fn deleted_clippings_stay_deleted(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    let (mut other, _) = Browser::signed_up(&app, "other@example.com").await;
    let file = || vec![book("A", &["one", "two", "one"]), book("B", &["three", "two"])];
    assert_eq!(import(&db, &user, file()).await.unwrap(), Imported { books: 2, clippings: 3 });

    // Only one's own
    let id = clipping_id(&db, "one").await.to_string();
    let form = [("clipping-id", id.as_str())];
    assert_eq!(
        other.post("/en/clippings/delete-clipping/", &form).await.status,
        StatusCode::NOT_FOUND
    );
    clipping_id(&db, "one").await;

    let delete = async |browser: &mut Browser, content: &str| {
        let form = format!("clipping-id={}", clipping_id(&db, content).await);
        let request = Request::post("/en/clippings/delete-clipping/")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::REFERER, "https://notes.test/en/clippings/browse/?page=1");
        browser.send(request, form.into()).await.location
    };
    assert_eq!(delete(&mut browser, "one").await, "/en/clippings/browse/?page=1");
    assert_eq!(delete(&mut browser, "three").await, "/en/clippings/browse/"); // book is empty now
    assert_eq!(import(&db, &user, file()).await.unwrap(), Imported { books: 0, clippings: 0 });
}

#[sqlx::test]
async fn random_and_slash_redirect(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    assert_eq!(browser.get("/en/clippings/random/").await.location, "/en/clippings/upload/");
    import(&db, &user, vec![book("A", &["one", "two"])]).await.unwrap();
    let page = browser.get("/en/clippings/random-fullscreen?refresh=60").await;
    assert_eq!(page.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(page.location, "/en/clippings/random-fullscreen/?refresh=60");
    assert!(!browser.get(&page.location).await.body.contains("<nav"));
    assert!(browser.get("/en/clippings/random/").await.body.contains("<nav"));
    assert_eq!(random_clippings(&db, user.id, 10, false).await.unwrap().len(), 2);
}

#[sqlx::test]
async fn public_and_admin_pages(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    let mut anonymous = Browser::new(&app);
    for path in [
        "/en/",
        "/en/contact/",
        "/en/support/",
        "/en/privacy-policy/",
        "/robots.txt",
        "/sitemap.xml",
        "/healthz",
        "/static/css/main.css",
    ] {
        assert_eq!(anonymous.get(path).await.status, StatusCode::OK, "{path}");
    }
    assert_eq!(anonymous.get("/nope/").await.status, StatusCode::NOT_FOUND);
    assert_eq!(anonymous.get("//evil.test").await.status, StatusCode::NOT_FOUND);
    assert_eq!(anonymous.get("/static/../Cargo.toml").await.status, StatusCode::NOT_FOUND);

    let admin_pages = ["/en/clippings/admin-statistics/", "/en/clippings/admin-donation/"];
    for path in admin_pages {
        assert_eq!(anonymous.get(path).await.status, StatusCode::FOUND);
        assert_eq!(browser.get(path).await.status, StatusCode::FORBIDDEN);
    }
    sqlx::query("UPDATE auth_user SET is_staff = true WHERE id = $1")
        .bind(user.id)
        .execute(&db)
        .await
        .unwrap();
    for path in admin_pages {
        assert_eq!(browser.get(path).await.status, StatusCode::OK);
    }
    // Only deliveries that have something to send are counted
    let deliveries = async |browser: &mut Browser, count: u8| {
        let body = browser.get("/en/clippings/admin-statistics/").await.body;
        let (before, _) = body.split_once("E-Mail Deliveries").unwrap();
        assert!(
            before
                .trim_end()
                .ends_with(&format!("<h4>{count}</h4>\n                            <span>"))
        );
    };
    browser.get("/en/clippings/email-delivery/").await;
    deliveries(&mut browser, 0).await;
    import(&db, &user, vec![book("A", &["one", "two"])]).await.unwrap();
    deliveries(&mut browser, 1).await;
    let active_users = async |browser: &mut Browser, count: u8| {
        let body = browser.get("/en/clippings/admin-statistics/").await.body;
        let (before, _) = body.split_once("<span>Active Users").unwrap();
        assert!(before.trim_end().ends_with(&format!("<h4>{count}</h4>")));
    };
    active_users(&mut browser, 1).await;
    sqlx::query("UPDATE clipping_manager_clipping SET created_at = now() - interval '13 months'")
        .execute(&db)
        .await
        .unwrap();
    active_users(&mut browser, 0).await;
    sqlx::query("UPDATE clipping_manager_book SET include_in_email = false")
        .execute(&db)
        .await
        .unwrap();
    deliveries(&mut browser, 0).await;

    let form = [
        ("email_content", "<b>hi</b>"),
        ("request_frequency", "monthly"),
        ("goal_amount", "150€"),
        ("progress_percentage", "120"),
        ("show_above_percentage", "30"),
    ];
    browser.post("/en/clippings/admin-donation/", &form).await;
    let body = browser.get("/en/clippings/admin-donation/").await.body;
    assert!(body.contains("value=\"100\"") && body.contains("value=\"monthly\" selected"));
    assert!(body.contains("name=\"show_above_percentage\" value=\"30\""));
}

// ---------- delivery ----------

#[sqlx::test]
async fn next_run_retries_failed_deliveries(db: PgPool) {
    let app = app(db.clone());
    for email in ["first@example.com", "second@example.com"] {
        let (mut browser, user) = Browser::signed_up(&app, email).await;
        browser.get("/en/clippings/email-delivery/").await;
        import(&db, &user, vec![book("Book", &["text"])]).await.unwrap();
    }
    let unreachable = Mailer::from_url("smtp://127.0.0.1:1").unwrap();
    let broken = App::new(db.clone(), unreachable, app.config.clone());

    assert!(deliver(&broken, Interval::Daily).await.is_err());
    let first = app_with_allowlist(db.clone(), "first@example.com");
    deliver(&first, Interval::Daily).await.unwrap();
    // Somebody got a mail today, so this is not an outage
    deliver(&broken, Interval::Daily).await.unwrap();
    deliver(&app, Interval::Daily).await.unwrap();
    let mails = outbox(&app);
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].0, "second@example.com");
}

#[sqlx::test]
async fn donation_position(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    browser.get("/en/clippings/email-delivery/").await;
    import(&db, &user, vec![book("Book", &["passage"])]).await.unwrap();
    // When no request is due, only the button is shown, always below
    for (above, frequency, is_above) in
        [(100, "every_email", true), (0, "every_email", false), (100, "never", false)]
    {
        sqlx::query("DELETE FROM clipping_manager_donationconfig").execute(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO clipping_manager_donationconfig VALUES (1, '', $1, '€500', 65, $2)",
        )
        .bind(frequency)
        .bind(above)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE clipping_manager_emaildelivery SET last_delivery = NULL")
            .execute(&db)
            .await
            .unwrap();
        deliver(&app, Interval::Daily).await.unwrap();
        let mail = mails(&app).pop().unwrap();
        for body in [mail.text, mail.html.unwrap()] {
            assert_eq!(body.matches("/en/support/").count(), 1);
            assert_eq!(body.contains("€500"), frequency != "never");
            assert_eq!(body.find("/en/support/") < body.find("passage"), is_above);
        }
    }
}

#[test]
fn unsubscribe_tokens_are_the_same_in_django() {
    let token = "42-ac567c238d2082aefeff20e4d7ecf00b94f65c97";
    assert_eq!(auth::unsubscribe_token(42, "test-secret"), token);
}

#[sqlx::test]
async fn unsubscribes_without_signing_in(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    browser.get("/en/clippings/email-delivery/").await;
    import(&db, &user, vec![book("Q&A", &["\"Quoted\" & <b>."])]).await.unwrap();
    deliver(&app, Interval::Daily).await.unwrap();
    let mail = mails(&app).remove(0);
    let url = mail.unsubscribe_url.unwrap();
    assert!(mail.text.starts_with("\"Quoted\" & <b>.\n— Q&A\n"));
    assert!(mail.text.contains(&url) && mail.html.unwrap().contains(&format!("href=\"{url}\"")));

    let path = url.strip_prefix("https://notes.test").unwrap();
    let active = async || -> bool {
        sqlx::query_scalar("SELECT active FROM clipping_manager_emaildelivery")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let mut anonymous = Browser::new(&app);
    let other_user = path.replace(&format!("/{}-", user.id), &format!("/{}-", user.id + 1));
    for invalid in [other_user.as_str(), "/unsubscribe/1-/", "/unsubscribe/x/"] {
        assert_eq!(anonymous.get(invalid).await.status, StatusCode::NOT_FOUND);
        assert_eq!(anonymous.post(invalid, &[]).await.status, StatusCode::NOT_FOUND);
    }
    assert!(anonymous.get(path).await.body.contains("Do you want to stop"));
    assert!(active().await);
    // Like a mail provider, without any browser headers
    let request =
        Request::post(path).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let page = anonymous.send(request, "List-Unsubscribe=One-Click".into()).await;
    assert!(page.status == StatusCode::OK && page.body.contains("Unsubscribed"));
    assert!(!active().await);
}

#[sqlx::test]
async fn delivers_once_a_day_and_honours_settings(db: PgPool) {
    let app = app(db.clone());
    let (mut browser, user) = Browser::signed_up(&app, "reader@example.com").await;
    let (mut empty, _) = Browser::signed_up(&app, "empty@example.com").await;
    empty.get("/en/clippings/email-delivery/").await;
    import(
        &db,
        &user,
        vec![
            book("Sent", &["a <b>", "b"]),
            book("Excluded", &["nope"]),
            (None, vec!["loose".into()]),
        ],
    )
    .await
    .unwrap();

    let page = "/en/clippings/email-delivery/";
    let included: i32 =
        sqlx::query_scalar("SELECT id FROM clipping_manager_book WHERE title = 'Sent'")
            .fetch_one(&db)
            .await
            .unwrap();
    browser.post(page, &[("save_book_settings", "1"), (&format!("book_{included}"), "on")]).await;
    browser.post(page, &[("active", "on"), ("interval", "9"), ("number_of_highlights", "5")]).await;
    assert!(browser.get(page).await.body.contains("Please choose"));
    browser.post(page, &[("active", "on"), ("interval", "1"), ("number_of_highlights", "5")]).await;
    sqlx::query("INSERT INTO clipping_manager_donationconfig VALUES (1, '<h1>Support</h1>', 'weekly', '€500', 65)")
        .execute(&db).await.unwrap();

    deliver(&app, Interval::Weekly).await.unwrap();
    assert!(outbox(&app).is_empty());
    let staging = app_with_allowlist(db.clone(), "somebody@example.com");
    deliver(&staging, Interval::Daily).await.unwrap();
    assert!(outbox(&staging).is_empty());
    deliver(&app, Interval::Daily).await.unwrap();
    deliver(&app, Interval::Daily).await.unwrap();
    let mails = outbox(&app);
    assert_eq!(mails.len(), 1);
    let (to, subject, body) = &mails[0];
    assert_eq!(
        (to.as_str(), subject.as_str()),
        ("reader@example.com", "Your Daily Kindle Highlights")
    );
    assert!(body.contains("a &#60;b&#62;") && !body.contains("nope") && !body.contains("loose"));
    assert!(body.contains("<h1>Support</h1>") && body.contains("65%</strong> of €500 goal"));

    // Next day: a mail again, but no donation request yet
    sqlx::query("UPDATE clipping_manager_emaildelivery SET last_delivery = last_delivery - interval '1 day'")
        .execute(&db).await.unwrap();
    deliver(&app, Interval::Daily).await.unwrap();
    let mails = outbox(&app);
    assert_eq!(mails.len(), 2);
    assert!(
        !mails[1].2.contains("Support</h1>")
            && mails[1].2.contains("reading-notes.com/en/support/")
    );

    // Older settings can be above the limit
    let texts: Vec<String> = (0..60).map(|i| format!("passage {i}.")).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    import(&db, &user, vec![book("Sent", &texts)]).await.unwrap();
    sqlx::query("UPDATE clipping_manager_emaildelivery SET last_delivery = NULL, number_of_highlights = 10000")
        .execute(&db).await.unwrap();
    assert!(browser.get(page).await.body.contains(r#"value="50" min="0" max="50""#));
    deliver(&app, Interval::Daily).await.unwrap();
    assert_eq!(outbox(&app)[2].2.matches("class=\"clipping-content\"").count(), 50);
    browser
        .post(page, &[("active", "on"), ("interval", "1"), ("number_of_highlights", "51")])
        .await;
    assert!(browser.get(page).await.body.contains("Please choose"));

    // Inactive
    browser.post(page, &[("interval", "1"), ("number_of_highlights", "5")]).await;
    sqlx::query("UPDATE clipping_manager_emaildelivery SET last_delivery = NULL")
        .execute(&db)
        .await
        .unwrap();
    deliver(&app, Interval::Daily).await.unwrap();
    assert_eq!(outbox(&app).len(), 3);
}
