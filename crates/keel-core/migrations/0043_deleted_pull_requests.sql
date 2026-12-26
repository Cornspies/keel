-- Pull requests that were deleted. Their rows and all that hung on them are
-- gone; this stays for as long as the repository does. Their numbers aren't
-- given out again, and their addresses say what became of them.
--
-- git deletes their commits some weeks later, unless something else has
-- them. Until then they count towards the same storage as before: otherwise
-- anybody could fill somebody else's by opening pull requests, closing and
-- deleting them. (Not always all of it: files that git had stored as a
-- difference to one of the repository are stored in full once nothing refers
-- to them, as after a forced push. What that adds counts for the
-- repository's owner until they're gone.)
CREATE TABLE deleted_pulls (
    repo_id     INTEGER NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    -- Negative for commits that no pull request has: it couldn't be opened
    -- after all when they were copied, or others took their place. It's here
    -- until they're gone, only for what they count.
    number      INTEGER NOT NULL,
    deleted_at  INTEGER NOT NULL,
    -- The newest of its commits, until that's gone and nothing is left to
    -- do. Then this and the next one are NULL.
    head_commit TEXT,
    -- From `pull_copies`: whom its commits count towards, and how much. 0 if
    -- they were the repository's own, or are gone.
    user_id     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    bytes       INTEGER NOT NULL,
    PRIMARY KEY (repo_id, number)
) WITHOUT ROWID;
-- For adding up what an account stores, and for deleting it.
CREATE INDEX deleted_pulls_user ON deleted_pulls (user_id) WHERE user_id IS NOT NULL;
