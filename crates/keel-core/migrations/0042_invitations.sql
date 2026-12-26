-- Whoever is added to an organization or a repository is invited first, and
-- is in once they accept. (org_members and collaborators have who is in.)
CREATE TABLE invitations (
    -- Never given out again, as forms name it (see 0031).
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    -- What to: one of these, or neither once it's deleted.
    org_id      INTEGER REFERENCES users (id) ON DELETE SET NULL,
    repo_id     INTEGER REFERENCES repositories (id) ON DELETE SET NULL,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- As in org_members or collaborators.
    role        TEXT    NOT NULL,
    -- Whoever invited them last. It works while they may invite.
    inviter_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- By whoever was invited.
    declined    INTEGER NOT NULL DEFAULT 0,
    -- By whoever may invite, or as they were removed.
    withdrawn   INTEGER NOT NULL DEFAULT 0,
    -- When they were invited, or declined. The row works for 30 days from
    -- then on, and it stays that long in any case: it's what keeps somebody
    -- from being invited over and over.
    since       INTEGER NOT NULL,
    UNIQUE (org_id, user_id),
    UNIQUE (repo_id, user_id),
    CHECK (org_id IS NULL OR (repo_id IS NULL AND role IN ('member', 'owner'))),
    CHECK (repo_id IS NULL OR role IN ('read', 'write', 'admin'))
);
CREATE INDEX invitations_user ON invitations (user_id);
CREATE INDEX invitations_inviter ON invitations (inviter_id);

-- The invitation that a mail is about: it isn't sent once that ended, which
-- is looked up before each mail that's sent.
ALTER TABLE mail_outbox ADD COLUMN invitation_id INTEGER;
CREATE INDEX mail_outbox_invitation ON mail_outbox (next_attempt_at)
    WHERE status = 'pending' AND invitation_id IS NOT NULL;
