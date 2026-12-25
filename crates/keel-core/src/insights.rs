//! Commit counts for a repository's contributor and activity graphs:
//! commits per day on the default branch, overall and per author.
//!
//! Counted once per repository and kept in memory; after a push only the
//! new commits are counted (unless history was rewritten). Commits are easy
//! to make, by as many people as somebody likes, so only so many of those
//! are told apart, and only so much is kept and counted at once.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use keel_git::{CommitStamp, GitRepo, Oid};
use moka::sync::Cache;
use tokio::sync::{Mutex, Semaphore};

use crate::per_id::PerId;
use crate::{Core, Error, Repo, Result, User};

pub const DAY: i64 = 86_400;

/// How many people a repository's commits are counted for. Those by others
/// count too, but nobody has them.
const MAX_PEOPLE: usize = 100_000;
/// Pages are only about those with the most commits.
const MAX_TOP: usize = 1_000;
/// How much memory all counts take together, and those of one repository for
/// everybody in it to be kept. With more, only the top people are, and all
/// of its commits are counted again after a push.
const MAX_BYTES: u64 = 96 * 1024 * 1024;
const MAX_WHOLE: usize = 32 * 1024 * 1024;
/// How long until commits that couldn't be counted are tried again.
const RETRY_AFTER: Duration = Duration::from_secs(600);
/// Most repositories that are counted at once.
const AT_ONCE: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct Contributor {
    /// The name on their latest commit.
    pub name: String,
    pub email: String,
    pub commits: i64,
    /// Commits per day (days since the Unix epoch, UTC).
    pub days: BTreeMap<i64, i64>,
    latest: i64,
}

#[derive(Clone, Debug)]
pub struct RepoActivity {
    pub branch: String,
    pub tip: Oid,
    /// Commits per day (days since the Unix epoch, UTC), without merges.
    pub days: BTreeMap<i64, i64>,
    /// By lowercased email: everybody, or the `top` if that's too much.
    people: HashMap<String, Contributor>,
    /// Those with the most commits, by their keys in `people`, in order.
    top: Vec<String>,
    /// How many people there are, and whether there are even more.
    total_people: usize,
    more_people: bool,
}

impl RepoActivity {
    fn new(branch: String, tip: Oid) -> Self {
        Self { branch, tip, days: BTreeMap::new(), people: HashMap::new(), top: Vec::new(), total_people: 0, more_people: false }
    }

    /// Adds a commit, if it's from before `until`.
    fn add(&mut self, s: CommitStamp, until: i64) {
        if !(0..=until).contains(&s.time) {
            return;
        }
        let day = s.time.div_euclid(DAY);
        *self.days.entry(day).or_default() += 1;
        let key = s.email.to_lowercase();
        if self.people.len() >= MAX_PEOPLE && !self.people.contains_key(&key) {
            self.more_people = true;
            return;
        }
        let p = self.people.entry(key).or_default();
        p.commits += 1;
        *p.days.entry(day).or_default() += 1;
        if p.commits == 1 || s.time >= p.latest {
            (p.name, p.email, p.latest) = (s.name, s.email, s.time);
        }
    }

    /// Adds the commits of `git` up to the tip, but not what's in `since`,
    /// and works out what's to be known about all of them.
    fn count(mut self, git: &GitRepo, since: Option<Oid>) -> keel_git::Result<Self> {
        let until = crate::now().saturating_add(DAY);
        git.commit_stamps(self.tip, since, |stamp| self.add(stamp, until))?;
        self.sum_up(MAX_WHOLE);
        Ok(self)
    }

    /// Finds those with the most commits. The others are forgotten if all of
    /// them take more than `max` bytes.
    fn sum_up(&mut self, max: usize) {
        self.total_people = self.people.len();
        let mut people: Vec<(&String, &Contributor)> = self.people.iter().collect();
        let first = |(a, x): &(&String, &Contributor), (b, y): &(&String, &Contributor)| {
            y.commits.cmp(&x.commits).then_with(|| x.name.cmp(&y.name)).then_with(|| a.cmp(b))
        };
        if people.len() > MAX_TOP {
            people.select_nth_unstable_by(MAX_TOP, first);
            people.truncate(MAX_TOP);
        }
        people.sort_unstable_by(first);
        self.top = people.into_iter().map(|(email, _)| email.clone()).collect();
        if self.bytes() > max {
            let top: HashSet<&String> = self.top.iter().collect();
            self.people.retain(|email, _| top.contains(email));
            self.people.shrink_to_fit();
        }
    }

