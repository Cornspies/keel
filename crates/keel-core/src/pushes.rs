//! Pushes. git receives them itself (`git receive-pack`) and runs two hooks
//! for each, which are keel again, as `keel hook <name>`:
//!
//! - `pre-receive` gets every update the push asks for, once all it sends
//!   has arrived and before any of it counts, and refuses what the pusher
//!   may not do. It asks the database at that moment: a push can take
//!   hours, and the pusher's access, or the branch rules, may be others
//!   than when it started.
//! - `post-receive` gets the updates git made.
//!
//! Both write down what they got, and once git has ended, however it did,
//! keel handles exactly that (see [`Core::after_receive`]): git also ends
//! with an error if it made the updates and the client was gone before it
//! could be told.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use keel_git::{GitRepo, Oid, RefChange, Refs};

use crate::protection::{BranchRule, MAX_VERIFY, check_update, rule_for, unverified_message, verified_tips};
use crate::repos::Staging;
use crate::{Access, Config, Core, GitTarget, MailConfig, Reservation, Result, User, invalid};

/// Most branches and tags one push may change. Each costs a push next to
/// nothing (70 bytes, and nothing to send if it points at something that's
/// there already), but stays in the list that every clone and fetch starts
/// with, and which is written anew as it grows.
const MAX_UPDATES: usize = 10_000;
/// Most reasons a refused push is told.
const MAX_REASONS: usize = 20;

const PRE_RECEIVE: &str = "pre-receive";
const POST_RECEIVE: &str = "post-receive";
const HOOKS: [&str; 2] = [PRE_RECEIVE, POST_RECEIVE];

// Environment variables the hooks get from the server.
/// keel's own program (see [`Config::program`]).
const EXE_ENV: &str = "KEEL_EXE";
const DATA_ENV: &str = "KEEL_DATA_DIR";
/// The repository's id, `7`, or for its wiki `7.wiki`.
const REPO_ENV: &str = "KEEL_REPO";
/// See [`Pusher::to_env`].
const PUSHER_ENV: &str = "KEEL_PUSHER";
/// Which password the pusher signed in with, if they did (see
/// [`password_id`]).
const PASSWORD_ENV: &str = "KEEL_PASSWORD";
/// The folder for what the hooks write down.
const NOTES_ENV: &str = "KEEL_PUSH";
/// Set when the server sends no mail, so unverified emails count (see
/// `commit_authors`).
const TRUST_EMAILS_ENV: &str = "KEEL_TRUST_EMAILS";

// Files in that folder: what git was asked to do (if it may), what it did,
// and why a hook couldn't do its work.
const ASKED: &str = "asked";
const MADE: &str = "made";
const PROBLEM: &str = "problem";

/// Who pushes, and what they signed in with, which must still let them in
/// when the push takes effect. (Or who uses Git LFS, see
/// [`Core::lfs_token`].)
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pusher {
    /// A person (by id), with their password.
    Password(i64),
    /// With one of their access tokens.
    Token(i64, TokenId),
    /// With one of their SSH keys, by its fingerprint.
    SshKey(i64, String),
    /// A deploy key of the repository, by id.
    DeployKey(i64),
}

/// An access token without its secret: what keel stores of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenId(pub(crate) Vec<u8>);

impl TokenId {
    pub fn of(secret: &str) -> Self {
        Self(crate::auth::hash_token(secret))
    }
}

impl Pusher {
    /// The person's id; `None` for a deploy key.
    pub fn user(&self) -> Option<i64> {
        match self {
            Self::Password(id) | Self::Token(id, _) | Self::SshKey(id, _) => Some(*id),
            Self::DeployKey(_) => None,
        }
    }

    pub(crate) fn to_env(&self) -> String {
        match self {
            Self::Password(user) => format!("password {user}"),
            Self::Token(user, token) => format!("token {user} {}", hex::encode(&token.0)),
            Self::SshKey(user, fingerprint) => format!("ssh {user} {fingerprint}"),
            Self::DeployKey(id) => format!("deploy {id}"),
        }
    }

    pub(crate) fn from_env(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, ' ');
        let (kind, id, with) = (parts.next()?, parts.next()?.parse().ok()?, parts.next());
        Some(match (kind, with) {
            ("password", None) => Self::Password(id),
            ("token", Some(hash)) => Self::Token(id, TokenId(hex::decode(hash).ok()?)),
            ("ssh", Some(fingerprint)) => Self::SshKey(id, fingerprint.to_owned()),
            ("deploy", None) => Self::DeployKey(id),
            _ => return None,
        })
    }
}

/// A push that git is receiving, from [`Core::git_session`] to
/// [`Core::after_receive`].
pub struct Receiving {
    pusher: Option<i64>,
    notes: Staging,
    /// All refs before the push, if git can't run keel's hooks.
    before: Option<Refs>,
    /// For what it sends, in the storage of whoever owns the repository.
    room: Arc<Reservation>,
    /// The most bytes that git takes.
    limit: u64,
}

/// Holds room for what a push sends, as it comes: git's own limit is what
/// there was when it started, and others may be pushing as well.
pub struct PushRoom {
    core: Core,
    room: Arc<Reservation>,
    limit: u64,
    bytes: u64,
}

impl PushRoom {
    /// Before git gets `bytes` more. After an error, which says why, it must
    /// not get anything any more.
    pub async fn more(&mut self, bytes: usize) -> Result<()> {
        self.bytes += bytes as u64;
        if self.bytes > self.limit {
            // git stops here by itself, and says so.
            return Ok(());
        }
        self.core.hold_storage(&self.room, self.bytes).await
    }
}

impl Receiving {
    /// For whoever hands git what the push sends.
    pub fn room(&self, core: &Core) -> PushRoom {
        PushRoom { core: core.clone(), room: self.room.clone(), limit: self.limit, bytes: 0 }
    }

    /// What the push changed in the repository at `path`, git having ended:
    /// `None` for nothing. Of other refs than branches and tags (notes,
    /// say), only that there were some.
    fn changes(&self, path: &Path) -> anyhow::Result<Option<Vec<RefChange>>> {
        let changed = |name: &str, old, new| {
            (name.starts_with("refs/heads/") || name.starts_with("refs/tags/")).then(|| RefChange { name: name.to_owned(), old, new })
        };
        if let Some(before) = &self.before {
            let changes = keel_git::ref_changes(before, &GitRepo::open(path)?.refs_snapshot()?);
            return Ok((!changes.is_empty()).then_some(changes));
        }
        let updates = match self.read(MADE)? {
            Some(made) => made,
            None => {
                // git was stopped before it could tell what it did: that
                // much of what it was asked as shows. Nothing, if the push
                // was refused or didn't arrive.
                let Some(asked) = self.read(ASKED)? else { return Ok(None) };
                let repo = GitRepo::open(path)?;
                asked.into_iter().filter(|u| repo.ref_target(&u.name()) == u.new).collect()
            }
        };
        let some = !updates.is_empty();
        // (Names that aren't UTF-8 aren't shown anywhere.)
        let changes = updates.iter().filter_map(|u| changed(std::str::from_utf8(&u.name).ok()?, u.old, u.new)).collect();
        Ok(some.then_some(changes))
    }

