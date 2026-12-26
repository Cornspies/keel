//! Domain logic shared by the web and SSH frontends: configuration, the
//! database, users, sessions, SSH keys, repositories and permissions.

// Macros rather than consts so queries stay `&'static str` via `concat!`
// (sqlx refuses dynamically built SQL).
macro_rules! user_columns {
    () => {
        "id, username, COALESCE(email, '') AS email, password_hash, is_admin, kind, created_at,
         email_verified_at IS NOT NULL AS email_verified, email_notifications, disabled_at IS NOT NULL AS disabled,
         totp_secret IS NOT NULL AS totp_enabled, avatar_type, avatar_version, theme, show_email"
    };
    (u) => {
        "u.id, u.username, COALESCE(u.email, '') AS email, u.password_hash, u.is_admin, u.kind, u.created_at,
         u.email_verified_at IS NOT NULL AS email_verified, u.email_notifications, u.disabled_at IS NOT NULL AS disabled,
         u.totp_secret IS NOT NULL AS totp_enabled, u.avatar_type, u.avatar_version, u.theme, u.show_email"
    };
}

mod activity;
mod admin;
mod auth;
mod auto_merge;
mod avatars;
mod backup;
mod cache;
mod config;
mod conversation;
mod data_dir;
mod deleted_pulls;
mod deploy_keys;
#[macro_use]
mod events;
mod file_edits;
mod fork_commits;
mod git_process;
mod identities;
mod imports;
mod insights;
mod invitations;
mod issue_templates;
mod issues;
mod labels;
mod lfs;
mod limited;
mod lookups;
mod mail;
mod metrics;
mod names;
mod notifications;
mod milestones;
mod mirrors;
mod per_id;
mod permissions;
mod profiles;
mod projects;
mod protection;
mod pulls;
mod pushes;
mod quotas;
mod reactions;
mod references;
mod secrets;
mod releases;
mod repos;
mod reviews;
mod signatures;
mod signing;
mod ssh_keys;
mod statuses;
mod system;
mod tokens;
mod totp;
mod upkeep;
mod users;
mod webhooks;
mod wiki;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sqlx::{ConnectOptions, Connection, SqlitePool};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

/// Has SQLite note how large the tables and their indexes are, where it
/// hasn't yet or they've grown a lot, to choose between ways to answer a
/// query: a sample of each, so also for the largest it's quick. (All tables,
/// `0x10000`, and not only those that this connection used; `0x10` is for
/// the sample.) Connections learn it when they open.
const MEASURE_TABLES: &str = "PRAGMA optimize = 0x10012";