    /// Whether everybody is still there, so that later commits can be added.
    fn is_whole(&self) -> bool {
        self.people.len() == self.total_people
    }

    /// Roughly how much memory it takes.
    fn bytes(&self) -> usize {
        let person = |(key, p): (&String, &Contributor)| 384 + key.len() + p.name.len() + p.email.len() + 32 * p.days.len();
        512 + 32 * self.days.len() + self.top.iter().map(|key| key.len() + 32).sum::<usize>() + self.people.iter().map(person).sum::<usize>()
    }

    pub fn total(&self) -> i64 {
        self.days.values().sum()
    }
}

/// The counts that are kept, by repository, and turns to count.
pub(crate) struct Counts {
    kept: Cache<i64, Arc<RepoActivity>>,
    /// The newest commits up to which it didn't work lately.
    failed: Cache<Oid, ()>,
    /// Each repository is counted once, however many ask, one of the same
    /// account at a time, and few at once.
    repos: PerId<Mutex<()>>,
    accounts: PerId<Mutex<()>>,
    all: Arc<Semaphore>,
}

impl Default for Counts {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            kept: Cache::builder()
                .max_capacity(MAX_BYTES)
                .weigher(|_, counted: &Arc<RepoActivity>| counted.bytes().min(u32::MAX as usize) as u32)
                .build(),
            failed: Cache::builder().max_capacity(10_000).time_to_live(RETRY_AFTER).build(),
            repos: PerId::default(),
            accounts: PerId::default(),
            all: Arc::new(Semaphore::new(cores.div_ceil(2).clamp(2, AT_ONCE))),
        }
    }
}

impl Counts {
    /// Those of repository `id` may be of another one now.
    pub(crate) fn forget(&self, id: i64) {
        self.kept.invalidate(&id);
    }
}

/// Counts the commits of the repository at `path` up to `tip` of `branch`.
/// It has those that are `known`.
fn count(path: &Path, branch: String, tip: Oid, known: Option<Arc<RepoActivity>>) -> keel_git::Result<RepoActivity> {
    let git = GitRepo::open(path)?;
    // If this fails, the commit counted to is gone (history was rewritten,
    // and git removed what nothing led to any more): all of them are counted
    // again.
    if let Some(known) = known.filter(|known| known.branch == branch && known.is_whole())
        && git.is_ancestor(known.tip, tip).unwrap_or(false)
        && let Ok(counted) = (RepoActivity { tip, ..RepoActivity::clone(&known) }).count(&git, Some(known.tip))
    {
        return Ok(counted);
    }
    RepoActivity::new(branch, tip).count(&git, None)
}

impl Contributor {
    /// Adds the commits of `other`, the same person with another address.
    fn join(&mut self, other: &Self) {
        if other.latest > self.latest {
            self.name.clone_from(&other.name);
            self.email.clone_from(&other.email);
            self.latest = other.latest;
        }
        self.commits += other.commits;
        for (day, n) in &other.days {
            *self.days.entry(*day).or_default() += n;
        }
    }
}

/// Who made the commits of a [`RepoActivity`].
pub struct Contributors<'a> {
    /// The people with the most commits, with the usernames of those who
    /// have accounts.
    pub top: Vec<(Cow<'a, Contributor>, Option<String>)>,
    /// How many people there are, and whether there are even more.
    pub total: usize,
    pub more: bool,
}

