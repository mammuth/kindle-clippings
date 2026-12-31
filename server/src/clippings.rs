//! Browsing, importing, exporting and deleting clippings

use crate::auth::{self, User};
use crate::parser;
use crate::web::{
    App, AppError, Ctx, Flash, Level, Nav, Staff, error_page, local_path, redirect, render,
};
use askama::Template;
use axum::Form;
use axum::extract::multipart::MultipartError;
use axum::extract::{Multipart, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::CookieJar;
use md5::{Digest, Md5};
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::HashMap;

const PAGE_SIZE: i64 = 15;
const BROWSE: &str = "/en/clippings/browse/";

#[derive(Template)]
#[template(path = "clippings/dashboard.html")]
struct DashboardPage<'a> {
    ctx: &'a Ctx,
    is_staff: bool,
}

pub async fn dashboard(user: User, ctx: Ctx) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    render(&ctx, &DashboardPage { ctx: &ctx, is_staff: user.is_staff })
}

pub fn dashboard_ctx(ctx: Ctx) -> Ctx {
    ctx.title("Your Dashboard").nav(Nav::Dashboard)
}

// ---------- browse and export ----------

#[derive(sqlx::FromRow)]
pub struct Clipping {
    id: i32,
    pub content: String,
    pub book_title: Option<String>,
    author: String,
}

impl Clipping {
    pub fn book(&self) -> &str {
        self.book_title.as_deref().unwrap_or("")
    }
}

#[derive(sqlx::FromRow)]
struct Book {
    id: i32,
    title: String,
    author_name: String,
    clippings: i64,
}

async fn books_with_clippings(db: &PgPool, user: &User) -> sqlx::Result<Vec<Book>> {
    sqlx::query_as(
        "SELECT b.id, b.title, b.author_name, count(*) AS clippings
         FROM clipping_manager_book b JOIN clipping_manager_clipping c ON c.book_id = b.id
         WHERE b.user_id = $1 GROUP BY b.id ORDER BY b.title",
    )
    .bind(user.id)
    .fetch_all(db)
    .await
}

struct Filter {
    book: Option<i32>,
    content: String,
    /// `content` as a LIKE pattern
    pattern: Option<String>,
}

impl Filter {
    fn from_query(query: &HashMap<String, String>) -> Self {
        let get = |name| query.get(name).map_or("", |value| value.trim());
        let content = get("content").replace('\0', "");
        let escaped = content.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_");
        Self {
            book: get("book").parse().ok(),
            pattern: (!content.is_empty()).then(|| format!("%{escaped}%")),
            content,
        }
    }

    async fn count(&self, db: &PgPool, user: &User) -> sqlx::Result<i64> {
        sqlx::query_scalar(
            "SELECT count(*) FROM clipping_manager_clipping c
             WHERE c.user_id = $1 AND NOT c.deleted
               AND ($2::int IS NULL OR c.book_id = $2)
               AND ($3::text IS NULL OR upper(c.content) LIKE upper($3))",
        )
        .bind(user.id)
        .bind(self.book)
        .bind(&self.pattern)
        .fetch_one(db)
        .await
    }

    async fn fetch(
        &self,
        db: &PgPool,
        user: &User,
        limit: Option<i64>,
        offset: i64,
    ) -> sqlx::Result<Vec<Clipping>> {
        sqlx::query_as(
            "SELECT c.id, c.content, b.title AS book_title,
                    coalesce(nullif(c.author_name, ''), b.author_name, '') AS author
             FROM clipping_manager_clipping c LEFT JOIN clipping_manager_book b ON b.id = c.book_id
             WHERE c.user_id = $1 AND NOT c.deleted
               AND ($2::int IS NULL OR c.book_id = $2)
               AND ($3::text IS NULL OR upper(c.content) LIKE upper($3))
             ORDER BY b.title, c.author_name, c.id
             LIMIT $4 OFFSET $5",
        )
        .bind(user.id)
        .bind(self.book)
        .bind(&self.pattern)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await
    }

    fn query_string(&self, page: Option<i64>) -> String {
        let mut pairs = Vec::new();
        if let Some(book) = self.book {
            pairs.push(("book", book.to_string()));
        }
        if !self.content.is_empty() {
            pairs.push(("content", self.content.clone()));
        }
        if let Some(page) = page {
            pairs.push(("page", page.to_string()));
        }
        serde_urlencoded::to_string(pairs).expect("plain strings")
    }
}

