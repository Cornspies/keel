use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use keel_core::{Config, Core, MailConfig, Network, SshConfig};
use keel_git::Whose;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, timeout, timeout_at};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "A fast, self-hosted git server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web UI, git over HTTP, and the SSH server.
    Serve(Box<ServeArgs>),
    /// Create a consistent online backup of a data directory.
    Backup {
        /// Source data directory.
        #[arg(long, env = "KEEL_DATA_DIR", default_value = "data")]
        data_dir: PathBuf,
        /// Destination directory (new or empty).
        out: PathBuf,
    },
    /// Internal git hook runner.
    #[command(hide = true)]
    Hook {
        /// Hook name, e.g. `pre-receive`.
        name: String,
    },
}

#[derive(clap::Args)]
struct ServeArgs {
    /// Directory for database, repositories, and keys.
    #[arg(long, env = "KEEL_DATA_DIR", default_value = "data")]
    data_dir: PathBuf,

    /// HTTP listen address.
    #[arg(long, env = "KEEL_HTTP_ADDR", default_value = "0.0.0.0:3000")]
    http_addr: SocketAddr,

    /// Public base URL for clone URLs and links [default: http://localhost:<http port>].
    #[arg(long, env = "KEEL_BASE_URL", value_parser = keel_core::parse_base_url)]
    base_url: Option<String>,

    /// Built-in SSH listen address.
    #[arg(long, env = "KEEL_SSH_ADDR", default_value = "0.0.0.0:2222")]
    ssh_addr: SocketAddr,

    /// Disable the built-in SSH server.
    #[arg(long, env = "KEEL_NO_SSH")]
    no_ssh: bool,

    /// Host name shown in SSH clone URLs [default: host of --base-url].
    #[arg(long, env = "KEEL_SSH_HOST")]
    ssh_host: Option<String>,

    /// Port shown in SSH clone URLs [default: port of --ssh-addr].
    #[arg(long, env = "KEEL_SSH_PORT")]
    ssh_port: Option<u16>,

    /// Disable public sign-ups after the first admin account.
    #[arg(long, env = "KEEL_CLOSED_REGISTRATION")]
    closed_registration: bool,

    /// Site title shown in the header.
    #[arg(long, env = "KEEL_SITE_NAME", default_value = "keel")]
    site_name: String,

    /// Allow webhooks, mirrors, and imports to reach loopback and private networks.
    #[arg(long, env = "KEEL_WEBHOOK_ALLOW_PRIVATE")]
    webhook_allow_private: bool,

    /// SMTP URL for outgoing email (prefer KEEL_SMTP_URL env var).
    #[arg(long, env = "KEEL_SMTP_URL", hide_env_values = true)]
    smtp_url: Option<String>,

    /// Maximum Git LFS and release asset file size, in MiB.
    #[arg(long, env = "KEEL_LFS_MAX_FILE_SIZE", default_value_t = 2048)]
    lfs_max_file_size: u64,

    /// Maximum git push size, in MiB.
    #[arg(long, env = "KEEL_MAX_PUSH_SIZE", default_value_t = 4096)]
    max_push_size: u64,

    /// Storage quota per account in MiB (admins exempt) [default: none].
    /// Organizations have their own, so set --max-repos too.
    #[arg(long, env = "KEEL_QUOTA")]
    quota: Option<u64>,

    /// Repository limit per account (admins exempt) [default: none].
    #[arg(long, env = "KEEL_MAX_REPOS")]
    max_repos: Option<u64>,

    /// Additional comma-separated networks webhooks, mirrors, and imports cannot reach.
    #[arg(long, env = "KEEL_BLOCK_OUTBOUND", value_delimiter = ',', value_parser = parse_network)]
    block_outbound: Vec<Network>,

    /// Encryption key file for stored secrets [default: <data dir>/secret.key].
    #[arg(long, env = "KEEL_SECRET_KEY_FILE")]
    secret_key_file: Option<PathBuf>,

    /// OpenID Connect issuer URL (confidential auth code flow).
    #[arg(long, env = "KEEL_OIDC_ISSUER", requires_all = ["oidc_client_id", "oidc_client_secret"])]
    oidc_issuer: Option<String>,

    /// OpenID Connect client ID.
    #[arg(long, env = "KEEL_OIDC_CLIENT_ID", requires = "oidc_issuer")]
    oidc_client_id: Option<String>,

    /// OpenID Connect client secret (prefer KEEL_OIDC_CLIENT_SECRET env var).
    #[arg(long, env = "KEEL_OIDC_CLIENT_SECRET", hide_env_values = true, requires = "oidc_issuer")]
    oidc_client_secret: Option<String>,

    /// Label for the SSO button ("Sign in with <name>").
    #[arg(long, env = "KEEL_OIDC_NAME", default_value = "single sign-on")]
    oidc_name: String,

    /// Allow OIDC users to sign up even when registration is closed.
    #[arg(long, env = "KEEL_OIDC_ALLOW_SIGNUP")]
    oidc_allow_signup: bool,

    /// Auto-link OIDC logins to existing accounts with a verified matching email (never admins or 2FA).
    #[arg(long, env = "KEEL_OIDC_LINK_BY_EMAIL", requires = "oidc_issuer")]
    oidc_link_by_email: bool,

    /// Bearer token protecting /metrics (and version info on /healthz).
    #[arg(long, env = "KEEL_METRICS_TOKEN", hide_env_values = true)]
    metrics_token: Option<String>,

    /// Email From header [default: "<site name> <noreply@<base-url host>>"].
    #[arg(long, env = "KEEL_MAIL_FROM")]
    mail_from: Option<String>,
}

