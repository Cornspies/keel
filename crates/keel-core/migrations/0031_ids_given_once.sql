-- no-transaction
-- The id of something deleted is never given to anything else.
--
-- Without AUTOINCREMENT, SQLite gives the highest id out again once its row
-- is deleted. But ids are kept outside the database: files are named after
-- them, and work that takes a while (sending mail and webhooks, mirrors,
-- imports, uploads, merges) goes by the id it started with. It would go on
-- with whatever was given the id meanwhile, which can be somebody else's.
--
-- SQLite can only add AUTOINCREMENT by building the table anew, with foreign
-- key enforcement off meanwhile (see 0004). The columns stay as they are.
PRAGMA foreign_keys = OFF;
BEGIN;

CREATE TABLE users_new (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    username            TEXT    NOT NULL UNIQUE COLLATE NOCASE,
    -- NULL for organizations.
    email               TEXT    UNIQUE COLLATE NOCASE,
    -- Empty for organizations, which can't sign in.
    password_hash       TEXT    NOT NULL DEFAULT '',
    is_admin            INTEGER NOT NULL DEFAULT 0,
    kind                TEXT    NOT NULL DEFAULT 'user' CHECK (kind IN ('user', 'org')),
    created_at          INTEGER NOT NULL,
    email_verified_at   INTEGER,
    email_notifications TEXT    NOT NULL DEFAULT 'participating'
                            CHECK (email_notifications IN ('all', 'participating', 'off')),
    disabled_at         INTEGER,
    totp_secret         TEXT,
    totp_pending        TEXT,
    totp_last_step      INTEGER NOT NULL DEFAULT 0,
    avatar_type         TEXT,
    avatar_version      INTEGER NOT NULL DEFAULT 0,
    theme               TEXT    NOT NULL DEFAULT 'auto' CHECK (theme IN ('auto', 'light', 'dark')),
    full_name           TEXT    NOT NULL DEFAULT '',
    bio                 TEXT    NOT NULL DEFAULT '',
    location            TEXT    NOT NULL DEFAULT '',
    website             TEXT    NOT NULL DEFAULT ''
);
INSERT INTO users_new (id, username, email, password_hash, is_admin, kind, created_at, email_verified_at,
        email_notifications, disabled_at, totp_secret, totp_pending, totp_last_step, avatar_type, avatar_version,
        theme, full_name, bio, location, website)
    SELECT id, username, email, password_hash, is_admin, kind, created_at, email_verified_at,
        email_notifications, disabled_at, totp_secret, totp_pending, totp_last_step, avatar_type, avatar_version,
        theme, full_name, bio, location, website
    FROM users;
DROP TABLE users;
ALTER TABLE users_new RENAME TO users;

-- They name the table; made again below.
DROP TRIGGER IF EXISTS stars_added;
DROP TRIGGER IF EXISTS stars_removed;
CREATE TABLE repositories_new (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name        TEXT    NOT NULL COLLATE NOCASE,
    description TEXT    NOT NULL DEFAULT '',
    is_private  INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    -- Bumped on every push.
    updated_at  INTEGER NOT NULL,
    forked_from INTEGER REFERENCES repositories (id) ON DELETE SET NULL,
    star_count  INTEGER NOT NULL DEFAULT 0,
    is_template INTEGER NOT NULL DEFAULT 0,
    template_id INTEGER REFERENCES repositories (id) ON DELETE SET NULL,
    -- Archived repositories are read-only.
    archived_at INTEGER,
    -- See 0024.
    disk_bytes  INTEGER NOT NULL DEFAULT 0,
    UNIQUE (owner_id, name)
);
INSERT INTO repositories_new (id, owner_id, name, description, is_private, created_at, updated_at, forked_from,
        star_count, is_template, template_id, archived_at, disk_bytes)
    SELECT id, owner_id, name, description, is_private, created_at, updated_at, forked_from,
        star_count, is_template, template_id, archived_at, disk_bytes
    FROM repositories;
