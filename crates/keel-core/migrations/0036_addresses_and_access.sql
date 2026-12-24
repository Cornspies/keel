-- Whether commits that somebody makes here carry their address. New
-- accounts get one that only stands for them instead; those from before
-- keep what they had.
ALTER TABLE users ADD COLUMN show_email INTEGER NOT NULL DEFAULT 0;
UPDATE users SET show_email = 1 WHERE kind = 'user';

-- When there's no point in sending a mail any more, as the link in it has
-- expired: while the mail server takes none, it's tried for days.
ALTER TABLE mail_outbox ADD COLUMN expires_at INTEGER;

-- A review that an administrator wrote with an access token that isn't for
-- administering the site: it counts for as much as anybody else's.
ALTER TABLE comments ADD COLUMN limited INTEGER NOT NULL DEFAULT 0;

-- What people wrote in comments isn't copied into the activity feed any
-- more, where it stayed when they edited or deleted them.
UPDATE events SET data = json_remove(data, '$.excerpt') WHERE kind = 'comment';