pub use auto_merge::{Stopped, parse_style, style_name};
pub use backup::{BackupReport, backup};
pub use activity::{Activity, CommentChange, IssueAction, label_json, time as json_time};
pub use admin::{AdminUser, SiteSettings, SiteStats};
pub use cache::{EntryCommits, SearchState};
pub use deploy_keys::{DeployKey, MAX_DEPLOY_KEYS};
pub use config::{Config, MailConfig, Network, OidcConfig, SshConfig, parse_base_url};
pub use conversation::{Entry, Gap, ThreadPlace, Timeline};
pub use data_dir::lock_data_dir;
pub(crate) use data_dir::{keep_unknown, newer_than_database};
pub use identities::{Claims, ExternalIdentity, SsoOutcome};
pub use insights::{Contributor, DAY, RepoActivity};
pub use invitations::{Invitation, Place, invited_to};
pub use issues::{Comment, Edited, Issue, IssueCounts, IssueFilter, unchanged, validate_issue};
pub use labels::{Chosen, LABEL_COLORS, Label, MAX_ASSIGNEES, MAX_ISSUE_LABELS};
pub use lfs::{LFS_TOKEN_SECS, LfsAccess, LfsLock, parse_pointer, valid_oid};
pub use lookups::look_up;
pub use metrics::Metrics;
pub use mail::Mail;
pub use names::{validate_email, validate_repo_name, validate_username};
pub use notifications::{Notification, Subscription};
pub use milestones::{Milestone, parse_due_date};
pub use mirrors::{MIRROR_INTERVALS, Mirror, MirrorRemote, PushMirror, SYNCED_BUT};
pub use quotas::{Reservation, file_bytes};
pub use permissions::{Access, OrgRole, Person};
pub use protection::{BranchRule, MergeCheck, rule_for};
pub use pushes::{PushRoom, Pusher, Receiving, TokenId, own_program, run_hook};
pub use fork_commits::{Behind, PullTips};
pub use git_process::{GitPipes, GitProcess};
pub use events::Event;
pub use system::StorageUsage;
pub use profiles::{MAX_BIO, Profile, day_of};
pub use releases::{Release, ReleaseAction, ReleaseAsset};
pub use pulls::{PullRequest, Seen, Traces, pull_ref, related};
pub use references::{MARKDOWN, with_links};
pub use repos::{
    ExploreQuery, ExploreSort, IssueHit, IssueQuery, IssueSort, IssuesFound, MAX_PINS, MAX_TOPICS, Repo, RepoChange,
    RepoHeaderStats, Stargazer, StateFilter, Transferred, parse_topics,
};
pub use reviews::{CommentPart, InlineAnchor, ReviewState, Verdict, comment_parts, suggestion, suggestion_digest};
pub use projects::{IssueCard, KANBAN, Project, ProjectCard, ProjectColumn, ProjectOwner, card_repo};
pub use signatures::{Committer, GpgKey, Verification, parse_gpg_key};
pub use ssh_keys::{MAX_KEYS, SshKey, parse_public_key};
pub use statuses::{CommitStatus, STATUS_STATES, combined_state};
pub use tokens::{AccessToken, TokenRights, looks_like_token};
pub use totp::{RECOVERY_CODES, SecondStep, UsedCode, totp_uri};
pub use users::{OtherAccess, THEMES, User};
pub use avatars::{MAX_AVATAR, identicon, image_type};
pub use file_edits::{FileEdit, FileWrite, check_path, clean_path, editable_text};
pub use imports::{
    Import, ImportOptions, ImportService, ImportSource, ImportedComment, ImportedIssue, ImportedLabel, ImportedMilestone,
    ImportedPull, ImportedRelease, import_source, label_color,
};
pub use issue_templates::{IssueTemplate, IssueTemplates, parse_issue_template};
pub use reactions::{REACTIONS, Reaction, ReactionGroup, reaction_kind};
pub use wiki::{GitSession, GitTarget, SPECIAL as WIKI_SPECIAL, WikiAction, WikiContent, WikiEdit, WikiPage, page_name, page_title};
pub use webhooks::{Attempt, Delivery, HookOwner, Outbound, WEBHOOK_EVENTS, Webhook, WebhookSummary, is_private_ip, sign};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    /// Invalid user input; the message is shown to the user.
    #[error("{0}")]
    Invalid(String),
    /// State changed since the caller read it (HTTP 409 Conflict).
    #[error("{0}")]
    Conflict(String),
    /// There's no room for this now, but there will be soon.
    #[error("{0}")]
    Busy(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        if e.as_database_error().is_some_and(|e| e.is_foreign_key_violation()) {
            // Should it ever be a mistake here, that's how to find out.
            tracing::warn!("refused, as something that it needs isn't there any more: {e}");
            return Self::Conflict("Something that this needs was deleted at the same moment. Reload and try again.".into());
        }
        Self::Internal(e.into())
    }
}

impl From<keel_git::Error> for Error {
    fn from(e: keel_git::Error) -> Self {
        match e {
            // It's what somebody pushed, not something wrong here.
            keel_git::Error::TooLarge(why) => Self::Invalid(sentence(&why)),
            e @ keel_git::Error::NoMemory => Self::Busy(format!("{} Try again in a few minutes.", sentence(&e.to_string()))),
            e => Self::Internal(e.into()),
        }
    }
}

/// `why`, a part of a sentence, as one of its own.
pub fn sentence(why: &str) -> String {
    let mut chars = why.chars();
    chars.next().map_or_else(String::new, |first| format!("{}{}.", first.to_uppercase(), chars.as_str()))
}

/// `text` on one line: line breaks and other control characters, which names
/// and titles can't have, become spaces, and those at its ends go away.
pub(crate) fn one_line(text: &str) -> String {
    let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    text.replace(breaks, " ").trim().to_owned()
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub(crate) fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(msg.into()))
}

pub(crate) fn conflict<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Conflict(msg.into()))
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Something that happened to a repository, for background work such as
/// cache warming and search indexing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoEvent {
    /// Refs changed (a push or a merge) and maintenance has run.
    Pushed { repo_id: i64 },
    Deleted { repo_id: i64 },
}