DROP TABLE repositories;
ALTER TABLE repositories_new RENAME TO repositories;
CREATE INDEX repositories_updated ON repositories (is_private, updated_at DESC);
CREATE INDEX repositories_forks ON repositories (forked_from);
CREATE INDEX repos_template ON repositories (template_id) WHERE template_id IS NOT NULL;
CREATE INDEX repos_public_stars ON repositories (is_private, star_count DESC, updated_at DESC);
CREATE INDEX repos_public_created ON repositories (is_private, created_at DESC);
CREATE TRIGGER stars_added AFTER INSERT ON stars BEGIN
    UPDATE repositories SET star_count = star_count + 1 WHERE id = NEW.repo_id;
END;
CREATE TRIGGER stars_removed AFTER DELETE ON stars BEGIN
    UPDATE repositories SET star_count = star_count - 1 WHERE id = OLD.repo_id;
END;

CREATE TABLE ssh_keys_new (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    -- "SHA256:<base64>" as printed by `ssh-keygen -l`.
    fingerprint  TEXT    NOT NULL UNIQUE,
    public_key   TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER
);
INSERT INTO ssh_keys_new (id, user_id, name, fingerprint, public_key, created_at, last_used_at)
    SELECT id, user_id, name, fingerprint, public_key, created_at, last_used_at FROM ssh_keys;
DROP TABLE ssh_keys;
ALTER TABLE ssh_keys_new RENAME TO ssh_keys;
CREATE INDEX ssh_keys_user ON ssh_keys (user_id);

CREATE TABLE deploy_keys_new (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id      INTEGER NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    title        TEXT    NOT NULL,
    fingerprint  TEXT    NOT NULL UNIQUE,
    public_key   TEXT    NOT NULL,
    can_write    INTEGER NOT NULL DEFAULT 0,
    creator_id   INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER
);
INSERT INTO deploy_keys_new (id, repo_id, title, fingerprint, public_key, can_write, creator_id, created_at, last_used_at)
    SELECT id, repo_id, title, fingerprint, public_key, can_write, creator_id, created_at, last_used_at FROM deploy_keys;
DROP TABLE deploy_keys;
ALTER TABLE deploy_keys_new RENAME TO deploy_keys;
CREATE INDEX deploy_keys_repo ON deploy_keys (repo_id);
CREATE INDEX deploy_keys_creator ON deploy_keys (creator_id) WHERE creator_id IS NOT NULL;

CREATE TABLE access_tokens_new (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    -- SHA-256 of the token; the token itself is shown once and never stored.
    token_hash   BLOB    NOT NULL UNIQUE,
    -- Last characters of the token, to tell tokens apart in the UI.
    hint         TEXT    NOT NULL,
    can_write    INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    expires_at   INTEGER,
    -- See 0025 and 0029.
    site_admin   INTEGER NOT NULL DEFAULT 0,
    manage_keys  INTEGER NOT NULL DEFAULT 0
);
INSERT INTO access_tokens_new (id, user_id, name, token_hash, hint, can_write, created_at, last_used_at, expires_at,
        site_admin, manage_keys)
    SELECT id, user_id, name, token_hash, hint, can_write, created_at, last_used_at, expires_at,
        site_admin, manage_keys
    FROM access_tokens;
DROP TABLE access_tokens;
ALTER TABLE access_tokens_new RENAME TO access_tokens;
CREATE INDEX access_tokens_user ON access_tokens (user_id);

CREATE TABLE issues_new (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id         INTEGER NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    number          INTEGER NOT NULL,
    author_id       INTEGER REFERENCES users (id) ON DELETE SET NULL,
    title           TEXT    NOT NULL,
    body            TEXT    NOT NULL DEFAULT '',
    is_pull         INTEGER NOT NULL DEFAULT 0,
    -- 'merged' only for pull requests.
    state           TEXT    NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'closed', 'merged')),
    comment_count   INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    closed_at       INTEGER,
    milestone_id    INTEGER REFERENCES milestones (id) ON DELETE SET NULL,
    -- See 0020.
    original_author TEXT,
    UNIQUE (repo_id, number)
);
INSERT INTO issues_new (id, repo_id, number, author_id, title, body, is_pull, state, comment_count, created_at,
        updated_at, closed_at, milestone_id, original_author)
    SELECT id, repo_id, number, author_id, title, body, is_pull, state, comment_count, created_at,
        updated_at, closed_at, milestone_id, original_author
    FROM issues;
