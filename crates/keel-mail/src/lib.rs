//! Sends the mail queued in keel's outbox (see `keel_core::mail`) through
//! SMTP. One background task sends due messages and records the outcome;
//! core schedules retries.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use keel_core::{Core, Mail, MailConfig};
use lettre::message::header::{ContentType, Header, HeaderName, HeaderValue};
use lettre::message::Mailbox;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

const MAIL_CONCURRENCY: usize = 4;
/// lettre's timeout, which its async transport applies to the TCP connect
/// alone, to each of the server's addresses in turn: the TLS handshake and
/// the server's answers have no bound of their own in lettre. Also the
/// bound on the check at startup, which only decides what to log.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The most one message may take, from connecting to the answer to QUIT,
/// and so the only bound on waiting for the server. A backstop for a
/// connection that stopped answering, not a deadline for a slow server: a
/// message given up on after the end of DATA may have been queued anyway,
/// and is retried. So it's as long as the outbox lease allows (LEASE_SECS,
/// 5 minutes, in keel_core::mail), less a minute: past the lease, the
/// message would be claimed and sent again while this send still runs.
const MAIL_TIMEOUT: Duration = Duration::from_secs(4 * 60);

/// The server's host if mail to it would go unencrypted over the network:
/// `smtp://` without `?tls=required` (STARTTLS), to another machine.
fn plain_over_network(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("smtp://")?;
    let (before, query) = rest.split_once('?').unwrap_or((rest, ""));
    if query.split('&').any(|p| p == "tls=required") {
        return None;
    }
    let authority = before.split('/').next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host_port.rsplit_once(':').map_or(host_port, |(h, _)| h),
    };
    let local = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    (!local).then_some(host)
}

/// `Auto-Submitted: auto-generated` (RFC 3834), so vacation responders
/// don't answer.
#[derive(Clone)]
struct AutoSubmitted;

impl Header for AutoSubmitted {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("Auto-Submitted")
    }

    fn parse(_: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self)
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), "auto-generated".into())
    }
}

/// A configured sender: the SMTP server and the From address.
pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl Mailer {
    /// Checks the configuration (without connecting).
    pub fn new(config: &MailConfig) -> anyhow::Result<Self> {
        if let Some(host) = plain_over_network(&config.smtp_url) {
            // Mail has password reset links, and the URL may have a password.
            tracing::warn!(
                "mail to {host} isn't encrypted (smtp:// without ?tls=required): anyone on the way can read \
                 password reset links and the SMTP password. Use smtps://, or add ?tls=required for STARTTLS."
            );
        }
        let transport = AsyncSmtpTransport::<Tokio1Executor>::from_url(&config.smtp_url)
            .context("invalid SMTP URL (expected e.g. smtps://user:password@smtp.example.com)")?
            .timeout(Some(CONNECT_TIMEOUT))
            .build();
        let from = config
            .from
            .parse()
            .with_context(|| format!("invalid From address {:?} (expected e.g. \"keel <git@example.com>\")", config.from))?;
        Ok(Self { transport, from })
    }

    fn message(&self, core: &Core, mail: &Mail) -> Result<Message, String> {
        let to: Mailbox = mail.to_addr.parse().map_err(|e| format!("invalid address {:?}: {e}", mail.to_addr))?;
        let mut builder = Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(&mail.subject)
            .message_id(Some(core.new_message_id()))
            .header(AutoSubmitted)
            .header(ContentType::TEXT_PLAIN);
        if let Some(thread) = &mail.thread {
            builder = builder.in_reply_to(thread.clone()).references(thread.clone());
        }
        builder.body(mail.body.clone()).map_err(|e| e.to_string())
    }

    /// Sends one message. `Err((reason, permanent))` on failure: permanent
    /// only if it's about the message, so that mail survives a day when the
    /// server refuses keel itself.
    ///
    /// Each message gets a connection of its own, which closes when the send
    /// ends or is dropped: lettre's transport is built without its pool (no
    /// "pool" feature). The worker drops a send it gives up on (MAIL_TIMEOUT)
    /// in the middle of the transaction, and the pool would take that
    /// connection back for the next message, which would then read the late
    /// answer to this one as its own, every answer after it one behind: a
    /// message the server rejected could be recorded as sent.
    pub async fn send(&self, core: &Core, mail: &Mail) -> Result<(), (String, bool)> {
        let message = self.message(core, mail).map_err(|e| (e, true))?;
        self.transport
            .send(message)
            .await
            .map(|_| ())
            .map_err(|e| (e.to_string(), unknown_recipient(&e)))
    }
}

