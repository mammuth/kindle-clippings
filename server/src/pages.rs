//! Public pages

use crate::web::{App, AppError, Ctx, Nav, render};
use askama::Template;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};

macro_rules! page {
    ($handler:ident, $template:literal, $title:literal, $nav:expr) => {
        pub async fn $handler(ctx: Ctx) -> Result<Response, AppError> {
            #[derive(Template)]
            #[template(path = $template)]
            struct Page<'a> {
                ctx: &'a Ctx,
            }
            let ctx = ctx.title($title).nav($nav);
            render(&ctx, &Page { ctx: &ctx })
        }
    };
}

page!(home, "pages/home.html", "Home", Nav::Home);
page!(contact, "pages/contact.html", "Contact", Nav::Contact);
page!(support, "pages/support.html", "❤️ Support The Project", Nav::Support);
page!(privacy_policy, "pages/privacy_policy.html", "Privacy Policy", Nav::None);

pub async fn robots(State(app): State<App>) -> String {
    format!("User-agent: *\nDisallow:\n\nSitemap: {}/sitemap.xml\n", app.config.site_url)
}

pub async fn sitemap(State(app): State<App>) -> impl IntoResponse {
    let urls: String = ["", "contact/", "privacy-policy/", "support/"]
        .map(|page| format!("<url><loc>{}/en/{page}</loc></url>\n", app.config.site_url))
        .concat();
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{urls}</urlset>\n"
    );
    ([(header::CONTENT_TYPE, "application/xml")], xml)
}