/// Shared handle to the database and configuration. Cheap to clone.
#[derive(Clone)]
pub struct Core {
    pub db: SqlitePool,
    pub config: Arc<Config>,
    events: tokio::sync::broadcast::Sender<RepoEvent>,
    /// Signalled when a webhook delivery is queued.
    hook_wakeup: Arc<tokio::sync::Notify>,
    /// Signalled when mail is queued.
    mail_wakeup: Arc<tokio::sync::Notify>,
    /// Signalled when a mirror should sync.
    mirror_wakeup: Arc<tokio::sync::Notify>,
    /// Signalled when something is to be pushed to a push mirror.
    push_wakeup: Arc<tokio::sync::Notify>,
    /// Signalled when an import is queued.
    import_wakeup: Arc<tokio::sync::Notify>,
    /// See [`auto_merge::AutoMerge`].
    auto_merge: Arc<per_id::PerId<auto_merge::AutoMerge>>,
    /// Commits (of a base and a head branch) that auto-merge couldn't merge
    /// lately.
    unmergeable: moka::sync::Cache<(keel_git::Oid, keel_git::Oid), ()>,
    /// See [`pulls::PullSync`].
    pull_sync: Arc<per_id::PerId<pulls::PullSync>>,
    /// Where branches of repositories were when all open pull requests into
    /// them were up to date. After a push, only those are gone through that
    /// it changes.
    pull_bases: moka::sync::Cache<(i64, String), keel_git::Oid>,
    /// Held for an account by whoever goes through many pull requests.
    many_pulls: Arc<per_id::PerId<tokio::sync::Mutex<()>>>,
    /// Held for a repository by whoever measures it.
    measuring: Arc<per_id::PerId<tokio::sync::Mutex<()>>>,
    /// See [`fork_commits`].
    fork_copies: Arc<fork_commits::ForkCopies>,
    contributions: Arc<profiles::Contributions>,
    /// Commit counts for graphs.
    counts: Arc<insights::Counts>,
    /// [`inbox_counts`](Self::inbox_counts) per user id.
    unread_cache: moka::sync::Cache<i64, (i64, i64)>,
    /// See [`signatures::SignatureCache`].
    signature_cache: Arc<signatures::SignatureCache>,
    /// Instance settings from the admin page, read on every page view.
    settings: Arc<std::sync::RwLock<SiteSettings>>,
    /// Signs short-lived tokens (Git LFS).
    token_secret: Arc<String>,
    metrics: Arc<Metrics>,
    /// See [`users::LoginFailures`].
    login_failures: Arc<std::sync::Mutex<users::LoginFailures>>,
    /// Signs the commits keel makes.
    signing_key: Arc<signing::SigningKey>,
    /// See [`Core::setup_code`].
    setup_code: Arc<std::sync::Mutex<Option<String>>>,
    /// Encrypts secrets kept in the database.
    secrets: Arc<secrets::SecretBox>,
    /// Held shared while a Git LFS file is moved into the store and
    /// recorded, and exclusively while `prune_lfs` removes unrecorded files,
    /// so pruning can't remove a file that's moved in but not recorded yet.
    lfs_gc: Arc<tokio::sync::RwLock<()>>,
    /// Short-lived cooldowns for manual webhook ping and redeliver actions.
    webhook_throttle: moka::sync::Cache<(u8, i64), ()>,
    /// How much mail of some kinds there was for an account in this hour.
    mail_counts: moka::sync::Cache<(mail::Counted, i64), Arc<std::sync::atomic::AtomicU32>>,
    /// Turns to copy a repository.
    copies: Arc<upkeep::Turns>,
    /// And to have a name looked up (see [`Core::check_mirror_host`]).
    lookups: Arc<upkeep::Turns>,
    /// See [`upkeep::Packing`].
    packing: Arc<upkeep::Packing>,
    /// Turns for [`Core::maintain`].
    upkeep: Arc<tokio::sync::Semaphore>,
    /// See [`repos::Creating`].
    creating: Arc<repos::Creating>,
    /// See [`quotas::Storage`].
    storage: Arc<quotas::Storage>,
    /// See [`mirrors::RemoteTurns`].
    remote_turns: Arc<mirrors::RemoteTurns>,
    /// Searches that read the texts of issues, a few at a time.
    text_searches: Arc<tokio::sync::Semaphore>,
    /// See [`Core::follow_up`].
    follow_ups: tokio_util::task::TaskTracker,
    /// See [`Core::hooks_problem`].
    hooks_problem: Option<Arc<str>>,
}

/// SQL that finds which ids of a JSON array no row of a table has, and
/// whether each was given out to one, which was deleted then. The table's ids
/// must be given out only once (see migration 0031).
macro_rules! ids_without_rows_sql {
    ($table:literal) => {
        concat!(
            "SELECT value, value <= COALESCE((SELECT seq FROM sqlite_sequence WHERE name = '",
            $table,
            "'), 0) FROM json_each(?1) WHERE NOT EXISTS (SELECT 1 FROM ",
            $table,
            " WHERE id = value)"
        )
    };
}
pub(crate) use ids_without_rows_sql;

/// Ids that files are named after, but no row has.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WithoutRows {
    /// Those of deleted rows, whose files can go.
    pub deleted: Vec<i64>,
    /// Those that weren't given out yet. Whatever left the file stopped
    /// before it was done, or the database is older than the files.
    pub unknown: Vec<i64>,
}