DROP TABLE issues;
ALTER TABLE issues_new RENAME TO issues;
CREATE INDEX issues_by_state ON issues (repo_id, is_pull, state, number DESC);
CREATE INDEX issues_milestone ON issues (milestone_id) WHERE milestone_id IS NOT NULL;
CREATE INDEX issues_author ON issues (author_id) WHERE author_id IS NOT NULL;
CREATE INDEX issues_global_state ON issues (state, is_pull, created_at DESC);

CREATE TABLE webhooks_new (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    -- Exactly one of these: a repository's hook, or an organization's,
    -- which gets the events of all its repositories.
    repo_id     INTEGER REFERENCES repositories (id) ON DELETE CASCADE,
    org_id      INTEGER REFERENCES users (id) ON DELETE CASCADE,
    url         TEXT    NOT NULL,
    secret      TEXT    NOT NULL DEFAULT '',
    events      TEXT    NOT NULL DEFAULT 'push',
    active      INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL,
    CHECK ((repo_id IS NULL) != (org_id IS NULL))
);
INSERT INTO webhooks_new (id, repo_id, org_id, url, secret, events, active, created_at)
    SELECT id, repo_id, org_id, url, secret, events, active, created_at FROM webhooks;
DROP TABLE webhooks;
ALTER TABLE webhooks_new RENAME TO webhooks;
CREATE INDEX webhooks_repo ON webhooks (repo_id);
CREATE INDEX webhooks_org ON webhooks (org_id);

CREATE TABLE webhook_deliveries_new (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    hook_id         INTEGER NOT NULL REFERENCES webhooks (id) ON DELETE CASCADE,
    guid            TEXT    NOT NULL,
    event           TEXT    NOT NULL,
    action          TEXT    NOT NULL DEFAULT '',
    payload         TEXT    NOT NULL,
    -- pending (queued or waiting to retry), ok or failed (gave up).
    status          TEXT    NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'ok', 'failed')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    response_status INTEGER,
    response_body   TEXT,
    error           TEXT,
    duration_ms     INTEGER,
    created_at      INTEGER NOT NULL,
    delivered_at    INTEGER
);
INSERT INTO webhook_deliveries_new (id, hook_id, guid, event, action, payload, status, attempts, next_attempt_at,
        response_status, response_body, error, duration_ms, created_at, delivered_at)
    SELECT id, hook_id, guid, event, action, payload, status, attempts, next_attempt_at,
        response_status, response_body, error, duration_ms, created_at, delivered_at
    FROM webhook_deliveries;
DROP TABLE webhook_deliveries;
ALTER TABLE webhook_deliveries_new RENAME TO webhook_deliveries;
CREATE INDEX webhook_deliveries_hook ON webhook_deliveries (hook_id, id DESC);
CREATE INDEX webhook_deliveries_due ON webhook_deliveries (next_attempt_at) WHERE status = 'pending';

CREATE TABLE mail_outbox_new (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    to_addr         TEXT    NOT NULL,
    subject         TEXT    NOT NULL,
    body            TEXT    NOT NULL,
    -- Message-ID of the conversation this belongs to (an issue), so mail
    -- clients thread the messages; NULL for one-off mail.
    thread          TEXT,
    status          TEXT    NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent', 'failed')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    error           TEXT,
    created_at      INTEGER NOT NULL,
    sent_at         INTEGER,
    -- See 0030.
    priority        INTEGER NOT NULL DEFAULT 0,
    user_id         INTEGER REFERENCES users (id) ON DELETE CASCADE,
    repo_id         INTEGER REFERENCES repositories (id) ON DELETE CASCADE
);
INSERT INTO mail_outbox_new (id, to_addr, subject, body, thread, status, attempts, next_attempt_at, error, created_at,
        sent_at, priority, user_id, repo_id)
    SELECT id, to_addr, subject, body, thread, status, attempts, next_attempt_at, error, created_at,
        sent_at, priority, user_id, repo_id
    FROM mail_outbox;