fn main() -> anyhow::Result<()> {
    ignore_empty_settings();
    match Cli::parse().command {
        Command::Serve(args) => {
            // Not into a file or the system's log.
            let colors = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
            tracing_subscriber::fmt()
                .with_ansi(colors)
                .with_env_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,tower_http=warn")),
                )
                .init();
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            give_back_freed_memory();
            // Until keel has ended.
            let _lock = keel_core::lock_data_dir(&args.data_dir)?;
            let runtime = tokio::runtime::Runtime::new()?;
            let served = runtime.block_on(serve(*args));
            // What's left is keel's own: fetches for mirrors, or packing.
            keel_git::stop_running(|_| true);
            runtime.shutdown_timeout(LAST_WORK);
            // Nothing uses the database any more. Closed, it's a single file.
            let core = served?;
            let closing = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
            let _ = closing.block_on(async { timeout(LAST_WORK, core.db.close()).await });
            Ok(())
        }
        Command::Backup { data_dir, out } => {
            let report = tokio::runtime::Runtime::new()?.block_on(keel_core::backup(&data_dir, &out))?;
            println!(
                "Backed up {} to {}: the database, {} repositories{}, {} wikis, {} large files, {} release files; {:.1} MB in {:.1}s.",
                data_dir.display(),
                out.display(),
                report.repos,
                if report.skipped > 0 { format!(" ({} deleted meanwhile, skipped)", report.skipped) } else { String::new() },
                report.wikis,
                report.lfs_objects,
                report.release_files,
                report.bytes as f64 / 1e6,
                report.took.as_secs_f64(),
            );
            if !report.secret_key {
                println!("secret.key is outside the data directory (--secret-key-file); back it up separately for restores.");
            }
            const SHOWN: usize = 100;
            for failed in report.failed.iter().take(SHOWN) {
                eprintln!("{failed}");
            }
            match report.failed.len() {
                0 => Ok(()),
                n if n > SHOWN => bail!("the rest was backed up, but not all of these, and {} more", n - SHOWN),
                _ => bail!("the rest was backed up, but not all of this"),
            }
        }
        Command::Hook { name } => match keel_core::run_hook(&name) {
            Some(code) => std::process::exit(code),
            None => bail!("unknown hook {name}"),
        },
    }
}

/// Takes settings that are set to nothing as not set, like `KEEL_QUOTA=` in
/// a file with variables, or what docker compose passes on of one that's
/// missing.
fn ignore_empty_settings() {
    let empty = std::env::vars_os().filter(|(name, value)| value.is_empty() && name.as_encoded_bytes().starts_with(b"KEEL_"));
    for (name, _) in empty.collect::<Vec<_>>() {
        // SAFETY: there's no other thread yet that could read them.
        unsafe { std::env::remove_var(name) };
    }
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let host = match authority.strip_prefix('[') {
        // IPv6 literal: keep the brackets.
        Some(v6) => format!("[{}]", v6.split(']').next()?),
        None => authority.split(':').next()?.to_owned(),
    };
    (!host.is_empty()).then_some(host)
}

fn parse_network(s: &str) -> Result<Network, String> {
    Network::parse(s).ok_or_else(|| format!("{s:?} isn't an address or network like 203.0.113.0/24"))
}

/// The oldest git keel works with (`merge-tree --write-tree`).
const MIN_GIT: (u32, u32) = (2, 38);