/// Whether the server's answer says that there's nobody at the address. It
/// refuses with the same kind of answer (5yz) if keel's password is wrong,
/// its address is blocked, or it has sent too much for today; only the
/// status code before the text ([RFC 3463]) tells those apart, if there is
/// one.
///
/// [RFC 3463]: https://www.rfc-editor.org/rfc/rfc3463
fn unknown_recipient(e: &lettre::transport::smtp::Error) -> bool {
    // No such mailbox, no such host, not an address, moved away, takes no
    // mail (RFC 7505), disabled.
    const CODES: [&str; 6] = ["5.1.1", "5.1.2", "5.1.3", "5.1.6", "5.1.10", "5.2.1"];
    let text = std::error::Error::source(e).map(ToString::to_string).unwrap_or_default();
    e.is_permanent() && text.split_whitespace().next().is_some_and(|code| CODES.contains(&code))
}

/// Starts the mail worker if mail is configured (needs a Tokio runtime).
/// Fails on an invalid configuration; a server that can't be reached is
/// only logged, and mail waits in the outbox.
pub fn start(core: Core) -> anyhow::Result<()> {
    let Some(config) = core.config.mail.clone() else {
        tracing::info!("email is off (set --smtp-url and --mail-from to send notifications and password resets)");
        return Ok(());
    };
    let mailer = Arc::new(Mailer::new(&config)?);
    tokio::spawn(async move {
        match tokio::time::timeout(CONNECT_TIMEOUT, mailer.transport.test_connection()).await {
            Ok(Ok(true)) => tracing::info!("email: connected to the SMTP server"),
            Ok(Err(e)) if e.status().is_some() => {
                tracing::warn!("email: the SMTP server refuses keel: {e}. Mail waits for up to two days; check --smtp-url");
            }
            Ok(Err(e)) => tracing::warn!("email: can't reach the SMTP server yet: {e}. Mail waits for up to two days"),
            Ok(Ok(false)) | Err(_) => {
                tracing::warn!("email: the SMTP server doesn't answer yet. Mail waits for up to two days");
            }
        }
        if let Err(e) = core.retry_mail().await {
            tracing::warn!("retrying the mail that waits: {e}");
        }
        let wakeup = core.mail_wakeup();
        let mut in_flight: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        loop {
            while let Some(res) = in_flight.try_join_next() {
                if let Err(e) = res {
                    tracing::warn!("mail task failed: {e}");
                }
            }
            if in_flight.len() < MAIL_CONCURRENCY {
                let want = (MAIL_CONCURRENCY - in_flight.len()) as i64;
                match core.claim_mail(want).await {
                    Ok(batch) if !batch.is_empty() => {
                        for mail in batch {
                            let (core, mailer) = (core.clone(), mailer.clone());
                            in_flight.spawn(async move {
                                let (result, permanent) =
                                    match tokio::time::timeout(MAIL_TIMEOUT, mailer.send(&core, &mail)).await {
                                        Ok(Ok(())) => (Ok(()), false),
                                        Ok(Err((e, permanent))) => {
                                            tracing::warn!(to = mail.to_addr, "sending mail failed: {e}");
                                            (Err(e), permanent)
                                        }
                                        Err(_) => {
                                            // Past the end of DATA the server may have queued the
                                            // message anyway, and each retry can deliver it again.
                                            // That includes one that took the message but never
                                            // answers QUIT: lettre's send waits for that answer.
                                            // The late answer goes nowhere: the connection closed
                                            // with the send.
                                            let e = "timed out sending mail".to_owned();
                                            tracing::warn!(to = mail.to_addr, "sending mail failed: {e}");
                                            (Err(e), false)
                                        }
                                    };
                                if let Err(e) = core.finish_mail(&mail, result, permanent).await {
                                    tracing::warn!("recording sent mail: {e}");
                                }
                            });
                        }
                        if in_flight.len() < MAIL_CONCURRENCY {
                            continue;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("claiming mail: {e}"),
                }
            }
            if in_flight.len() >= MAIL_CONCURRENCY {
                if let Some(Err(e)) = in_flight.join_next().await {
                    tracing::warn!("mail task failed: {e}");
                }
                continue;
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let wait = match core.next_mail_due().await {
                Ok(Some(due)) => (due - now).clamp(1, 60),
                _ => 60,
            };
            tokio::select! {
                Some(res) = in_flight.join_next(), if !in_flight.is_empty() => {
                    if let Err(e) = res {
                        tracing::warn!("mail task failed: {e}");
                    }
                }
                _ = wakeup.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(wait as u64)) => {}
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod url_tests {
    use super::plain_over_network;

    #[test]
    fn unencrypted_mail_over_the_network() {
        assert_eq!(plain_over_network("smtp://user:pw@smtp.example.com:587"), Some("smtp.example.com"));
        assert_eq!(plain_over_network("smtp://relay.lan?tls=opportunistic"), Some("relay.lan"));
        assert_eq!(plain_over_network("smtp://smtp.example.com:587?tls=required"), None);
        assert_eq!(plain_over_network("smtps://user:pw@smtp.example.com"), None);
        assert_eq!(plain_over_network("smtp://localhost:25"), None);
        assert_eq!(plain_over_network("smtp://127.0.0.1:25"), None);
        assert_eq!(plain_over_network("smtp://[::1]:25"), None);
    }
}
