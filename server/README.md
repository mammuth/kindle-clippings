# Reading Notes, Rust server

The Django app in this repository as one Rust binary (axum, sqlx, askama), with the same database, URLs
and pages.

## Run it

```sh
cd server
docker compose up --build            # http://localhost:8080, mails are only logged

cargo run -- serve                   # or directly, needs the variables below
cargo run -- deliver daily           # sends highlights; also: weekly, biweekly
DATABASE_URL=postgres://postgres@localhost/postgres cargo test   # creates a database per test
```

| Variable | |
|---|---|
| `DATABASE_URL` | required |
| `SECRET_KEY` | required. Signs sessions and links, the same value as in the Django app |
| `EMAIL_URL` | required. `smtp://user:password@host:587/?tls=True` or `console:` |
| `SITE_URL` | default `https://reading-notes.com`. Used for links in mails and Secure cookies |
| `BIND` | default `0.0.0.0:8080` |
| `EMAIL_DELIVERY_ALLOWLIST` | comma separated. If set, highlights only go to these addresses (staging) |
| `EMAIL_DELIVERY_PAUSE` | seconds between two highlight mails, default 3 |
| `SENTRY_DSN` | optional |

There is no admin user to create: `UPDATE auth_user SET is_staff = true WHERE email = '…'` gives
access to the statistics and the donation request.

## Layout

```
src/web.rs        router, middleware, page context, flash messages, errors
src/auth.rs       passwords, sessions, sign in, sign up, password reset
src/clippings.rs  browse, import, export, delete, random, statistics
src/delivery.rs   mail settings, donation request, sending
src/parser.rs     My Clippings.txt and plain text files
src/pages.rs      public pages, content in templates/pages
src/tests.rs      integration tests through the router
src/bin/corpus.rs runs the parser over many files
```

## Decisions

- **The schema, passwords and sessions are Django's formats**, shared with the Django app in this
  repository. Both can run on one database, and the migrations only add what is missing.
- **No CSRF tokens.** Unsafe requests from other origins are rejected based on the `Sec-Fetch-Site`
  and `Origin` headers. The reverse proxy has to keep the `Host` header.
- **`deliver daily` can run several times a day** to retry failed mails. Each run sends to everyone who
  hasn't got a mail that day (UTC). It exits with an error if mails failed and none was sent all day.

## Changing the parser

Existing clippings must keep their exact text, or people get duplicates when they upload their file
again. To compare the parser before and after a change, run it over a folder of real files:

```sh
cargo run --release --bin corpus -- corpus/ > before.tsv   # one line per file, with a digest
cargo run --release --bin corpus -- corpus/ --formats      # position lines not understood
```