fn check_git() -> anyhow::Result<()> {
    let out = keel_git::command()
        .arg("--version")
        .output()
        .context("`git` was not found in PATH; keel needs it to serve clones and pushes")?;
    if !out.status.success() {
        bail!("`git --version` failed");
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    match git_version(&version) {
        Some(v) if v >= MIN_GIT => {}
        Some(_) => bail!("{version} is too old: keel needs git {}.{} or newer", MIN_GIT.0, MIN_GIT.1),
        None => tracing::warn!("couldn't tell the version of {version:?}"),
    }
    tracing::info!("using {version}");
    Ok(())
}

/// Major and minor version of `git version 2.43.0` (or `2.39.5 (Apple Git-154)`).
fn git_version(output: &str) -> Option<(u32, u32)> {
    let mut parts = output.strip_prefix("git version ")?.split(['.', ' ']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Has large blocks of memory go back to the system once they're freed.
/// glibc keeps ever larger ones, up to 32 MiB each, for the threads that
/// used them: hundreds of megabytes, after a few dozen people looked at a
/// very large folder at once. Above 1 MiB it asks the system for each block
/// instead. By itself that makes ordinary pages a little slower, as it also
/// gives back every smaller piece at the end of its memory right away; so
/// that waits until there's 4 MiB of it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn give_back_freed_memory() {
    // SAFETY: only sets two numbers, before there are other threads.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 4 << 20);
    }
}

/// About how many files and sockets keel can have open at its limits: 1024
/// web connections and 256 more waiting for a place, 512 SSH connections,
/// three pipes to each of 64 git processes, and the database, the search
/// index, mail and webhooks, with room to spare.
#[cfg(unix)]
const OPEN_FILES_NEEDED: libc::rlim_t = 4096;
/// What keel raises its limit on open files to, if it may.
#[cfg(unix)]
const OPEN_FILES_WANTED: libc::rlim_t = 65536;

/// Raises the limit on open files towards what the system allows
/// ([`OPEN_FILES_WANTED`] at most), as it's often 1024: below what keel's
/// connections can take, and past it accepting them fails ("Too many open
/// files"), for the web and SSH alike, before keel's own limits are
/// reached. Warns if it stays below [`OPEN_FILES_NEEDED`].
#[cfg(unix)]
fn raise_open_file_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit only writes to `limit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let soft = raised_open_file_limit(limit.rlim_cur, limit.rlim_max, |soft| {
        let raised = libc::rlimit { rlim_cur: soft, rlim_max: limit.rlim_max };
        // SAFETY: setrlimit only reads `raised`.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 }
    });
    if soft < OPEN_FILES_NEEDED {
        tracing::warn!(
            "open file limit is {soft} (need ~{OPEN_FILES_NEEDED}); raise it via LimitNOFILE= or ulimit -n"
        );
    }
}

#[cfg(not(unix))]
fn raise_open_file_limit() {}

/// Raises the limit on open files from `soft` towards `hard`, to
/// [`OPEN_FILES_WANTED`] at most and never lower, with `set`, which says
/// whether the system took a limit; returns the limit then. Some systems
/// take less than their hard limit (macOS no more than
/// `kern.maxfilesperproc`), so a refused limit is tried again halved. In
/// `rlim_t`, which isn't `u64` everywhere (`i64` on FreeBSD, 32 bits on
/// some systems).
#[cfg(unix)]
fn raised_open_file_limit(soft: libc::rlim_t, hard: libc::rlim_t, mut set: impl FnMut(libc::rlim_t) -> bool) -> libc::rlim_t {
    let mut wanted = OPEN_FILES_WANTED.min(hard);
    while wanted > soft {
        if set(wanted) {
            return wanted;
        }
        wanted /= 2;
    }
    soft
}

/// Runs keel until somebody tells it to stop.
async fn serve(args: ServeArgs) -> anyhow::Result<Core> {
    check_git()?;
    raise_open_file_limit();
    let base_url = args.base_url.unwrap_or_else(|| format!("http://localhost:{}", args.http_addr.port()));
    let ssh = (!args.no_ssh).then(|| SshConfig {
        public_host: args
            .ssh_host
            .or_else(|| host_of(&base_url))
            .unwrap_or_else(|| "localhost".into()),
        public_port: args.ssh_port.unwrap_or(args.ssh_addr.port()),
    });
    let mail = args.smtp_url.map(|smtp_url| MailConfig {
        from: args.mail_from.unwrap_or_else(|| {
            let host = host_of(&base_url).unwrap_or_else(|| "localhost".into());
            // In quotes, it can have commas and the like in it.
            let name = args.site_name.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{name}\" <noreply@{}>", host.trim_matches(['[', ']']))
        }),
        smtp_url,
    });
    let config = Config {
        data_dir: args.data_dir,
        base_url,
        ssh,
        open_registration: !args.closed_registration,
        site_name: args.site_name,
        webhook_allow_private: args.webhook_allow_private,
        lfs_max_bytes: args.lfs_max_file_size.saturating_mul(1 << 20),
        metrics_token: args.metrics_token.filter(|t| !t.is_empty()),
        mail,
        require_setup_code: true,
        max_push_bytes: args.max_push_size.saturating_mul(1 << 20),
        quota_bytes: args.quota.map(|q| q.saturating_mul(1 << 20)),
        max_repos: args.max_repos,
        blocked_networks: args.block_outbound,
        secret_key_file: args.secret_key_file,
        program: Some(keel_core::own_program().context("finding keel's own program")?),
        oidc: match (args.oidc_issuer, args.oidc_client_id, args.oidc_client_secret) {
            (Some(issuer), Some(client_id), Some(client_secret)) => {
                let issuer = issuer.trim_end_matches('/').to_owned();
                if !keel_web::secure_url(&issuer) {
                    bail!("--oidc-issuer must be an https:// URL (http:// only for localhost)");
                }
                Some(keel_core::OidcConfig {
                    issuer,
                    client_id,
                    client_secret,
                    name: args.oidc_name,
                    allow_signup: args.oidc_allow_signup,
                    link_by_email: args.oidc_link_by_email,
                })
            }
            _ => None,
        },
    };
    // Easy mistakes when the server goes on the internet.
    if config.base_url.starts_with("https://") && args.http_addr.ip().is_unspecified() {
        tracing::warn!(
            "listening on {} with an https:// public URL: if a reverse proxy serves it, listen on 127.0.0.1 \
             (--http-addr 127.0.0.1:{}) so nobody can reach keel past it, unencrypted",
            args.http_addr,
            args.http_addr.port()
        );
    }
    if config.quota_bytes.is_some() && config.max_repos.is_none() {
        tracing::warn!(
            "--quota doesn't limit much without --max-repos: organizations have a quota of their own, \
             and accounts can create any number of them"
        );
    } else if config.open_registration && (config.quota_bytes.is_none() || config.max_repos.is_none()) {
        tracing::warn!(
            "anyone can sign up, and accounts have no --quota or --max-repos limit: \
             consider --closed-registration, or set both"
        );
    }
    let core = Core::open(config)
        .await
        .context("opening the data directory")?;

    if core.config.quota_bytes.is_some() {
        // Repositories from before quotas existed haven't been measured.
        let core = core.clone();
        tokio::spawn(async move {
            if let Err(e) = core.measure_repos().await {
                tracing::warn!("measuring disk usage failed: {e}");
            }
        });
    }
    core.start_maintenance();
    keel_hooks::start(core.clone());
    keel_mail::start(core.clone()).context("setting up email")?;
    keel_mirror::start(core.clone());
    let app = keel_web::router(keel_web::AppState::new(core.clone()));
    let listener = listen(args.http_addr).with_context(|| format!("binding {}", args.http_addr))?;
    tracing::info!(
        "web UI listening on {} (public URL {})",
        args.http_addr,
        core.config.base_url
    );
    let (stop, mut stopping) = watch::channel(false);
    let mut told = stopping.clone();
    let refused = {
        let core = core.clone();
        move |answer| core.metrics().refused_connection(answer)
    };
    let mut web = Box::pin(serve_http(listener, app, HTTP_LIMITS, refused, async move {
        let _ = told.wait_for(|stop| *stop).await;
    }));
    let mut ssh = Box::pin({
        let core = core.clone();
        async move {
            if args.no_ssh {
                // As the server would: not over before keel stops.
                let _ = stopping.wait_for(|stop| *stop).await;
                return Ok(());
            }
            keel_ssh::serve(core, args.ssh_addr, stopping).await
        }
    });
    tokio::select! {
        // It couldn't start.
        Err(e) = &mut ssh => return Err(e),
        () = &mut web => {}
        () = stop_signal() => {}
    }
    tracing::info!("shutting down");
    stop.send_replace(true);
    tokio::select! {
        () = wind_down(&core, web, ssh) => {}
        () = stop_signal() => tracing::warn!("told to stop again: not waiting any longer"),
    }
    Ok(core)
}

/// How long the requests and git commands that are under way when keel is to
/// stop have to finish. Nobody can reach it meanwhile, so it isn't long. All
/// in all it takes less than the ten seconds that Docker waits, unless
/// something needs this long.
const FINISH: Duration = Duration::from_secs(8);
/// How much longer what belongs to changes that were made has (see
/// [`Core::follow_up`]).
const FOLLOW_UP: Duration = Duration::from_secs(5);
/// How long work that can't be cut off has at the very end. It's nothing that
/// anybody waits for any more.
const LAST_WORK: Duration = Duration::from_secs(2);

/// Waits for the work that's under way, once the two servers take no more of
/// it.
async fn wind_down(core: &Core, web: impl Future + Unpin, mut ssh: impl Future + Unpin) {
    let cut_off = Instant::now() + FINISH;
    let (web, over_ssh) = tokio::join!(timeout_at(cut_off, web), timeout_at(cut_off, &mut ssh));
    if web.is_err() || over_ssh.is_err() {
        tracing::warn!("cutting off the requests and git commands that aren't done after {FINISH:?}");
        keel_git::stop_running(|whose| whose != Whose::Keel);
    }
    let finish = async {
        if over_ssh.is_err() {
            // Whose git it was is told.
            let _ = timeout(LAST_WORK, ssh).await;
        }
        core.finish().await;
    };
    if timeout_at(cut_off + FOLLOW_UP, finish).await.is_err() {
        tracing::warn!("cutting off what the last changes led to: some of it may be missing in the activity, webhooks or pull requests");
    }
}

/// Limits on the web server's connections (see [`serve_http`]).
#[derive(Clone, Copy)]
struct HttpLimits {
    /// Connections served at once.
    connections: usize,
    /// Connections past those that wait for a slot; any more are closed
    /// right away.
    waiting: usize,
    /// How long they wait before they're answered with a 503.
    wait: Duration,
    /// How long a connection has to send a request's headers: from when it
    /// gets its slot, and from the end of the previous response on a
    /// kept-alive one. It's closed otherwise, so silent and idle connections
    /// give their slots back.
    request_head: Duration,
    /// How long a request's handler may wait for the client to send more of
    /// its body. The body fails then, which ends the request and closes the
    /// connection: a client that stops sending one would otherwise keep its
    /// slot for good. Longer than git over HTTP's own limit and nginx's
    /// `client_body_timeout` (a minute each), so that those answer first.
    body_stall: Duration,
    /// How long a response may wait for the client to read some of it before
    /// the connection is closed: a client that stops reading would otherwise
    /// keep its slot for good. A write waits until the socket has room, which
    /// the kernel reports only after a third of its [buffer](SEND_BUFFER)
    /// drained, and a proxy may read more only after it passed on what it
    /// has, so a slow client that keeps reading can make one wait minutes. As
    /// long as archives and git over HTTP wait for a client that takes none
    /// of an answer (ten minutes each), so that this doesn't cut off what
    /// those keep going.
    write_stall: Duration,
}

/// The web server's limits, which the README's "Behind nginx" describes.
const HTTP_LIMITS: HttpLimits = HttpLimits {
    connections: 1024,
    waiting: 256,
    wait: Duration::from_secs(2),
    request_head: Duration::from_secs(30),
    body_stall: Duration::from_secs(120),
    write_stall: Duration::from_secs(10 * 60),
};

/// How much the kernel keeps of what a client hasn't read (it takes up to
/// twice as much memory for that). Left to itself, it's several megabytes for
/// each connection, which count towards a container's memory: a few hundred
/// clients that don't read would get keel killed. That it's the same for all
/// limits how fast an answer can go far away, but there's a proxy in between
/// that is near.
const SEND_BUFFER: u32 = 256 << 10;

/// Listens for connections, which get a [`SEND_BUFFER`].
fn listen(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    use tokio::net::TcpSocket;
    let socket = if addr.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }?;
    // Or keel couldn't start again for a minute, because of connections that
    // just ended.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.set_send_buffer_size(SEND_BUFFER)?;
    socket.bind(addr)?;
    socket.listen(1024)
}

/// Serves `app` until `shutdown` completes, then lets the requests in
/// progress finish, unless this is dropped before: `axum::serve`, but with
/// [`HttpLimits`]. That gives hyper
/// no timer, which turns off hyper's deadline for request headers, and waits
/// for each connection's first byte (to tell HTTP/1 from HTTP/2, which keel
/// isn't built with) for as long as it takes. Connections without a place are
/// reported to `refused`, with the status that they get.
async fn serve_http(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    limits: HttpLimits,
    refused: impl Fn(&'static str) + Clone + Send + 'static,
    shutdown: impl Future<Output = ()>,
) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(limits.request_head);
    let slots = Arc::new(Semaphore::new(limits.connections));
    let queue = Arc::new(Semaphore::new(limits.waiting));
    let busy = busy();
    // Tells the connections to finish up.
    let (stop, stopping) = watch::channel(false);
    // They end with this, if it's dropped before.
    let mut open = tokio::task::JoinSet::new();
    let mut warned: Option<std::time::Instant> = None;
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            stream = accept(&listener) => stream,
            Some(_) = open.join_next() => continue,
            () = &mut shutdown => break,
        };
        if let Ok(slot) = slots.clone().try_acquire_owned() {
            let io = TrackedStream::new(stream, slot, limits.write_stall);
            open.spawn(serve_connection(http.clone(), app.clone(), io, limits.body_stall, stopping.clone()));
            continue;
        }
        if warned.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
            tracing::warn!(
                "all {} web connections are in use: new ones get a 503 unless one closes within {:?}",
                limits.connections,
                limits.wait
            );
            warned = Some(std::time::Instant::now());
        }
        // Accepted rather than left in the kernel's backlog, so the client
        // hears back soon either way.
        let Ok(place) = queue.clone().try_acquire_owned() else {
            refused("none");
            continue; // closes it
        };
        let (http, app, busy, refused) = (http.clone(), app.clone(), busy.clone(), refused.clone());
        let (slots, mut stopping) = (slots.clone(), stopping.clone());
        open.spawn(async move {
            let waited = tokio::select! {
                slot = tokio::time::timeout(limits.wait, slots.acquire_owned()) => slot,
                _ = stopping.changed() => return,
            };
            let (app, permit) = match waited {
                Ok(Ok(slot)) => {
                    drop(place);
                    (app, slot)
                }
                // Its request is still read (within the same deadline), and
                // answered with a 503 while it keeps its place.
                _ => {
                    refused("503");
                    (busy, place)
                }
            };
            let io = TrackedStream::new(stream, permit, limits.write_stall);
            serve_connection(http, app, io, limits.body_stall, stopping).await;
        });
    }
    drop(listener);
    stop.send_replace(true);
    while open.join_next().await.is_some() {}
}

/// The next connection to `listener`, retrying after errors like
/// `axum::serve`.
async fn accept(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                // Answers of several parts, as git's are, would wait on the
                // way for the client to confirm the first.
                let _ = stream.set_nodelay(true);
                return stream;
            }
            // The client gave up already.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                ) => {}
            // Most likely out of file descriptors: wait for some to close.
            Err(e) => {
                tracing::error!("accepting a web connection: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Serves HTTP/1 on one connection until it's closed. Once `stopping`
/// changes, it finishes the request in progress and closes.
async fn serve_connection(
    http: hyper::server::conn::http1::Builder,
    app: axum::Router,
    io: TrackedStream,
    body_stall: Duration,
    mut stopping: watch::Receiver<bool>,
) {
    let app = hyper_util::service::TowerToHyperService::new(app);
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        hyper::service::Service::call(&app, req.map(|body| RequestBody::new(body, body_stall)))
    });
    let conn = http.serve_connection(hyper_util::rt::TokioIo::new(io), service).with_upgrades();
    let mut conn = std::pin::pin!(conn);
    let result = tokio::select! {
        result = conn.as_mut() => result,
        _ = stopping.changed() => {
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    };
    if let Err(e) = result {
        tracing::trace!("web connection: {e}");
    }
}

/// What connections get when no slot frees up for them.
fn busy() -> axum::Router {
    axum::Router::new().fallback(|| async {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "10"), (axum::http::header::CONNECTION, "close")],
            "Too many connections, try again in a moment.\n",
        )
    })
}

/// A deadline for waiting that gets nowhere: it starts when the waiting
/// does, and starts over once something gets through, so a transfer that's
/// slow but going isn't cut off however long it takes.
struct Stall {
    limit: Duration,
    /// Whether there's been waiting since `deadline` was set.
    waiting: bool,
    /// Set again (not made anew) whenever waiting starts, which it does all
    /// the time while data streams.
    deadline: Pin<Box<tokio::time::Sleep>>,
}

impl Stall {
    fn new(limit: Duration) -> Self {
        Self { limit, waiting: false, deadline: Box::pin(tokio::time::sleep(limit)) }
    }

    /// Something got through: the next wait starts over.
    fn progress(&mut self) {
        self.waiting = false;
    }

    /// Whether waiting, since something last got through, has reached the
    /// limit. Until it has, `cx` is woken when it does.
    fn waited_out(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        if !self.waiting {
            self.waiting = true;
            self.deadline.as_mut().reset(tokio::time::Instant::now() + self.limit);
        }
        self.deadline.as_mut().poll(cx).is_ready()
    }
}

/// A connection's socket. It holds the connection's slot, and fails a write
/// that has waited [`HttpLimits::write_stall`] for the client to read
/// anything.
struct TrackedStream<S = tokio::net::TcpStream> {
    inner: S,
    _permit: OwnedSemaphorePermit,
    write_stall: Stall,
}

impl<S> TrackedStream<S> {
    fn new(inner: S, permit: OwnedSemaphorePermit, write_stall: Duration) -> Self {
        Self { inner, _permit: permit, write_stall: Stall::new(write_stall) }
    }

    /// A write's `poll`, or an error once writes have waited for
    /// `write_stall` without getting anywhere.
    fn unless_stalled<T>(
        &mut self,
        cx: &mut std::task::Context<'_>,
        poll: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if poll.is_ready() {
            self.write_stall.progress();
            poll
        } else if self.write_stall.waited_out(cx) {
            Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the client stopped reading")))
        } else {
            Poll::Pending
        }
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for TrackedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for TrackedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.unless_stalled(cx, poll)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.unless_stalled(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// A request's body. It fails once the handler has waited
/// [`HttpLimits::body_stall`] for the client to send more of it, which ends
/// the request; hyper then closes the connection, since the body wasn't
/// read to the end. Only waiting for the client counts, so a handler that
/// takes its time before reading the body, or between chunks, isn't cut off.
struct RequestBody {
    inner: hyper::body::Incoming,
    body_stall: Duration,
    /// Made once the handler first has to wait: most bodies are empty, or in
    /// by the time they're read.
    stall: Option<Stall>,
}

impl RequestBody {
    fn new(inner: hyper::body::Incoming, body_stall: Duration) -> Self {
        Self { inner, body_stall, stall: None }
    }
}

impl hyper::body::Body for RequestBody {
    type Data = hyper::body::Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                if let Some(stall) = &mut this.stall {
                    stall.progress();
                }
                Poll::Ready(frame.map(|frame| frame.map_err(Into::into)))
            }
            Poll::Pending => {
                let limit = this.body_stall;
                if this.stall.get_or_insert_with(|| Stall::new(limit)).waited_out(cx) {
                    let e = std::io::Error::new(std::io::ErrorKind::TimedOut, "the client stopped sending");
                    Poll::Ready(Some(Err(e.into())))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Resolves when somebody tells keel to stop.
async fn stop_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

#[cfg(test)]
mod tests {
    use std::task::Context;
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn open_file_limits_are_raised_as_far_as_allowed() {
        let raised = |soft, hard| raised_open_file_limit(soft, hard, |_| true);
        assert_eq!(raised(1024, 524_288), OPEN_FILES_WANTED);
        assert_eq!(raised(1024, 8192), 8192);
        assert_eq!(raised(1024, libc::RLIM_INFINITY), OPEN_FILES_WANTED, "unlimited");
        assert_eq!(raised(1024, 1024), 1024);
        assert_eq!(raised(1 << 20, 1 << 20), 1 << 20, "never lowered");
        // A system that takes less than its hard limit, as macOS does:
        // as much as it takes, halving what it refused.
        let mut tried = Vec::new();
        let taken = raised_open_file_limit(256, libc::RLIM_INFINITY, |limit| {
            tried.push(limit);
            limit <= 24_576
        });
        assert_eq!((taken, tried), (16_384, vec![65_536, 32_768, 16_384]));
        // One that takes no more, down to where the limit already is.
        let mut tried = Vec::new();
        let taken = raised_open_file_limit(4096, 524_288, |limit| {
            tried.push(limit);
            false
        });
        assert_eq!((taken, tried), (4096, vec![65_536, 32_768, 16_384, 8192]));
        // This system.
        raise_open_file_limit();
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: getrlimit only writes to `limit`.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
        assert!(limit.rlim_cur >= OPEN_FILES_WANTED.min(limit.rlim_max));
    }

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://git.example.com").as_deref(), Some("git.example.com"));
        assert_eq!(host_of("http://localhost:3000/x").as_deref(), Some("localhost"));
        assert_eq!(host_of("http://[::1]:3000").as_deref(), Some("[::1]"));
        assert_eq!(host_of("nonsense"), None);
    }

    /// Settings from the environment that are set to nothing count as not
    /// set. (In a process of its own: others read theirs meanwhile.)
    #[test]
    fn empty_settings() {
        const CHILD: &str = "KEEL_TEST_EMPTY_SETTINGS";
        if std::env::var_os(CHILD).is_some() {
            ignore_empty_settings();
            assert_eq!(std::env::var("KEEL_QUOTA"), Err(std::env::VarError::NotPresent));
            assert_eq!(std::env::var("KEEL_SITE_NAME").as_deref(), Ok("git"));
            assert_eq!(std::env::var("OTHER").as_deref(), Ok(""));
            let args = Cli::try_parse_from(["keel", "serve"]).unwrap();
            let Command::Serve(args) = args.command else { panic!() };
            assert_eq!((args.quota, args.site_name.as_str(), args.base_url), (None, "git", None));
            return;
        }
        let me = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::empty_settings", "--nocapture"])
            .envs([(CHILD, "1"), ("KEEL_QUOTA", ""), ("KEEL_BASE_URL", ""), ("KEEL_SITE_NAME", "git"), ("OTHER", "")])
            .output()
            .unwrap();
        assert!(me.status.success(), "{}{}", String::from_utf8_lossy(&me.stdout), String::from_utf8_lossy(&me.stderr));
    }

    /// What the kernel keeps for a client that doesn't read has its limit.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn send_buffers() {
        use std::os::fd::AsRawFd;
        for addr in ["127.0.0.1:0", "[::1]:0"] {
            let listener = listen(addr.parse().unwrap()).unwrap();
            let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let stream = accept(&listener).await;
            let (mut size, mut len) = (0 as libc::c_int, size_of::<libc::c_int>() as libc::socklen_t);
            // SAFETY: getsockopt writes an int to `size`, whose size `len` says.
            let got = unsafe {
                libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw mut size).cast(), &raw mut len)
            };
            // (Twice that, as the kernel counts what it needs besides.)
            assert_eq!((got, size as u32), (0, 2 * SEND_BUFFER));
            let mut sent = 0;
            while let Ok(n) = stream.try_write(&[0; 64 << 10]) {
                sent += n;
            }
            assert!(sent < 8 << 20, "{sent}");
        }
    }

    #[test]
    fn git_versions() {
        assert_eq!(git_version("git version 2.43.0"), Some((2, 43)));
        assert_eq!(git_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(git_version("git version 2.45.windows.1"), Some((2, 45)));
        assert_eq!(git_version("nonsense"), None);
        assert!(git_version("git version 2.37.1").unwrap() < MIN_GIT);
    }

    /// Short limits, so the tests don't wait long.
    const QUICK: HttpLimits = HttpLimits {
        connections: 2,
        waiting: 1,
        wait: Duration::from_millis(200),
        request_head: Duration::from_millis(300),
        body_stall: Duration::from_millis(300),
        write_stall: Duration::from_millis(300),
    };
    /// Longer than anything in the tests should take.
    const PATIENCE: Duration = Duration::from_secs(10);

    const GET: &str = "GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n";
    const KEEP_ALIVE: &str = "GET / HTTP/1.1\r\nHost: test\r\n\r\n";
    const SLOW: &str = "GET /slow HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n";
    const BIG: &str = "GET /big HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n";
    /// Heads of uploads whose bodies never come: with a length, chunked, and
    /// waiting for hyper's `100 Continue` (sent once the handler reads).
    const SILENT_BODIES: [&str; 3] = [
        "POST /upload HTTP/1.1\r\nHost: test\r\nContent-Length: 100\r\n\r\n",
        "POST /upload HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n",
        "POST /upload HTTP/1.1\r\nHost: test\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n",
    ];

    struct Server {
        addr: SocketAddr,
        /// What connections without a place got.
        refused: Arc<std::sync::Mutex<Vec<&'static str>>>,
        stop: tokio::sync::oneshot::Sender<()>,
        done: tokio::task::JoinHandle<()>,
    }

    /// Serves `/` ("hello"), `/slow` ([`Ticks`]), `/big` (64 MiB, more than
    /// sockets buffer) and `/upload` (how much it got) with `limits`.
    async fn start(limits: HttpLimits) -> Server {
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "hello" }))
            .route("/slow", axum::routing::get(|| async { axum::body::Body::new(Ticks::new()) }))
            .route("/big", axum::routing::get(|| async { vec![0u8; 64 << 20] }))
            .route("/upload", axum::routing::post(|body: axum::body::Bytes| async move { format!("got {} bytes", body.len()) }));
        let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let refused = Arc::new(std::sync::Mutex::new(Vec::new()));
        let noted = refused.clone();
        let done = tokio::spawn(serve_http(listener, app, limits, move |answer| noted.lock().unwrap().push(answer), async {
            let _ = stopped.await;
        }));
        Server { addr, refused, stop, done }
    }

    const TICKS: usize = 8;
    const TICK: Duration = Duration::from_millis(100);

    /// A response body of `TICKS` lines, `TICK` apart: it takes longer than
    /// `QUICK`'s deadlines.
    struct Ticks {
        left: usize,
        next: Pin<Box<tokio::time::Sleep>>,
    }

    impl Ticks {
        fn new() -> Self {
            Self { left: TICKS, next: Box::pin(tokio::time::sleep(TICK)) }
        }
    }

    impl hyper::body::Body for Ticks {
        type Data = hyper::body::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            if self.left == 0 {
                return Poll::Ready(None);
            }
            std::task::ready!(self.next.as_mut().poll(cx));
            self.left -= 1;
            self.next.as_mut().reset(tokio::time::Instant::now() + TICK);
            Poll::Ready(Some(Ok(hyper::body::Frame::data(hyper::body::Bytes::from_static(b"tick\n")))))
        }
    }

    /// Sends `request` on a new connection and returns what comes back
    /// until the server closes it.
    async fn exchange(addr: SocketAddr, request: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        // A connection closed at once may refuse it.
        let _ = s.write_all(request.as_bytes()).await;
        until_closed(&mut s).await
    }

    /// What the server sends on `s` until it closes it.
    async fn until_closed(s: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
        let mut out = Vec::new();
        tokio::time::timeout(PATIENCE, async {
            // Closing with a request unread resets the connection.
            let _ = s.read_to_end(&mut out).await;
        })
        .await
        .expect("the server should close the connection");
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Reads the response to a `GET /` off a connection that stays open.
    async fn read_hello(s: &mut TcpStream) -> String {
        let mut got = Vec::new();
        while !got.ends_with(b"hello") {
            let mut buf = [0; 1024];
            let n = tokio::time::timeout(PATIENCE, s.read(&mut buf)).await.expect("a response").unwrap();
            assert!(n > 0, "closed after {:?}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&got).into_owned()
    }

    #[tokio::test]
    async fn silent_connections_are_closed() {
        let server = start(QUICK).await;
        let started = Instant::now();
        let mut silent = TcpStream::connect(server.addr).await.unwrap();
        assert_eq!(until_closed(&mut silent).await, "");
        assert!(started.elapsed() >= QUICK.request_head);
    }

    #[tokio::test]
    async fn trickled_headers_dont_extend_the_deadline() {
        let server = start(QUICK).await;
        let started = Instant::now();
        let (mut from, mut to) = TcpStream::connect(server.addr).await.unwrap().into_split();
        to.write_all(b"GET / HTTP/1.1\r\nHost: test\r\nX-Slow: ").await.unwrap();
        tokio::spawn(async move {
            while to.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert_eq!(until_closed(&mut from).await, "");
        assert!(started.elapsed() >= QUICK.request_head);
    }

    #[tokio::test]
    async fn idle_connections_are_closed() {
        let limits = HttpLimits { request_head: Duration::from_secs(1), ..QUICK };
        let server = start(limits).await;
        let mut s = TcpStream::connect(server.addr).await.unwrap();
        s.write_all(KEEP_ALIVE.as_bytes()).await.unwrap();
        assert!(read_hello(&mut s).await.starts_with("HTTP/1.1 200"));
        // Kept alive, with the deadline starting over after each response.
        tokio::time::sleep(Duration::from_millis(100)).await;
        s.write_all(KEEP_ALIVE.as_bytes()).await.unwrap();
        assert!(read_hello(&mut s).await.starts_with("HTTP/1.1 200"));
        assert_eq!(until_closed(&mut s).await, "");
    }

    #[tokio::test]
    async fn silent_connections_give_their_slots_back() {
        // The review's case: silent connections take every slot.
        let server = start(QUICK).await;
        let mut silent = Vec::new();
        for _ in 0..QUICK.connections {
            silent.push(TcpStream::connect(server.addr).await.unwrap());
        }
        for s in &mut silent {
            assert_eq!(until_closed(s).await, "");
        }
        let response = exchange(server.addr, GET).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[tokio::test]
    async fn connections_wait_for_a_slot() {
        let limits = HttpLimits { wait: PATIENCE, ..QUICK };
        let server = start(limits).await;
        let mut silent = Vec::new();
        for _ in 0..limits.connections {
            silent.push(TcpStream::connect(server.addr).await.unwrap());
        }
        // Served once a silent one times out.
        let response = exchange(server.addr, GET).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[tokio::test]
    async fn connections_over_the_limit_get_a_503() {
        // The silent connection keeps its slot for the whole test.
        let limits = HttpLimits { connections: 1, request_head: PATIENCE, ..QUICK };
        let server = start(limits).await;
        let _silent = TcpStream::connect(server.addr).await.unwrap();
        let started = Instant::now();
        let response = exchange(server.addr, GET).await;
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(response.to_ascii_lowercase().contains("retry-after:"), "{response}");
        assert!(started.elapsed() >= limits.wait);
        assert_eq!(*server.refused.lock().unwrap(), ["503"]);
    }

    #[tokio::test]
    async fn connections_past_the_waiting_ones_are_closed() {
        let limits = HttpLimits { connections: 1, waiting: 1, wait: PATIENCE, request_head: PATIENCE, ..QUICK };
        let server = start(limits).await;
        let _silent = TcpStream::connect(server.addr).await.unwrap();
        let _waiting = TcpStream::connect(server.addr).await.unwrap();
        let started = Instant::now();
        assert_eq!(exchange(server.addr, GET).await, "");
        // At once, rather than after waiting.
        assert!(started.elapsed() < PATIENCE / 2);
        assert_eq!(*server.refused.lock().unwrap(), ["none"]);
    }

    #[tokio::test]
    async fn silent_bodies_are_cut_off() {
        let server = start(QUICK).await;
        for head in SILENT_BODIES {
            let started = Instant::now();
            let response = exchange(server.addr, head).await;
            assert!(started.elapsed() >= QUICK.body_stall, "{head}");
            // Answered by the handler, whose body failed.
            assert!(response.contains("HTTP/1.1 400"), "{head}: {response}");
        }
    }

    #[tokio::test]
    async fn silent_bodies_give_their_slots_back() {
        // The review's case, with heads that promise a body: they take every
        // slot, then send nothing more.
        let limits = HttpLimits { wait: PATIENCE, ..QUICK };
        let server = start(limits).await;
        let mut silent = Vec::new();
        for head in SILENT_BODIES.iter().cycle().take(limits.connections) {
            let mut s = TcpStream::connect(server.addr).await.unwrap();
            s.write_all(head.as_bytes()).await.unwrap();
            silent.push(s);
        }
        // Served once one of theirs fails.
        let response = exchange(server.addr, GET).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[tokio::test]
    async fn slow_uploads_arent_cut_off() {
        let server = start(QUICK).await;
        let (mut from, mut to) = TcpStream::connect(server.addr).await.unwrap().into_split();
        let head = format!("POST /upload HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Length: {TICKS}\r\n\r\n");
        to.write_all(head.as_bytes()).await.unwrap();
        // A byte a tick: longer than every deadline in all, but never for long
        // between bytes.
        for _ in 0..TICKS {
            tokio::time::sleep(TICK).await;
            to.write_all(b"x").await.unwrap();
        }
        let response = until_closed(&mut from).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with(&format!("got {TICKS} bytes")), "{response}");
    }

    #[tokio::test]
    async fn slow_responses_arent_cut_off() {
        let server = start(QUICK).await;
        let response = exchange(server.addr, SLOW).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(response.matches("tick").count(), TICKS);
    }

    #[tokio::test]
    async fn writes_fail_once_the_client_stops_reading() {
        let limit = Duration::from_millis(500);
        let (server_side, mut client) = tokio::io::duplex(64);
        let slot = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let mut io = TrackedStream::new(server_side, slot, limit);
        // A client reading slowly: each write waits for it, but not for
        // long, so they get through even though that takes longer than the limit.
        let reader = tokio::spawn(async move {
            let (mut got, mut buf) = (0, [0; 64]);
            while got < 1600 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                got += client.read(&mut buf).await.unwrap();
            }
            client
        });
        let started = Instant::now();
        tokio::time::timeout(PATIENCE, io.write_all(&[0; 1600])).await.expect("written").unwrap();
        assert!(started.elapsed() > limit, "{:?}", started.elapsed());
        let _client = reader.await.unwrap();
        // One that stopped reading.
        let started = Instant::now();
        let err = tokio::time::timeout(PATIENCE, io.write_all(&[0; 640])).await.expect("failed").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= limit);
    }

    #[tokio::test]
    async fn stalled_clients_give_their_slots_back() {
        // Neither the deadline for headers nor the wait for a slot ends
        // before the test does.
        let limits = HttpLimits { connections: 1, wait: PATIENCE * 2, request_head: PATIENCE * 2, ..QUICK };
        let server = start(limits).await;
        // A client that asks for more than the sockets buffer, and reads none of it.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        let mut stalled = socket.connect(server.addr).await.unwrap();
        stalled.write_all(BIG.as_bytes()).await.unwrap();
        let response = exchange(server.addr, GET).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[tokio::test]
    async fn shutting_down_finishes_requests_in_progress() {
        // Deadlines that don't close anything during the test.
        let limits = HttpLimits { request_head: PATIENCE * 2, ..QUICK };
        let server = start(limits).await;
        let mut idle = TcpStream::connect(server.addr).await.unwrap();
        idle.write_all(KEEP_ALIVE.as_bytes()).await.unwrap();
        read_hello(&mut idle).await;
        let mut slow = TcpStream::connect(server.addr).await.unwrap();
        slow.write_all(SLOW.as_bytes()).await.unwrap();
        // Under way once the first tick is in.
        let mut response = Vec::new();
        while !response.ends_with(b"tick\n\r\n") {
            let mut buf = [0; 1024];
            let n = tokio::time::timeout(PATIENCE, slow.read(&mut buf)).await.expect("a tick").unwrap();
            assert!(n > 0, "closed after {:?}", String::from_utf8_lossy(&response));
            response.extend_from_slice(&buf[..n]);
        }

        server.stop.send(()).unwrap();
        assert_eq!(until_closed(&mut idle).await, "");
        let response = String::from_utf8_lossy(&response).into_owned() + &until_closed(&mut slow).await;
        assert_eq!(response.matches("tick").count(), TICKS, "{response}");
        tokio::time::timeout(PATIENCE, server.done).await.expect("stopped").unwrap();
        assert!(TcpStream::connect(server.addr).await.is_err());
    }

    #[tokio::test]
    async fn cut_off_requests() {
        let server = start(QUICK).await;
        let mut slow = TcpStream::connect(server.addr).await.unwrap();
        slow.write_all(SLOW.as_bytes()).await.unwrap();
        let n = slow.read(&mut [0; 1024]).await.unwrap();
        assert!(n > 0, "under way");
        server.stop.send(()).unwrap();
        tokio::time::sleep(TICK).await;
        assert!(!server.done.is_finished());
        // As after [`FINISH`].
        server.done.abort();
        assert!(until_closed(&mut slow).await.matches("tick").count() < TICKS / 2);
    }

    #[tokio::test]
    async fn shutting_down_doesnt_wait_for_silent_bodies() {
        // A deadline for headers that doesn't close anything during the test.
        let limits = HttpLimits { request_head: PATIENCE * 2, ..QUICK };
        let server = start(limits).await;
        let mut silent = TcpStream::connect(server.addr).await.unwrap();
        silent.write_all(SILENT_BODIES[2].as_bytes()).await.unwrap();
        // Under way once the handler asks for the body.
        let mut buf = [0; 64];
        let n = tokio::time::timeout(PATIENCE, silent.read(&mut buf)).await.expect("100 Continue").unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 100"), "{:?}", String::from_utf8_lossy(&buf[..n]));

        server.stop.send(()).unwrap();
        assert!(until_closed(&mut silent).await.contains("HTTP/1.1 400"));
        tokio::time::timeout(PATIENCE, server.done).await.expect("stopped").unwrap();
    }
}
