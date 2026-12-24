//! Commit counts for a repository's contributor and activity graphs:
//! commits per day on the default branch, overall and per author.
//!
//! Counted once per repository and kept in memory; after a push only the
//! new commits are counted (unless history was rewritten).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use keel_git::{CommitStamp, GitRepo, Oid};

use crate::{Core, Repo, Result, User};

pub const DAY: i64 = 86_400;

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
    /// By lowercased email.
    pub people: HashMap<String, Contributor>,
}

impl RepoActivity {
    fn new(branch: String, tip: Oid) -> Self {
        Self { branch, tip, days: BTreeMap::new(), people: HashMap::new() }
    }

    fn add(&mut self, stamps: &[CommitStamp]) {
        let max_time = crate::now().saturating_add(DAY);
        for s in stamps {
            if !(0..=max_time).contains(&s.time) {
                continue;
            }
            let day = s.time.div_euclid(DAY);
            *self.days.entry(day).or_default() += 1;
            let p = self.people.entry(s.email.to_lowercase()).or_default();
            if p.commits == 0 || s.time >= p.latest {
                p.name.clone_from(&s.name);
                p.email.clone_from(&s.email);
                p.latest = s.time;
            }
            p.commits += 1;
            *p.days.entry(day).or_default() += 1;
        }
    }

    pub fn total(&self) -> i64 {
        self.days.values().sum()
    }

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
    /// How many people there are.
    pub total: usize,
}

impl Core {
    /// Commit counts for `repo`'s default branch; `None` if it has no
    /// commits.
    pub async fn repo_activity(&self, repo: &Repo) -> Result<Option<Arc<RepoActivity>>> {
        enum Outcome {
            Empty,
            Unchanged,
            Counted(RepoActivity),
        }
        let cached = self.activity_cache.get(&repo.id);
        let (path, known) = (self.repo_path(repo), cached.clone());
        let outcome = tokio::task::spawn_blocking(move || -> keel_git::Result<Outcome> {
            let git = GitRepo::open(&path)?;
            let Some(branch) = git.default_branch()? else { return Ok(Outcome::Empty) };
            let Some(tip) = git.branch_tip(&branch) else { return Ok(Outcome::Empty) };
            if let Some(c) = known.filter(|c| c.branch == branch) {
                if c.tip == tip {
                    return Ok(Outcome::Unchanged);
                }
                // If this fails, the commit counted to is gone (history was
                // rewritten, and git removed what nothing led to any more):
                // all of them are counted again.
                if git.is_ancestor(c.tip, tip).unwrap_or(false)
                    && let Ok(newer) = git.commit_stamps(tip, Some(c.tip))
                {
                    let mut next = RepoActivity::clone(&c);
                    next.add(&newer);
                    next.tip = tip;
                    return Ok(Outcome::Counted(next));
                }
            }
            let mut fresh = RepoActivity::new(branch, tip);
            fresh.add(&git.commit_stamps(tip, None)?);
            Ok(Outcome::Counted(fresh))
        })
        .await
        .map_err(anyhow::Error::from)??;
        match outcome {
            Outcome::Empty => {
                self.activity_cache.invalidate(&repo.id);
                Ok(None)
            }
            Outcome::Unchanged => Ok(cached),
            Outcome::Counted(fresh) => {
                let fresh = Arc::new(fresh);
                self.activity_cache.insert(repo.id, fresh.clone());
                Ok(Some(fresh))
            }
        }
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
        let mut people: HashMap<&str, Cow<Contributor>> =
            activity.people.iter().map(|(email, c)| (email.as_str(), Cow::Borrowed(c))).collect();
        let given = self.given_addresses(activity.people.keys().map(String::as_str));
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
        let total = people.len();
        let mut top: Vec<(&str, Cow<Contributor>)> = people.into_iter().collect();
        top.sort_by(|(_, a), (_, b)| b.commits.cmp(&a.commits).then_with(|| a.name.cmp(&b.name)));
        top.truncate(n);
        let mut accounts = self.commit_authors(&top.iter().map(|(email, _)| *email).collect::<Vec<_>>()).await?;
        Ok(Contributors { top: top.into_iter().map(|(email, c)| (c, accounts.remove(email))).collect(), total })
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

    #[tokio::test]
    async fn counting() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        assert!(core.repo_activity(&repo).await.unwrap().is_none(), "empty");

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
        commit("Ada L.", "ADA@example.com", (D + 12) * DAY);
        let remote = core.repo_path(&repo);
        push(&["push", "-q", remote.to_str().unwrap(), "main"]);

        let a = core.repo_activity(&repo).await.unwrap().unwrap();
        assert_eq!(a.total(), 3);
        assert_eq!(a.days.get(&(D + 10)), Some(&2));
        let top: Vec<_> = core.contributors(&a, 10).await.unwrap().top.into_iter().map(|(c, _)| c).collect();
        assert_eq!((top[0].name.as_str(), top[0].commits), ("Ada L.", 2), "latest name, emails ignore case");
        assert_eq!(top[1].name, "Bob");

        // Only the new commits are counted after a push.
        commit("Bob", "bob@example.com", (D + 13) * DAY);
        push(&["push", "-q", remote.to_str().unwrap(), "main"]);
        let b = core.repo_activity(&repo).await.unwrap().unwrap();
        assert_eq!((b.total(), core.contributors(&b, 10).await.unwrap().top[1].0.commits), (4, 2));
        assert!(Arc::ptr_eq(&b, &core.repo_activity(&repo).await.unwrap().unwrap()), "unchanged: cached");

        // A rewritten branch is counted again.
        push(&["reset", "-q", "--hard", "HEAD~2"]);
        push(&["push", "-qf", remote.to_str().unwrap(), "main"]);
        assert_eq!(core.repo_activity(&repo).await.unwrap().unwrap().total(), 2);
        // Also if git has removed the commits it had before.
        let mut before = RepoActivity::clone(&core.repo_activity(&repo).await.unwrap().unwrap());
        before.tip = Oid::from_str(&"1".repeat(40)).unwrap();
        before.days.clear();
        core.activity_cache.insert(repo.id, Arc::new(before));
        assert_eq!(core.repo_activity(&repo).await.unwrap().unwrap().total(), 2);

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
            let stamp = CommitStamp { name: name.into(), email: email.into(), time: day * DAY };
            activity.add(&vec![stamp; n]);
        }
        let found = core.contributors(&activity, 3).await.unwrap();
        let top: Vec<_> = found.top.iter().map(|(c, user)| (c.name.as_str(), user.as_deref(), c.commits, c.days.len())).collect();
        assert_eq!(top, [("ada", Some("ada"), 5, 2), ("Bob B.", Some("bob"), 4, 2), ("Zed", None, 1, 1)]);
        assert_eq!(found.total, 4);
        assert_eq!(activity.people.len(), 6);
    }
}