    fn read(&self, name: &str) -> anyhow::Result<Option<Vec<Update>>> {
        match std::fs::File::open(self.notes.path().join(name)) {
            Ok(file) => Ok(Some(read_updates(std::io::BufReader::new(file))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Why a hook couldn't do its work, if so. The client was only told
    /// that something's wrong.
    fn problem(&self) -> Option<String> {
        std::fs::read_to_string(self.notes.path().join(PROBLEM)).ok()
    }
}

impl Core {
    /// Prepares receiving a push to `target` from `pusher`, with `room` for
    /// it: the environment `git receive-pack` needs, for its limits and
    /// keel's hooks.
    pub(crate) async fn receive_push(
        &self,
        target: &GitTarget,
        pusher: &Pusher,
        room: Reservation,
    ) -> Result<(Vec<(String, String)>, Receiving)> {
        let id = target.repo.id;
        let left = self.storage_room(target.repo.owner_id, self.config.max_push_bytes).await?;
        // Git takes 0 for unlimited, so it's at least 1.
        let limit = left.map_or(self.config.max_push_bytes, |left| self.config.max_push_bytes.min(left).max(1));
        let mut env = self.receive_config(limit);
        let notes = Staging::new(&self.config).map_err(anyhow::Error::from)?;
        let mut before = None;
        if let Some(program) = &self.config.program
            && HOOKS.iter().all(|hook| can_run(&self.config.hooks_dir().join(hook)))
        {
            let path = |p: &Path| p.to_string_lossy().into_owned();
            env.push((EXE_ENV.into(), path(program)));
            env.push((DATA_ENV.into(), path(&self.config.data_dir)));
            env.push((REPO_ENV.into(), if target.wiki { format!("{id}.wiki") } else { id.to_string() }));
            env.push((PUSHER_ENV.into(), pusher.to_env()));
            if let Pusher::Password(user) = pusher
                && let Some(user) = self.user_by_id(*user).await?
            {
                env.push((PASSWORD_ENV.into(), password_id(&user)));
            }
            env.push((NOTES_ENV.into(), path(notes.path())));
            if !self.mail_enabled() {
                env.push((TRUST_EMAILS_ENV.into(), "1".into()));
            }
        } else {
            // git skips hooks it can't run, without a word, so nothing would
            // check the push.
            if !target.wiki && !self.branch_rules(id).await?.is_empty() {
                tracing::error!(
                    repo = id,
                    "refused a push to a repository with branch rules: git can't run keel's hooks in {}, which check them. \
                     Is it on a file system mounted with noexec?",
                    self.config.hooks_dir().display()
                );
                return invalid(
                    "This repository has branch rules, which the server can't check at the moment, so it takes no pushes. \
                     Please tell its administrator.",
                );
            }
            let path = self.target_path(target);
            before = Some(
                tokio::task::spawn_blocking(move || GitRepo::open(&path)?.refs_snapshot())
                    .await
                    .map_err(anyhow::Error::from)??,
            );
        }
        Ok((env, Receiving { pusher: pusher.user(), notes, before, room: Arc::new(room), limit }))
    }

    /// Settings for `git receive-pack`, as `-c key=value` options in the
    /// environment (git 2.31+): the most bytes a push may send, and keel's
    /// hooks instead of the repository's.
    fn receive_config(&self, limit: u64) -> Vec<(String, String)> {
        let hooks = self.config.hooks_dir().to_string_lossy().into_owned();
        let config = [("receive.maxInputSize", limit.to_string()), ("core.hooksPath", hooks)];
        let mut env = vec![("GIT_CONFIG_COUNT".to_owned(), config.len().to_string())];
        for (i, (key, value)) in config.into_iter().enumerate() {
            env.push((format!("GIT_CONFIG_KEY_{i}"), key.to_owned()));
            env.push((format!("GIT_CONFIG_VALUE_{i}"), value));
        }
        env
    }

    /// Handles what a push to `target` changed, if anything, once git has
    /// ended. That it ended with an error doesn't mean that nothing did.
    pub async fn after_receive(&self, target: &GitTarget, push: Receiving) -> Result<()> {
        let (id, path, pusher, room) = (target.repo.id, self.target_path(target), push.pusher, push.room.clone());
        let (changes, problem) = tokio::task::spawn_blocking(move || (push.changes(&path), push.problem()))
            .await
            .map_err(anyhow::Error::from)?;
        if let Some(problem) = problem {
            tracing::error!(repo = id, "a push couldn't be checked: {problem}");
        }
        match changes? {
            Some(changes) if target.wiki => {
                self.after_wiki_push(&target.repo, pusher, changes, room).await;
                Ok(())
            }
            Some(changes) => self.after_arrival(id, pusher, changes, Some(room)).await,
            None => {
                // What it sent may be there still, taking space.
                let core = self.clone();
                tokio::spawn(async move { core.count_arrived(id, Some(&room)).await });
                Ok(())
            }
        }
    }

    /// Why branch rules don't work for pushes, as found when keel started,
    /// if they don't.
    pub fn hooks_problem(&self) -> Option<&str> {
        self.hooks_problem.as_deref()
    }
}

/// Whether git can run the hook at `path`. On a file system mounted with
/// `noexec`, it can't whatever the file's mode says.
fn can_run(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: takes a string that ends with a NUL, and only reads it.
        std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) == 0 })
    }
    #[cfg(not(unix))]
    path.is_file()
}

/// The program that's running, for [`Config::program`]. To be found once,
/// when keel starts: after an upgrade has replaced it, the system names a
/// file that's gone.
pub fn own_program() -> std::io::Result<PathBuf> {
    let program = std::env::current_exe()?;
    // (As here, if it was replaced just now.)
    let gone = program.to_str().and_then(|p| p.strip_suffix(" (deleted)")).map(PathBuf::from);
    Ok(gone.unwrap_or(program))
}

