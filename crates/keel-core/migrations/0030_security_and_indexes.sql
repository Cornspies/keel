-- Columns for auto-merge head SHA pinning and mail prioritization / revocation.
ALTER TABLE pull_requests ADD COLUMN auto_merge_head TEXT;

ALTER TABLE mail_outbox ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mail_outbox ADD COLUMN user_id INTEGER REFERENCES users(id) ON DELETE CASCADE;
ALTER TABLE mail_outbox ADD COLUMN repo_id INTEGER REFERENCES repositories(id) ON DELETE CASCADE;

-- Hot-path query indexes & foreign-key cascade indexes.
CREATE INDEX issue_subscriptions_issue ON issue_subscriptions (issue_id, subscribed);

CREATE INDEX notifications_issue ON notifications (issue_id);
CREATE INDEX notifications_actor ON notifications (actor_id) WHERE actor_id IS NOT NULL;
CREATE INDEX notifications_user_updated ON notifications (user_id, updated_at DESC, id DESC);
CREATE INDEX notifications_inbox_id ON notifications (user_id, unread, updated_at DESC, id DESC);
CREATE INDEX notifications_read_prune ON notifications (updated_at) WHERE unread = 0;

CREATE INDEX events_issue ON events (issue_id) WHERE issue_id IS NOT NULL;
CREATE INDEX events_release ON events (release_id) WHERE release_id IS NOT NULL;
CREATE INDEX events_created ON events (created_at);

CREATE INDEX IF NOT EXISTS issues_author ON issues (author_id) WHERE author_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_global_state ON issues (state, is_pull, created_at DESC);

CREATE INDEX comments_author ON comments (author_id, issue_id) WHERE author_id IS NOT NULL;
CREATE INDEX reactions_user ON reactions (user_id);
CREATE INDEX pinned_repos_repo ON pinned_repos (repo_id);

CREATE INDEX repos_template ON repositories (template_id) WHERE template_id IS NOT NULL;
CREATE INDEX repos_public_stars ON repositories (is_private, star_count DESC, updated_at DESC);
CREATE INDEX repos_public_created ON repositories (is_private, created_at DESC);

CREATE INDEX imports_queued ON imports (created_at) WHERE status = 'queued';
CREATE INDEX sessions_expires ON sessions (expires_at);
CREATE INDEX email_tokens_expires ON email_tokens (expires_at);

CREATE INDEX mail_outbox_priority ON mail_outbox (priority DESC, next_attempt_at) WHERE status = 'pending';
CREATE INDEX mail_outbox_prune ON mail_outbox (created_at) WHERE status != 'pending';
CREATE INDEX mail_outbox_user ON mail_outbox (user_id) WHERE user_id IS NOT NULL;
CREATE INDEX mail_outbox_repo ON mail_outbox (repo_id) WHERE repo_id IS NOT NULL;

CREATE INDEX last_commit_cache_lookup ON last_commit_cache (repo_id, path, id DESC);
CREATE INDEX releases_latest ON releases (repo_id, draft, prerelease, COALESCE(published_at, created_at) DESC, id DESC);

-- Remaining user foreign keys (partial where nullable).
CREATE INDEX commit_statuses_creator ON commit_statuses (creator_id) WHERE creator_id IS NOT NULL;
CREATE INDEX deploy_keys_creator ON deploy_keys (creator_id) WHERE creator_id IS NOT NULL;
CREATE INDEX imports_created_by ON imports (created_by) WHERE created_by IS NOT NULL;
CREATE INDEX lfs_locks_owner ON lfs_locks (owner_id);
CREATE INDEX project_cards_creator ON project_cards (creator_id) WHERE creator_id IS NOT NULL;
CREATE INDEX projects_creator ON projects (creator_id) WHERE creator_id IS NOT NULL;
CREATE INDEX pull_requests_merged_by ON pull_requests (merged_by) WHERE merged_by IS NOT NULL;
CREATE INDEX release_assets_uploader ON release_assets (uploader_id) WHERE uploader_id IS NOT NULL;
CREATE INDEX releases_author ON releases (author_id) WHERE author_id IS NOT NULL;
CREATE INDEX review_requests_requested_by ON review_requests (requested_by) WHERE requested_by IS NOT NULL;