impl Core {
    /// Commit counts for `repo`'s default branch; `None` if it has no
    /// commits. It's busy if there are none after `wait`, or if counting
    /// didn't work lately. Once it has begun, it goes on for the next one
    /// who asks.
    pub async fn repo_activity(&self, repo: &Repo, wait: Duration) -> Result<Option<Arc<RepoActivity>>> {
        let counts = &self.counts;
        let newest = |g: &GitRepo| {
            let Some(branch) = g.default_branch()? else { return Ok(None) };
            Ok(g.branch_tip(&branch).map(|tip| (branch, tip)))
        };
        let Some((branch, tip)) = self.git(repo.id, newest).await? else {
            counts.forget(repo.id);
            return Ok(None);
        };
        let kept = || counts.kept.get(&repo.id).filter(|c| c.tip == tip && c.branch == branch);
        if let Some(kept) = kept() {
            return Ok(Some(kept));
        }
        let busy = || Error::Busy("The commits of this repository are still being counted. Try again in a moment.".into());
        if counts.failed.contains_key(&tip) {
            return Err(busy());
        }
        let counted = async {
            let once = counts.repos.of(repo.id).lock_owned().await;
            if let Some(kept) = kept() {
                return Ok(Some(kept));
            }
            let account = counts.accounts.of(self.account_behind(repo.owner_id).await?).lock_owned().await;
            let slot = counts.all.clone().acquire_owned().await.map_err(anyhow::Error::from)?;
            let (id, path) = (repo.id, self.repo_path(repo));
            let (known, all, failed) = (counts.kept.get(&id), counts.kept.clone(), counts.failed.clone());
            let branch = branch.clone();
            let work = move || {
                let _held = (once, account, slot);
                match count(&path, branch, tip, known) {
                    Ok(counted) => {
                        let counted = Arc::new(counted);
                        all.insert(id, counted.clone());
                        Ok(Some(counted))
                    }
                    Err(e) => {
                        failed.insert(tip, ());
                        Err(e.into())
                    }
                }
            };
            tokio::task::spawn_blocking(work).await.map_err(anyhow::Error::from)?
        };
        tokio::time::timeout(wait, counted).await.unwrap_or_else(|_| Err(busy()))
    }

    /// The account behind the owner of a repository: for an organization
    /// whoever created it, or somebody with many of them would be as many
    /// accounts.
    pub async fn account_behind(&self, owner_id: i64) -> Result<i64> {
        let account: Option<(i64,)> =
            sqlx::query_as(concat!("SELECT ", crate::mirrors::account!(), " FROM users u WHERE u.id = ?1"))
                .bind(owner_id)
                .fetch_optional(&self.db)
                .await?;
        Ok(account.map_or(owner_id, |(id,)| id))
    }

