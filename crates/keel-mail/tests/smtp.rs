//! Sends through a minimal SMTP server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use keel_core::{Config, Core, Mail, MailConfig};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Accepts every message and keeps its DATA. Says that there's no
/// `bad@…`, refuses mail to `later@…` as if keel had sent too much, and
/// mail to `spam@…` once it has the message. Queues mail
/// to `slow@…` but answers only when the client speaks again, so after it
/// gave up waiting. After queueing mail to `late@…`, `hangup@…` or
/// `grumpy@…`, it answers QUIT late, hangs up instead, or answers with an
/// error.
async fn smtp_server() -> (u16, Arc<Mutex<Vec<String>>>) {
    let received: Arc<Mutex<Vec<String>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let r = received.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let r = r.clone();
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 test ESMTP\r\n").await.unwrap();
                let mut rcpt = String::new();
                let mut late = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    if std::mem::take(&mut late) {
                        write.write_all(b"250 queued\r\n").await.unwrap();
                    }
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("RCPT") {
                        rcpt.clone_from(&upper);
                    }
                    let reply: &[u8] = if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        b"250 test\r\n"
                    } else if upper.starts_with("RCPT") && upper.contains("BAD@") {
                        b"550 5.1.1 no such user\r\n"
                    } else if upper.starts_with("RCPT") && upper.contains("LATER@") {
                        b"550 5.7.1 daily limit reached\r\n"
                    } else if upper.starts_with("DATA") {
                        write.write_all(b"354 go ahead\r\n").await.unwrap();
                        let mut data = String::new();
                        while let Ok(Some(l)) = lines.next_line().await {
                            if l == "." {
                                break;
                            }
                            data.push_str(&l);
                            data.push('\n');
                        }
                        if rcpt.contains("SPAM@") {
                            b"554 rejected\r\n"
                        } else {
                            r.lock().unwrap().push(data);
                            if rcpt.contains("SLOW@") {
                                late = true;
                                continue;
                            }
                            b"250 queued\r\n"
                        }
                    } else if upper.starts_with("QUIT") {
                        if rcpt.contains("HANGUP@") {
                            break;
                        }
                        if rcpt.contains("LATE@") {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        let bye: &[u8] = if rcpt.contains("GRUMPY@") { b"554 no\r\n" } else { b"221 bye\r\n" };
                        let _ = write.write_all(bye).await;
                        break;
                    } else {
                        b"250 ok\r\n"
                    };
                    write.write_all(reply).await.unwrap();
                }
            });
        }
    });
    (port, received)
}

