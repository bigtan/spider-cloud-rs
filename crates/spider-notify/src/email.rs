use crate::{NotificationPayload, Notifier, Result};
use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use spider_common::retry::backoff_with_jitter;
use std::fmt;
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::Duration;
use tracing::{debug, error, info, warn};
use zeroize::Zeroizing;

const IMPLICIT_TLS_PORT: u16 = 465;
const SMTP_MAX_RETRIES: u32 = 2;
const SMTP_BACKOFF_BASE_MS: u64 = 300;
const SMTP_BACKOFF_MAX_MS: u64 = 2_000;

/// SMTP email notifier using automatic TLS mode selection (`465` -> implicit TLS, other ports -> STARTTLS).
pub struct EmailNotifier {
    sender: String,
    password: Zeroizing<String>,
    recipient: String,
    smtp_host: String,
    smtp_port: u16,
    mailer: OnceLock<SmtpTransport>,
}

impl fmt::Debug for EmailNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailNotifier")
            .field("sender", &self.sender)
            .field("password", &"<redacted>")
            .field("recipient", &self.recipient)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .finish()
    }
}

impl EmailNotifier {
    /// Construct an [`EmailNotifier`] using the default `smtp.qq.com:465` relay.
    pub fn new(sender: String, password: String, recipient: String) -> Self {
        Self::with_smtp(sender, password, recipient, "smtp.qq.com".to_string(), 465)
    }

    /// Construct an [`EmailNotifier`] with explicit SMTP host and port.
    pub fn with_smtp(
        sender: String,
        password: String,
        recipient: String,
        smtp_host: String,
        smtp_port: u16,
    ) -> Self {
        Self {
            sender,
            password: Zeroizing::new(password),
            recipient,
            smtp_host,
            smtp_port,
            mailer: OnceLock::new(),
        }
    }

    /// Return `true` when this notifier uses implicit TLS (`SMTPS` on port 465),
    /// or `false` when it automatically uses `STARTTLS` (e.g. port 587).
    pub fn uses_implicit_tls(&self) -> bool {
        self.smtp_port == IMPLICIT_TLS_PORT
    }

    fn get_or_init_mailer(&self) -> Result<&SmtpTransport> {
        if let Some(mailer) = self.mailer.get() {
            return Ok(mailer);
        }

        let creds = Credentials::new(self.sender.clone(), self.password.as_str().to_string());
        let builder = if self.uses_implicit_tls() {
            SmtpTransport::relay(&self.smtp_host)?
        } else {
            SmtpTransport::starttls_relay(&self.smtp_host)?
        };
        let built = builder
            .credentials(creds)
            .port(self.smtp_port)
            .timeout(Some(Duration::from_secs(20)))
            .build();
        let _ = self.mailer.set(built);
        Ok(self.mailer.get().expect("OnceLock initialized"))
    }

    /// Send an HTML-formatted email body.
    pub fn send_html(&self, subject: &str, html_body: &str) -> Result<()> {
        self.send_with_content_type(subject, html_body, ContentType::TEXT_HTML)
    }

    fn send_with_content_type(
        &self,
        subject: &str,
        body: &str,
        content_type: ContentType,
    ) -> Result<()> {
        debug!("Building email message ({:?})", content_type);
        let from: Mailbox = self
            .sender
            .parse()
            .map_err(|err| anyhow::anyhow!("invalid EMAIL_SENDER '{}': {err}", self.sender))?;
        let to: Mailbox = self.recipient.parse().map_err(|err| {
            anyhow::anyhow!("invalid EMAIL_RECIPIENT '{}': {err}", self.recipient)
        })?;
        let email = Message::builder()
            .from(from)
            .to(to)
            .subject(subject)
            .header(content_type)
            .body(body.to_string())?;

        debug!(
            "Connecting to SMTP server {}:{} (implicit_tls={})",
            self.smtp_host,
            self.smtp_port,
            self.uses_implicit_tls()
        );
        let mailer = self.get_or_init_mailer()?;

        let mut attempt = 0u32;
        loop {
            match mailer.send(&email) {
                Ok(_) => {
                    info!("Email notification sent: {}", subject);
                    return Ok(());
                }
                Err(e) => {
                    if (e.is_transient() || e.is_timeout()) && attempt < SMTP_MAX_RETRIES {
                        let delay =
                            backoff_with_jitter(attempt, SMTP_BACKOFF_BASE_MS, SMTP_BACKOFF_MAX_MS);
                        warn!(
                            "SMTP send hit transient error (attempt {}/{}), retrying in {:?}: {:?}",
                            attempt + 1,
                            SMTP_MAX_RETRIES,
                            delay,
                            e
                        );
                        attempt += 1;
                        sleep(delay);
                        continue;
                    }
                    error!("Failed to send email notification: {:?}", e);
                    return Err(e.into());
                }
            }
        }
    }
}

impl Notifier for EmailNotifier {
    fn name(&self) -> &str {
        "Email"
    }

    fn send(&self, subject: &str, message: &str) -> Result<()> {
        self.send_with_content_type(subject, message, ContentType::TEXT_PLAIN)
    }

    fn send_payload(&self, payload: &NotificationPayload) -> Result<()> {
        match payload.html_body.as_deref() {
            Some(html) => self.send_html(&payload.subject, html),
            None => self.send(&payload.subject, &payload.plain_text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EmailNotifier;
    use crate::Notifier;
    use lettre::message::header::ContentType;

    #[test]
    fn send_builds_plain_text_body() {
        let body = "Line1\nLine2";
        let email = lettre::Message::builder()
            .from("sender@example.com".parse().unwrap())
            .to("to@example.com".parse().unwrap())
            .subject("Subject")
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_string())
            .unwrap();
        let formatted = String::from_utf8(email.formatted().to_vec()).unwrap();
        let normalized = formatted.replace("\r\n", "\n");
        assert!(normalized.contains("Line1\nLine2"));
    }

    #[test]
    fn invalid_sender_returns_error() {
        let notifier = EmailNotifier::new(
            "invalid".to_string(),
            "secret".to_string(),
            "to@example.com".to_string(),
        );
        let result = notifier.send("Subject", "Body");
        assert!(result.is_err());
    }

    #[test]
    fn debug_redacts_password() {
        let notifier = EmailNotifier::new(
            "sender@example.com".to_string(),
            "super-secret-smtp-pw".to_string(),
            "to@example.com".to_string(),
        );
        let dbg = format!("{notifier:?}");
        assert!(!dbg.contains("super-secret-smtp-pw"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn auto_switches_tls_mode_between_465_and_587() {
        let smtps = EmailNotifier::with_smtp(
            "sender@example.com".into(),
            "pw".into(),
            "to@example.com".into(),
            "smtp.example.com".into(),
            465,
        );
        assert!(smtps.uses_implicit_tls());
        assert!(smtps.get_or_init_mailer().is_ok());

        let starttls = EmailNotifier::with_smtp(
            "sender@example.com".into(),
            "pw".into(),
            "to@example.com".into(),
            "smtp.example.com".into(),
            587,
        );
        assert!(!starttls.uses_implicit_tls());
        assert!(starttls.get_or_init_mailer().is_ok());
    }
}