#[derive(Template)]
#[template(path = "clippings/browse.html")]
struct BrowsePage<'a> {
    ctx: &'a Ctx,
    filter: Filter,
    books: Vec<Book>,
    books_count: i64,
    clippings: Vec<Clipping>,
    clippings_count: i64,
    matching: i64,
    page: i64,
    pages: i64,
}

impl BrowsePage<'_> {
    fn is_selected(&self, book: &Book) -> bool {
        self.filter.book == Some(book.id)
    }

    fn page_link(&self, page: i64) -> String {
        format!("?{}", self.filter.query_string(Some(page)))
    }
}

pub async fn browse(
    State(app): State<App>,
    user: User,
    ctx: Ctx,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    let mut filter = Filter::from_query(&query);
    let books = books_with_clippings(&app.db, &user).await?;
    // An unknown book is ignored rather than showing an empty list
    filter.book = filter.book.filter(|id| books.iter().any(|book| book.id == *id));

    let matching = filter.count(&app.db, &user).await?;
    let pages = ((matching + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
    let page = query.get("page").map_or(Ok(1), |page| page.parse()).unwrap_or(0);
    if !(1..=pages).contains(&page) {
        return Ok(error_page(ctx, StatusCode::NOT_FOUND, "Not Found"));
    }
    let clippings = filter.fetch(&app.db, &user, Some(PAGE_SIZE), (page - 1) * PAGE_SIZE).await?;
    let (clippings_count, books_count) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM clipping_manager_clipping WHERE user_id = $1 AND NOT deleted),
                (SELECT count(*) FROM clipping_manager_book WHERE user_id = $1)",
    )
    .bind(user.id)
    .fetch_one(&app.db)
    .await?;

    let ctx = ctx.title("Browse Clippings").nav(Nav::Browse);
    render(
        &ctx,
        &BrowsePage {
            ctx: &ctx,
            filter,
            books,
            books_count,
            clippings,
            clippings_count,
            matching,
            page,
            pages,
        },
    )
}

pub async fn export(
    State(app): State<App>,
    user: User,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    let clippings = Filter::from_query(&query).fetch(&app.db, &user, None, 0).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"kindle-clippings-export.md\""),
        ],
        markdown(&clippings),
    )
        .into_response())
}

/// Expects the clippings ordered by book, those without a book last
fn markdown(clippings: &[Clipping]) -> String {
    let mut lines = vec!["# Quotes Collection".to_owned()];
    for (i, clipping) in clippings.iter().enumerate() {
        if i == 0 || clippings[i - 1].book_title != clipping.book_title {
            lines.push(match &clipping.book_title {
                Some(title) => format!("\n## Book: *{title}*\n"),
                None => "## Miscellaneous\n".to_owned(),
            });
        }
        let author = match clipping.author.as_str() {
            "" => String::new(),
            author => format!("— {author}"),
        };
        lines.push(format!("> \"{}\"{author}\n", clipping.content));
    }
    lines.join("\n")
}

#[derive(Template)]
#[template(path = "clippings/books.html")]
struct BooksPage<'a> {
    ctx: &'a Ctx,
    books: Vec<Book>,
}

pub async fn books(State(app): State<App>, user: User, ctx: Ctx) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    let books = books_with_clippings(&app.db, &user).await?;
    render(&ctx, &BooksPage { ctx: &ctx, books })
}

// ---------- random ----------

/// Up to `limit` different clippings. Mails leave out clippings without a book and excluded books.
pub async fn random_clippings(
    db: &PgPool,
    user_id: i32,
    limit: i64,
    for_mail: bool,
) -> sqlx::Result<Vec<Clipping>> {
    sqlx::query_as(
        "SELECT c.id, c.content, b.title AS book_title, '' AS author
         FROM clipping_manager_clipping c LEFT JOIN clipping_manager_book b ON b.id = c.book_id
         WHERE c.user_id = $1 AND NOT c.deleted AND (NOT $3 OR b.include_in_email)
         ORDER BY random() LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .bind(for_mail)
    .fetch_all(db)
    .await
}

#[derive(Template)]
#[template(path = "clippings/random.html")]
struct RandomPage<'a> {
    ctx: &'a Ctx,
    clipping: &'a Clipping,
    fullscreen: bool,
}

pub async fn random(state: State<App>, user: User, ctx: Ctx) -> Result<Response, AppError> {
    random_page(state, user, ctx, false).await
}

pub async fn random_fullscreen(
    state: State<App>,
    user: User,
    ctx: Ctx,
) -> Result<Response, AppError> {
    random_page(state, user, ctx, true).await
}

