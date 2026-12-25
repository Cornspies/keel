//! Branch protection: rules for branches matching a pattern, enforced when
//! merging pull requests (required approvals) and on pushes (see
//! `pushes.rs`).

use serde::{Deserialize, Serialize};

use std::collections::HashMap;

use keel_git::{GitRepo, Oid};

use crate::reviews::{ReviewState, Verdict};
use crate::{Core, Issue, PullRequest, Repo, Result, Verification, invalid, now, pull_ref};

const MAX_RULES: usize = 50;

/// Most commits one push may bring to a branch requiring verified ones.
pub(crate) const MAX_VERIFY: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct BranchRule {
    pub id: i64,
    /// A branch name, or a glob: `*` matches anything but `/`, `**`
    /// anything.
    pub pattern: String,
    /// Changes must go through pull requests; pushing to the branch is
    /// refused (creating it isn't).
    pub require_pull: bool,
    /// Approvals from people with write access needed to merge.
    pub required_approvals: i64,
    /// Reviews only count for the commit they were given on.
    pub dismiss_stale: bool,
    /// Allow force pushes, and deleting the branch unless `require_pull`.
    pub allow_force_push: bool,
    /// Status contexts that must succeed before merging, comma-separated.
    pub required_checks: String,
    /// Every commit the branch gets must be verified (see `signatures`).
    /// Commits keel makes are, as it signs them.
    #[serde(default)]
    pub require_signed: bool,
}

impl BranchRule {
    pub fn matches(&self, branch: &str) -> bool {
        glob_match(&self.pattern, branch)
    }

    pub fn checks(&self) -> Vec<&str> {
        self.required_checks.split(',').map(str::trim).filter(|c| !c.is_empty()).collect()
    }
}

/// Normalizes a comma- or newline-separated list of contexts.
fn normalize_checks(s: &str) -> Result<String> {
    let mut checks: Vec<&str> = Vec::new();
    for c in s.split([',', '\n']).map(str::trim).filter(|c| !c.is_empty()) {
        if c.chars().count() > 100 || c.chars().any(char::is_control) {
            return invalid("Check names are at most 100 characters.");
        }
        if !checks.contains(&c) {
            checks.push(c);
        }
    }
    if checks.len() > 20 {
        return invalid("A rule can require at most 20 checks.");
    }
    Ok(checks.join(","))
}

/// `*` matches any run of characters other than `/`, and `**` any run at
/// all. Without `**`, the pattern and the name match segment by segment.
fn glob_match(pattern: &str, name: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == name;
    }
    if pattern.contains("**") {
        return deep_match(pattern, name);
    }
    let (mut patterns, mut names) = (pattern.split('/'), name.split('/'));
    loop {
        match (patterns.next(), names.next()) {
            (None, None) => return true,
            (Some(p), Some(n)) if segment_match(p, n) => {}
            _ => return false,
        }
    }
}