/// Writes the hooks that [`Core::receive_push`] points git at.
pub(crate) fn install_hooks(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for hook in HOOKS {
        // A program that's gone would give the client the shell's complaint,
        // with where things are on the server.
        let script = format!(
            "#!/bin/sh\n\
             # Written by keel, for the pushes it receives.\n\
             [ -n \"${EXE_ENV}\" ] || exit 0\n\
             command -v \"${EXE_ENV}\" >/dev/null 2>&1 || {{ echo \"keel: the server can't check pushes right now; please tell its administrator\" >&2; exit 1; }}\n\
             exec \"${EXE_ENV}\" hook {hook}\n"
        );
        let path = dir.join(hook);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(script.as_str()) {
            std::fs::write(&path, script)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// Runs the hooks in `dir` as git will, but without a push: why that
/// fails, if so.
pub(crate) fn try_hooks(dir: &Path, program: &Path) -> Option<String> {
    for hook in HOOKS {
        let path = dir.join(hook);
        let mut command = Command::new(&path);
        command.env(EXE_ENV, program).env_remove(NOTES_ENV);
        let mut tries = 0;
        let run = loop {
            match command.output() {
                // Another thread is starting a program just now, and still
                // has the file open that was written above.
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                run => break run,
            }
        };
        match run {
            Ok(out) if out.status.success() => {}
            Ok(out) => return Some(format!("{} failed: {}", path.display(), String::from_utf8_lossy(&out.stderr).trim())),
            Err(e) => return Some(format!("{} can't be run: {e}", path.display())),
        }
    }
    None
}

// -- In the hooks' own process ----------------------------------------------

/// One ref a push is to change, or changed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Update {
    /// As git has it, which needn't be UTF-8.
    name: Vec<u8>,
    old: Option<Oid>,
    new: Option<Oid>,
}

impl Update {
    fn name(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.name)
    }

    fn write(&self, mut to: impl Write) -> std::io::Result<()> {
        let id = |id: Option<Oid>| id.unwrap_or(Oid::ZERO_SHA1);
        write!(to, "{} {} ", id(self.old), id(self.new))?;
        to.write_all(&self.name)?;
        to.write_all(b"\n")
    }
}

/// Changes with the user's password, and says nothing about it.
fn password_id(user: &User) -> String {
    hex::encode(crate::auth::hash_token(user.password_hash()))
}

/// Reads the lines git gives its hooks: `<old> <new> <name>`, where all
/// zeros is no such ref. Stops once there are more than [`MAX_UPDATES`].
fn read_updates(mut input: impl BufRead) -> anyhow::Result<Vec<Update>> {
    let id = |hex: &[u8]| {
        anyhow::ensure!(hex.len() == 40, "not an object id");
        let id = Oid::from_str(std::str::from_utf8(hex)?)?;
        Ok((!id.is_zero()).then_some(id))
    };
    let mut updates = Vec::new();
    let mut line = Vec::new();
    while updates.len() <= MAX_UPDATES {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let mut parts = line.strip_suffix(b"\n").unwrap_or(&line).splitn(3, |&b| b == b' ');
        let (Some(old), Some(new), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            anyhow::bail!("not a ref update: {}", String::from_utf8_lossy(&line));
        };
        updates.push(Update { name: name.to_vec(), old: id(old)?, new: id(new)? });
    }
    Ok(updates)
}

/// What the server tells the hooks about a push.
struct Push {
    config: Config,
    repo_id: i64,
    wiki: bool,
    pusher: Pusher,
    /// The [`password_id`] they had when the push started.
    password: Option<String>,
    notes: PathBuf,
}

impl Push {
    /// `None` if there's no push: keel just tries whether git can run its
    /// hooks (see [`try_hooks`]).
    fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(notes) = std::env::var_os(NOTES_ENV) else { return Ok(None) };
        let var = |name| std::env::var(name).map_err(|e| anyhow::anyhow!("{name}: {e}"));
        let repo = var(REPO_ENV)?;
        let (id, wiki) = repo.strip_suffix(".wiki").map_or((repo.as_str(), false), |id| (id, true));
        let data_dir = std::env::var_os(DATA_ENV).ok_or_else(|| anyhow::anyhow!("{DATA_ENV} isn't set"))?;
        // Only whether mail is configured matters here.
        let mail = std::env::var_os(TRUST_EMAILS_ENV).is_none().then(|| MailConfig { smtp_url: String::new(), from: String::new() });
        Ok(Some(Self {
            config: Config { data_dir: data_dir.into(), mail, ..Config::default() },
            repo_id: id.parse()?,
            wiki,
            pusher: Pusher::from_env(&var(PUSHER_ENV)?).ok_or_else(|| anyhow::anyhow!("{PUSHER_ENV} isn't a pusher"))?,
            password: std::env::var(PASSWORD_ENV).ok(),
            notes: notes.into(),
        }))
    }

    /// Writes `updates` down as `name`, all of them or nothing.
    fn note(&self, name: &str, updates: &[Update]) -> anyhow::Result<()> {
        let part = self.notes.join(format!("{name}.part"));
        let mut file = std::io::BufWriter::new(std::fs::File::create(&part)?);
        for update in updates {
            update.write(&mut file)?;
        }
        file.into_inner()?;
        std::fs::rename(part, self.notes.join(name))?;
        Ok(())
    }

    /// Why the push may not make `updates` in `repo`; empty if it may.
    fn refusals(&self, repo: &GitRepo, updates: &[Update]) -> anyhow::Result<Vec<String>> {
        if updates.len() > MAX_UPDATES {
            return Ok(vec![format!("a push can change at most {MAX_UPDATES} branches and tags; push them in several parts")]);
        }
        let created = updates.iter().filter(|u| u.old.is_none()).count();
        let deleted = updates.iter().filter(|u| u.new.is_none()).count();
        if created > deleted {
            match repo.check_ref_limit(created - deleted) {
                Err(keel_git::Error::TooLarge(why)) => return Ok(vec![why]),
                checked => checked?,
            }
        }
        for update in updates.iter().filter(|u| u.new.is_none()) {
            // git deletes without looking if what the client says is there
            // isn't an object, all zeros included. Clients say what they
            // were told.
            let there = repo.ref_target(&update.name());
            if update.old.is_none() || (there != update.old && std::str::from_utf8(&update.name).is_ok()) {
                return Ok(vec![format!("{} changed since you last fetched; fetch and try again", update.name())]);
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(async {
            let core = Core::open_read_only(self.config.clone()).await?;
            let rules = match self.rules(&core).await? {
                Ok(rules) => rules,
                Err(why) => return Ok(vec![why]),
            };
            let mut refused = Vec::new();
            let mut to_verify = Vec::new();
            for update in updates {
                let name = update.name();
                let is_newer = || match (update.old, update.new) {
                    (Some(old), Some(new)) => repo.is_ancestor(old, new).unwrap_or(false),
                    _ => false,
                };
                refused.extend(check_update(&rules, &name, update.old, update.new, is_newer));
                if let (Some(branch), Some(new)) = (name.strip_prefix("refs/heads/"), update.new)
                    && rule_for(&rules, branch).is_some_and(|r| r.require_signed)
                {
                    to_verify.push((branch.to_owned(), update.old, new));
                }
            }
            if refused.is_empty() && !to_verify.is_empty() {
                refused = verify(&core, repo, &rules, to_verify).await?;
            }
            Ok(refused)
        })
    }

    /// The branch rules the push is under, or why it may not go through at
    /// all, as things are now.
    async fn rules(&self, core: &Core) -> Result<Result<Vec<BranchRule>, String>> {
        let Some(repo) = core.repo_by_id(self.repo_id).await? else {
            return Ok(Err("this repository was deleted".into()));
        };
        let access = match &self.pusher {
            Pusher::DeployKey(id) => match core.working_deploy_key(repo.id, *id).await? {
                Some(key) if key.can_write && !self.wiki => Access::Write,
                _ => Access::None,
            },
            Pusher::Password(id) => {
                let same = |u: &User| self.password.as_deref() == Some(password_id(u).as_str());
                let user = core.user_by_id(*id).await?.filter(|u| !u.totp_enabled && same(u));
                core.granted_access(&repo, user.as_ref()).await?
            }
            Pusher::Token(id, token) => {
                let owner = core.token_owner(token).await?;
                let user = owner.filter(|(user, rights)| user.id == *id && rights.write).map(|(user, _)| user);
                core.granted_access(&repo, user.as_ref()).await?
            }
            Pusher::SshKey(id, fingerprint) => {
                let user = core.ssh_key_owner(fingerprint).await?.filter(|user| user.id == *id);
                core.granted_access(&repo, user.as_ref()).await?
            }
        };
        if access < Access::Write {
            return Ok(Err("you can't push to this repository any more".into()));
        }
        if repo.is_archived() {
            return Ok(Err("this repository was archived, so it's read-only".into()));
        }
        if self.wiki {
            // Branch rules are the repository's.
            return Ok(Ok(Vec::new()));
        }
        if core.is_mirror(repo.id).await? {
            return Ok(Err("this repository is a mirror now; push to the repository it mirrors".into()));
        }
        Ok(Ok(core.branch_rules(repo.id).await?))
    }
}

/// Why the pushed commits can't go to branches that require verified ones,
/// given as name, old and new tip; empty if they can. A branch gets the
/// commits from its old tip to the new one; new branches, those that aren't
/// on another branch requiring verified commits yet.
async fn verify(
    core: &Core,
    repo: &GitRepo,
    rules: &[BranchRule],
    updates: Vec<(String, Option<Oid>, Oid)>,
) -> anyhow::Result<Vec<String>> {
    let mut lists = Vec::new();
    let mut found = 0;
    let mut created: Vec<(String, Oid)> = Vec::new();
    for (branch, old, new) in updates {
        match old {
            Some(old) => {
                let ids = repo.commit_ids(&[new], &[old], MAX_VERIFY + 1)?;
                found += ids.len();
                lists.push((format!("{branch} requires"), ids));
                if found > 10 * MAX_VERIFY {
                    return Ok(vec!["that's too many commits to verify at once; push fewer branches at a time".into()]);
                }
            }
            None => created.push((branch, new)),
        }
    }
    if let Some((first, _)) = created.first() {
        let names = if created.len() == 1 { format!("{first} requires") } else { format!("{first} and other new branches require") };
        let tips: Vec<Oid> = created.iter().map(|(_, tip)| *tip).collect();
        lists.push((names, repo.commit_ids(&tips, &verified_tips(repo, rules)?, MAX_VERIFY + 1)?));
    }
    let mut all: Vec<Oid> = lists.iter().flat_map(|(_, ids)| ids.iter().copied()).collect();
    all.sort();
    all.dedup();
    let (mut found, mut left) = (HashMap::new(), &all[..]);
    while !left.is_empty() {
        let (signed, read) = repo.signed_commits(left)?;
        left = &left[read..];
        found.extend(core.verify_signed(signed).await?);
    }
    Ok(lists.into_iter().filter_map(|(names, ids)| unverified_message(&names, &ids, &found)).collect())
}

/// Runs the hook `name` (`keel hook <name>`), inside `git receive-pack`, so
/// its environment leads to what was pushed. Returns the exit code, or
/// `None` if keel has no such hook.
pub fn run_hook(name: &str) -> Option<i32> {
    let run = match name {
        PRE_RECEIVE => pre_receive,
        POST_RECEIVE => post_receive,
        _ => return None,
    };
    let push = match Push::from_env() {
        Ok(Some(push)) => push,
        Ok(None) => return Some(0),
        Err(e) => {
            eprintln!("keel: {e:#}");
            return Some(1);
        }
    };
    let refused = match run(&push) {
        Ok(refused) => refused,
        Err(e) => {
            // For the server's log. The pusher can't do anything about it.
            let _ = std::fs::write(push.notes.join(PROBLEM), format!("{e:#}"));
            vec!["the server couldn't check this push; try again later, or tell its administrator".to_owned()]
        }
    };
    for why in refused.iter().take(MAX_REASONS) {
        eprintln!("keel: {why}");
    }
    if refused.len() > MAX_REASONS {
        eprintln!("keel: … and {} more", refused.len() - MAX_REASONS);
    }
    Some(i32::from(!refused.is_empty()))
}

fn pre_receive(push: &Push) -> anyhow::Result<Vec<String>> {
    let mut input = std::io::stdin().lock();
    let updates = read_updates(&mut input)?;
    // What arrived, which isn't in the repository yet.
    let checked = match std::env::var_os("GIT_QUARANTINE_PATH") {
        Some(objects) => keel_git::check_objects(Path::new(&objects)),
        None => Ok(()), // Nothing had to.
    };
    let refused = match checked {
        Ok(()) => push.refusals(&GitRepo::open_from_env()?, &updates)?,
        Err(keel_git::Error::Refused(why)) => vec![why],
        Err(e) => return Err(e.into()),
    };
    if refused.is_empty() {
        push.note(ASKED, &updates)?;
    } else {
        // Whatever else there is, so that git doesn't fail writing it.
        std::io::copy(&mut input, &mut std::io::sink())?;
    }
    Ok(refused)
}

fn post_receive(push: &Push) -> anyhow::Result<Vec<String>> {
    push.note(MADE, &read_updates(std::io::stdin().lock())?)?;
    Ok(Vec::new())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{Event, FileEdit, FileWrite, GitPipes, GitProcess, Repo, User};
    use keel_git::{Service, git_command};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A core whose hooks run a script instead of keel, which writes down
    /// what it gets as keel would. It isn't written by this process: git,
    /// started by another test at that moment, could still have it open when
    /// it's to be run.
    async fn with_hooks() -> (Core, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("keel");
        let script = "#!/bin/sh\n[ -n \"$KEEL_PUSH\" ] || exit 0\n\
                      case $2 in\npre-receive) cat >\"$KEEL_PUSH/asked\" ;;\npost-receive) cat >\"$KEEL_PUSH/made\" ;;\nesac\n";
        let wrote = Command::new("sh").args(["-c", "printf %s \"$1\" >\"$2\" && chmod +x \"$2\"", "-", script]).arg(&program).status();
        assert!(wrote.unwrap().success());
        let config = Config { data_dir: dir.path().join("data"), program: Some(program), ..Config::default() };
        (Core::open(config).await.unwrap(), dir)
    }

    /// A repository of `owner`'s with a commit on `main`.
    async fn repo_with_commit(core: &Core, owner: &User, name: &str) -> (GitTarget, Oid) {
        let repo = core.create_repo(owner, name, "", false).await.unwrap();
        let file = FileWrite { path: "README.md".into(), content: Some(b"# Engine".to_vec()), from: None, new: true };
        let edit = FileEdit { branch: "main".into(), base: None, new_branch: None, message: "First".into(), files: vec![file] };
        let (_, first) = core.commit_file_edit(&repo, owner, edit).await.unwrap();
        (GitTarget { repo, wiki: false }, first)
    }

    /// A ref, what it's said to be at, and what it's to be.
    type Change<'a> = (&'a str, Option<Oid>, Option<Oid>);

    /// What a client sends to make `changes`, of objects that are there.
    fn request(changes: &[Change<'_>]) -> Vec<u8> {
        let id = |id: Option<Oid>| id.unwrap_or(Oid::ZERO_SHA1);
        let mut out = Vec::new();
        for (i, (name, old, new)) in changes.iter().enumerate() {
            let line = format!("{} {} {name}{}", id(*old), id(*new), if i == 0 { "\0report-status" } else { "" });
            out.extend(format!("{:04x}{line}", line.len() + 4).into_bytes());
        }
        out.extend(b"0000");
        if changes.iter().any(|(_, _, new)| new.is_some()) {
            // A pack of no objects.
            out.extend(b"PACK\0\0\0\x02\0\0\0\0");
            out.extend(hex::decode("029d08823bd8a8eab510ad6ac75c823cfd3ed31e").unwrap());
        }
        out
    }

    /// Runs git for `session` with `input`: what it answers.
    async fn receive(session: &crate::GitSession, input: &[u8]) -> String {
        let mut cmd = git_command(Service::ReceivePack, &session.path, true, false, None);
        cmd.envs(session.env.iter().map(|(k, v)| (k, v)));
        let (mut git, GitPipes { mut stdin, mut stdout, mut stderr }) = GitProcess::start(cmd, keel_git::Whose::Keel).unwrap();
        stdin.write_all(input).await.unwrap();
        drop(stdin);
        let (mut answer, mut errors) = (String::new(), String::new());
        let (out, err) = tokio::join!(stdout.read_to_string(&mut answer), stderr.read_to_string(&mut errors));
        out.and(err).unwrap();
        git.ended().await.unwrap();
        answer + &errors
    }

    async fn push(core: &Core, target: &GitTarget, by: i64, changes: &[Change<'_>]) -> String {
        let session = core.git_session(target, Some(&Pusher::Password(by))).await.unwrap().unwrap();
        let answer = receive(&session, &request(changes)).await;
        core.after_receive(target, session.push.unwrap()).await.unwrap();
        answer
    }

    /// What `user` did, oldest first, once there are `count` such events.
    async fn events(core: &Core, user: i64, count: usize) -> Vec<(String, String)> {
        let summary = |e: Event| (e.kind, e.ref_name.unwrap_or_default());
        for _ in 0..600 {
            let events = core.user_events(user, None, None, 100).await.unwrap();
            if events.len() >= count {
                return events.into_iter().rev().map(summary).collect();
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("fewer than {count} events");
    }

    fn event(kind: &str, name: &str) -> (String, String) {
        (kind.into(), name.into())
    }

    #[tokio::test]
    async fn pushes_that_overlap() {
        let (core, _dir) = with_hooks().await;
        assert_eq!(core.hooks_problem(), None);
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let (target, first) = repo_with_commit(&core, &ada, "engine").await;
        core.set_collaborator(&target.repo, "bob", Access::Write).await.unwrap();
        events(&core, ada.id, 1).await;

        // Bob's push starts, then Ada's comes and goes, then his arrives.
        let session = core.git_session(&target, Some(&Pusher::Password(bob.id))).await.unwrap().unwrap();
        let answer = push(&core, &target, ada.id, &[("refs/heads/ada", None, Some(first)), ("refs/tags/v1", None, Some(first))]).await;
        assert!(answer.contains("ok refs/heads/ada"), "{answer}");
        let answer = receive(&session, &request(&[("refs/heads/bob", None, Some(first))])).await;
        assert!(answer.contains("ok refs/heads/bob"), "{answer}");
        let notes = session.push.as_ref().unwrap().notes.path().to_owned();
        assert!(notes.is_dir());
        core.after_receive(&target, session.push.unwrap()).await.unwrap();
        assert!(!notes.exists(), "cleaned up");

        // Each did what they did.
        assert_eq!(events(&core, bob.id, 1).await, [event("create_ref", "refs/heads/bob")]);
        let ada_did = events(&core, ada.id, 3).await;
        assert_eq!(ada_did[1..], [event("create_ref", "refs/heads/ada"), event("create_ref", "refs/tags/v1")]);

        // Of a push that git takes in part, that part.
        let changes = [("refs/heads/ada", Some(first), None), ("refs/heads/ada/x", None, Some(first)), ("refs/heads/main", Some(first), None)];
        let answer = push(&core, &target, bob.id, &changes).await;
        assert!(answer.contains("ok refs/heads/ada\n") && answer.contains("ng refs/heads/main"), "{answer}");
        let deleted = events(&core, bob.id, 2).await;
        assert_eq!(deleted[1], event("delete_ref", "refs/heads/ada"));
        assert!(!deleted.iter().any(|(_, name)| name == "refs/heads/main"));
    }

    #[tokio::test]
    async fn pushes_cut_off() {
        let (core, _dir) = with_hooks().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let (target, first) = repo_with_commit(&core, &ada, "engine").await;
        let path = core.repo_path(&target.repo);
        let start = async || core.git_session(&target, Some(&Pusher::Password(ada.id))).await.unwrap().unwrap().push.unwrap();
        let note = |push: &Receiving, name: &str, changes: &[Change<'_>]| {
            let mut file = std::fs::File::create(push.notes.path().join(name)).unwrap();
            for &(name, old, new) in changes {
                Update { name: name.into(), old, new }.write(&mut file).unwrap();
            }
        };
        // Before git asked whether it may, there's nothing to handle.
        let push = start().await;
        assert_eq!((push.changes(&path).unwrap(), push.problem()), (None, None));
        // After that, what shows of it, all or some or none.
        let other = Oid::from_str(&"1".repeat(40)).unwrap();
        let (made, not_made) = (("refs/heads/main", Some(other), Some(first)), ("refs/heads/topic", Some(first), Some(other)));
        note(&push, ASKED, &[not_made]);
        assert_eq!(push.changes(&path).unwrap(), None);
        note(&push, ASKED, &[not_made, made, ("refs/heads/gone", Some(first), None)]);
        let changes = push.changes(&path).unwrap().unwrap();
        assert_eq!(changes, [RefChange::branch("main", Some(other), Some(first)), RefChange::branch("gone", Some(first), None)]);
        // What git says it did counts, whatever shows by now, but only
        // branches and tags are told about.
        note(&push, MADE, &[not_made, ("refs/notes/commits", None, Some(first))]);
        assert_eq!(push.changes(&path).unwrap().unwrap(), [RefChange::branch("topic", Some(first), Some(other))]);
        note(&push, MADE, &[("refs/notes/commits", None, Some(first))]);
        assert_eq!(push.changes(&path).unwrap(), Some(Vec::new()));
        std::fs::write(push.notes.path().join(PROBLEM), "no such table").unwrap();
        assert_eq!(push.problem().as_deref(), Some("no such table"));
        std::fs::write(push.notes.path().join(MADE), "nonsense").unwrap();
        assert!(push.changes(&path).is_err());
    }

    #[tokio::test]
    async fn without_hooks() {
        // As on a file system mounted with `noexec`, though here because
        // keel's program isn't known.
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let (target, first) = repo_with_commit(&core, &ada, "engine").await;
        events(&core, ada.id, 1).await;
        let answer = push(&core, &target, ada.id, &[("refs/heads/topic", None, Some(first))]).await;
        assert!(answer.contains("ok refs/heads/topic"), "{answer}");
        assert_eq!(events(&core, ada.id, 2).await[1], event("create_ref", "refs/heads/topic"));
        // With branch rules, nothing would check a push.
        core.save_branch_rule(target.repo.id, &rule("main")).await.unwrap();
        let refused = core.git_session(&target, Some(&Pusher::Password(ada.id))).await.err().unwrap();
        assert!(refused.to_string().contains("branch rules"), "{refused}");
        assert!(core.git_session(&target, None).await.unwrap().is_some(), "reading works");
        // The wiki has none.
        let wiki = GitTarget { wiki: true, ..target };
        assert!(core.git_session(&wiki, Some(&Pusher::Password(ada.id))).await.is_ok());
    }

    #[tokio::test]
    async fn trying_the_hooks() {
        let (core, dir) = with_hooks().await;
        let hooks = core.config.hooks_dir();
        let program = core.config.program.clone().unwrap();
        assert_eq!(try_hooks(&hooks, &program), None);
        let gone = try_hooks(&hooks, &dir.path().join("gone")).unwrap();
        assert!(gone.contains("please tell its administrator") && !gone.contains("gone"), "{gone}");
        assert!(can_run(&hooks.join(PRE_RECEIVE)));
        std::fs::set_permissions(hooks.join(PRE_RECEIVE), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert!(try_hooks(&hooks, &program).unwrap().contains("can't be run"));
        assert!(!can_run(&hooks.join(PRE_RECEIVE)) && !can_run(&hooks.join("none")));
        // Which starting keel again repairs.
        install_hooks(&hooks).unwrap();
        assert_eq!(try_hooks(&hooks, &program), None);
    }

    #[tokio::test]
    async fn settings_for_git() {
        let (mut core, _dir) = with_hooks().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let target = GitTarget { repo, wiki: false };
        let room = core.reserve_storage(ada.id, 1).await.unwrap();
        let (env, _) = core.receive_push(&target, &Pusher::DeployKey(7), room).await.unwrap();
        let get = |env: &[(String, String)], name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        assert_eq!(get(&env, REPO_ENV), Some(target.repo.id.to_string()));
        assert_eq!(get(&env, PUSHER_ENV).as_deref(), Some("deploy 7"));
        assert_eq!(get(&env, TRUST_EMAILS_ENV).as_deref(), Some("1"), "no mail here");
        assert!(core.config.hooks_dir().is_absolute());
        let hooks = core.config.hooks_dir().to_string_lossy().into_owned();
        let settings = |env: &[(String, String)]| {
            let count: usize = get(env, "GIT_CONFIG_COUNT").unwrap().parse().unwrap();
            let one = |i| (get(env, &format!("GIT_CONFIG_KEY_{i}")).unwrap(), get(env, &format!("GIT_CONFIG_VALUE_{i}")).unwrap());
            (0..count).map(one).collect::<std::collections::HashMap<_, _>>()
        };
        assert_eq!(settings(&env)["core.hooksPath"], hooks);
        assert_eq!(settings(&env)["receive.maxInputSize"], (4_u64 << 30).to_string());
        // At most what's left of the owner's storage.
        let config = std::sync::Arc::make_mut(&mut core.config);
        (config.max_push_bytes, config.quota_bytes) = (10_000, Some(1 << 20));
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let target = GitTarget { repo: core.create_repo(&bob, "engine", "", false).await.unwrap(), wiki: false };
        let limit = async || {
            let session = core.git_session(&target, Some(&Pusher::Password(bob.id))).await.unwrap().unwrap();
            let push = session.push.unwrap();
            assert_eq!(settings(&session.env)["receive.maxInputSize"], push.limit.to_string());
            push.limit
        };
        assert_eq!(limit().await, 10_000);
        let left = core.storage_room(bob.id, u64::MAX).await.unwrap().unwrap();
        let other = core.reserve_storage(bob.id, left - 5_000).await.unwrap();
        assert_eq!(limit().await, 4_999, "and the byte the push started with");
        // But never 0: that's no limit.
        assert!(core.hold_storage(&other, left - 1).await.is_ok());
        assert_eq!(limit().await, 1);
        assert!(core.hold_storage(&other, left).await.is_ok());
        assert!(core.git_session(&target, Some(&Pusher::Password(bob.id))).await.is_err());
    }

    #[tokio::test]
    async fn pushes_at_once_share_the_storage() {
        let (mut core, _dir) = with_hooks().await;
        core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let (target, first) = repo_with_commit(&core, &bob, "engine").await;
        events(&core, bob.id, 1).await;
        std::sync::Arc::make_mut(&mut core.config).quota_bytes = Some(1 << 20);
        let left = core.storage_room(bob.id, u64::MAX).await.unwrap().unwrap();
        let start = async || core.git_session(&target, Some(&Pusher::Password(bob.id))).await.unwrap().unwrap();
        let [one, two] = [start().await, start().await];
        let mut rooms = [&one, &two].map(|session| session.push.as_ref().unwrap().room(&core));
        // Each alone would fit.
        let most = left as usize * 3 / 4;
        rooms[0].more(most).await.unwrap();
        let e = rooms[1].more(most).await.unwrap_err();
        assert!(matches!(&e, crate::Error::Invalid(m) if m.contains("bob is out of storage")), "{e:?}");
        // Beyond what git was told to take at most, it says so itself.
        assert!(rooms[1].more(1 << 20).await.is_ok());

        // One that sent nothing, in the end, has nothing.
        core.after_receive(&target, two.push.unwrap()).await.unwrap();
        let answer = receive(&one, &request(&[("refs/heads/topic", None, Some(first))])).await;
        assert!(answer.contains("ok refs/heads/topic"), "{answer}");
        core.after_receive(&target, one.push.unwrap()).await.unwrap();
        drop(rooms);
        events(&core, bob.id, 2).await;
        let all = async || core.storage_room(bob.id, u64::MAX).await.unwrap().unwrap() >= left - (64 << 10);
        for _ in 0..100 {
            if all().await {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(all().await);
    }

    #[test]
    fn what_the_hooks_read() {
        for pusher in [
            Pusher::Password(3),
            Pusher::Token(4, TokenId::of("keel_abc")),
            Pusher::SshKey(5, "SHA256:ToiPQbjHyCmXO/EZaL9k5PIVsPHQExG47zuWe2Y7hxU".into()),
            Pusher::DeployKey(6),
        ] {
            assert_eq!(Pusher::from_env(&pusher.to_env()), Some(pusher));
        }
        for bad in ["", "password", "password x", "password 1 2", "token 1", "token 1 xyz", "ssh 1", "deploy", "root 1"] {
            assert_eq!(Pusher::from_env(bad), None, "{bad:?}");
        }

        let (zero, one) = ("0".repeat(40), "1".repeat(40));
        let id = Oid::from_str(&one).unwrap();
        let mut input = format!("{zero} {one} refs/heads/new\n{one} {zero} refs/tags/a b\n").into_bytes();
        input.extend(format!("{zero} {zero} refs/heads/").into_bytes());
        input.extend(b"\xff\n");
        let updates = read_updates(input.as_slice()).unwrap();
        assert_eq!(updates[0], Update { name: b"refs/heads/new".to_vec(), old: None, new: Some(id) });
        assert_eq!(updates[1], Update { name: b"refs/tags/a b".to_vec(), old: Some(id), new: None });
        assert_eq!(updates[2], Update { name: b"refs/heads/\xff".to_vec(), old: None, new: None });
        // Written down and read again, they're the same.
        let mut written = Vec::new();
        updates.iter().for_each(|u| u.write(&mut written).unwrap());
        assert_eq!(written, input);
        for bad in ["x", "1 2 refs/heads/x", &format!("{one} refs/heads/x")] {
            assert!(read_updates(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(read_updates(&b""[..]).unwrap().is_empty());
        let many = format!("{zero} {one} refs/heads/x\n").repeat(MAX_UPDATES + 50);
        assert_eq!(read_updates(many.as_bytes()).unwrap().len(), MAX_UPDATES + 1);
    }

    fn rule(pattern: &str) -> BranchRule {
        BranchRule {
            id: 0,
            pattern: pattern.into(),
            require_pull: true,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push: false,
            required_checks: String::new(),
            require_signed: false,
        }
    }

    /// Why `pusher` may not make `changes` in `repo`, or its `wiki`.
    async fn refusals(core: &Core, repo: &Repo, wiki: bool, pusher: &Pusher, changes: &[Change<'_>]) -> Vec<String> {
        let password = match pusher {
            Pusher::Password(id) => Some(password_id(&core.user_by_id(*id).await.unwrap().unwrap())),
            _ => None,
        };
        refusals_with(core, repo, wiki, (pusher, password), changes).await
    }

    /// The same for somebody who had that password when the push started.
    async fn refusals_with(
        core: &Core,
        repo: &Repo,
        wiki: bool,
        (pusher, password): (&Pusher, Option<String>),
        changes: &[Change<'_>],
    ) -> Vec<String> {
        let push = Push {
            config: Config::clone(&core.config),
            repo_id: repo.id,
            wiki,
            pusher: pusher.clone(),
            password,
            notes: PathBuf::new(),
        };
        let updates: Vec<_> = changes.iter().map(|&(name, old, new)| Update { name: name.into(), old, new }).collect();
        let path = core.config.repo_path(repo.id);
        tokio::task::spawn_blocking(move || push.refusals(&GitRepo::open(&path).unwrap(), &updates)).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn what_pushes_may_change() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let (GitTarget { repo, .. }, first) = repo_with_commit(&core, &ada, "engine").await;
        let (old, new) = (Some(first), Some(Oid::from_str(&"1".repeat(40)).unwrap()));
        let ada = Pusher::Password(ada.id);
        let why = async |changes: &[Change<'_>]| refusals(&core, &repo, false, &ada, changes).await.join("\n");
        core.save_branch_rule(repo.id, &rule("release/**")).await.unwrap();
        let git = GitRepo::open(&core.repo_path(&repo)).unwrap();
        for name in ["refs/heads/topic", "refs/heads/release/1", "refs/heads/release/1x/hotfix"] {
            git.update_ref(name, old, None).unwrap();
        }

        assert_eq!(why(&[("refs/heads/topic", old, new), ("refs/heads/more", None, old), ("refs/tags/v1", None, old)]).await, "");
        assert!(why(&[("refs/heads/release/1", old, new)]).await.contains("pull request"));
        assert!(why(&[("refs/heads/release/1x/hotfix", old, new)]).await.contains("pull request"));
        assert_eq!(why(&[("refs/heads/topic", old, None)]).await, "");
        assert!(why(&[("refs/heads/release/1", old, None)]).await.contains("can't be deleted"));
        // git deletes a branch without a look at what a client says it has
        // it for, if that's nothing, or not there.
        for claimed in [None, new] {
            for name in ["refs/heads/release/1", "refs/heads/topic"] {
                assert!(why(&[(name, claimed, None)]).await.contains("changed since you last fetched"), "{name} {claimed:?}");
            }
        }
        // One of them is enough to refuse all.
        assert!(!why(&[("refs/heads/topic", old, new), ("refs/heads/release/1", old, new)]).await.is_empty());
        let names: Vec<_> = (0..=MAX_UPDATES).map(|i| format!("refs/tags/v{i}")).collect();
        let many: Vec<Change<'_>> = names.iter().map(|name| (name.as_str(), None, old)).collect();
        assert_eq!(why(&many[1..]).await, "");
        assert!(why(&many).await.contains("at most 10000 branches and tags"));
        // The wiki's branches aren't the repository's.
        assert!(refusals(&core, &repo, true, &ada, &[("refs/heads/release/1", old, new)]).await.is_empty());

        // There can only be so many. Four branches are there, and with
        // these there's a place for one more.
        let packed: String = (0..keel_git::MAX_REFS - 5).map(|i| format!("{first} refs/notes/n{i:06}\n")).collect();
        std::fs::write(core.repo_path(&repo).join("packed-refs"), packed).unwrap();
        assert_eq!(why(&[("refs/heads/topic", old, new), ("refs/tags/v1", None, old)]).await, "");
        assert_eq!(why(&many[..2]).await, "a repository can have at most 100000 branches and tags");
        assert_eq!(why(&[many[0], many[1], ("refs/heads/topic", old, None)]).await, "");
    }

    #[tokio::test]
    async fn who_may_push_when_it_takes_effect() {
        const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC6zoxk3Z5bwvcVFAgXzaj00HQ9WJq6OzV7DGgTKSwKF";
        const OTHER: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICfostx/oKp+O+xjcX255z9zQFvnoQ+vdTuFIYxBV87f";
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let (GitTarget { repo, .. }, first) = repo_with_commit(&core, &ada, "engine").await;
        let (other, _) = repo_with_commit(&core, &ada, "other").await;
        let why = async |pusher: &Pusher| refusals(&core, &repo, false, pusher, &[("refs/heads/topic", None, Some(first))]).await.join("\n");
        const NO: &str = "you can't push to this repository any more";

        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let (write, secret) = core.create_token(bob.id, "ci", true, false, false, None).await.unwrap();
        let (_, read) = core.create_token(bob.id, "read", false, false, false, None).await.unwrap();
        let (_, old) = core.create_token(bob.id, "old", true, false, false, Some(-1)).await.unwrap();
        let ssh = core.add_ssh_key(bob.id, "laptop", OTHER).await.unwrap();
        let password = Pusher::Password(bob.id);
        let token = Pusher::Token(bob.id, TokenId::of(&secret));
        let key = Pusher::SshKey(bob.id, ssh.fingerprint.clone());
        let deploy = core.add_deploy_key(&repo, &ada, "", KEY, true).await.unwrap();
        let deploy_key = Pusher::DeployKey(deploy.id);
        let all = [&password, &token, &key];
        for pusher in all.into_iter().chain([&deploy_key]) {
            assert_eq!(why(pusher).await, "", "{pusher:?}");
        }
        // Not with a token that only reads or has expired, with somebody
        // else's, or a deploy key where it isn't one.
        for pusher in [
            Pusher::Token(bob.id, TokenId::of(&read)),
            Pusher::Token(bob.id, TokenId::of(&old)),
            Pusher::Token(ada.id, TokenId::of(&secret)),
            Pusher::SshKey(ada.id, ssh.fingerprint.clone()),
            Pusher::DeployKey(deploy.id + 1),
        ] {
            assert_eq!(why(&pusher).await, NO, "{pusher:?}");
        }
        let change = [("refs/heads/topic", None, Some(first))];
        assert_eq!(refusals(&core, &other.repo, false, &deploy_key, &change).await, [NO]);
        assert_eq!(refusals(&core, &repo, true, &deploy_key, &change).await, [NO], "nor in the wiki");

        // Nor with a password that was changed since the push started.
        let old = password_id(&core.user_by_id(bob.id).await.unwrap().unwrap());
        sqlx::query("UPDATE users SET password_hash = 'another' WHERE id = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        for password_then in [Some(old), None] {
            assert_eq!(refusals_with(&core, &repo, false, (&password, password_then), &change).await, [NO]);
        }
        assert_eq!(why(&password).await, "");

        // Bob can't push when he's no collaborator, or his account is
        // disabled, whatever he signed in with.
        core.set_collaborator(&repo, "bob", Access::Read).await.unwrap();
        for pusher in all {
            assert_eq!(why(pusher).await, NO);
        }
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        core.set_disabled(&ada, &bob, true).await.unwrap();
        for pusher in all {
            assert_eq!(why(pusher).await, NO);
        }
        core.set_disabled(&ada, &bob, false).await.unwrap();
        // Two-factor authentication makes the password alone too little.
        sqlx::query("UPDATE users SET totp_secret = 'x' WHERE id = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        assert_eq!((why(&password).await.as_str(), why(&token).await.as_str(), why(&key).await.as_str()), (NO, "", ""));
        // Credentials that were removed are gone.
        core.delete_token(bob.id, write.id).await.unwrap();
        core.delete_ssh_key(bob.id, ssh.id).await.unwrap();
        core.delete_deploy_key(repo.id, deploy.id).await.unwrap();
        assert_eq!([why(&token).await, why(&key).await, why(&deploy_key).await], [NO; 3]);

        // Repositories that don't take pushes any more.
        let ada = Pusher::Password(ada.id);
        assert_eq!(why(&ada).await, "");
        core.set_archived(repo.id, true, None).await.unwrap();
        assert!(why(&ada).await.contains("archived"));
        core.set_archived(repo.id, false, None).await.unwrap();
        sqlx::query("INSERT INTO mirrors (repo_id, url, interval_secs, next_sync_at, created_at) VALUES (?1, 'https://example.com/x', 3600, 0, 0)")
            .bind(repo.id)
            .execute(&core.db)
            .await
            .unwrap();
        assert!(why(&ada).await.contains("mirror"));
        assert!(refusals(&core, &repo, true, &ada, &change).await.is_empty(), "its wiki isn't one");
        sqlx::query("DELETE FROM repositories WHERE id = ?1").bind(repo.id).execute(&core.db).await.unwrap();
        assert!(why(&ada).await.contains("deleted"));
    }
}
