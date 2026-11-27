//! Outgoing mail: sign-in links. Any provider that takes SMTP works (Resend,
//! Amazon SES, Postmark, Mailgun, SendGrid, a server of your own); which one
//! is a line in `lacho.toml`:
//!
//! ```toml
//! [mail]
//! from = "Lacho <login@example.com>"
//! smtp = "smtps://smtp.resend.com:465"
//! username = "resend"
//! password = "${RESEND_API_KEY}"
//! ```
//!
//! `smtps://` is TLS from the start (port 465); `smtp://` upgrades with
//! STARTTLS and refuses a server that cannot (port 587); `smtp://…?tls=none`
//! is plain, for a mail catcher on this machine.

use anyhow::{Context, Result};
use lettre::message::{header::ContentType, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

/// `[mail]` in `lacho.toml`.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailConfig {
    /// The sender, `Name <address>` or a bare address.
    pub from: String,
    /// The SMTP server: `smtps://host:465`, `smtp://host:587` (STARTTLS),
    /// or `smtp://host:1025?tls=none`. A user and password in the URL work
    /// too; `username` and `password` here take their place.
    pub smtp: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

/// Sends mail through the configured server.
#[derive(Clone)]
pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl std::fmt::Debug for Mailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mailer").field("from", &self.from.to_string()).finish()
    }
}

impl Mailer {
    pub fn new(cfg: &MailConfig) -> Result<Self> {
        let from: Mailbox = cfg.from.trim().parse().with_context(|| format!("[mail].from {:?}", cfg.from))?;
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::from_url(&smtp_url(cfg.smtp.trim()))
            .with_context(|| "[mail].smtp is not an smtp:// or smtps:// URL")?;
        if !cfg.username.is_empty() || !cfg.password.is_empty() {
            builder = builder.credentials(Credentials::new(cfg.username.clone(), cfg.password.clone()));
        }
        Ok(Self { transport: builder.build(), from })
    }

    pub fn from(&self) -> &Mailbox {
        &self.from
    }

    /// Send one message with a plain text and an HTML body.
    pub async fn send(&self, to: &str, subject: &str, text: String, html: String) -> Result<()> {
        let to: Mailbox = to.parse().with_context(|| format!("address {to:?}"))?;
        let message = Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(subject)
            .multipart(
                MultiPart::alternative()
                    .singlepart(SinglePart::builder().header(ContentType::TEXT_PLAIN).body(text))
                    .singlepart(SinglePart::builder().header(ContentType::TEXT_HTML).body(html)),
            )
            .context("build the message")?;
        self.transport.send(message).await.context("send through the SMTP server")?;
        Ok(())
    }
}

/// `smtp://` alone means STARTTLS, required: a password never goes over a
/// plain connection unless the URL says `tls=none`. (The mail library reads
/// a bare `smtp://` as plain.)
fn smtp_url(url: &str) -> String {
    if !url.starts_with("smtp://") {
        return url.to_string();
    }
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let mut params: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
    let tls = params.iter().position(|p| p.starts_with("tls="));
    match tls.map(|i| params[i]) {
        Some("tls=none") => {
            params.remove(tls.unwrap());
        }
        Some(_) => {}
        None => params.push("tls=required"),
    }
    if params.is_empty() { base.to_string() } else { format!("{base}?{}", params.join("&")) }
}

/// The sign-in mail for `url`.
pub fn sign_in_message(url: &str, minutes: i64) -> (String, String, String) {
    let subject = "Sign in to Lacho".to_string();
    let text = format!("Sign in to Lacho:\n\n{url}\n\nThe link works once and expires in {minutes} minutes. If you did not ask for it, ignore this mail.\n");
    let escaped = url.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let html = format!(
        "<p>Sign in to Lacho:</p><p><a href=\"{escaped}\">Sign in</a></p><p>The link works once and expires in {minutes} minutes. If you did not ask for it, ignore this mail.</p>"
    );
    (subject, text, html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_with_a_url_and_a_key_makes_a_mailer() {
        let cfg = MailConfig {
            from: "Lacho <login@example.com>".into(),
            smtp: "smtps://smtp.resend.com:465".into(),
            username: "resend".into(),
            password: "re_key".into(),
        };
        let mailer = Mailer::new(&cfg).unwrap();
        assert_eq!(mailer.from().email.to_string(), "login@example.com");
        for smtp in ["smtp://smtp.example.com:587", "smtp://127.0.0.1:1025?tls=none", "smtps://user:pass@mail.example.com"] {
            Mailer::new(&MailConfig { smtp: smtp.into(), ..cfg.clone() }).unwrap();
        }
        assert!(Mailer::new(&MailConfig { smtp: "https://api.resend.com".into(), ..cfg.clone() }).is_err());
        assert!(Mailer::new(&MailConfig { from: "not an address".into(), ..cfg }).is_err());
    }

    #[test]
    fn plain_smtp_is_only_what_the_url_asks_for() {
        assert_eq!(smtp_url("smtp://mail.example.com:587"), "smtp://mail.example.com:587?tls=required");
        assert_eq!(smtp_url("smtp://mail.example.com:587?tls=opportunistic"), "smtp://mail.example.com:587?tls=opportunistic");
        assert_eq!(smtp_url("smtp://127.0.0.1:1025?tls=none"), "smtp://127.0.0.1:1025");
        assert_eq!(smtp_url("smtps://smtp.resend.com:465"), "smtps://smtp.resend.com:465");
    }

    #[test]
    fn the_sign_in_mail_carries_the_link() {
        let (subject, text, html) = sign_in_message("https://lacho.dev/login/verify?token=a&b", 15);
        assert_eq!(subject, "Sign in to Lacho");
        assert!(text.contains("https://lacho.dev/login/verify?token=a&b"));
        assert!(html.contains("href=\"https://lacho.dev/login/verify?token=a&amp;b\""));
        assert!(text.contains("15 minutes"));
    }
}