/// Makes a data directory from before 0.15 (or one someone loosened)
/// private again: the directory `0700`, the database files `0600`. SQLite
/// gives its `-wal` and `-shm` files the database's permissions.
fn tighten_permissions(config: &Config) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let data_dir = &config.data_dir;
        let db = data_dir.join("keel.db");
        let wal = data_dir.join("keel.db-wal");
        let shm = data_dir.join("keel.db-shm");
        let secret_key = config.secret_key_path();
        let ssh_key = config.ssh_host_key_path();
        for (path, mode) in [
            (data_dir.as_path(), 0o700),
            (db.as_path(), 0o600),
            (wal.as_path(), 0o600),
            (shm.as_path(), 0o600),
            (secret_key.as_path(), 0o600),
            (ssh_key.as_path(), 0o600),
        ] {
            let Ok(meta) = std::fs::metadata(path) else { continue };
            if meta.permissions().mode() & 0o077 != 0 {
                match std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
                    Ok(()) => tracing::info!("made {} private ({mode:o})", path.display()),
                    Err(e) => tracing::warn!("{} is readable by others and couldn't be changed: {e}", path.display()),
                }
            }
        }
    }
}

/// Brings the database's tables up to date with this version of keel.
async fn migrate(db: &mut sqlx::SqliteConnection) -> anyhow::Result<()> {
    use sqlx::migrate::MigrateError::VersionMissing;
    let migrations = sqlx::migrate!("./migrations");
    match migrations.run(db).await {
        Err(VersionMissing(_)) => anyhow::bail!(
            "the database is from a newer version of keel than this one, which can't use it: run that version (or a newer \
             one) again, or restore the backup from before the upgrade"
        ),
        r => r.context("updating the database"),
    }
}

impl Core {
    /// Opens (creating if needed) the data directory and database and runs
    /// migrations.
    pub async fn open(mut config: Config) -> anyhow::Result<Self> {
        data_dir::make(&config.data_dir)?;
        let repos = config.repos_dir();
        std::fs::create_dir_all(&repos).with_context(|| format!("making {}", repos.display()))?;
        // Repositories half made when keel last stopped (see `repos::Staging`).
        let _ = std::fs::remove_dir_all(repos.join("tmp"));
        // And what mirror syncs and imports cut off then fetched: the next
        // sync would remove it, but a repository that's no longer a mirror
        // gets none.
        for repo in std::fs::read_dir(&repos).with_context(|| format!("reading {}", repos.display()))?.flatten() {
            if repo.file_name().to_string_lossy().ends_with(".git")
                && let Err(e) = keel_git::remove_leftover_fetch(&repo.path())
            {
                tracing::warn!("{}: {e}", repo.path().display());
            }
        }
        // Every path is built from `data_dir`; keep them all absolute. Git
        // resolves a relative `core.hooksPath` from the repository it runs
        // in, finds no hook there and silently skips branch protection.
        config.data_dir = std::fs::canonicalize(&config.data_dir)?;
        pushes::install_hooks(&config.hooks_dir()).with_context(|| format!("writing {}", config.hooks_dir().display()))?;
        let hooks_problem = config.program.as_deref().and_then(|program| pushes::try_hooks(&config.hooks_dir(), program));
        if let Some(problem) = &hooks_problem {
            tracing::error!(
                "git can't run keel's hooks, so repositories with branch rules take no pushes: {problem} \
                 (is the data directory on a file system mounted with noexec?)"
            );
        }
        let options = SqliteConnectOptions::new()
            .filename(config.db_path())
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
            .pragma("cache_size", "-32000")
            .pragma("temp_store", "MEMORY")
            .pragma("mmap_size", "268435456");
        // Some rebuild whole tables; slow statements are logged in full.
        let quiet = options.clone().disable_statement_logging().connect().await;
        let mut quiet = quiet.with_context(|| format!("opening {}", config.db_path().display()))?;
        migrate(&mut quiet).await?;
        if let Err(e) = sqlx::query(MEASURE_TABLES).execute(&mut quiet).await {
            tracing::warn!("PRAGMA optimize: {e}");
        }
        quiet.close().await?;
        let db = SqlitePoolOptions::new()
            .max_connections(16)
            // The database is a local file: there's no server that could
            // have hung up, and the test costs each query another trip to
            // the connection's thread. Kept connections keep their cache.
            .test_before_acquire(false)
            .idle_timeout(None)
            // New ones know what the tables were last measured as.
            .max_lifetime(Duration::from_secs(24 * 3600))
            .connect_with(options)
            .await?;
        tighten_permissions(&config);
        let signing_key = signing::SigningKey::load(&config.data_dir.join(signing::KEY_FILE), true)?;
        // A missing key must not be replaced while secrets need the old one.
        let key_path = config.secret_key_path();
        let create = !key_path.exists();
        if create && secrets::any_encrypted(&db).await? {
            anyhow::bail!(
                "the database has encrypted secrets, but their key {} is missing: restore it, \
                 or point --secret-key-file at it",
                key_path.display()
            );
        }
        let secret_box = secrets::SecretBox::load(&key_path, create)?;
        // The secret that signs LFS tokens (and more) is derived with the
        // key too, which isn't in the database.
        let token_secret = Arc::new(secret_box.bind(&Self::load_token_secret(&db).await?));
        let mut core = Self::assemble(db, config, token_secret, signing_key, secret_box);
        core.hooks_problem = hooks_problem.map(Into::into);
        let encrypted = core.encrypt_plain_secrets().await?;
        if encrypted > 0 {
            tracing::info!("encrypted {encrypted} secrets stored by an earlier version");
        }
        core.load_settings().await?;
        core.announce_setup_code().await?;
        Ok(core)
    }