/// Matches one segment without backtracking into earlier stars: on a
/// mismatch, only the last star takes one more character. Never more than
/// `pattern.len() * name.len()` steps, without recursion.
fn segment_match(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut i, mut j) = (0, 0);
    // After the last star: where the pattern goes on, and where in `name`
    // the rest of the pattern is tried.
    let mut star = None;
    while j < n.len() {
        if p.get(i) == Some(&'*') {
            i += 1;
            star = Some((i, j));
        } else if p.get(i) == Some(&n[j]) {
            i += 1;
            j += 1;
        } else if let Some((after, from)) = star {
            i = after;
            j = from + 1;
            star = Some((after, j));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

/// Matches a pattern with `**` by following every way to match it at once,
/// which takes `pattern.len() * name.len()` steps, whatever they are.
fn deep_match(pattern: &str, name: &str) -> bool {
    enum Part {
        Char(char),
        Star,
        Stars,
    }
    let mut parts = Vec::new();
    for c in pattern.chars() {
        match (c, parts.last()) {
            ('*', Some(Part::Star | Part::Stars)) => {
                parts.pop();
                parts.push(Part::Stars);
            }
            ('*', _) => parts.push(Part::Star),
            (c, _) => parts.push(Part::Char(c)),
        }
    }
    // Whether the first `i` parts match what was read of the name. Stars
    // may match nothing.
    let mut ways = vec![false; parts.len() + 1];
    ways[0] = true;
    let skip_stars = |ways: &mut [bool]| {
        for (i, part) in parts.iter().enumerate() {
            ways[i + 1] |= ways[i] && !matches!(part, Part::Char(_));
        }
    };
    skip_stars(&mut ways);
    for c in name.chars() {
        let mut next = vec![false; parts.len() + 1];
        for (i, part) in parts.iter().enumerate().filter(|(i, _)| ways[*i]) {
            match part {
                Part::Char(p) => next[i + 1] |= *p == c,
                Part::Star => next[i] |= c != '/',
                Part::Stars => next[i] = true,
            }
        }
        skip_stars(&mut next);
        ways = next;
    }
    ways[parts.len()]
}

/// The rule for `branch`: an exact match, otherwise the longest matching
/// pattern, where `**` is as long as `*`, but comes after it.
pub fn rule_for<'a>(rules: &'a [BranchRule], branch: &str) -> Option<&'a BranchRule> {
    rules.iter().find(|r| r.pattern == branch).or_else(|| {
        let length = |r: &BranchRule| (r.pattern.replace("**", "*").len(), !r.pattern.contains("**"));
        rules.iter().filter(|r| r.matches(branch)).max_by_key(|r| length(r))
    })
}

fn validate_pattern(p: &str) -> Result<()> {
    let ok = !p.is_empty()
        && p.len() <= 200
        && !p.starts_with('/')
        && !p.ends_with('/')
        && !p.contains("//")
        && !p.contains("..")
        && !p.starts_with("refs/")
        && p.chars().all(|c| !c.is_control() && !" ~^:?[\\".contains(c));
    if !ok {
        return invalid("Enter a branch name like main, or a pattern like release/*.");
    }
    Ok(())
}

/// Whether a pull request may be merged under its base branch's rule, and
/// if not, why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeCheck {
    pub rule: Option<BranchRule>,
    /// Approvals that count.
    pub approvals: i64,
    /// Whose latest review requests changes, of those that count. That's in
    /// the way only where the rule asks for approvals.
    pub changes_requested: Vec<String>,
    /// The rule's required checks and their state on the head commit
    /// (`None`: not reported yet).
    pub checks: Vec<(String, Option<String>)>,
}

impl MergeCheck {
    pub fn required(&self) -> i64 {
        self.rule.as_ref().map_or(0, |r| r.required_approvals)
    }

    /// Why merging is blocked, if it is.
    pub fn blocked(&self) -> Option<String> {
        let failing: Vec<String> = self
            .checks
            .iter()
            .filter(|(_, state)| state.as_deref() != Some("success"))
            .map(|(context, state)| match state.as_deref() {
                Some("pending") => format!("{context} is pending"),
                Some(_) => format!("{context} failed"),
                None => format!("{context} hasn't reported"),
            })
            .collect();
        if !failing.is_empty() {
            return Some(format!("Required checks: {}.", failing.join(", ")));
        }
        let (need, have) = (self.required(), self.approvals);
        if need > 0 && !self.changes_requested.is_empty() {
            return Some(format!("{} requested changes.", self.changes_requested.join(", ")));
        }
        if have < need {
            let s = if need == 1 { "" } else { "s" };
            return Some(format!("{need} approving review{s} from people with write access required ({have} so far)."));
        }
        None
    }
}