async fn random_page(
    State(app): State<App>,
    user: User,
    ctx: Ctx,
    fullscreen: bool,
) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    match random_clippings(&app.db, user.id, 1, false).await?.first() {
        Some(clipping) => render(&ctx, &RandomPage { ctx: &ctx, clipping, fullscreen }),
        None => Ok(Flash::new(Level::Warning, "You need to import your highlights first!")
            .redirect("/en/clippings/upload/")),
    }
}

// ---------- delete ----------

#[derive(Deserialize)]
pub struct DeleteForm {
    #[serde(rename = "clipping-id")]
    clipping_id: i32,
}

pub async fn delete(
    State(app): State<App>,
    user: User,
    headers: HeaderMap,
    Form(form): Form<DeleteForm>,
) -> Result<Response, AppError> {
    let book_not_empty: Option<bool> = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM clipping_manager_clipping other
                        WHERE other.book_id = c.book_id AND other.id <> c.id AND NOT other.deleted)
         FROM clipping_manager_clipping c WHERE c.id = $1 AND c.user_id = $2",
    )
    .bind(form.clipping_id)
    .bind(user.id)
    .fetch_optional(&app.db)
    .await?;
    let Some(book_not_empty) = book_not_empty else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    // Keeps the hash, so that importing the same file again doesn't bring the clipping back
    sqlx::query(
        "UPDATE clipping_manager_clipping
         SET content = '', book_id = NULL, author_name = '', url = '', deleted = true
         WHERE id = $1 AND user_id = $2",
    )
    .bind(form.clipping_id)
    .bind(user.id)
    .execute(&app.db)
    .await?;

    // Back to the filtered list, unless the filter was a book which is gone now
    let previous = headers
        .get(header::REFERER)
        .and_then(|referer| referer.to_str().ok())
        .and_then(|referer| referer.find(BROWSE).map(|start| &referer[start..]))
        .and_then(local_path);
    Ok(redirect(previous.filter(|_| book_not_empty).unwrap_or(BROWSE)))
}

pub async fn delete_account(
    State(app): State<App>,
    user: User,
    jar: CookieJar,
) -> Result<Response, AppError> {
    let mut tx = app.db.begin().await?;
    for table in [
        "clipping_manager_clipping",
        "clipping_manager_book",
        "clipping_manager_emaildelivery",
        "account_emailaddress",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE user_id = $1")))
            .bind(user.id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM auth_user WHERE id = $1").bind(user.id).execute(&mut *tx).await?;
    // Fails for staff who edited pages in Django CMS, its tables still refer to them
    tx.commit().await?;

    auth::end_session(&app, &jar).await?;
    let deleted = Flash::new(Level::Success, "Your account and all your data have been deleted.");
    Ok((CookieJar::new().add(auth::removal_cookie()), deleted.redirect("/")).into_response())
}

// ---------- import ----------

#[derive(Template)]
#[template(path = "clippings/upload.html")]
struct UploadPage<'a> {
    ctx: &'a Ctx,
}

pub async fn upload_page(_: User, ctx: Ctx) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    render(&ctx, &UploadPage { ctx: &ctx })
}

#[derive(Template)]
#[template(path = "clippings/upload_plaintext.html")]
struct PlaintextPage<'a> {
    ctx: &'a Ctx,
}

pub async fn plaintext_page(_: User, ctx: Ctx) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    render(&ctx, &PlaintextPage { ctx: &ctx })
}

struct Upload {
    file: String,
    fields: HashMap<String, String>,
}

/// Reads the form. The error is meant for the user.
async fn read_upload(mut form: Multipart) -> Result<Upload, Flash> {
    let failed = |error: MultipartError| {
        let text = match error.status() {
            StatusCode::PAYLOAD_TOO_LARGE => "The file is too large.",
            _ => "Could not process the uploaded file",
        };
        Flash::new(Level::Error, text)
    };
    let mut upload = Upload { file: String::new(), fields: HashMap::new() };
    while let Some(field) = form.next_field().await.map_err(failed)? {
        let name = field.name().unwrap_or_default().to_owned();
        let text = parser::decode(&field.bytes().await.map_err(failed)?);
        if name == "clippings_file" {
            upload.file = text;
        } else {
            upload.fields.insert(name, text.trim().to_owned());
        }
    }
    if upload.file.is_empty() {
        return Err(Flash::new(Level::Error, "The submitted file is empty."));
    }
    Ok(upload)
}

