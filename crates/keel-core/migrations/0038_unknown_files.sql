-- Large files (Git LFS) that are stored though no repository has them, and
-- since when. They're only deleted after a while: perhaps keel was started
-- with another database than the one they're from.
CREATE TABLE lfs_unknown (
    oid   TEXT PRIMARY KEY,
    since INTEGER NOT NULL
) WITHOUT ROWID;