    /// Opens an existing data directory read-only, without migrations or
    /// cleaning up: for the hook that checks a push, which runs in its own
    /// process while the server does.
    pub(crate) async fn open_read_only(config: Config) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(config.db_path())
            .read_only(true)
            .busy_timeout(Duration::from_secs(5));
        let db = SqlitePoolOptions::new().max_connections(2).connect_with(options).await?;
        let signing_key = signing::SigningKey::load(&config.data_dir.join(signing::KEY_FILE), false)?;
        Ok(Self::assemble(db, config, Arc::default(), signing_key, secrets::SecretBox::ephemeral()))
    }

    fn assemble(
        db: SqlitePool,
        config: Config,
        token_secret: Arc<String>,
        signing_key: signing::SigningKey,
        secret_box: secrets::SecretBox,
    ) -> Self {
        Self {
            db,
            config: Arc::new(config),
            events: tokio::sync::broadcast::channel(256).0,
            hook_wakeup: Arc::default(),
            mail_wakeup: Arc::default(),
            mirror_wakeup: Arc::default(),
            push_wakeup: Arc::default(),
            import_wakeup: Arc::default(),
            auto_merge: Arc::default(),
            unmergeable: moka::sync::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(600))
                .build(),
            pull_sync: Arc::default(),
            pull_bases: moka::sync::Cache::builder()
                .weigher(|(_, branch): &(i64, String), _| 100 + branch.len() as u32)
                .max_capacity(4 * 1024 * 1024)
                .build(),
            many_pulls: Arc::default(),
            measuring: Arc::default(),
            fork_copies: Arc::default(),
            contributions: Arc::default(),
            counts: Arc::default(),
            unread_cache: moka::sync::Cache::builder()
                .max_capacity(50_000)
                .time_to_live(Duration::from_secs(30))
                .build(),
            signature_cache: Arc::default(),
            settings: Arc::default(),
            token_secret,
            metrics: Arc::default(),
            login_failures: Arc::default(),
            signing_key: Arc::new(signing_key),
            setup_code: Arc::default(),
            secrets: Arc::new(secret_box),
            lfs_gc: Arc::default(),
            mail_counts: moka::sync::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(3600))
                .build(),
            webhook_throttle: moka::sync::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(5))
                .build(),
            copies: Arc::new(upkeep::Turns::to_copy()),
            lookups: Arc::new(lookups::turns()),
            packing: Arc::default(),
            upkeep: Arc::new(tokio::sync::Semaphore::new(upkeep::upkeep_at_once())),
            creating: Arc::default(),
            storage: Arc::default(),
            remote_turns: Arc::default(),
            text_searches: Arc::new(tokio::sync::Semaphore::new(repos::text_searches_at_once())),
            follow_ups: tokio_util::task::TaskTracker::new(),
            hooks_problem: None,
        }
    }

    /// Runs `sql`, which changes at most `?2` of the rows that `?1` picks,
    /// until there are none left. One statement for all of them would keep
    /// everybody else from writing until it's done, for seconds if there are
    /// tens of thousands; this lets them in between. Returns how many there
    /// were.
    pub(crate) async fn in_parts(&self, sql: &'static str, of: i64) -> Result<u64> {
        const ROWS: u32 = 1000;
        let mut changed = 0;
        loop {
            let started = std::time::Instant::now();
            let rows = sqlx::query(sql).bind(of).bind(ROWS).execute(&self.db).await?.rows_affected();
            changed += rows;
            if rows < u64::from(ROWS) {
                return Ok(changed);
            }
            // As long as it took: those waiting try only every so often.
            tokio::time::sleep(started.elapsed().max(Duration::from_millis(5))).await;
        }
    }

    /// Which of `ids`, found as names of files, have no row. `sql` is from
    /// [`ids_without_rows_sql`].
    pub(crate) async fn ids_without_rows(&self, sql: &'static str, ids: &[i64]) -> Result<WithoutRows> {
        let mut found = WithoutRows::default();
        for some in ids.chunks(10_000) {
            // While nobody else writes: what was being added when its file
            // was found has its row by now.
            let mut tx = self.write_tx().await?;
            let rows: Vec<(i64, bool)> = sqlx::query_as(sql)
                .bind(serde_json::to_string(some).map_err(anyhow::Error::from)?)
                .fetch_all(&mut *tx)
                .await?;
            for (id, given_out) in rows {
                if given_out { &mut found.deleted } else { &mut found.unknown }.push(id);
            }
        }
        Ok(found)
    }

    /// Starts a transaction that writes. It takes the write lock up front
    /// (`BEGIN IMMEDIATE`), waiting for other writers as long as the busy
    /// timeout allows. A plain `BEGIN` reads first and upgrades when it
    /// writes, which SQLite refuses at once (`database is locked`) if
    /// another connection wrote in between, as the background workers often
    /// do.
    pub(crate) async fn write_tx(&self) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        Ok(self.db.begin_with("BEGIN IMMEDIATE").await?)
    }

    /// The public key commits keel makes are signed with, in OpenSSH's
    /// format, for `allowed_signers` files.
    pub fn signing_public_key(&self) -> &str {
        &self.signing_key.public
    }

    /// What signs the commits keel makes, to move into blocking git work.
    pub(crate) fn signer(&self) -> Arc<signing::SigningKey> {
        self.signing_key.clone()
    }

    /// Subscribes to repository events. Slow subscribers may miss events
    /// (they get `RecvError::Lagged`) rather than holding up pushes.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<RepoEvent> {
        self.events.subscribe()
    }

    pub(crate) fn emit(&self, event: RepoEvent) {
        // No subscribers is fine.
        let _ = self.events.send(event);
    }

    /// Does `work` in the background, whatever becomes of whoever asked for
    /// it. It belongs to a change that was made, like the activity entry and
    /// the webhooks of a push, so when keel stops, it waits for it (see
    /// [`finish`](Self::finish)).
    pub fn follow_up<T: Send + 'static>(&self, work: impl Future<Output = T> + Send + 'static) -> tokio::task::JoinHandle<T> {
        self.follow_ups.spawn(work)
    }

    /// Waits until everything given to [`follow_up`](Self::follow_up) is
    /// done.
    pub async fn finish(&self) {
        self.follow_ups.close();
        self.follow_ups.wait().await;
    }

    /// Removes what expired, is no longer used or was left behind, now and
    /// every six hours, in the background: with a lot of files it takes a
    /// while, which starting doesn't wait for.
    pub fn start_maintenance(&self) {
        self.auto_merge_regularly();
        let core = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(6 * 3600));
            let mut started = true;
            let packing = Arc::new(tokio::sync::Mutex::new(()));
            loop {
                // The first one comes at once.
                interval.tick().await;
                // First, as it can be in the way of pushes.
                if let Err(e) = core.clean_repos().await {
                    tracing::warn!("cleaning up repositories: {e}");
                }
                if let Err(e) = core.delete_expired_sessions().await {
                    tracing::warn!("pruning expired sessions: {e}");
                }
                if let Err(e) = core.prune_notifications().await {
                    tracing::warn!("pruning notifications: {e}");
                }
                if let Err(e) = core.prune_invitations().await {
                    tracing::warn!("pruning invitations: {e}");
                }
                if let Err(e) = core.prune_mail().await {
                    tracing::warn!("pruning mail: {e}");
                }
                if let Err(e) = core.prune_events().await {
                    tracing::warn!("pruning events: {e}");
                }
                if let Err(e) = core.prune_lfs().await {
                    tracing::warn!("pruning LFS objects: {e}");
                }
                if let Err(e) = core.prune_release_assets().await {
                    tracing::warn!("pruning release files: {e}");
                }
                if let Err(e) = sqlx::query("PRAGMA optimize").execute(&core.db).await {
                    tracing::warn!("PRAGMA optimize: {e}");
                }
                // Can take longer than the time until the next round, which
                // then leaves it out.
                let started = std::mem::take(&mut started);
                if let Ok(turn) = packing.clone().try_lock_owned() {
                    let core = core.clone();
                    tokio::spawn(async move {
                        let done = if started { core.tidy_repos().await } else { core.pack_repos().await };
                        if let Err(e) = done {
                            tracing::warn!("tidying repositories: {e}");
                        }
                        drop(turn);
                    });
                }
            }
        });
    }

    #[cfg(test)]
    pub(crate) async fn for_tests() -> (Self, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            ..Config::default()
        };
        (Self::open(config).await.unwrap(), dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_transactions_wait_for_each_other() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        const SET: &str = "UPDATE users SET bio = ?2 WHERE id = ?1";
        const APPEND: &str = "UPDATE users SET bio = bio || ?2 WHERE id = ?1";
        const READ: &str = "SELECT bio FROM users";

        // The old way: a transaction that reads, then writes after another
        // connection wrote, fails at once.
        let mut stale = core.db.begin().await.unwrap();
        sqlx::query(READ).fetch_all(&mut *stale).await.unwrap();
        sqlx::query(SET).bind(ada.id).bind("other").execute(&core.db).await.unwrap();
        let e = sqlx::query(SET).bind(ada.id).bind("stale").execute(&mut *stale).await.unwrap_err();
        assert!(e.to_string().contains("locked"), "{e}");
        drop(stale);

        // Write transactions take the lock first, so the second waits.
        let mut first = core.write_tx().await.unwrap();
        sqlx::query(SET).bind(ada.id).bind("first").execute(&mut *first).await.unwrap();
        let other = core.clone();
        let second = tokio::spawn(async move {
            let mut tx = other.write_tx().await.unwrap();
            sqlx::query(READ).fetch_all(&mut *tx).await.unwrap();
            sqlx::query(APPEND).bind(ada.id).bind(" then second").execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!second.is_finished(), "waits for the first");
        first.commit().await.unwrap();
        second.await.unwrap();
        assert_eq!(core.profile(ada.id).await.unwrap().bio, "first then second");
    }

    #[tokio::test]
    async fn relative_data_dir_becomes_absolute() {
        let dir = tempfile::tempdir().unwrap();
        // The same directory as a path relative to the current directory,
        // without changing it (tests run in parallel).
        let cwd = std::env::current_dir().unwrap();
        let mut relative = std::path::PathBuf::new();
        for _ in 1..cwd.components().count() {
            relative.push("..");
        }
        relative.push(dir.path().strip_prefix("/").unwrap());
        assert!(relative.is_relative());
        let config = Config { data_dir: relative, ..Config::default() };
        let core = Core::open(config).await.unwrap();
        assert!(core.config.data_dir.is_absolute());
        assert_eq!(core.config.data_dir, std::fs::canonicalize(dir.path()).unwrap());
        assert!(core.config.hooks_dir().is_absolute());
    }

    #[tokio::test]
    async fn migration_0030_indexes_are_used_in_query_plans() {
        let (core, _dir) = Core::for_tests().await;

        async fn plan(db: &sqlx::SqlitePool, sql: &'static str) -> Vec<String> {
            let rows: Vec<(i32, i32, i32, String)> = sqlx::query_as(sql).fetch_all(db).await.unwrap();
            rows.into_iter().map(|(_, _, _, detail)| detail).collect()
        }

        async fn assert_uses_index(db: &sqlx::SqlitePool, label: &str, sql: &'static str, expected_index: &str, forbid_temp_btree: bool) {
            let details = plan(db, sql).await;
            let joined = details.join("\n");
            assert!(
                joined.contains(expected_index),
                "{label}: expected index `{expected_index}` in query plan, got:\n{joined}"
            );
            assert!(
                !details.iter().any(|d| d.starts_with("SCAN ") && !d.contains("USING INDEX") && !d.contains("USING COVERING INDEX")),
                "{label}: unexpected unindexed full table scan in query plan:\n{joined}"
            );
            if forbid_temp_btree {
                assert!(
                    !joined.contains("TEMP B-TREE"),
                    "{label}: unexpected TEMP B-TREE sort in query plan:\n{joined}"
                );
            }
        }

        assert_uses_index(
            &core.db,
            "notifications_inbox_id",
            "EXPLAIN QUERY PLAN SELECT id FROM notifications WHERE user_id = 1 AND unread = 1 ORDER BY updated_at DESC, id DESC LIMIT 50",
            "notifications_inbox_id",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "notifications_user_updated",
            "EXPLAIN QUERY PLAN SELECT id FROM notifications WHERE user_id = 1 ORDER BY updated_at DESC, id DESC LIMIT 50",
            "notifications_user_updated",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "notifications_read_prune",
            "EXPLAIN QUERY PLAN DELETE FROM notifications WHERE unread = 0 AND updated_at < 100",
            "notifications_read_prune",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "issue_subscriptions_issue",
            "EXPLAIN QUERY PLAN SELECT user_id FROM issue_subscriptions WHERE issue_id = 1 AND subscribed = 1",
            "issue_subscriptions_issue",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "events_created",
            "EXPLAIN QUERY PLAN DELETE FROM events WHERE created_at < 100",
            "events_created",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "issues_global_state",
            "EXPLAIN QUERY PLAN SELECT id FROM issues WHERE state = 'open' AND is_pull = 0 ORDER BY created_at DESC LIMIT 20",
            "issues_global_state",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "comments_author",
            "EXPLAIN QUERY PLAN SELECT 1 FROM comments WHERE author_id = 1 AND issue_id = 2",
            "comments_author",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "comments_entries",
            "EXPLAIN QUERY PLAN SELECT id FROM comments WHERE issue_id = 1 AND reply_to IS NULL AND id < 9 ORDER BY id DESC LIMIT 10",
            "COVERING INDEX comments_entries",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "repos_public_stars",
            "EXPLAIN QUERY PLAN SELECT id FROM repositories WHERE is_private = 0 ORDER BY star_count DESC, updated_at DESC LIMIT 20",
            "repos_public_stars",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "repos_public_created",
            "EXPLAIN QUERY PLAN SELECT id FROM repositories WHERE is_private = 0 ORDER BY created_at DESC LIMIT 20",
            "repos_public_created",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "imports_queued",
            "EXPLAIN QUERY PLAN SELECT repo_id FROM imports WHERE status = 'queued' ORDER BY created_at LIMIT 1",
            "imports_queued",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "sessions_expires",
            "EXPLAIN QUERY PLAN DELETE FROM sessions WHERE expires_at <= 100",
            "sessions_expires",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "email_tokens_expires",
            "EXPLAIN QUERY PLAN DELETE FROM email_tokens WHERE expires_at < 100",
            "email_tokens_expires",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "mail_outbox_priority",
            "EXPLAIN QUERY PLAN SELECT id FROM mail_outbox WHERE status = 'pending' AND next_attempt_at <= 100 ORDER BY priority DESC, next_attempt_at ASC, id ASC LIMIT 20",
            "mail_outbox_priority",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "mail_outbox_prune",
            "EXPLAIN QUERY PLAN DELETE FROM mail_outbox WHERE status != 'pending' AND created_at < 100",
            "mail_outbox_prune",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "mail_outbox_user",
            "EXPLAIN QUERY PLAN SELECT id FROM mail_outbox WHERE user_id = 1",
            "mail_outbox_user",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "mail_outbox_revoke",
            "EXPLAIN QUERY PLAN DELETE FROM mail_outbox WHERE status = 'pending' AND priority = 0 AND user_id = 1",
            "USING INDEX",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "last_commit_cache_lookup",
            "EXPLAIN QUERY PLAN SELECT commit_id, entries FROM last_commit_cache WHERE repo_id = 1 AND path = '' ORDER BY id DESC LIMIT 10",
            "last_commit_cache_lookup",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "releases_latest",
            "EXPLAIN QUERY PLAN SELECT id FROM releases WHERE repo_id = 1 AND draft = 0 AND prerelease = 0 ORDER BY COALESCE(published_at, created_at) DESC, id DESC LIMIT 1",
            "releases_latest",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "webhook_deliveries_due",
            "EXPLAIN QUERY PLAN SELECT id FROM webhook_deliveries WHERE status = 'pending' AND next_attempt_at <= 100 ORDER BY next_attempt_at LIMIT 20",
            "webhook_deliveries_due",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "commit_statuses_recent",
            "EXPLAIN QUERY PLAN SELECT context FROM commit_statuses WHERE repo_id = 1 AND updated_at > 100",
            "commit_statuses_recent",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "lfs_objects_oid",
            "EXPLAIN QUERY PLAN SELECT repo_id FROM lfs_objects WHERE oid = 'abc'",
            "lfs_objects_oid",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "notifications_issue",
            "EXPLAIN QUERY PLAN SELECT id FROM notifications WHERE issue_id = 1",
            "notifications_issue",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "reactions_user",
            "EXPLAIN QUERY PLAN SELECT id FROM reactions WHERE user_id = 1",
            "reactions_user",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "pinned_repos_repo",
            "EXPLAIN QUERY PLAN SELECT owner_id FROM pinned_repos WHERE repo_id = 1",
            "pinned_repos_repo",
            false,
        )
        .await;
        assert_uses_index(
            &core.db,
            "invitations_user",
            concat!("EXPLAIN QUERY PLAN SELECT COUNT(*)", crate::invitations::working_invitations!(), " AND n.user_id = 1 AND n.declined = 0"),
            "invitations_user",
            true,
        )
        .await;
        assert_uses_index(
            &core.db,
            "lfs_locks_owner",
            "EXPLAIN QUERY PLAN SELECT id FROM lfs_locks WHERE owner_id = 1",
            "lfs_locks_owner",
            false,
        )
        .await;
    }
}
