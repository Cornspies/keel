//! The conversation of an issue or pull request: the part of it that a page
//! shows.
//!
//! There can be thousands of comments, of up to 64 KiB each. A page shows
//! the first and the newest, or those around one of them, and says how many
//! there are in between.

use std::collections::HashMap;

use serde_json::json;

use crate::issues::{comment_select, shown_text};
use crate::{Comment, Core, Result};

/// How many comments and events a page shows all of.
const WHOLE: i64 = 120;
/// Of a longer conversation: the first ones and the last.
const FIRST: i64 = 20;
const LAST: i64 = 80;
/// Around one of them: before it, and from it on.
const BEFORE: i64 = 10;
const FROM: i64 = 90;
/// Replies shown in a thread on a line of a diff, and those of them before
/// the one that was asked for.
const REPLIES: usize = 50;
const REPLIES_BEFORE: usize = 10;
/// And in all threads on a page.
const ALL_REPLIES: usize = 200;
/// No more text than this is read: the rest is left out.
const MAX_TEXT: i64 = 4 * 1024 * 1024;

/// Comments or events that aren't shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub count: i64,
    /// The one to ask for to see the nearest of them.
    pub show: i64,
}

/// An entry of a conversation: a comment, a review or an event.
#[derive(Clone, Debug)]
pub struct Entry {
    /// What isn't shown right before it.
    pub gap: Option<Gap>,
    pub comment: Comment,
    /// For a comment on a line of a diff: the replies, oldest first.
    pub replies: Vec<Comment>,
    /// Replies that aren't shown, before and after those.
    pub earlier: Option<Gap>,
    pub later: Option<Gap>,
}

#[derive(Clone, Debug)]
pub struct Timeline {
    /// Oldest first.
    pub entries: Vec<Entry>,
    /// What isn't shown after the last of them.
    pub gap: Option<Gap>,
}

/// Where a comment on a line of a diff was made. It starts a thread.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ThreadPlace {
    pub id: i64,
    pub path: Option<String>,
    pub side: Option<String>,
    pub line: Option<i64>,
    pub blob_id: Option<String>,
}

/// Which replies of a thread are shown: from, up to.
fn window(replies: &[i64], at: Option<i64>, max: usize) -> (usize, usize) {
    if replies.len() <= max {
        return (0, replies.len());
    }
    // The newest, unless another was asked for.
    let last = replies.len() - max;
    let from = match at.and_then(|at| replies.iter().position(|id| *id == at)) {
        Some(n) => n.saturating_sub(REPLIES_BEFORE.min(max / 2)).min(last),
        None => last,
    };
    (from, from + max)
}

impl Core {
    /// What a page shows of a conversation. `at` is a comment that must be
    /// among it, if it's there.
    pub async fn timeline(&self, issue_id: i64, at: Option<i64>) -> Result<Timeline> {
        let count = async |condition: &'static str, id: i64| -> Result<i64> {
            let (n,): (i64,) = sqlx::query_as(match condition {
                "all" => "SELECT COUNT(*) FROM comments WHERE issue_id = ?1 AND reply_to IS NULL AND ?2 = ?2",
                "before" => "SELECT COUNT(*) FROM comments WHERE issue_id = ?1 AND reply_to IS NULL AND id < ?2",
                _ => "SELECT COUNT(*) FROM comments WHERE issue_id = ?1 AND reply_to IS NULL AND id > ?2",
            })
            .bind(issue_id)
            .bind(id)
            .fetch_one(&self.db)
            .await?;
            Ok(n)
        };
        // Up to `limit` entries from `id` on, or before it.
        let entries = async |from: bool, id: i64, limit: i64| -> Result<Vec<i64>> {
            let ids: Vec<(i64,)> = sqlx::query_as(if from {
                "SELECT id FROM comments WHERE issue_id = ?1 AND reply_to IS NULL AND id >= ?2 ORDER BY id LIMIT ?3"
            } else {
                "SELECT id FROM comments WHERE issue_id = ?1 AND reply_to IS NULL AND id < ?2 ORDER BY id DESC LIMIT ?3"
            })
            .bind(issue_id)
            .bind(id)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;
            let mut ids: Vec<i64> = ids.into_iter().map(|(id,)| id).collect();
            if !from {
                ids.reverse();
            }
            Ok(ids)
        };