impl Core {
    pub async fn branch_rules(&self, repo_id: i64) -> Result<Vec<BranchRule>> {
        Ok(sqlx::query_as(
            "SELECT id, pattern, require_pull, required_approvals, dismiss_stale, allow_force_push, required_checks,
                require_signed
             FROM branch_protections WHERE repo_id = ?1 ORDER BY pattern",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn branch_rule(&self, repo_id: i64, branch: &str) -> Result<Option<BranchRule>> {
        Ok(rule_for(&self.branch_rules(repo_id).await?, branch).cloned())
    }

    /// Creates a rule (`rule.id` 0) or updates rule `rule.id`.
    pub async fn save_branch_rule(&self, repo_id: i64, rule: &BranchRule) -> Result<()> {
        let pattern = rule.pattern.trim();
        validate_pattern(pattern)?;
        if !(0..=10).contains(&rule.required_approvals) {
            return invalid("Required approvals are 0–10.");
        }
        let checks = normalize_checks(&rule.required_checks)?;
        if rule.id == 0 && self.branch_rules(repo_id).await?.len() >= MAX_RULES {
            return invalid(format!("A repository can have at most {MAX_RULES} rules."));
        }
        let result = if rule.id == 0 {
            sqlx::query(
                "INSERT INTO branch_protections
                    (repo_id, pattern, require_pull, required_approvals, dismiss_stale, allow_force_push, created_at,
                     required_checks, require_signed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(repo_id)
            .bind(pattern)
            .bind(rule.require_pull)
            .bind(rule.required_approvals)
            .bind(rule.dismiss_stale)
            .bind(rule.allow_force_push)
            .bind(now())
            .bind(&checks)
            .bind(rule.require_signed)
            .execute(&self.db)
            .await
        } else {
            sqlx::query(
                "UPDATE branch_protections SET pattern = ?3, require_pull = ?4, required_approvals = ?5,
                    dismiss_stale = ?6, allow_force_push = ?7, required_checks = ?8, require_signed = ?9
                 WHERE repo_id = ?1 AND id = ?2",
            )
            .bind(repo_id)
            .bind(rule.id)
            .bind(pattern)
            .bind(rule.require_pull)
            .bind(rule.required_approvals)
            .bind(rule.dismiss_stale)
            .bind(rule.allow_force_push)
            .bind(&checks)
            .bind(rule.require_signed)
            .execute(&self.db)
            .await
        };
        match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                invalid(format!("There already is a rule for {pattern}."))
            }
            Err(e) => Err(e.into()),
            Ok(_) => {
                // Something may have waited for just that.
                self.auto_merge_soon(repo_id);
                Ok(())
            }
        }
    }

    pub async fn delete_branch_rule(&self, repo_id: i64, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM branch_protections WHERE repo_id = ?1 AND id = ?2")
            .bind(repo_id)
            .bind(id)
            .execute(&self.db)
            .await?;
        self.auto_merge_soon(repo_id);
        Ok(())
    }

    /// What a pull request needs before it may be merged. `head` is its
    /// current head commit (for discarding stale reviews).
    pub async fn merge_check(&self, repo: &Repo, issue: &Issue, pull: &PullRequest, head: Option<&str>) -> Result<MergeCheck> {
        let rule = self.branch_rule(repo.id, &pull.base_ref).await?;
        let reviews = self.review_states(repo, issue).await?;
        self.merge_check_with(repo, head, rule, &reviews, None).await
    }

    /// [`merge_check`](Self::merge_check) for who knows the rule and the
    /// [reviews](Self::review_states) already, and maybe the statuses.
    pub async fn merge_check_with(
        &self,
        repo: &Repo,
        head: Option<&str>,
        rule: Option<BranchRule>,
        reviews: &[ReviewState],
        preloaded_statuses: Option<&[crate::CommitStatus]>,
    ) -> Result<MergeCheck> {
        let dismiss_stale = rule.as_ref().is_some_and(|r| r.dismiss_stale);
        let required: Vec<String> = rule.as_ref().map(|r| r.checks().into_iter().map(str::to_owned).collect()).unwrap_or_default();
        let checks = if required.is_empty() {
            Vec::new()
        } else {
            let fetched;
            let statuses: &[crate::CommitStatus] = match preloaded_statuses {
                Some(s) => s,
                None => {
                    fetched = match head {
                        Some(head) => self.statuses(repo.id, head).await?,
                        None => Vec::new(),
                    };
                    &fetched
                }
            };
            required
                .into_iter()
                .map(|context| {
                    let state = statuses.iter().find(|s| s.context == context).map(|s| s.state.clone());
                    (context, state)
                })
                .collect()
        };
        let mut check = MergeCheck { rule, approvals: 0, changes_requested: Vec::new(), checks };
        for review in reviews.iter().filter(|r| r.counts && !(dismiss_stale && r.commit.as_deref() != head)) {
            match review.verdict {
                Verdict::Approved => check.approvals += 1,
                Verdict::ChangesRequested => check.changes_requested.push(review.by.clone()),
            }
        }
        Ok(check)
    }

    /// Whether keel itself (merging, applying suggestions, deleting a
    /// merged branch) may move `branch` of `repo_id` without a pull request
    /// (`via_pull` false), or delete it.
    pub async fn may_update_branch(&self, repo_id: i64, branch: &str, via_pull: bool, delete: bool) -> Result<bool> {
        let Some(rule) = self.branch_rule(repo_id, branch).await? else { return Ok(true) };
        Ok(if delete { may_delete(&rule) } else { via_pull || !rule.require_pull })
    }
}

impl Core {
    /// Why `branch` (requiring verified commits) can't get the commits
    /// from `base` to `head`, if it can't: the first ones that aren't
    /// verified.
    pub(crate) async fn unverified(&self, repo_id: i64, branch: &str, base: Oid, head: Oid) -> Result<Option<String>> {
        self.unverified_commits(repo_id, branch, head, move |_| Ok(vec![base])).await
    }

    /// Why `branch` can't be made at `head`, if a rule in `rules` asks for
    /// verified commits there and some aren't. Those on other branches that
    /// need them were checked when they got there.
    pub(crate) async fn unverified_branch(&self, repo_id: i64, branch: &str, head: Oid) -> Result<Option<String>> {
        let rules = self.branch_rules(repo_id).await?;
        if !rule_for(&rules, branch).is_some_and(|r| r.require_signed) {
            return Ok(None);
        }
        self.unverified_commits(repo_id, branch, head, move |g| verified_tips(g, &rules)).await
    }

    async fn unverified_commits(
        &self,
        repo_id: i64,
        branch: &str,
        head: Oid,
        checked: impl FnOnce(&GitRepo) -> keel_git::Result<Vec<Oid>> + Send + 'static,
    ) -> Result<Option<String>> {
        let ids = self.git(repo_id, move |g| g.commit_ids(&[head], &checked(g)?, MAX_VERIFY + 1)).await?;
        let found = self.verify_commits(repo_id, ids.clone()).await?;
        Ok(unverified_message(&format!("{branch} requires"), &ids, &found))
    }
}

/// The tips of the branches in `repo` that only have verified commits,
/// by `rules`.
pub(crate) fn verified_tips(repo: &GitRepo, rules: &[BranchRule]) -> keel_git::Result<Vec<Oid>> {
    let refs = repo.refs_snapshot()?;
    let branches = refs.iter().filter_map(|(name, tip)| Some((name.strip_prefix("refs/heads/")?, *tip)));
    let mut tips: Vec<Oid> =
        branches.filter(|(name, _)| rule_for(rules, name).is_some_and(|r| r.require_signed)).map(|(_, tip)| tip).collect();
    tips.sort();
    tips.dedup();
    Ok(tips)
}

/// Whether branches under `rule` may be deleted. Not when they need pull
/// requests, even if force pushes are allowed: deleting and pushing anew
/// would replace the branch without one.
fn may_delete(rule: &BranchRule) -> bool {
    rule.allow_force_push && !rule.require_pull
}

/// Why one ref update breaks `rules`, if it does. `fast_forward` tells
/// whether `old` is an ancestor of `new`. Without `new` it's a deletion,
/// whatever `old` says: that's for the client to claim.
pub(crate) fn check_update(
    rules: &[BranchRule],
    refname: &str,
    old: Option<Oid>,
    new: Option<Oid>,
    fast_forward: impl FnOnce() -> bool,
) -> Option<String> {
    let branch = refname.strip_prefix("refs/heads/")?;
    let rule = rule_for(rules, branch)?;
    match (old, new) {
        (_, None) if !may_delete(rule) => Some(format!("{branch} is protected and can't be deleted.")),
        // Creating a branch is fine.
        (_, None) | (None, Some(_)) => None,
        (Some(_), Some(_)) if rule.require_pull => {
            Some(format!("{branch} is protected: changes must be made through a pull request."))
        }
        (Some(_), Some(_)) if !rule.allow_force_push && !fast_forward() => {
            Some(format!("{branch} is protected and can't be force-pushed."))
        }
        _ => None,
    }
}

/// Why a branch can't get the commits `ids`, if some aren't verified.
/// `requires` begins the sentence, like "main requires".
pub(crate) fn unverified_message(requires: &str, ids: &[Oid], found: &HashMap<Oid, Verification>) -> Option<String> {
    if ids.len() > MAX_VERIFY {
        return Some(format!("{requires} verified commits, and that's more than {MAX_VERIFY} new ones to check."));
    }
    let bad: Vec<String> = ids
        .iter()
        .filter_map(|id| match found.get(id) {
            Some(v) if v.verified => None,
            Some(v) => Some(format!("{} ({})", &id.to_string()[..10], v.reason.replace('_', " "))),
            None => Some(format!("{} (unsigned)", &id.to_string()[..10])),
        })
        .collect();
    if bad.is_empty() {
        return None;
    }
    let more = if bad.len() > 5 { format!(" and {} more", bad.len() - 5) } else { String::new() };
    Some(format!(
        "{requires} verified commits; not verified: {}{more}.",
        bad.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
    ))
}

/// Head commit pinned for a pull request, as a string.
pub(crate) async fn pinned_head(core: &Core, repo_id: i64, number: i64) -> Result<Option<String>> {
    Ok(core
        .git(repo_id, move |g| Ok(g.ref_tip(&pull_ref(number))))
        .await?
        .map(|h| h.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Access;

    fn rule(pattern: &str, require_pull: bool, allow_force_push: bool) -> BranchRule {
        BranchRule {
            id: 1,
            pattern: pattern.into(),
            require_pull,
            required_approvals: 0,
            dismiss_stale: false,
            allow_force_push,
            required_checks: String::new(),
            require_signed: false,
        }
    }

    #[test]
    fn patterns() {
        assert!(glob_match("main", "main"));
        assert!(!glob_match("main", "mainline"));
        assert!(glob_match("release/*", "release/1.0"));
        assert!(!glob_match("release/*", "release/1.0/hotfix"));
        assert!(!glob_match("release/*", "releases/1"));
        assert!(glob_match("*", "anything"));
        assert!(!glob_match("*", "a/b"));
        assert!(glob_match("v*-stable", "v2-stable"));
        assert!(glob_match("*/*", "a/b"));
        assert!(glob_match("release/*", "release/v1-β"));
        assert!(glob_match("*", "β"));
        assert!(glob_match("*β*", "αβγ"));
        assert!(!glob_match("*-β", "α-βx"));
        assert!(glob_match("a*b*c", "aXbYbZc"));
        assert!(!glob_match("a*b*c", "aXbYbZ"));
        assert!(glob_match("**", ""));
        // `**` crosses slashes, `*` next to it doesn't.
        assert!(glob_match("**", "a") && glob_match("**", "a/b/c"));
        assert!(glob_match("release/**", "release/1") && glob_match("release/**", "release/1/hotfix"));
        assert!(!glob_match("release/**", "releases/1") && !glob_match("release/**", "release"));
        assert!(glob_match("**/fix", "a/b/fix") && !glob_match("**/fix", "a/b/fixes"));
        assert!(glob_match("**-v*", "a/b-v2") && !glob_match("**-v*", "a/b-v2/c"));
        assert!(glob_match("***", "a/b") && glob_match("a**b*c**", "aX/YbZcW/V"));
        assert!(!glob_match("*/*", "a"));
        let started = std::time::Instant::now();
        assert!(!glob_match(&("a*".repeat(50) + "b"), &"a".repeat(200)));
        assert!(!glob_match(&"*a".repeat(100), &"a".repeat(99)));
        assert!(!glob_match(&("**a*".repeat(40) + "b"), &"a/".repeat(200)));
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "{:?}", started.elapsed());

        let rules = [rule("*", false, true), rule("release/*", true, false), rule("main", true, false)];
        assert_eq!(rule_for(&rules, "main").unwrap().pattern, "main");
        assert_eq!(rule_for(&rules, "topic").unwrap().pattern, "*");
        assert_eq!(rule_for(&rules, "release/2").unwrap().pattern, "release/*");
        assert!(rule_for(&rules, "user/topic").is_none());
        let rules = [rule("**", true, false), rule("*", false, true), rule("release/**", true, true), rule("*/*", false, false)];
        assert_eq!(rule_for(&rules, "topic").unwrap().pattern, "*");
        assert_eq!(rule_for(&rules, "release/2").unwrap().pattern, "release/**");
        assert_eq!(rule_for(&rules, "user/topic").unwrap().pattern, "*/*");
        assert_eq!(rule_for(&rules, "a/b/c").unwrap().pattern, "**");

        assert!(validate_pattern("release/*").is_ok() && validate_pattern("**").is_ok());
        for bad in ["", "refs/heads/main", "a b", "a..b", "/x", "x/"] {
            assert!(validate_pattern(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn updates() {
        let (a, b) = (Oid::from_str(&"1".repeat(40)).ok(), Oid::from_str(&"2".repeat(40)).ok());
        let rules = [
            rule("main", true, false),
            rule("dev", false, false),
            rule("wild", false, true),
            rule("reviewed", true, true),
        ];
        let check = |r: &str, old, new, ff: bool| check_update(&rules, r, old, new, || ff);
        assert!(check("refs/heads/main", None, b, true).is_none(), "creating is fine");
        assert!(check("refs/heads/main", a, b, true).unwrap().contains("pull request"));
        assert!(check("refs/heads/main", a, None, true).unwrap().contains("deleted"));
        assert!(check("refs/heads/dev", a, b, true).is_none());
        assert!(check("refs/heads/dev", a, b, false).unwrap().contains("force"));
        assert!(check("refs/heads/wild", a, b, false).is_none());
        assert!(check("refs/heads/wild", a, None, false).is_none());
        assert!(check("refs/heads/other", a, None, false).is_none());
        // Deleting and pushing anew would skip the pull requests.
        assert!(check("refs/heads/reviewed", a, None, false).unwrap().contains("deleted"));
        assert!(check("refs/heads/reviewed", None, b, false).is_none(), "creating still is");
        assert!(check("refs/tags/main", a, None, false).is_none(), "tags aren't branches");
        // Deleting is deleting, also if the client says there's nothing.
        assert!(check("refs/heads/main", None, None, false).unwrap().contains("deleted"));
        assert!(check("refs/heads/reviewed", None, None, false).unwrap().contains("deleted"));
    }

    #[tokio::test]
    async fn rules_and_merge_checks() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let mut r = BranchRule { id: 0, required_approvals: 1, dismiss_stale: true, ..rule("main", true, false) };
        core.save_branch_rule(repo.id, &r).await.unwrap();
        assert!(core.save_branch_rule(repo.id, &r).await.is_err(), "duplicate");
        assert!(core.save_branch_rule(repo.id, &BranchRule { pattern: "refs/x".into(), ..r.clone() }).await.is_err());
        r.id = core.branch_rules(repo.id).await.unwrap()[0].id;
        assert!(!core.may_update_branch(repo.id, "main", false, false).await.unwrap());
        assert!(core.may_update_branch(repo.id, "main", true, false).await.unwrap());
        assert!(!core.may_update_branch(repo.id, "main", true, true).await.unwrap());
        assert!(core.may_update_branch(repo.id, "topic", false, true).await.unwrap());

        // A pull request (flagged directly; see reviews.rs).
        let issue = core.create_issue(repo.id, &ada, "Change", "").await.unwrap();
        sqlx::query("UPDATE issues SET is_pull = 1 WHERE id = ?1").bind(issue.id).execute(&core.db).await.unwrap();
        sqlx::query("INSERT INTO pull_requests (issue_id, base_ref, head_ref) VALUES (?1, 'main', 'topic')")
            .bind(issue.id)
            .execute(&core.db)
            .await
            .unwrap();
        let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        let review = |user, verdict, commit: &'static str| {
            let (core, issue) = (core.clone(), issue.clone());
            async move {
                let id = core.add_review(&issue, &user, verdict, "", None).await.unwrap();
                sqlx::query("UPDATE comments SET commit_id = ?2 WHERE id = ?1")
                    .bind(id)
                    .bind(commit)
                    .execute(&core.db)
                    .await
                    .unwrap();
            }
        };
        let check = core.merge_check(&repo, &issue, &pull, Some("c1")).await.unwrap();
        assert!(check.blocked().unwrap().contains("1 approving review"));
        review(eve.clone(), Verdict::Approved, "c1").await;
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some("c1")).await.unwrap().approvals, 0, "eve can't write");
        review(bob.clone(), Verdict::ChangesRequested, "c1").await;
        let check = core.merge_check(&repo, &issue, &pull, Some("c1")).await.unwrap();
        assert_eq!(check.blocked().unwrap(), "bob requested changes.");
        review(bob.clone(), Verdict::Approved, "c1").await;
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some("c1")).await.unwrap().blocked(), None);
        // An administrator can write everywhere, but not with an access
        // token that isn't for administering the site.
        core.set_site_admin(&eve, true).await.unwrap();
        let (_, token) = core.create_token(eve.id, "ci", true, false, false, None).await.unwrap();
        let (limited, _) = core.authenticate_token(&token).await.unwrap().unwrap();
        assert!(!limited.is_admin);
        review(limited, Verdict::ChangesRequested, "c1").await;
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some("c1")).await.unwrap().blocked(), None);
        let admin = core.user_by_id(eve.id).await.unwrap().unwrap();
        review(admin, Verdict::ChangesRequested, "c1").await;
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some("c1")).await.unwrap().blocked().unwrap(), "eve requested changes.");
        core.set_site_admin(&eve, false).await.unwrap();
        // A new push makes the approval stale, unless that's turned off.
        assert!(core.merge_check(&repo, &issue, &pull, Some("c2")).await.unwrap().blocked().is_some());
        core.save_branch_rule(repo.id, &BranchRule { dismiss_stale: false, ..r.clone() }).await.unwrap();
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some("c2")).await.unwrap().blocked(), None);

        // Required checks: on the head commit, all must succeed.
        let head = "c".repeat(40);
        let mut with_checks = BranchRule { required_approvals: 0, required_checks: "ci/build,\n lint, ci/build".into(), ..r.clone() };
        core.save_branch_rule(repo.id, &with_checks).await.unwrap();
        with_checks = core.branch_rules(repo.id).await.unwrap().remove(0);
        assert_eq!(with_checks.checks(), ["ci/build", "lint"]);
        let blocked = |c: MergeCheck| c.blocked().unwrap_or_default();
        let msg = blocked(core.merge_check(&repo, &issue, &pull, Some(&head)).await.unwrap());
        assert_eq!(msg, "Required checks: ci/build hasn't reported, lint hasn't reported.");
        core.set_status(&repo, &ada, &head, "failure", "ci/build", "", "").await.unwrap();
        core.set_status(&repo, &ada, &head, "pending", "lint", "", "").await.unwrap();
        let msg = blocked(core.merge_check(&repo, &issue, &pull, Some(&head)).await.unwrap());
        assert_eq!(msg, "Required checks: ci/build failed, lint is pending.");
        core.set_status(&repo, &ada, &head, "success", "ci/build", "", "").await.unwrap();
        core.set_status(&repo, &ada, &head, "success", "lint", "", "").await.unwrap();
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some(&head)).await.unwrap().blocked(), None);
        assert!(core.merge_check(&repo, &issue, &pull, Some(&"d".repeat(40))).await.unwrap().blocked().is_some(), "per commit");

        // Requested changes are in the way only where approvals are
        // asked for.
        review(bob.clone(), Verdict::ChangesRequested, "c3").await;
        let check = core.merge_check(&repo, &issue, &pull, Some(&head)).await.unwrap();
        assert_eq!((check.changes_requested.len(), check.blocked()), (0, None), "stale");
        core.save_branch_rule(repo.id, &BranchRule { required_checks: String::new(), dismiss_stale: false, ..with_checks }).await.unwrap();
        let check = core.merge_check(&repo, &issue, &pull, Some(&head)).await.unwrap();
        assert_eq!((check.changes_requested.as_slice(), check.blocked()), (&["bob".to_owned()][..], None));
        core.delete_branch_rule(repo.id, r.id).await.unwrap();
        assert!(core.may_update_branch(repo.id, "main", false, true).await.unwrap());
        assert_eq!(core.merge_check(&repo, &issue, &pull, Some(&head)).await.unwrap().blocked(), None);
    }
}