DROP TABLE mail_outbox;
ALTER TABLE mail_outbox_new RENAME TO mail_outbox;
CREATE INDEX mail_outbox_due ON mail_outbox (next_attempt_at) WHERE status = 'pending';
CREATE INDEX mail_outbox_priority ON mail_outbox (priority DESC, next_attempt_at) WHERE status = 'pending';
CREATE INDEX mail_outbox_prune ON mail_outbox (created_at) WHERE status != 'pending';
CREATE INDEX mail_outbox_user ON mail_outbox (user_id) WHERE user_id IS NOT NULL;
CREATE INDEX mail_outbox_repo ON mail_outbox (repo_id) WHERE repo_id IS NOT NULL;

CREATE TABLE push_mirrors_new (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id         INTEGER NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    -- Without credentials, which are kept apart so they're never shown.
    url             TEXT    NOT NULL,
    username        TEXT    NOT NULL DEFAULT '',
    password        TEXT    NOT NULL DEFAULT '',
    -- Changes are waiting to be pushed.
    pending         INTEGER NOT NULL DEFAULT 1,
    next_attempt_at INTEGER NOT NULL,
    -- Failed attempts since the last success, for backing off.
    attempts        INTEGER NOT NULL DEFAULT 0,
    pushed_at       INTEGER,
    last_error      TEXT,
    created_at      INTEGER NOT NULL
);
INSERT INTO push_mirrors_new (id, repo_id, url, username, password, pending, next_attempt_at, attempts, pushed_at,
        last_error, created_at)
    SELECT id, repo_id, url, username, password, pending, next_attempt_at, attempts, pushed_at,
        last_error, created_at
    FROM push_mirrors;
DROP TABLE push_mirrors;
ALTER TABLE push_mirrors_new RENAME TO push_mirrors;
CREATE INDEX push_mirrors_repo ON push_mirrors (repo_id);
CREATE INDEX push_mirrors_due ON push_mirrors (next_attempt_at) WHERE pending = 1;

CREATE TABLE releases_new (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id         INTEGER NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    tag             TEXT    NOT NULL,
    -- For a draft whose tag doesn't exist yet: the branch or commit to
    -- create it at when it's published.
    target          TEXT    NOT NULL DEFAULT '',
    title           TEXT    NOT NULL DEFAULT '',
    notes           TEXT    NOT NULL DEFAULT '',
    draft           INTEGER NOT NULL DEFAULT 0,
    prerelease      INTEGER NOT NULL DEFAULT 0,
    author_id       INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at      INTEGER NOT NULL,
    published_at    INTEGER,
    -- See 0020.
    original_author TEXT,
    UNIQUE (repo_id, tag)
);
INSERT INTO releases_new (id, repo_id, tag, target, title, notes, draft, prerelease, author_id, created_at,
        published_at, original_author)
    SELECT id, repo_id, tag, target, title, notes, draft, prerelease, author_id, created_at,
        published_at, original_author
    FROM releases;
DROP TABLE releases;
ALTER TABLE releases_new RENAME TO releases;
CREATE INDEX releases_latest ON releases (repo_id, draft, prerelease, COALESCE(published_at, created_at) DESC, id DESC);
CREATE INDEX releases_author ON releases (author_id) WHERE author_id IS NOT NULL;

-- Files attached to releases, stored as data/releases/<id>.
CREATE TABLE release_assets_new (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    release_id   INTEGER NOT NULL REFERENCES releases (id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    size         INTEGER NOT NULL,
    content_type TEXT    NOT NULL,
    downloads    INTEGER NOT NULL DEFAULT 0,
    uploader_id  INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at   INTEGER NOT NULL,
    UNIQUE (release_id, name)
);
INSERT INTO release_assets_new (id, release_id, name, size, content_type, downloads, uploader_id, created_at)
    SELECT id, release_id, name, size, content_type, downloads, uploader_id, created_at FROM release_assets;
DROP TABLE release_assets;
ALTER TABLE release_assets_new RENAME TO release_assets;
CREATE INDEX release_assets_uploader ON release_assets (uploader_id) WHERE uploader_id IS NOT NULL;

COMMIT;
PRAGMA foreign_keys = ON;