        let total = count("all", 0).await?;
        // The entry `at` is in: a reply's is the comment that began the thread.
        let around: Option<(i64,)> = match at.filter(|_| total > WHOLE) {
            Some(id) => {
                sqlx::query_as("SELECT COALESCE(reply_to, id) FROM comments WHERE issue_id = ?1 AND id = ?2")
                    .bind(issue_id)
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?
            }
            None => None,
        };
        // The entries shown, and what's missing before some and at the end.
        let mut shown;
        let mut gaps: HashMap<i64, Gap> = HashMap::new();
        let mut end = None;
        if total <= WHOLE {
            shown = entries(true, 0, WHOLE).await?;
        } else if let Some((id,)) = around {
            shown = entries(false, id, BEFORE).await?;
            shown.extend(entries(true, id, FROM).await?);
            if let (Some(&first), Some(&last)) = (shown.first(), shown.last()) {
                let before = count("before", first).await?;
                if before > 0 {
                    // Those are shown up to the first of these.
                    let show = entries(false, first, FROM).await?.first().copied().unwrap_or(first);
                    gaps.insert(first, Gap { count: before, show });
                }
                let after = count("after", last).await?;
                if after > 0
                    && let Some(&show) = entries(true, last + 1, 1).await?.first()
                {
                    end = Some(Gap { count: after, show });
                }
            }
        } else {
            shown = entries(true, 0, FIRST + 1).await?;
            // The first of those that aren't shown.
            let show = shown.pop();
            let last = entries(false, i64::MAX, LAST).await?;
            if let (Some(show), Some(&next)) = (show, last.first()) {
                gaps.insert(next, Gap { count: total - FIRST - LAST, show });
            }
            shown.extend(last.into_iter().filter(|id| show.is_none_or(|show| *id >= show)));
        }
        let entries = self
            .with_replies(issue_id, &shown, at)
            .await?
            .into_iter()
            .map(|mut entry| {
                entry.gap = gaps.remove(&entry.comment.id);
                entry
            })
            .collect();
        Ok(Timeline { entries, gap: end })
    }

    /// These comments, oldest first, with their replies. `at` is one to show
    /// for sure, among them or the replies.
    pub async fn with_replies(&self, issue_id: i64, ids: &[i64], at: Option<i64>) -> Result<Vec<Entry>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: i64,
            reply_to: Option<i64>,
            bytes: i64,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, reply_to, octet_length(body) AS bytes FROM comments
             WHERE issue_id = ?1 AND (id IN (SELECT value FROM json_each(?2)) OR reply_to IN (SELECT value FROM json_each(?2)))
             ORDER BY id",
        )
        .bind(issue_id)
        .bind(json!(ids).to_string())
        .fetch_all(&self.db)
        .await?;
        let mut firsts = Vec::new();
        let mut threads: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut bytes: HashMap<i64, i64> = HashMap::new();
        for row in &rows {
            bytes.insert(row.id, row.bytes);
            match row.reply_to {
                Some(first) => threads.entry(first).or_default().push(row.id),
                None => firsts.push(row.id),
            }
        }

        // Which replies are shown. The thread that was asked for comes first.
        let asked = |first: &i64| at.is_some_and(|at| *first == at || threads.get(first).is_some_and(|t| t.contains(&at)));
        let mut order = firsts.clone();
        order.sort_by_key(|id| !asked(id));
        let mut left = ALL_REPLIES;
        let mut windows: HashMap<i64, (usize, usize)> = HashMap::new();
        for first in &order {
            let Some(replies) = threads.get(first) else { continue };
            let (from, to) = window(replies, at, REPLIES.min(left));
            left -= to - from;
            windows.insert(*first, (from, to));
        }
        let replies_of = |first: &i64| match (threads.get(first), windows.get(first)) {
            (Some(replies), Some(&(from, to))) => &replies[from..to],
            _ => &[],
        };

        // Which texts are read: that one's, then those after it, or the
        // newest first.
        let mut wanted: Vec<i64> = order.iter().flat_map(|first| std::iter::once(first).chain(replies_of(first))).copied().collect();
        match at {
            Some(_) => wanted.sort_by_key(|id| Some(*id) != at),
            None => wanted.reverse(),
        }
        let mut room = MAX_TEXT;
        let with_text: Vec<i64> = wanted
            .iter()
            .copied()
            .filter(|id| {
                let bytes = bytes.get(id).copied().unwrap_or(0);
                let fits = bytes <= room;
                if fits {
                    room -= bytes;
                }
                fits || Some(*id) == at
            })
            .collect();
        let comments: Vec<Comment> = sqlx::query_as(concat!(
            comment_select!(
                "c.hunk",
                "CASE WHEN c.id IN (SELECT value FROM json_each(?2)) THEN ",
                shown_text!("c.body"),
                " ELSE '' END AS body, c.id NOT IN (SELECT value FROM json_each(?2)) AS text_left_out"
            ),
            "WHERE c.id IN (SELECT value FROM json_each(?1))"
        ))
        .bind(json!(wanted).to_string())
        .bind(json!(with_text).to_string())
        .fetch_all(&self.db)
        .await?;
        let mut comments: HashMap<i64, Comment> = comments.into_iter().map(|c| (c.id, c)).collect();

        let mut entries = Vec::with_capacity(firsts.len());
        for first in &firsts {
            let replies: Vec<Comment> = replies_of(first).iter().filter_map(|id| comments.remove(id)).collect();
            let Some(comment) = comments.remove(first) else { continue };
            let (mut earlier, mut later) = (None, None);
            if let (Some(all), Some(&(from, to))) = (threads.get(first), windows.get(first)) {
                if from > 0 {
                    let show = all[from.saturating_sub(REPLIES - REPLIES_BEFORE)];
                    earlier = Some(Gap { count: from as i64, show });
                }
                if to < all.len() {
                    later = Some(Gap { count: (all.len() - to) as i64, show: all[to] });
                }
            }
            entries.push(Entry { gap: None, comment, replies, earlier, later });
        }
        Ok(entries)
    }

    /// The comments on lines of a pull request's diff that began a thread,
    /// oldest first.
    pub async fn thread_places(&self, issue_id: i64) -> Result<Vec<ThreadPlace>> {
        Ok(sqlx::query_as(
            "SELECT id, path, side, line, blob_id FROM comments
             WHERE issue_id = ?1 AND kind = 'inline' AND reply_to IS NULL ORDER BY id",
        )
        .bind(issue_id)
        .fetch_all(&self.db)
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Issue, User};

    async fn issue(core: &Core) -> (User, Issue) {
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "Crash", "On start").await.unwrap();
        (ada, issue)
    }

    /// Adds `n` comments (or replies to one) of `text`; returns their ids.
    async fn add(core: &Core, issue: &Issue, n: i64, text: &str, to: Option<i64>) -> Vec<i64> {
        let ids: Vec<(i64,)> = sqlx::query_as(
            "WITH RECURSIVE n (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < ?2)
             INSERT INTO comments (issue_id, kind, body, created_at, updated_at, reply_to)
             SELECT ?1, IIF(?4 IS NULL, 'comment', 'inline'), ?3, 1, 1, ?4 FROM n RETURNING id",
        )
        .bind(issue.id)
        .bind(n)
        .bind(text)
        .bind(to)
        .fetch_all(&core.db)
        .await
        .unwrap();
        ids.into_iter().map(|(id,)| id).collect()
    }

    fn ids(t: &Timeline) -> Vec<i64> {
        t.entries.iter().map(|e| e.comment.id).collect()
    }

    #[tokio::test]
    async fn long_conversations_are_shown_in_parts() {
        let (core, _dir) = Core::for_tests().await;
        let (_, issue) = issue(&core).await;
        let mut all = add(&core, &issue, 120, "hello", None).await;
        let t = core.timeline(issue.id, Some(all[50])).await.unwrap();
        assert_eq!((ids(&t), t.gap), (all.clone(), None), "all of a short one, whatever was asked for");
        assert!(t.entries.iter().all(|e| e.gap.is_none() && e.comment.body == "hello"));

        all.extend(add(&core, &issue, 280, "hello", None).await);
        // The first and the newest.
        let t = core.timeline(issue.id, None).await.unwrap();
        assert_eq!(ids(&t), [&all[..20], &all[320..]].concat());
        assert_eq!((t.entries[20].gap, t.gap), (Some(Gap { count: 300, show: all[20] }), None));
        assert_eq!(t.entries.iter().filter(|e| e.gap.is_some()).count(), 1);
        // Around one of them.
        let t = core.timeline(issue.id, Some(all[200])).await.unwrap();
        assert_eq!(ids(&t), all[190..290]);
        assert_eq!(t.entries[0].gap, Some(Gap { count: 190, show: all[100] }));
        assert_eq!(t.gap, Some(Gap { count: 110, show: all[290] }));
        // One that isn't there (any more).
        assert_eq!(ids(&core.timeline(issue.id, Some(i64::MAX)).await.unwrap()).len(), 100);

        // Every comment can be reached from the first page, both ways.
        let mut seen: Vec<i64> = Vec::new();
        let mut next = Some(all[0]);
        while let Some(at) = next {
            let t = core.timeline(issue.id, Some(at)).await.unwrap();
            seen.extend(ids(&t).into_iter().filter(|id| !seen.contains(id)).collect::<Vec<_>>());
            next = t.gap.map(|g| g.show);
        }
        assert_eq!(seen, all);
        let mut next = all.last().copied();
        while let Some(at) = next {
            let t = core.timeline(issue.id, Some(at)).await.unwrap();
            seen.retain(|id| !ids(&t).contains(id));
            next = t.entries[0].gap.map(|g| g.show);
        }
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[tokio::test]
    async fn long_threads_too() {
        let (core, _dir) = Core::for_tests().await;
        let (_, issue) = issue(&core).await;
        let firsts = add(&core, &issue, 6, "a line", None).await;
        let replies = add(&core, &issue, 70, "a reply", Some(firsts[1])).await;
        let entry = |t: &Timeline, first: i64| t.entries.iter().find(|e| e.comment.id == first).unwrap().clone();
        let shown = |e: &Entry| e.replies.iter().map(|c| c.id).collect::<Vec<_>>();

        let t = core.timeline(issue.id, None).await.unwrap();
        assert_eq!(ids(&t), firsts, "replies are no entries of their own");
        let e = entry(&t, firsts[1]);
        assert_eq!((shown(&e), e.later), (replies[20..].to_vec(), None));
        assert_eq!(e.earlier, Some(Gap { count: 20, show: replies[0] }));
        let e = entry(&core.timeline(issue.id, Some(replies[12])).await.unwrap(), firsts[1]);
        assert_eq!(shown(&e), replies[2..52]);
        assert_eq!((e.earlier, e.later), (Some(Gap { count: 2, show: replies[0] }), Some(Gap { count: 18, show: replies[52] })));

        // Many long threads: some are only shown with how many replies they
        // have, but the one asked for is.
        let mut last = Vec::new();
        for first in &firsts[2..] {
            last = add(&core, &issue, 60, "a reply", Some(*first)).await;
        }
        let t = core.timeline(issue.id, None).await.unwrap();
        assert_eq!(t.entries.iter().map(|e| e.replies.len()).collect::<Vec<_>>(), [0, 50, 50, 50, 50, 0]);
        assert_eq!(entry(&t, firsts[5]).earlier.map(|g| g.count), Some(60));
        let t = core.timeline(issue.id, Some(last[59])).await.unwrap();
        assert_eq!(shown(&entry(&t, firsts[5])).last(), Some(&last[59]));
        assert_eq!(core.with_replies(issue.id, &firsts[..2], None).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn long_texts_are_left_out() {
        let (core, _dir) = Core::for_tests().await;
        let (ada, issue) = issue(&core).await;
        let long = "x".repeat(65_536);
        let all = add(&core, &issue, 100, &long, None).await;
        let left_out = |t: &Timeline| t.entries.iter().filter(|e| e.comment.text_left_out).map(|e| e.comment.id).collect::<Vec<_>>();
        let t = core.timeline(issue.id, None).await.unwrap();
        assert_eq!((t.entries.len(), left_out(&t)), (100, all[..36].to_vec()), "the newest 4 MiB are read");
        assert!(t.entries[..36].iter().all(|e| e.comment.body.is_empty()));
        // Any of them can be asked for.
        let t = core.timeline(issue.id, Some(all[7])).await.unwrap();
        assert!(t.entries[7].comment.body == long && !left_out(&t).contains(&all[7]));

        // An import could bring anything.
        let huge = add(&core, &issue, 1, &"é".repeat(5_000_000), None).await[0];
        let c = core.comment(issue.id, huge).await.unwrap().unwrap();
        assert!(c.body.len() < 140_000 && c.body.ends_with("é\n\n*(The rest is too long to show.)*"), "{}", c.body.len());
        // Whatever fits on GitHub is shown whole.
        let most = add(&core, &issue, 1, &"𝕏".repeat(65_536), None).await[0];
        assert_eq!(core.comment(issue.id, most).await.unwrap().unwrap().body.chars().count(), 65_536);

        // There's a last one: later for people with write access, whom
        // others can't keep from writing.
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let fill = async || {
            add(&core, &issue, 2_500, "x", None).await;
            crate::issues::touch(&mut core.db.acquire().await.unwrap(), issue.id).await.unwrap();
            core.issue(issue.repo_id, issue.number).await.unwrap().unwrap()
        };
        let full = fill().await;
        let refused = core.add_comment(&full, &bob, "One more").await;
        assert!(matches!(&refused, Err(crate::Error::Invalid(why)) if why.contains("2500 comments")), "{refused:?}");
        core.add_comment(&full, &ada, "One more").await.unwrap();
        let refused = core.add_comment(&fill().await, &ada, "One more").await;
        assert!(matches!(&refused, Err(crate::Error::Invalid(why)) if why.contains("5000 comments")), "{refused:?}");
        core.set_issue_open(&issue, &ada, false).await.unwrap();
    }
}