#[tokio::test]
async fn sends_queued_mail() {
    let (port, received) = smtp_server().await;
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        base_url: "https://git.example.com".into(),
        mail: Some(MailConfig { smtp_url: format!("smtp://127.0.0.1:{port}"), from: "keel <git@example.com>".into() }),
        ..Config::default()
    };
    let core = Core::open(config).await.unwrap();
    let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
    let bad = core.register("bad", "bad@example.com", "password1").await.unwrap();
    let later = core.register("later", "later@example.com", "password1").await.unwrap();
    // From before keel was started, when the server refused everything.
    assert!(core.send_verification(&ada).await.unwrap());
    let waiting = core.claim_mail(1).await.unwrap().remove(0);
    core.finish_mail(&waiting, Err("535 5.7.8 wrong password".into()), false).await.unwrap();
    keel_mail::start(core.clone()).unwrap();
    assert!(core.send_verification(&bad).await.unwrap());
    assert!(core.send_verification(&later).await.unwrap());

    // Until the last one was refused as well: the others may be done before.
    let mut stats = core.site_stats().await.unwrap();
    for _ in 0..100 {
        if !received.lock().unwrap().is_empty()
            && (stats.pending_mail, stats.failed_mail) == (1, 1)
            && stats.mail_error.as_ref().is_some_and(|e| e.contains("5.7.1"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        stats = core.site_stats().await.unwrap();
    }
    let all = received.lock().unwrap().clone();
    assert_eq!(all.len(), 1, "{all:?}");
    let message = &all[0];
    assert!(message.contains("From: keel <git@example.com>"), "{message}");
    assert!(message.contains("To: ada@example.com"));
    assert!(message.contains("Subject: [keel] Verify your email address"));
    assert!(message.contains("Auto-Submitted: auto-generated"));
    assert!(message.contains("@git.example.com>"), "Message-ID uses the site's host");
    assert!(message.contains("https://git.example.com/email/verify#token="));
    // The address that doesn't exist was given up on. What the server
    // refused for another reason is tried again.
    assert_eq!((stats.pending_mail, stats.failed_mail), (1, 1));
    assert_eq!(stats.mail_error.as_deref(), Some("permanent error (550): 5.7.1 daily limit reached"));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let due = core.next_mail_due().await.unwrap().unwrap();
    assert!((now + 30..=now + 60).contains(&due), "{due} at {now}");
}

/// Giving up on a message (the worker's timeout drops the send) mustn't
/// hand its connection to the next one: the late answer to the first would
/// be read as the second's, every answer after it one behind, and a
/// message the server rejected recorded as sent.
#[tokio::test]
async fn timed_out_send_does_not_shift_replies() {
    let (port, received) = smtp_server().await;
    let dir = tempfile::tempdir().unwrap();
    let config =
        Config { data_dir: dir.path().to_owned(), base_url: "https://git.example.com".into(), ..Config::default() };
    let core = Core::open(config).await.unwrap();
    let mailer = keel_mail::Mailer::new(&MailConfig {
        smtp_url: format!("smtp://127.0.0.1:{port}"),
        from: "keel <git@example.com>".into(),
    })
    .unwrap();
    let mail = |to: &str| Mail {
        id: 0,
        to_addr: to.into(),
        subject: "Hello".into(),
        body: "Hi.\n".into(),
        thread: None,
        attempts: 0,
        expires_at: None,
        invitation_id: None,
    };

    // Give up once the server has the whole message, while it holds back
    // its answer.
    let slow = mail("slow@example.com");
    let server_has_it = async {
        for _ in 0..500 {
            if !received.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server never got the message");
    };
    tokio::select! {
        res = mailer.send(&core, &slow) => panic!("the server hasn't answered, yet: {res:?}"),
        () = server_has_it => {}
    }
    // A connection pool would take the dropped send's connection back in a
    // task of its own (lettre's does).
    tokio::time::sleep(Duration::from_millis(50)).await;

    let res = mailer.send(&core, &mail("spam@example.com")).await;
    assert!(matches!(&res, Err((e, false)) if e.contains("554")), "{res:?}");
}

/// The answer to the end of DATA decides. Once the server has queued the
/// message, how it takes QUIT (late, by hanging up, or with an error)
/// mustn't make the message a failure, to be sent again.
#[tokio::test]
async fn quit_does_not_decide_a_sent_message() {
    let (port, received) = smtp_server().await;
    let dir = tempfile::tempdir().unwrap();
    let config =
        Config { data_dir: dir.path().to_owned(), base_url: "https://git.example.com".into(), ..Config::default() };
    let core = Core::open(config).await.unwrap();
    let mailer = keel_mail::Mailer::new(&MailConfig {
        smtp_url: format!("smtp://127.0.0.1:{port}"),
        from: "keel <git@example.com>".into(),
    })
    .unwrap();
    let mail = |to: &str| Mail {
        id: 0,
        to_addr: to.into(),
        subject: "Hello".into(),
        body: "Hi.\n".into(),
        thread: None,
        attempts: 0,
        expires_at: None,
        invitation_id: None,
    };

    for to in ["late@example.com", "hangup@example.com", "grumpy@example.com"] {
        let res = tokio::time::timeout(Duration::from_secs(5), mailer.send(&core, &mail(to))).await;
        assert!(matches!(res, Ok(Ok(()))), "{to}: {res:?}");
    }
    assert_eq!(received.lock().unwrap().len(), 3);
}

/// What the URL asks for is insisted on: no mail without STARTTLS with
/// `?tls=required`, nor without logging in when the URL has a password.
/// The test server offers neither.
#[tokio::test]
async fn insists_on_starttls_and_login() {
    let (port, received) = smtp_server().await;
    let dir = tempfile::tempdir().unwrap();
    let config =
        Config { data_dir: dir.path().to_owned(), base_url: "https://git.example.com".into(), ..Config::default() };
    let core = Core::open(config).await.unwrap();
    let ada = Mail {
        id: 0,
        to_addr: "ada@example.com".into(),
        subject: "Hello".into(),
        body: "Hi.\n".into(),
        thread: None,
        attempts: 0,
        expires_at: None,
        invitation_id: None,
    };
    for (url, why) in [
        (format!("smtp://127.0.0.1:{port}?tls=required"), "STARTTLS"),
        (format!("smtp://user:secret@127.0.0.1:{port}"), "authentication"),
    ] {
        let mailer =
            keel_mail::Mailer::new(&MailConfig { smtp_url: url.clone(), from: "keel <git@example.com>".into() })
                .unwrap();
        let res = mailer.send(&core, &ada).await;
        assert!(matches!(&res, Err((e, _)) if e.contains(why)), "{url}: {res:?}");
    }
    assert!(received.lock().unwrap().is_empty());
}

/// Also a check that lettre's pool stays off (see Mailer::send): it needs
/// a Tokio runtime even to be built, and this test has none.
#[test]
fn rejects_bad_configuration() {
    let bad_url = MailConfig { smtp_url: "nonsense".into(), from: "git@example.com".into() };
    assert!(keel_mail::Mailer::new(&bad_url).is_err());
    let bad_from = MailConfig { smtp_url: "smtp://localhost".into(), from: "not an address".into() };
    assert!(keel_mail::Mailer::new(&bad_from).is_err());
}
