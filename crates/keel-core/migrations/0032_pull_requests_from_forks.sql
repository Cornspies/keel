-- no-transaction
-- Whom the commits of pull requests from forks count towards, an entry in
-- the conversation for new commits, and shorter excerpts in comments on
-- lines. Can run again if it was interrupted.
PRAGMA foreign_keys = OFF;
BEGIN;

-- The commits of a pull request from a fork are copied into the repository
-- it's for. Until it's merged they count towards the storage of whoever
-- opened it: the repository's owner can neither refuse nor remove them.
CREATE TABLE IF NOT EXISTS pull_copies (
    issue_id  INTEGER PRIMARY KEY REFERENCES issues (id) ON DELETE CASCADE,
    repo_id   INTEGER NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    -- NULL if the account was deleted: then they count towards nobody's.
    user_id   INTEGER REFERENCES users (id) ON DELETE SET NULL,
    bytes     INTEGER NOT NULL,
    -- When the last of them were copied. Commits that were replaced since
    -- (by a force push) are kept for two weeks, and count that long; after
    -- that it's measured what is left, and this is NULL. 0: not measured
    -- yet, being from before this table.
    copied_at INTEGER
);
CREATE INDEX IF NOT EXISTS pull_copies_repo ON pull_copies (repo_id);
CREATE INDEX IF NOT EXISTS pull_copies_user ON pull_copies (user_id) WHERE user_id IS NOT NULL;
INSERT OR IGNORE INTO pull_copies (issue_id, repo_id, user_id, bytes, copied_at)
    SELECT i.id, i.repo_id, i.author_id, 0, 0
    FROM pull_requests p JOIN issues i ON i.id = p.issue_id
    WHERE i.state != 'merged' AND p.head_repo_id IS NOT i.repo_id;

CREATE TABLE comments_new (
    -- Never given out again (see 0031): links in mail name it.
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    issue_id        INTEGER NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
    author_id       INTEGER REFERENCES users (id) ON DELETE SET NULL,
    -- See 0021 and 0023; new here: pushed and force_pushed, new commits in
    -- a pull request (`commit_id` is the newest).
    kind            TEXT    NOT NULL DEFAULT 'comment' CHECK (kind IN (
                        'comment', 'inline', 'approved', 'changes_requested',
                        'closed', 'reopened', 'merged',
                        'pushed', 'force_pushed',
                        'labeled', 'unlabeled', 'assigned', 'unassigned',
                        'review_requested', 'review_request_removed',
                        'milestoned', 'demilestoned',
                        'ready_for_review', 'converted_to_draft',
                        'auto_merge_enabled', 'auto_merge_disabled',
                        'added_to_project', 'moved_columns_in_project', 'removed_from_project')),
    body            TEXT    NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    path            TEXT,
    side            TEXT    CHECK (side IN ('old', 'new')),
    line            INTEGER,
    commit_id       TEXT,
    blob_id         TEXT,
    -- Only of the first comment of a thread.
    hunk            TEXT,
    reply_to        INTEGER REFERENCES comments (id) ON DELETE CASCADE,
    original_author TEXT
);
INSERT INTO comments_new (id, issue_id, author_id, kind, body, created_at, updated_at,
        path, side, line, commit_id, blob_id, hunk, reply_to, original_author)
    SELECT id, issue_id, author_id, kind, body, created_at, updated_at,
        path, side, line, commit_id, blob_id, CASE WHEN reply_to IS NULL THEN hunk END, reply_to, original_author
    FROM comments;
DROP TABLE comments;
ALTER TABLE comments_new RENAME TO comments;
CREATE INDEX comments_by_issue ON comments (issue_id, id);
CREATE INDEX comments_replies ON comments (reply_to) WHERE reply_to IS NOT NULL;
CREATE INDEX comments_author ON comments (author_id, issue_id) WHERE author_id IS NOT NULL;

-- Excerpts can have lines of several megabytes. They are now stored as
-- `short_hunk` (reviews.rs) leaves them.
WITH RECURSIVE
    long (id, hunk) AS (SELECT id, hunk || char(10) FROM comments WHERE length(hunk) > 500),
    lines (id, n, line, rest) AS (
        SELECT id, 1, substr(hunk, 1, instr(hunk, char(10)) - 1), substr(hunk, instr(hunk, char(10)) + 1) FROM long
        UNION ALL
        SELECT id, n + 1, substr(rest, 1, instr(rest, char(10)) - 1), substr(rest, instr(rest, char(10)) + 1)
        FROM lines WHERE rest != ''
    ),
    short (id, hunk) AS (
        SELECT id, group_concat(CASE WHEN length(line) > 500 THEN substr(line, 1, 500) || '…' ELSE line END,
            char(10) ORDER BY n)
        FROM lines GROUP BY id
    )
UPDATE comments SET hunk = short.hunk FROM short WHERE short.id = comments.id;

COMMIT;
PRAGMA foreign_keys = ON;
