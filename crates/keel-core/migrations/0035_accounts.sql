-- When somebody last showed that they are the account's owner: with the
-- password (and a code), or at the single sign-on provider. Changes that
-- give access to others need that to be recent.
ALTER TABLE sessions ADD COLUMN confirmed_at INTEGER;
-- From the first step of signing in, for the session after the second.
ALTER TABLE login_challenges ADD COLUMN confirmed_at INTEGER;

-- Links that were used, or don't work any more, stay for a day: they still
-- count for how many mails an account or a mailbox gets. `mailbox` is where
-- the mail probably arrived (`ada+keel@` is `ada@`), if it was to an address
-- that nobody had shown to be theirs.
ALTER TABLE email_tokens ADD COLUMN used_at INTEGER;
ALTER TABLE email_tokens ADD COLUMN mailbox TEXT NOT NULL DEFAULT '';
CREATE INDEX email_tokens_mailbox ON email_tokens (mailbox, created_at);
CREATE INDEX email_tokens_created ON email_tokens (created_at);

-- Who caused a notification email: when their account is disabled, those
-- still waiting aren't sent.
ALTER TABLE mail_outbox ADD COLUMN actor_id INTEGER REFERENCES users (id) ON DELETE CASCADE;
CREATE INDEX mail_outbox_actor ON mail_outbox (actor_id) WHERE actor_id IS NOT NULL;

-- Who created an organization: that's whose limit it counts for, whoever
-- owns it now.
ALTER TABLE users ADD COLUMN creator_id INTEGER REFERENCES users (id) ON DELETE SET NULL;
UPDATE users SET creator_id =
    (SELECT m.user_id FROM org_members m WHERE m.org_id = users.id AND m.role = 'owner' ORDER BY m.created_at, m.user_id LIMIT 1)
WHERE kind = 'org';
CREATE INDEX users_creator ON users (creator_id) WHERE creator_id IS NOT NULL;

-- Names of keys had no limit.
UPDATE ssh_keys SET name = substr(name, 1, 100) WHERE length(name) > 100;
