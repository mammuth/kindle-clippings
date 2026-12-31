use anyhow::{Context, bail};
use lettre::message::header::{ContentType, HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use percent_encoding::percent_decode_str;

const DOMAIN: &str = "maxi-muth.de";
const FROM: &str = "kindle-clippings@maxi-muth.de";

pub enum Mailer {
    Smtp(AsyncSmtpTransport<Tokio1Executor>),
    Console,
    #[cfg(test)]
    Memory(std::sync::Mutex<Vec<Mail>>),
}

impl Mailer {
    pub fn from_url(url: &str) -> anyhow::Result<Self> {
        if url.starts_with("console") {
            return Ok(Self::Console);
        }
        let server = SmtpServer::parse(url)?;
        let builder = match server.security {
            Security::StartTls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&server.host)?
            }
            Security::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&server.host)?,
            Security::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&server.host),
        }
        .port(server.port);
        Ok(Self::Smtp(match server.credentials {
            Some((user, password)) => builder.credentials(Credentials::new(user, password)).build(),
            None => builder.build(),
        }))
    }

    pub async fn send(&self, mail: Mail) -> anyhow::Result<()> {
        let message = mail.message()?;
        match self {
            Self::Smtp(transport) => {
                transport.send(message).await?;
            }
            Self::Console => tracing::info!("mail to {}: {}\n{}", mail.to, mail.subject, mail.text),
            #[cfg(test)]
            Self::Memory(outbox) => outbox.lock().unwrap().push(mail),
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct Mail {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: Option<String>,
    /// Has to unsubscribe on POST without a session, see RFC 8058
    pub unsubscribe_url: Option<String>,
}

impl Mail {
    fn message(&self) -> anyhow::Result<Message> {
        let mut message = Message::builder()
            .from(FROM.parse::<Mailbox>()?)
            .to(Mailbox::new(None, self.to.parse().context("recipient address")?))
            .subject(&self.subject)
            .message_id(Some(format!("<{:032x}@{DOMAIN}>", rand::random::<u128>())));
        if let Some(url) = &self.unsubscribe_url {
            let header =
                |name, value| HeaderValue::new(HeaderName::new_from_ascii_str(name), value);
            message = message
                .raw_header(header("List-Unsubscribe", format!("<{url}>")))
                .raw_header(header("List-Unsubscribe-Post", "List-Unsubscribe=One-Click".into()));
        }
        Ok(match &self.html {
            Some(html) => message
                .multipart(MultiPart::alternative_plain_html(self.text.clone(), html.clone()))?,
            None => message.header(ContentType::TEXT_PLAIN).body(self.text.clone())?,
        })
    }
}

#[derive(Debug, PartialEq)]
enum Security {
    None,
    StartTls,
    Tls,
}

#[derive(Debug, PartialEq)]
struct SmtpServer {
    host: String,
    port: u16,
    credentials: Option<(String, String)>,
    security: Security,
}

impl SmtpServer {
    /// Parses Django's EMAIL_URL. The deployed value has an unescaped `@` in the user name and no
    /// usable port, which strict URL parsers reject.
    fn parse(url: &str) -> anyhow::Result<Self> {
        let (scheme, rest) = url.split_once("://").context("EMAIL_URL: missing scheme")?;
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let enabled = |name: &str| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .any(|(key, value)| key == name && value.to_lowercase().starts_with("true"))
        };
        let security = match scheme {
            "smtps" => Security::StartTls, // sic, that is what dj-email-url does
            "smtp" if enabled("ssl") => Security::Tls,
            "smtp" if enabled("tls") => Security::StartTls,
            "smtp" => Security::None,
            _ => bail!("EMAIL_URL: unsupported scheme {scheme}"),
        };
        let (credentials, address) = match rest.rsplit_once('@') {
            Some((credentials, address)) => (Some(credentials), address),
            None => (None, rest),
        };
        let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
        let address = address.trim_end_matches('/');
        let (host, port) = match address.split_once(':') {
            Some((host, port)) => (host, port.parse().context("EMAIL_URL: invalid port")?),
            None => (
                address,
                match security {
                    Security::None => 25,
                    Security::StartTls => 587,
                    Security::Tls => 465,
                },
            ),
        };
        if host.is_empty() {
            bail!("EMAIL_URL: missing host");
        }
        Ok(Self {
            host: host.into(),
            port,
            credentials: credentials
                .map(|c| c.split_once(':').unwrap_or((c, "")))
                .map(|(user, password)| (decode(user), decode(password))),
            security,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_messages() {
        let url = format!("https://reading-notes.com/unsubscribe/2611-{}/", "a".repeat(40));
        let mut mail = Mail {
            to: "reader@example.com".into(),
            text: "text".into(),
            html: Some("<b>html</b>".into()),
            unsubscribe_url: Some(url.clone()),
            ..Default::default()
        };
        let raw = |mail: &Mail| String::from_utf8(mail.message().unwrap().formatted()).unwrap();
        let unfolded = raw(&mail).replace("\r\n ", " ").replace("  ", " ");
        assert!(unfolded.contains(&format!("\r\nList-Unsubscribe: <{url}>\r\n")), "{unfolded}");
        assert!(unfolded.contains("\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"));
        assert!(unfolded.contains("multipart/alternative"));
        assert!(unfolded.find("text/plain").unwrap() < unfolded.find("text/html").unwrap());

        (mail.html, mail.unsubscribe_url) = (None, None);
        let plain = raw(&mail);
        assert!(plain.contains("text/plain") && !plain.contains("multipart"));
        assert!(!plain.contains("List-Unsubscribe"));
    }

    #[test]
    fn parses_email_urls() {
        let server = |url| SmtpServer::parse(url).unwrap();
        assert_eq!(
            server("smtp://me@example.com:p%40ss@mail.example.com?tls=True:587"),
            SmtpServer {
                host: "mail.example.com".into(),
                port: 587,
                credentials: Some(("me@example.com".into(), "p@ss".into())),
                security: Security::StartTls,
            }
        );
        assert_eq!(server("smtp://u:p@h:2525/?ssl=True").security, Security::Tls);
        assert_eq!(server("smtp://u:p@h:2525/?ssl=True").port, 2525);
        assert_eq!(server("smtp://localhost:1025").credentials, None);
        assert!(SmtpServer::parse("mail.example.com").is_err());
        assert!(SmtpServer::parse("smtp://").is_err());
    }
}