pub async fn upload(
    State(app): State<App>,
    user: User,
    headers: HeaderMap,
    form: Multipart,
) -> Result<Response, AppError> {
    let upload = match read_upload(form).await {
        Ok(upload) => upload,
        Err(message) => return Ok(message.redirect("/en/clippings/upload/")),
    };
    // Raw files are kept to be able to improve the parser
    let language: Option<String> = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(255).collect());
    sqlx::query(
        "INSERT INTO clipping_manager_myclippingsfile (content, uploaded_at, language_header)
         VALUES ($1, now(), $2)",
    )
    .bind(&upload.file)
    .bind(language)
    .execute(&app.db)
    .await?;

    let books = tokio::task::spawn_blocking(move || {
        parser::kindle(&upload.file)
            .into_iter()
            .map(|(title, clippings)| (Some(NewBook { title, author: String::new() }), clippings))
            .collect()
    })
    .await?;
    let imported = import(&app.db, &user, books).await?;
    let text = format!(
        "Successfully imported {} new clippings from {} books",
        imported.clippings, imported.books
    );
    Ok(Flash::new(Level::Success, text).redirect("/en/clippings/"))
}

pub async fn upload_plaintext(
    State(app): State<App>,
    user: User,
    form: Multipart,
) -> Result<Response, AppError> {
    let page = "/en/clippings/upload-plaintext/";
    let mut upload = match read_upload(form).await {
        Ok(upload) => upload,
        Err(message) => return Ok(message.redirect(page)),
    };
    let book = upload
        .fields
        .remove("book_title")
        .filter(|title| !title.is_empty())
        .map(|title| NewBook { title, author: upload.fields.remove("author").unwrap_or_default() });
    let imported = import(&app.db, &user, vec![(book, parser::plaintext(&upload.file))]).await?;
    let text = format!("Successfully uploaded {} clippings.", imported.clippings);
    Ok(Flash::new(Level::Success, text).redirect(page))
}

pub struct NewBook {
    pub title: String,
    pub author: String,
}

#[derive(Debug, PartialEq)]
pub struct Imported {
    pub books: u64,
    pub clippings: u64,
}

