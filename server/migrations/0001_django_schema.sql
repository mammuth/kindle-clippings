-- The tables this app uses, with the columns and constraints Django 1.11 / allauth gave them. On the
-- production database every statement is a no-op, so the Django app can keep running against it.

CREATE TABLE IF NOT EXISTS auth_user (
    id serial PRIMARY KEY,
    password varchar(128) NOT NULL,
    last_login timestamptz,
    is_superuser boolean NOT NULL,
    username varchar(150) NOT NULL UNIQUE,
    first_name varchar(30) NOT NULL,
    last_name varchar(30) NOT NULL,
    email varchar(254) NOT NULL,
    is_staff boolean NOT NULL,
    is_active boolean NOT NULL,
    date_joined timestamptz NOT NULL
);

CREATE TABLE IF NOT EXISTS account_emailaddress (
    id serial PRIMARY KEY,
    email varchar(254) NOT NULL UNIQUE,
    verified boolean NOT NULL,
    "primary" boolean NOT NULL,
    user_id integer NOT NULL REFERENCES auth_user (id) DEFERRABLE INITIALLY DEFERRED
);
CREATE INDEX IF NOT EXISTS account_emailaddress_user_id_2c513194 ON account_emailaddress (user_id);

CREATE TABLE IF NOT EXISTS django_session (
    session_key varchar(40) PRIMARY KEY,
    session_data text NOT NULL,
    expire_date timestamptz NOT NULL
);
CREATE INDEX IF NOT EXISTS django_session_expire_date_a5c62663 ON django_session (expire_date);

CREATE TABLE IF NOT EXISTS clipping_manager_book (
    id serial PRIMARY KEY,
    title varchar(500) NOT NULL,
    user_id integer NOT NULL REFERENCES auth_user (id) DEFERRABLE INITIALLY DEFERRED,
    author_name varchar(500) NOT NULL,
    include_in_email boolean NOT NULL,
    UNIQUE (title, user_id)
);
CREATE INDEX IF NOT EXISTS clipping_manager_book_user_id_99f3c8c2 ON clipping_manager_book (user_id);

CREATE TABLE IF NOT EXISTS clipping_manager_clipping (
    id serial PRIMARY KEY,
    content text NOT NULL,
    book_id integer REFERENCES clipping_manager_book (id) DEFERRABLE INITIALLY DEFERRED,
    user_id integer NOT NULL REFERENCES auth_user (id) DEFERRABLE INITIALLY DEFERRED,
    author_name varchar(500),
    url varchar(200),
    content_hash varchar(100),
    deleted boolean NOT NULL,
    UNIQUE (user_id, book_id, content_hash)
);
CREATE INDEX IF NOT EXISTS clipping_manager_clipping_book_id_c2523f78 ON clipping_manager_clipping (book_id);
CREATE INDEX IF NOT EXISTS clipping_manager_clipping_user_id_d5173f71 ON clipping_manager_clipping (user_id);

CREATE TABLE IF NOT EXISTS clipping_manager_emaildelivery (
    id serial PRIMARY KEY,
    interval smallint NOT NULL CHECK (interval >= 0),
    last_delivery timestamptz,
    user_id integer NOT NULL UNIQUE REFERENCES auth_user (id) DEFERRABLE INITIALLY DEFERRED,
    number_of_highlights smallint NOT NULL CHECK (number_of_highlights >= 0),
    active boolean NOT NULL,
    donation_request_last_sent_at timestamptz
);

CREATE TABLE IF NOT EXISTS clipping_manager_donationconfig (
    id serial PRIMARY KEY,
    email_content text NOT NULL,
    request_frequency varchar(20) NOT NULL,
    goal_amount varchar(100) NOT NULL,
    progress_percentage smallint NOT NULL CHECK (progress_percentage >= 0)
);

CREATE TABLE IF NOT EXISTS clipping_manager_myclippingsfile (
    id serial PRIMARY KEY,
    content text NOT NULL,
    uploaded_at timestamptz NOT NULL,
    language_header varchar(255)
);