    /// The accounts commits by these (lowercased) emails belong to: their
    /// verified email (any email if this server can't send mail to verify
    /// them).
    pub async fn commit_authors(&self, emails: &[&str]) -> Result<HashMap<String, String>> {
        // `u.email` is `COLLATE NOCASE`, and compared as it is its unique
        // index finds each address. `lower(u.email) = j.value` reads every
        // account for every address instead: 67 ms with 20,000 accounts.
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT lower(u.email), u.username FROM json_each(?1) j JOIN users u ON u.email = j.value
             WHERE u.kind = 'user' AND u.disabled_at IS NULL AND (u.email_verified_at IS NOT NULL OR ?2)",
        )
        .bind(serde_json::json!(emails).to_string())
        .bind(!self.mail_enabled())
        .fetch_all(&self.db)
        .await?;
        let mut accounts: HashMap<String, String> = rows.into_iter().collect();
        // Addresses that keel gave out itself are nobody else's, even if
        // somebody entered one as theirs.
        let given = self.given_addresses(emails.iter().copied());
        if !given.is_empty() {
            let ids: Vec<i64> = given.iter().map(|(id, _)| *id).collect();
            let names: Vec<(i64, String)> = sqlx::query_as(
                "SELECT id, username FROM users
                 WHERE id IN (SELECT value FROM json_each(?1)) AND kind = 'user' AND disabled_at IS NULL",
            )
            .bind(serde_json::json!(ids).to_string())
            .fetch_all(&self.db)
            .await?;
            let names: HashMap<i64, String> = names.into_iter().collect();
            for (id, email) in given {
                match names.get(&id) {
                    Some(name) => accounts.insert(email.to_owned(), name.clone()),
                    None => accounts.remove(email),
                };
            }
        }
        Ok(accounts)
    }

    /// Those of `emails` (lowercased) that keel gave out itself, with the
    /// ids of the accounts they stand for (see `given_email`).
    fn given_addresses<'a>(&self, emails: impl Iterator<Item = &'a str>) -> Vec<(i64, &'a str)> {
        let host = self.address_host();
        emails
            .filter_map(|e| Some((e.strip_suffix(host.as_str())?.strip_suffix('@')?.split_once('+')?.0.parse().ok()?, e)))
            .collect()
    }

    /// The `n` people with the most commits in `activity`. Commits that
    /// somebody made with their address, and here with the one that stands
    /// for them, count together.
    pub async fn contributors<'a>(&self, activity: &'a RepoActivity, n: usize) -> Result<Contributors<'a>> {
        // Whoever has few commits, where there are very many people, isn't
        // looked at.
        let mut people: HashMap<&str, Cow<Contributor>> =
            activity.top.iter().filter_map(|email| Some((email.as_str(), Cow::Borrowed(activity.people.get(email)?)))).collect();
        let others = activity.total_people - people.len();
        let given = self.given_addresses(activity.top.iter().map(String::as_str));
        if !given.is_empty() {
            let ids: Vec<i64> = given.iter().map(|(id, _)| *id).collect();
            let owners: Vec<(i64, String)> = sqlx::query_as(
                "SELECT id, lower(email) FROM users
                 WHERE id IN (SELECT value FROM json_each(?1)) AND kind = 'user' AND disabled_at IS NULL
                   AND (email_verified_at IS NOT NULL OR ?2)",
            )
            .bind(serde_json::json!(ids).to_string())
            .bind(!self.mail_enabled())
            .fetch_all(&self.db)
            .await?;
            let owners: HashMap<i64, String> = owners.into_iter().collect();
            let mut first: HashMap<i64, &str> = HashMap::new();
            for (id, email) in given {
                let own = owners.get(&id).and_then(|own| Some(*people.get_key_value(own.as_str())?.0));
                let with = *first.entry(id).or_insert(own.unwrap_or(email));
                if with != email
                    && let Some(more) = people.remove(email)
                    && let Some(person) = people.get_mut(with)
                {
                    person.to_mut().join(&more);
                }
            }
        }
        let total = others + people.len();
        let mut top: Vec<(&str, Cow<Contributor>)> = people.into_iter().collect();
        top.sort_by(|(_, a), (_, b)| b.commits.cmp(&a.commits).then_with(|| a.name.cmp(&b.name)));
        top.truncate(n);
        let mut accounts = self.commit_authors(&top.iter().map(|(email, _)| *email).collect::<Vec<_>>()).await?;
        let top = top.into_iter().map(|(email, c)| (c, accounts.remove(email))).collect();
        Ok(Contributors { top, total, more: activity.more_people })
    }

    /// The address for commits that keel makes, and signs, for `user`:
    /// theirs, if they want it seen and showed that it's theirs (or this
    /// server can't send mail to find out), else the one that stands for
    /// them.
    pub fn commit_email(&self, user: &User) -> String {
        if user.show_email && (user.email_verified || !self.mail_enabled()) {
            user.email.clone()
        } else {
            self.given_email(user)
        }
    }

    /// An address here that only stands for `user`, and gets no mail. They
    /// can use it for their own commits, too.
    pub fn given_email(&self, user: &User) -> String {
        format!("{}+{}@{}", user.id, user.username, self.address_host())
    }

    /// The host of addresses that only stand for accounts.
    fn address_host(&self) -> String {
        format!("users.noreply.{}", self.mail_domain().to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const SOON: Duration = Duration::from_secs(60);

    fn stamp(name: &str, email: &str, time: i64) -> CommitStamp {
        CommitStamp { name: name.into(), email: email.into(), time }
    }

    #[tokio::test]
    async fn counting() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        assert!(core.repo_activity(&repo, SOON).await.unwrap().is_none(), "empty");

        let work = tempfile::tempdir().unwrap();
        let commit = |name: &str, email: &str, time: i64| {
            let out = Command::new("git")
                .args(["commit", "-q", "--allow-empty", "-m", "x"])
                .current_dir(work.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", name)
                .env("GIT_AUTHOR_EMAIL", email)
                .env("GIT_AUTHOR_DATE", format!("{time} +0000"))
                .env("GIT_COMMITTER_NAME", name)
                .env("GIT_COMMITTER_EMAIL", email)
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        let push = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(work.path()).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        push(&["init", "-q", "-b", "main"]);
        // Git reads small timestamps as dates; these are days in 2023.
        const D: i64 = 19_700;
        commit("Ada", "ada@example.com", (D + 10) * DAY);
        commit("Bob", "bob@example.com", (D + 10) * DAY + 5);
        commit("Ada Lovelace", "ADA@example.com", (D + 12) * DAY);
        let remote = core.repo_path(&repo);
        push(&["push", "-q", remote.to_str().unwrap(), "main"]);

        // Who can't wait that long is told so, and counted is later.
        let turns = core.counts.all.clone().acquire_many_owned(core.counts.all.available_permits() as u32).await.unwrap();
        assert!(matches!(core.repo_activity(&repo, Duration::from_millis(50)).await, Err(Error::Busy(_))));
        drop(turns);
        let a = core.repo_activity(&repo, SOON).await.unwrap().unwrap();
        assert_eq!(a.total(), 3);
        assert_eq!(a.days.get(&(D + 10)), Some(&2));
        let top: Vec<_> = core.contributors(&a, 10).await.unwrap().top.into_iter().map(|(c, _)| c).collect();
        assert_eq!((top[0].name.as_str(), top[0].commits), ("Ada Lovelace", 2), "latest name, emails ignore case");
        assert_eq!(top[1].name, "Bob");

        // Only the new commits are counted after a push.
        commit("Bob", "bob@example.com", (D + 13) * DAY);
        push(&["push", "-q", remote.to_str().unwrap(), "main"]);
        let (b, same) = tokio::join!(core.repo_activity(&repo, SOON), core.repo_activity(&repo, SOON));
        let b = b.unwrap().unwrap();
        assert_eq!((b.total(), core.contributors(&b, 10).await.unwrap().top[1].0.commits), (4, 2));
        assert!(Arc::ptr_eq(&b, &same.unwrap().unwrap()), "counted once, however many ask");
        assert!(Arc::ptr_eq(&b, &core.repo_activity(&repo, SOON).await.unwrap().unwrap()), "unchanged: cached");

        // Nor is all of it counted again if there's more to know about it
        // than is kept, but all is after the next push.
        let mut some = RepoActivity::clone(&b);
        some.people.remove("bob@example.com");
        core.counts.kept.insert(repo.id, Arc::new(some));
        assert_eq!(core.contributors(&core.repo_activity(&repo, SOON).await.unwrap().unwrap(), 10).await.unwrap().total, 2);
        commit("Bob", "bob@example.com", (D + 14) * DAY);
        push(&["push", "-q", remote.to_str().unwrap(), "main"]);
        let c = core.repo_activity(&repo, SOON).await.unwrap().unwrap();
        assert_eq!((c.total(), core.contributors(&c, 10).await.unwrap().top[0].0.commits), (5, 3));

        // A rewritten branch is counted again.
        push(&["reset", "-q", "--hard", "HEAD~3"]);
        push(&["push", "-qf", remote.to_str().unwrap(), "main"]);
        assert_eq!(core.repo_activity(&repo, SOON).await.unwrap().unwrap().total(), 2);
        // Also if git has removed the commits it had before.
        let mut before = RepoActivity::clone(&core.repo_activity(&repo, SOON).await.unwrap().unwrap());
        before.tip = Oid::from_str(&"1".repeat(40)).unwrap();
        before.days.clear();
        core.counts.kept.insert(repo.id, Arc::new(before));
        let found = core.repo_activity(&repo, SOON).await.unwrap().unwrap();
        assert_eq!(found.total(), 2);
        // What didn't work isn't tried again for each page.
        core.counts.kept.invalidate_all();
        core.counts.failed.insert(found.tip, ());
        assert!(matches!(core.repo_activity(&repo, SOON).await, Err(Error::Busy(_))));

        // Without mail, keel can't know whether an address is somebody's.
        // It isn't shown unless they want that.
        assert_eq!(core.commit_email(&ada), format!("{}+ada@users.noreply.localhost", ada.id));
        core.set_show_email(ada.id, true).await.unwrap();
        let ada = core.user_by_id(ada.id).await.unwrap().unwrap();
        assert_eq!(core.commit_email(&ada), "ada@example.com");
        let made_up = format!("{}+anything@users.noreply.localhost", ada.id);
        for (given, name) in [
            (made_up.as_str(), Some("ada")),
            ("99+ada@users.noreply.localhost", None),
            ("ada@users.noreply.localhost", None),
            ("1+ada@noreply.localhost", None),
        ] {
            assert_eq!(core.commit_authors(&[given]).await.unwrap().get(given).map(String::as_str), name, "{given}");
        }
        // It's nobody else's, even if they entered it as theirs.
        let eve = core.register("eve", &made_up, "password1").await.unwrap();
        assert_eq!(core.commit_authors(&[&made_up]).await.unwrap()[&made_up], "ada");
        core.delete_user(&ada, &eve).await.unwrap();

        let authors = core.commit_authors(&["ada@example.com", "bob@example.com"]).await.unwrap();
        assert_eq!(authors.get("ada@example.com").map(String::as_str), Some("ada"), "no mail: any email counts");
        assert_eq!(authors.len(), 1);
        // Whatever the case the account's address is written in, and found
        // through the index on it.
        sqlx::query("UPDATE users SET email = 'Ada@Example.COM' WHERE id = ?1").bind(ada.id).execute(&core.db).await.unwrap();
        let authors = core.commit_authors(&["ada@example.com", "ada@example.com"]).await.unwrap();
        assert_eq!(authors.get("ada@example.com").map(String::as_str), Some("ada"));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT lower(u.email), u.username FROM json_each('[]') j JOIN users u ON u.email = j.value",
        )
        .fetch_all(&core.db)
        .await
        .unwrap();
        assert!(plan.iter().any(|(.., detail)| detail.contains("SEARCH u USING INDEX")), "{plan:?}");
    }

    /// Somebody's commits with their address, and with the one that stands
    /// for them, count together.
    #[tokio::test]
    async fn people_with_several_addresses() {
        let (core, _dir) = Core::for_tests().await;
        for name in ["ada", "bob", "eve"] {
            core.register(name, &format!("{name}@example.com"), "password1").await.unwrap();
        }
        let commits = [
            ("Ada", "Ada@Example.com", 1, 3),
            ("ada", "1+ada@users.noreply.localhost", 5, 2),
            // Nothing with the address of bob's account.
            ("bob", "2+bob@users.noreply.localhost", 2, 1),
            ("Bob B.", "2+old@users.noreply.localhost", 3, 3),
            ("Zed", "zed@example.com", 4, 1),
            ("nobody", "99+x@users.noreply.localhost", 1, 1),
        ];
        let mut activity = RepoActivity::new("main".into(), Oid::ZERO_SHA1);
        for (name, email, day, n) in commits {
            (0..n).for_each(|_| activity.add(stamp(name, email, day * DAY), 5 * DAY));
        }
        activity.add(stamp("Ada", "ada@example.com", 6 * DAY), 5 * DAY); // tomorrow
        activity.sum_up(MAX_WHOLE);
        let found = core.contributors(&activity, 3).await.unwrap();
        let top: Vec<_> = found.top.iter().map(|(c, user)| (c.name.as_str(), user.as_deref(), c.commits, c.days.len())).collect();
        assert_eq!(top, [("ada", Some("ada"), 5, 2), ("Bob B.", Some("bob"), 4, 2), ("Zed", None, 1, 1)]);
        assert_eq!((found.total, found.more), (4, false));
        assert_eq!(activity.people.len(), 6);
    }

    #[tokio::test]
    async fn very_many_people() {
        let (core, _dir) = Core::for_tests().await;
        let mut activity = RepoActivity::new("main".into(), Oid::ZERO_SHA1);
        // Person i has i % 1,000 + 1 commits, over two days.
        const MORE: usize = 5;
        for i in 0..MAX_PEOPLE + MORE {
            for n in 0..if i < 3_000 { i % 1_000 + 1 } else { 1 } {
                activity.add(stamp(&format!("P{i:06}"), &format!("p{i}@example.com"), n as i64 % 2 * DAY), DAY);
            }
        }
        let all = 3 * (1..=1_000).sum::<usize>() + MAX_PEOPLE - 3_000 + MORE;
        activity.sum_up(usize::MAX);
        let looked_at = |a: &RepoActivity| (a.total(), a.total_people, a.more_people, a.people.len(), a.is_whole(), a.top.len());
        assert_eq!(looked_at(&activity), (all as i64, MAX_PEOPLE, true, MAX_PEOPLE, true, MAX_TOP));
        let found = core.contributors(&activity, 4).await.unwrap();
        let top: Vec<_> = found.top.iter().map(|(p, _)| (p.name.as_str(), p.commits)).collect();
        assert_eq!(top, [("P000999", 1_000), ("P001999", 1_000), ("P002999", 1_000), ("P000998", 999)]);
        assert_eq!((found.total, found.more), (MAX_PEOPLE, true));
        // Much of that isn't kept, but what pages show is.
        let mut less = activity.clone();
        less.sum_up(activity.bytes() - 1);
        assert_eq!(looked_at(&less), (all as i64, MAX_PEOPLE, true, MAX_TOP, false, MAX_TOP));
        assert!(less.bytes() < activity.bytes() / 50, "{} of {}", less.bytes(), activity.bytes());
        let found = core.contributors(&less, 4).await.unwrap();
        assert_eq!((found.top[3].0.name.as_str(), found.total), ("P000998", MAX_PEOPLE));
        // None of it together takes more than there's room for.
        for id in 0..20 {
            core.counts.kept.insert(id, Arc::new(activity.clone()));
        }
        core.counts.kept.run_pending_tasks();
        assert!(core.counts.kept.weighted_size() <= MAX_BYTES && core.counts.kept.entry_count() >= 1);
    }
}