/// Adds the clippings the user doesn't have yet, in any book, and didn't delete either
pub async fn import(
    db: &PgPool,
    user: &User,
    books: Vec<(Option<NewBook>, Vec<String>)>,
) -> sqlx::Result<Imported> {
    const MAX_LENGTH: usize = 500;
    let shorten = |text: &str| text.chars().take(MAX_LENGTH).collect::<String>();
    let mut imported = Imported { books: 0, clippings: 0 };
    let mut tx = db.begin().await?;
    // One import per user at a time. The key space is separate from the one for signups.
    sqlx::query("SELECT pg_advisory_xact_lock(1, $1)").bind(user.id).execute(&mut *tx).await?;

    for (book, clippings) in books {
        let book_id: Option<i32> = match book {
            None => None,
            Some(book) => {
                let title = shorten(&book.title);
                imported.books += sqlx::query(
                    "INSERT INTO clipping_manager_book (user_id, title, author_name, include_in_email)
                     VALUES ($1, $2, $3, true) ON CONFLICT (title, user_id) DO NOTHING",
                )
                .bind(user.id)
                .bind(&title)
                .bind(shorten(&book.author))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                sqlx::query_scalar(
                    "SELECT id FROM clipping_manager_book WHERE user_id = $1 AND title = $2",
                )
                .bind(user.id)
                .bind(&title)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        let hashes: Vec<String> =
            clippings.iter().map(|content| auth::hex(&Md5::digest(content))).collect();
        imported.clippings += sqlx::query(
            "INSERT INTO clipping_manager_clipping (user_id, book_id, content, content_hash, deleted, created_at)
             SELECT $1, $2, new.content, new.hash, false, now()
             FROM (SELECT DISTINCT ON (hash) content, hash, position
                   FROM unnest($3::text[], $4::text[]) WITH ORDINALITY AS file (content, hash, position)
                   ORDER BY hash, position) new
             WHERE NOT EXISTS (SELECT 1 FROM clipping_manager_clipping old
                               WHERE old.user_id = $1 AND old.content_hash = new.hash)
             ORDER BY new.position",
        )
        .bind(user.id)
        .bind(book_id)
        .bind(&clippings)
        .bind(&hashes)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    tx.commit().await?;
    Ok(imported)
}

// ---------- statistics ----------

#[derive(Template)]
#[template(path = "clippings/statistics.html")]
struct StatisticsPage<'a> {
    ctx: &'a Ctx,
    /// Groups of title and value
    statistics: [Vec<(&'static str, String)>; 3],
}

pub async fn statistics(
    State(app): State<App>,
    user: User,
    ctx: Ctx,
) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    let books = books_with_clippings(&app.db, &user).await?;
    let contents: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM clipping_manager_clipping WHERE user_id = $1 AND NOT deleted",
    )
    .bind(user.id)
    .fetch_all(&app.db)
    .await?;
    let words: Vec<usize> = contents
        .iter()
        .map(|content| content.split(parser::is_space).filter(|word| !word.is_empty()).count())
        .collect();

    // Users with more clippings or books than this one
    let (more_clippings, more_books): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM (SELECT 1 FROM clipping_manager_clipping WHERE NOT deleted
                                       GROUP BY user_id HAVING count(*) > $1) a),
                (SELECT count(*) FROM (SELECT 1 FROM clipping_manager_clipping
                                       WHERE book_id IS NOT NULL
                                       GROUP BY user_id HAVING count(DISTINCT book_id) > $2) b)",
    )
    .bind(contents.len() as i64)
    .bind(books.len() as i64)
    .fetch_one(&app.db)
    .await?;

    let describe = |book: Option<&Book>| {
        book.map(|book| format!("{} ({} clippings)", book.title, book.clippings))
            .unwrap_or_default()
    };
    let optional = |value: Option<usize>| value.map(|value| value.to_string()).unwrap_or_default();
    let mean = |sum: usize, count: usize| optional(sum.checked_div(count));
    let rank = |better: i64| match contents.len() {
        0 => String::new(),
        _ => format!("You are #{}", better + 1),
    };
    let in_books: i64 = books.iter().map(|book| book.clippings).sum();
    let statistics = [
        vec![
            ("Number of clippings", contents.len().to_string()),
            ("Number of books", books.len().to_string()),
            ("Book with most clippings", describe(books.iter().max_by_key(|book| book.clippings))),
            ("Book with least clippings", describe(books.iter().min_by_key(|book| book.clippings))),
        ],
        vec![
            ("Mean clippings per book", mean(in_books as usize, books.len())),
            ("Words in longest clipping", optional(words.iter().max().copied())),
            ("Words in shortest clipping", optional(words.iter().min().copied())),
            ("Mean word count", mean(words.iter().sum(), words.len())),
        ],
        vec![
            ("Clippings number rank", rank(more_clippings)),
            ("Books number rank", rank(more_books)),
        ],
    ];
    render(&ctx, &StatisticsPage { ctx: &ctx, statistics })
}

#[derive(sqlx::FromRow)]
struct Totals {
    users: i64,
    active_users: i64,
    clippings: i64,
    books: i64,
    deliveries: i64,
}

#[derive(Template)]
#[template(path = "clippings/admin_statistics.html")]
struct AdminStatisticsPage<'a> {
    ctx: &'a Ctx,
    totals: Totals,
    top_users: Vec<(String, i64)>,
}

pub async fn admin_statistics(
    _: Staff,
    State(app): State<App>,
    ctx: Ctx,
) -> Result<Response, AppError> {
    let ctx = dashboard_ctx(ctx);
    let totals = sqlx::query_as(
        "SELECT (SELECT count(*) FROM auth_user) AS users,
                (SELECT count(DISTINCT user_id) FROM clipping_manager_clipping
                 WHERE created_at > now() - interval '12 months') AS active_users,
                (SELECT count(*) FROM clipping_manager_clipping WHERE NOT deleted) AS clippings,
                (SELECT count(*) FROM clipping_manager_book) AS books,
                (SELECT count(*) FROM clipping_manager_emaildelivery d WHERE active AND EXISTS (
                    SELECT 1 FROM clipping_manager_clipping c JOIN clipping_manager_book b ON b.id = c.book_id
                    WHERE c.user_id = d.user_id AND NOT c.deleted AND b.include_in_email)) AS deliveries",
    )
    .fetch_one(&app.db)
    .await?;
    let top_users = sqlx::query_as(
        "SELECT u.email, count(*) FROM auth_user u JOIN clipping_manager_clipping c ON c.user_id = u.id
         GROUP BY u.id ORDER BY count(*) DESC, u.id LIMIT 30",
    )
    .fetch_all(&app.db)
    .await?;
    render(&ctx, &AdminStatisticsPage { ctx: &ctx, totals, top_users })
}
