-- no-transaction
-- Who changed what somebody else wrote, reviews that somebody dismissed, and
-- entries in the conversation for these and for changed titles. Can run
-- again if it was interrupted.
PRAGMA foreign_keys = OFF;
BEGIN;

CREATE TABLE comments_new (
    -- Never given out again (see 0031): links in mail name it.
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    issue_id        INTEGER NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
    author_id       INTEGER REFERENCES users (id) ON DELETE SET NULL,
    -- New here: renamed (`body` has both titles), comment_deleted (whose it
    -- was) and review_dismissed (whose).
    kind            TEXT    NOT NULL DEFAULT 'comment' CONSTRAINT known_kind CHECK (kind IN (
                        'comment', 'inline', 'approved', 'changes_requested',
                        'closed', 'reopened', 'merged', 'renamed',
                        'pushed', 'force_pushed',
                        'labeled', 'unlabeled', 'assigned', 'unassigned',
                        'review_requested', 'review_request_removed', 'review_dismissed',
                        'milestoned', 'demilestoned',
                        'ready_for_review', 'converted_to_draft',
                        'auto_merge_enabled', 'auto_merge_disabled',
                        'comment_deleted',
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
    original_author TEXT,
    -- See 0036.
    limited         INTEGER NOT NULL DEFAULT 0,
    -- The account that changed the text last, also if it was deleted since.
    -- NULL if nobody did, or if it was before this column (then `updated_at`
    -- is later than `created_at`).
    edited_by       INTEGER,
    -- Since when a review doesn't count any more.
    dismissed_at    INTEGER
);
INSERT INTO comments_new (id, issue_id, author_id, kind, body, created_at, updated_at,
        path, side, line, commit_id, blob_id, hunk, reply_to, original_author, limited)
    SELECT id, issue_id, author_id, kind, body, created_at, updated_at,
        path, side, line, commit_id, blob_id, hunk, reply_to, original_author, limited
    FROM comments;
-- Ids that were given out stay taken, also those of comments deleted since.
DELETE FROM sqlite_sequence WHERE name = 'comments_new';
INSERT INTO sqlite_sequence (name, seq) SELECT 'comments_new', seq FROM sqlite_sequence WHERE name = 'comments';
DROP TABLE comments;
ALTER TABLE comments_new RENAME TO comments;
CREATE INDEX comments_by_issue ON comments (issue_id, id);
CREATE INDEX comments_entries ON comments (issue_id, id, reply_to) WHERE reply_to IS NULL;
CREATE INDEX comments_replies ON comments (reply_to) WHERE reply_to IS NOT NULL;
CREATE INDEX comments_author ON comments (author_id, issue_id) WHERE author_id IS NOT NULL;

COMMIT;
PRAGMA foreign_keys = ON;
