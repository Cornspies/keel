# keel

Self-hosted git server. One binary, one data directory, no external services.

## Features

- **Git hosting**: HTTP(S) (password or access token) and built-in SSH; per-repo read/write deploy keys.
- **Code & repository UI**: files, syntax highlighting, diffs, `.zip`/`.tar.gz` archives, blame (`.git-blame-ignore-revs`), language/contributor insights, `.mailmap`, web editing/uploads.
- **Signed commits**: verifies SSH/OpenPGP signatures; signs server-made commits (merges, web edits, wikis, templates).
- **Issues & pull requests**: shared numbering, Markdown (`#123`, `@name`), labels, assignees, milestones, reactions, `.github` templates, GitHub search qualifiers, line comments, one-click suggestions, merge/squash/rebase, drafts, auto-merge.
- **Protection & CI**: pattern-based branch rules, required approvals/checks/verified commits, GitHub-compatible commit statuses.
- **Organization**: topics, stars, Explore, pinned repos, user/org profiles, contribution calendar, activity feed, project boards, repo templates, archiving, renames/transfers (with redirects).
- **Ecosystem**: Git LFS (HTTP/SSH, file locking), releases & assets (resumable downloads), git-backed wikis (`[[links]]`, `_Sidebar`, `_Footer`), pull/push mirrors, importer from GitHub, Gitea, Forgejo, or another keel (code, issues, pull requests with their changes and reviews, releases, wiki).
- **Notifications & hooks**: web inbox, optional SMTP email, signed GitHub-format webhooks with retries and delivery log.
- **Auth & admin**: Argon2id, TOTP 2FA + recovery codes, OpenID Connect (OIDC), scoped PATs, orgs and collaborators (by invitation), admin & system dashboard, light/dark themes, GitHub-style JSON API.

CI is external: trigger builds via webhooks and report results with commit statuses.

## Quick start

Requires Rust `1.99.1+` to build and `git` `2.38+` (`merge-tree --write-tree`; rebasing pull requests, and a second look at conflicts between branches that were merged in both directions, take `2.40+`) on `PATH` at runtime. Keep git up to date, as it works on what people push: whoever can push can use the holes in 2.38.0 to 2.38.2 and 2.39.0.

```sh
cargo build --release
./target/release/keel serve
```

Releases have the program for Linux on x86_64 and aarch64. [GitHub's CLI](https://cli.github.com), once you've signed in with `gh auth login`, can check that a download was built by this repository's release workflow, and for which version:

```sh
gh attestation verify keel-0.28.0-x86_64-linux.tar.gz --repo Cornspies/keel
```

Open `http://localhost:3000`. Creating the first account (admin) requires the startup setup code printed in the logs:

```
WARN no accounts yet: sign up at http://localhost:3000/register with the setup code K7QD-M2XA-9TPW-RC4F to become the administrator
```

Then push:

```sh
git push http://localhost:3000/<you>/<repo>.git main     # HTTP: password or access token
git push ssh://git@localhost:2222/<you>/<repo>.git main  # SSH: add public key in Settings
```

State lives in `./data`: `keel.db` (SQLite), `repos/<id>.git` (plus `repos/tmp` cleaned on start), `lfs/`, `releases/`, `avatars/`, SSH host key, server commit-signing key, `secret.key`, `search/` (Tantivy index, rebuilt if deleted), and `hooks/` (written on start). Only one keel at a time can use it (`keel.lock`): another one waits up to 30 s for the first to stop, then gives up. Files that the database doesn't know aren't deleted at once, as somebody may have put back an older database: large files stay for two weeks, and what's in the place of a new repository or release file is moved to `unknown/` beside it. The log says so in both cases. git runs the hooks to check pushes, so the file system must not be mounted `noexec`; if git can't run them, keel logs an error, says so in `/admin`, and refuses pushes to repositories with branch rules.

Database secrets (TOTP, webhooks, mirrors, imports) are encrypted with AES-256-GCM using `secret.key`, which also derives signing keys for LFS/OIDC/image-proxy tokens. Keep a backup of `secret.key` (move it outside `data/` via `--secret-key-file` to separate it from DB backups); without it, keel refuses to start on encrypted databases.

## Configuration

Every CLI flag has an environment variable equivalent (empty ones count as not set):

| Flag | Env | Default / Notes |
| --- | --- | --- |
| `--data-dir` | `KEEL_DATA_DIR` | `data` |
| `--http-addr` | `KEEL_HTTP_ADDR` | `0.0.0.0:3000` |
| `--base-url` | `KEEL_BASE_URL` | `http://localhost:<http port>`; only scheme, host, and port, as keel can't run below a path |
| `--ssh-addr` | `KEEL_SSH_ADDR` | `0.0.0.0:2222` |
| `--no-ssh` | `KEEL_NO_SSH` | SSH enabled |
| `--ssh-host` / `--ssh-port` | `KEEL_SSH_HOST` / `KEEL_SSH_PORT` | `--base-url` host / `--ssh-addr` port |
| `--closed-registration` | `KEEL_CLOSED_REGISTRATION` | open (also toggleable in `/admin`) |
| `--site-name` | `KEEL_SITE_NAME` | `keel` |
| `--quota` | `KEEL_QUOTA` | none; per-account storage limit in MiB (git, wikis, LFS, releases, each LFS or release file as at least 4 KiB; commits of a pull request from a fork count towards whoever opened it until it's merged, or, if it's deleted or a forced push replaced them, until they're pruned); organizations have one of their own, so set `--max-repos` too |
| `--max-repos` | `KEEL_MAX_REPOS` | none; max repositories per account or organization, and organizations an account can create (they count for it whoever owns them later) |
| `--lfs-max-file-size` | `KEEL_LFS_MAX_FILE_SIZE` | `2048` MiB (also limits release files) |
| `--max-push-size` | `KEEL_MAX_PUSH_SIZE` | `4096` MiB per push |
| `--webhook-allow-private` | `KEEL_WEBHOOK_ALLOW_PRIVATE` | off; blocks loopback/private targets on hooks/mirrors/imports |
| `--block-outbound` | `KEEL_BLOCK_OUTBOUND` | additional CIDRs/IPs to block (e.g. `203.0.113.0/24,2001:db8::/32`) |
| `--secret-key-file` | `KEEL_SECRET_KEY_FILE` | `<data dir>/secret.key` (created if missing) |
| `--smtp-url` | `KEEL_SMTP_URL` | off (e.g. `smtps://user:pass@host` or `smtp://user:pass@host:587?tls=required`) |
| `--mail-from` | `KEEL_MAIL_FROM` | `<site name> <noreply@<base-url host>>` |
| `--metrics-token` | `KEEL_METRICS_TOKEN` | off; enables `/metrics` and version details on `/healthz` |
| `--oidc-issuer`, `--oidc-client-id`, `--oidc-client-secret` | `KEEL_OIDC_*` | OIDC login |
| `--oidc-name` | `KEEL_OIDC_NAME` | `single sign-on` |
| `--oidc-allow-signup` | `KEEL_OIDC_ALLOW_SIGNUP` | off; lets OIDC sign up users even when registration is closed |
| `--oidc-link-by-email` | `KEEL_OIDC_LINK_BY_EMAIL` | off; auto-links matching verified emails (never admins/2FA) |

Set `KEEL_SMTP_URL` via env var to keep credentials out of `ps`. Behind a TLS reverse proxy:

- Set `--base-url https://git.example.com` (marks cookies `Secure`) and `--http-addr 127.0.0.1:3000`.
- With open registration, set `--quota` and `--max-repos`.
- Add the server's public IPs to `--block-outbound` so hooks/mirrors cannot reach local services.

### Single sign-on (OIDC)

Register keel as a confidential client (auth code flow, scopes `openid email profile`, redirect URI `<base-url>/login/oidc/callback`):

```sh
KEEL_OIDC_CLIENT_SECRET='…' ./keel serve --base-url https://git.example.com \
    --oidc-issuer https://id.example.com/realms/main --oidc-client-id keel --oidc-name "Example ID"
```

Sign-in order: (1) linked account, (2) matching email verified on both sides if `--oidc-link-by-email` is set (only turn on if the provider's `email_verified` is trusted; skips admins and 2FA accounts), (3) new passwordless account if sign-up is open or `--oidc-allow-signup` is set. Uses PKCE over HTTPS (or `http://localhost` for testing). Passwordless OIDC users confirm sensitive changes by signing in at the provider again (`prompt=login`), which counts for 10 minutes, or set a password.

## Backups & monitoring

```sh
./keel backup --data-dir data /backups/keel-2026-10-24
```

Takes a hot consistent copy of `keel.db`, keys, and `secret.key` (if inside `data/`), then of repos, wikis, LFS, release assets, and avatars, with `0700`/`0600` permissions and without following symlinks. Whatever is damaged or can't be read doesn't keep the rest from being copied: it's listed at the end, and the exit code is `1`. Restore by passing `--data-dir <backup>`.

To upgrade, make a backup, replace the program, and restart it: it brings the database up to date when it starts. An older keel can't use that database any more (0.27.1 and older ones say that a migration "was previously applied but is missing"), so going back means restoring the backup.

When keel is told to stop (`SIGTERM`, or Ctrl+C), it takes no more connections. Requests, clones, and pushes that are under way get 8 s to finish, and what follows pushes (activity, webhooks, pull requests) 5 s more; then it ends, or at once if it's told again. Under systemd, set `KillMode=mixed`, or git is stopped together with keel and nothing can finish. Docker needs a stop timeout above 10 s for all of it (`--stop-timeout 20`, or `stop_grace_period: 20s` in a compose file).

- `GET /healthz`: `200 {"status":"ok"}` when DB is reachable (`503` otherwise); adds version/uptime only with the metrics bearer token.
- `GET /metrics`: Prometheus metrics when `--metrics-token` is set. Requests take until the last byte of their answer; those whose client didn't wait for it have the status 499. To notice trouble early, watch `keel_http_connections_refused_total` (all connections were in use) and `keel_disk_free_bytes`:

```yaml
scrape_configs:
  - job_name: keel
    scheme: https
    authorization: { credentials: "<token>" }
    static_configs: [{ targets: ["git.example.com"] }]
```

## Reverse proxy (nginx)

Use nginx 1.30.9, 1.31.11 or newer, or your distribution's package with all updates: strangers can crash older ones, or worse.

keel ignores `X-Forwarded-For`, so enforce per-IP HTTP rate limits at your proxy:

```nginx
# Whom requests count for: an IPv4 address, or an IPv6 network (/64), as every line has one.
# Those listed here with a 1 have no limits, e.g. CI servers: `192.0.2.10 1;`
geo $keel_unlimited { default 0; }
map $keel_unlimited$binary_remote_addr $keel_client {
    "~^1" "";
    "~(?s)^0(.{8}).{8}$" $1;
    default $binary_remote_addr;
}
map $request_method $keel_sign_in { POST $keel_client; default ""; }
limit_req_zone $keel_sign_in zone=keel_login:10m rate=10r/m;
map $http_authorization $keel_basic { "~*^\s*basic" $keel_client; default ""; }
limit_req_zone $keel_basic zone=keel_git:10m rate=300r/m;
map $uri $keel_git_client { "~/(info/refs|git-upload-pack|git-receive-pack)$" $keel_client; default ""; }
limit_conn_zone $keel_git_client zone=keel_git_conn:10m;
limit_req_zone $keel_client zone=keel_all:10m rate=20r/s;
limit_req_status 429;
limit_conn_zone $keel_client zone=keel_conn:10m;
limit_conn_status 429;

server {
    listen 443 ssl;
    listen [::]:443 ssl;
    http2 on;                          # before nginx 1.25.1: `listen 443 ssl http2;`
    http2_max_concurrent_streams 30;   # browsers wait with the rest instead of being refused
    server_name git.example.com;
    ssl_certificate     /etc/letsencrypt/live/git.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/git.example.com/privkey.pem;

    client_max_body_size 0;
    proxy_http_version 1.1;
    proxy_request_buffering off;
    proxy_buffering off;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
    large_client_header_buffers 4 16k;
    proxy_set_header Host $host;
    limit_conn keel_conn 64;

    location ~ ^/(login|login/2fa|register|password/forgot|password/reset)$ {
        limit_req zone=keel_login burst=10 delay=5;
        limit_req zone=keel_all burst=500 delay=100;
        proxy_pass http://127.0.0.1:3000;
    }

    location / {
        limit_req zone=keel_git burst=300 delay=60;
        limit_conn keel_git_conn 16;
        limit_conn keel_conn 64;
        limit_req zone=keel_all burst=500 delay=100;
        proxy_pass http://127.0.0.1:3000;
    }
}
server { listen 80; listen [::]:80; server_name git.example.com; return 301 https://$host$request_uri; }
```

Requests over a limit wait for their turn first, and are refused with `429` only once too many are waiting. Every clone, fetch or push of a private repository over HTTPS takes two or three requests with credentials (5 a second after the first 60), and every Git LFS file and picture one request (20 a second after the first 100). From one address, 16 requests by git and 64 in all can be under way at the same moment; more are refused with `429` at once. People behind one address share these limits, so list the addresses of CI servers that start many jobs at once. keel sends `Strict-Transport-Security` itself if its base URL begins with `https://`.

Ensure open file limits allow at least `4096` descriptors (`LimitNOFILE=` under systemd; keel tries to raise `RLIMIT_NOFILE` up to `65536` on startup).

## JSON API

Served at `/api/v1` with GitHub-compatible paths, `page`/`per_page` `Link` headers, and `{"message": "…"}` errors. Authenticate with `Authorization: Bearer <token>` (cookies and passwords are not accepted). Requests accept JSON with or without `Content-Type`. Renamed/transferred repos keep resolving by old names; issue endpoints exclude pull requests (`/pulls`).

```sh
curl -H "Authorization: Bearer $TOKEN" http://localhost:3000/api/v1/user
curl -H "Authorization: Bearer $TOKEN" -d '{"title":"Crash on start","labels":["bug"]}' \
     http://localhost:3000/api/v1/repos/ada/engine/issues
curl -X PUT -H "Authorization: Bearer $TOKEN" -d '{"merge_method":"squash"}' \
     http://localhost:3000/api/v1/repos/ada/engine/pulls/7/merge
```

| Endpoint | Notes |
| --- | --- |
| `GET /version` | authenticated; returns server version |
| `GET /user`, `GET /user/repos`, `POST /user/repos` | optional mirror fields: `mirror_url`, `mirror_username`, `mirror_password`, `mirror_interval` |
| `GET /users/{name}`, `/users/{name}/repos`, `GET /orgs/{org}`, `POST /orgs/{org}/repos` | orgs expose `description`; users expose `bio` |
| `GET`, `POST /user/keys`, `GET`, `DELETE /user/keys/{id}`, `/user/gpg_keys[/{id}]` | writes require a `keys`-scoped token |
| `GET`, `POST /repos/{owner}/{repo}/keys`, `GET`, `DELETE …/keys/{id}` | deploy keys (`read_only` defaults `true`); writes require `keys`-scoped token |
| `GET`, `PATCH`, `DELETE /repos/{owner}/{repo}` | `name`, `description`, `private`, `is_template`, `archived` |
| `POST /repos/{owner}/{repo}/generate` | from template: `owner`, `name`, `description`, `private`, `include_all_branches` |
| `GET`, `PUT /repos/{owner}/{repo}/topics` | `{"names": ["rust", "cli"]}` |
| `GET /search/repositories`, `GET /search/issues` | web query syntax & sort params |
| `GET`, `PUT`, `DELETE /user/starred/{owner}/{repo}`, `…/starred`, `…/stargazers` | `204` on match/success, `404` otherwise |
| `POST /repos/migrate`, `GET /repos/{owner}/{repo}/import` | import from GitHub, Gitea, Forgejo, or another keel, and how it's going |
| `POST /repos/{owner}/{repo}/transfer` | `new_owner`: you or an organization you belong to |
| `GET /repos/{owner}/{repo}/branches[/{branch}]`, `/tags` | includes `protected` flag |
| `GET /repos/{owner}/{repo}/commits[/{sha}]`, `/contents[/{path}]` | includes `commit.verification`; contents are base64, folders in pages of up to 1,000 entries |
| `POST /repos/{owner}/{repo}/statuses/{sha}`, `GET …/commits/{sha}/status[es]` | `state`, `context`, `description`, `target_url` |
| `GET /repos/{owner}/{repo}/labels`, `/milestones` | repository labels and milestones |
| `GET`, `POST /repos/{owner}/{repo}/issues`, `PATCH …/issues/{n}`, `/issues/{n}/comments` | excludes pull requests |
| `GET`, `POST`, `DELETE …/issues/{n}/reactions[/{id}]`, `…/comments/{id}/reactions[/{id}]` | `+1`, `-1`, `laugh`, `hooray`, `confused`, `heart`, `rocket`, `eyes` |
| `GET`, `POST /repos/{owner}/{repo}/pulls`, `GET`, `PATCH`, `DELETE …/pulls/{n}` | includes `draft`, `auto_merge`, `approvals`, `merge_blocked_by`, `merge_base`; `title`, `body`, `state` and `base` can be changed; only closed ones that weren't merged can be deleted (`410` afterwards) |
| `GET /repos/{owner}/{repo}/pulls/{n}/reviews`, `GET …/pulls/{n}/comments` | reviews, and comments on lines |
| `POST /repos/{owner}/{repo}/pulls/{n}/reviews`, `PUT …/pulls/{n}/merge` | optional `commit_id` / `sha` and `base` checks (`409` on mismatch; not for `COMMENT`) |
| `PUT /repos/{owner}/{repo}/pulls/{n}/reviews/{id}/dismissals` | takes a verdict back: your own, or any with write access |
| `GET /repos/{owner}/{repo}/projects[/{n}]`, `/orgs/{org}/projects[/{n}]` | `POST …/{n}/cards`, `POST …/cards/{id}/moves` |
| `GET`, `POST /repos/{owner}/{repo}/releases`, `/latest`, `/tags/{tag}`, `PATCH`, `DELETE …/{id}` | assets: `POST …/{id}/assets?name=<file>`, `DELETE …/assets/{asset}`; files of private repositories can be downloaded from their `browser_download_url` with the same header |

## Architecture & performance

```
crates/
  keel         CLI binary & server wiring
  keel-core    SQLite schema/migrations, domain logic, hooks, auth, backups
  keel-git     libgit2 + git CLI operations, diffs, merge/rebase, repacking
  keel-search  Tantivy trigram code search index
  keel-hooks   webhook delivery worker (reqwest)
  keel-mail    SMTP outbox worker (lettre)
  keel-mirror  pull/push mirrors, LFS client, importer
  keel-web     axum router, askama HTML, JSON API, smart HTTP git, Git LFS
  keel-ssh     built-in SSH server (russh)
scripts/
  smoke-test.sh  end-to-end suite (git, ssh, curl)
```

- **Rendering & caching**: askama SSR templates (no JS build step; small progressive JS for UX), brotli compression (quality 4 dynamic, max quality static), object-ID-keyed Moka caches, bounded syntax highlighting (256 KiB, max 500 bytes/line), display (2 MiB / 50k lines, blame 20k lines), diffs (300 files / 10k lines, a single file 20k), and web uploads (25 MiB/file, 100 MiB total). Markdown that would take too long to format is shown as it was written. Browsers may keep pages, so that Back shows them at once and with what was typed there, but not to another account, and none with passwords or secrets (settings, admin, signing in).
- **Long conversations & lists**: an issue or pull request with more than 120 comments and events shows its first 20 and last 80, and links to those between; at most 2,500 comments (5,000 by people with write access) and 100 labels per issue, 1,000 labels and 1,000 milestones per repository, and 500 project boards per repository or organization. Profiles and organizations list 30 repositories and 100 people per page. Where counting somebody's contributions takes long, their calendar is up to five minutes old. Pages are made and sent in parts; while very many large ones are being sent, further ones are answered with `503` and `Retry-After`.
- **Large folders & many branches**: a folder's page and `/contents` list 1,000 entries at a time, `/branches` 100 branches and tags (with a filter), and menus the 100 newest. A repository can have 100,000 branches and tags. Pushes with a folder of more than about 350,000 files (its list takes over 16 MiB) are refused. Diffs look at the first 10,000 changed files, language statistics at the first 100,000 files; a commit with more than 800,000 has no archive and isn't in the search over all repositories, nor is a repository with far more text than its size on disk suggests. A wiki can have 20,000 files, a repository 50 issue templates.
- **Git & maintenance**: smart HTTP/SSH stream directly to `git upload-pack`/`receive-pack` with constant memory. A fetch stops when its client leaves; a push that was sent completely takes effect and is recorded either way. Partial clones can leave out files (`blob:none`, `blob:limit`, `object:type`) or files and folders (`tree:0`). All git processes together get half of the memory (at least 512 MiB): if they need more, the largest of whoever has the most is stopped, and its client told so. Files larger than 1/32 of the memory (at most 512 MiB) are stored whole instead of as differences. Two repositories are copied at a time for forks and templates, one per account. Pushes of more than 20 branches and tags are summarized in the activity feed, and webhooks get at most 100 `push` events per push. Background maintenance packs `>32` loose refs, builds bitmaps, packs `>2000` loose objects (or 32 MiB of them) / `>16` packs, updates commit-graph Bloom filters, and removes stale lock files and other leftovers of interrupted git processes (also on start and every 6 h). Commits and files that no branch, tag, or pull request contains any more are looked for once a week and deleted two weeks after they're found, or within about ten minutes if somebody asks for it (**Settings → Removed commits**, after a forced push that takes a leaked password out, or once the pull request that has it was deleted, say).
- **Reads & search**: libgit2 for trees/blobs/diffs; Bloom-filtered `git log` for path history, and deep history. The last commit of each entry of a folder (of up to 10,000) comes from a cache (updated incrementally after pushes, persisted in SQLite); a page looks for missing ones for up to 2 s, and the rest follows in the background. Default branches are trigram-indexed in Tantivy; non-default branches diff against the index. A code search looks at the 1,000 files that fit best, for at most 5 s of processor time, and says so if there's more; regular expressions see the first 64 KiB of a line. Searches for words in issues read every title and text that the viewer can see, for at most 5 s.
- **Pull requests & mirrors**: `refs/pull/<n>/head` snapshots (read via alternates beforehand); `git merge-tree --write-tree` + CAS `git update-ref` merges/rebases without working trees. After a push, `git rev-list` tells which open pull requests it changed something about, and only those are brought up to date (after a restart, the first push to a branch goes through all of them). Pull mirrors fetch into quarantine before atomic swap; push mirrors retry with backoff.
- **Reviews & merging**: a review counts if its author can push to the repository. Requested changes are in the way only where a branch rule requires approvals. Reviewers and people with write access can dismiss a review. If a pull request gets another base branch, its approvals are dismissed and auto-merge is turned off; requested changes stay. Comments and suggestions follow their line when other lines of the file change, and a suggestion is only applied to the version of the file that was on the page. Where a branch rule asks for signed commits, those to be rebased have to be signed as well. A squashed commit has the contributor as its author, and others who wrote part of it as `Co-authored-by`. Pull requests into a repository are merged one after the other. Auto-merge looks again when commits, reviews, statuses, rules, or access change, and every five minutes; when it gives up (new commits, conflicts), the pull request and a notification say why. A pull request counts as merged if its commits got into the base branch, not if its branch was reset to something that was there before. Closed ones that weren't merged can be deleted, with everything written in them, by administrators of the repository, and by whoever opened them from a fork if nobody else wrote in them; their numbers aren't given out again, and webhooks get `pull_request` with the action `deleted`. Webhooks for reviews and comments have the writer's `author_association`.
- **Editing**: a text that somebody other than its author changed says who did, also in the API and in webhooks (`edited_by`), and its author gets a notification with both versions. Changed titles and base branches, and comments that others deleted, leave an entry in the conversation; webhooks for `edited` have what was there before in `changes`. If a text (of an issue, comment, release, milestone, project, or note), a file, or a wiki page was changed since somebody began to edit it, saving first shows them what it says now. Files whose names begin or end with a space, and wiki pages that aren't UTF-8, take git to change. Unsent texts stay in the browser tab until they're sent or discarded, or the account signs out; refused forms come back with what was typed (except secrets).
- **Mirrors & imports**: from and to servers that speak git's smart HTTP protocol (not plain file hosting), with every version of up to 500,000 Git LFS files. 4 pull mirrors, 4 push mirrors, and 3 imports are worked on at once, one of each per account (organizations count towards whoever created them), and those of other accounts come first. A mirror that takes longer than an hour goes on when it's its turn again; an import ends there and keeps what it has. A server that says nothing for a minute, or sends large files slower than 256 KiB/s, isn't waited for. Imported issues and pull requests keep their numbers, so nobody can open others in that repository until the import is done. Imported issues, comments, and releases name their authors with the server they're on (`octo@github.com`). An imported pull request that's closed or merged shows its changes if its merge commit, the source, or its base branch tells which commit it branched off from.
- **Server signing**: browser edits, suggestions, wiki edits, merges, squashes, and rebases are signed by `data/signing_ed25519_key` (`GET /signing-key.pub`). They carry `<id>+<name>@users.noreply.<host>`, which people can also use for commits of their own, unless they choose in their settings to show the account's address (with mail on, once it's verified); accounts from before there was a choice show it. Commit lists name whose signature it is if that's not the author:

```sh
echo "* namespaces=\"git\" $(curl -s https://git.example.com/signing-key.pub)" >> ~/.ssh/allowed_signers
git -c gpg.ssh.allowedSignersFile=~/.ssh/allowed_signers verify-commit HEAD
```

### Measured on `git.git` (82k commits, release build, warm cache)

| Page | Latency |
| --- | --- |
| Tree (cached last commits / first view) | ~4 ms / ~30–130 ms (+ background fill) |
| Highlighted file (7,860 lines, cached / cold) | ~6 ms / ~340 ms |
| Commit list (first / page 1,659) | ~3 ms / ~25 ms |
| File history / Commit diff | ~10 ms / ~3 ms |
| Blame (`diff.c`, cached / cold) | ~9 ms / ~0.4 s |
| Code search (single repo or global) | ~15 ms |
| Contributors / Commit activity graph | ~5 ms (~375 ms cold) / ~1 ms |
| 50 RSA-3072 signed commits (cached / cold) | ~3.5 ms / ~20 ms |

## Security

- **Passwords & lockout**: Argon2id (bounded 1 hash/CPU + wait queue), locked out after 10 wrong attempts in 15 minutes. Browsers that signed in before (`keel_known` cookie, a year) have attempts of their own, so strangers can lock an account out of new browsers and of HTTP git with a password, but not of those, nor of tokens and SSH. A password reset ends a lockout.
- **Password resets**: a new password ends all sessions, pending sign-ins, and reset links. Access tokens and keys stay: after a reset, keel says how many there are, and of connected sign-ins, and offers to remove them all. If the address isn't verified, somebody else may have made the account, so the reset removes them, and 2FA, at once (not for administrators, nor if there's 2FA and an earlier address was verified). Disabling an account also stops its tokens, keys, deploy keys, mirrors, and waiting mail, and what organizations have that nobody else owns.
- **Sessions & tokens**: 256-bit random tokens stored as SHA-256 hashes; `HttpOnly; SameSite=Lax` cookies (`__Host-` on HTTPS). PATs are shown once, hashed, scoped (`write`, `admin`, `keys`), and optionally expire. API accepts tokens only. An account can have 100 SSH and 100 GPG keys.
- **2FA & confirmation**: RFC 6238 TOTP + 10 hashed single-use recovery codes (10 failures / 15 min lock). Sensitive settings, 2FA, OIDC, and admin actions require current password + 2FA confirmation. What gives lasting access or can't be undone (collaborators, members, deploy keys, webhooks, push mirrors, transfers, deletions, removing all tokens and keys) asks for it unless that was in the last 10 minutes. A repository that a member moves to an organization they don't own leaves its deploy keys, webhooks, push mirrors, and collaborators behind. With 2FA on, HTTP git rejects passwords.
- **CSRF & redirects**: checks `Sec-Fetch-Site`, `Origin`, or `Referer`; HTTPS rejects HTTP origins. Login redirects allow sanitized local paths only.
- **Mail links**: single-use SHA-256 tokens placed in URL fragment (`#token=`) to stay out of HTTP logs; generic forgot-password response avoids account enumeration. Verification links only work signed in to the account they're for. An account gets 3 links a minute apart, then one per hour (resets) or day (verification); unverified addresses get 10 a day per mailbox, and 200 an hour altogether (twice that for the day's first link of accounts older than a week).
- **Notices & notifications**: notifications are kept for half a year after they were read, and unread ones for a year without news. People hear at their verified address of new tokens and keys for their account, a changed password or address, 2FA that was turned off, and newly connected single sign-on. An account causes at most 200 notification emails an hour, and gets at most 30. Invitations to organizations and repositories work for 30 days (declined ones for 30 days from then on), as long as whoever sent them may invite there. Of those that aren't accepted, an account can send 10 to one person in that time, and 100 altogether (site administrators: no limit). Mail that the server doesn't take waits for two days (links until they expire); `/admin` shows its last error.
- **Storage & encryption**: DB secrets AES-256-GCM encrypted with `secret.key`; `data/` enforced `0700` and `keel.db*` `0600` at startup. Private repos return `404` (web/API) or `401` (git) to unauthorized users and withhold commits/forks/redirects. When one is made public, its earlier activity loses commit titles, deleted branches, and wiki page names; removed commits can still be opened by their id until they're pruned.
- **Content & proxy isolation**: strict CSP; raw/LFS files served sandboxed with `X-Content-Type-Options: nosniff`; external Markdown images proxied via HMAC-signed `/_image` (max 10 MiB, never pages of keel itself); characters that are invisible or turn text around are named in code, diffs, and file names.
- **SSRF & hooks**: webhooks (HMAC-SHA256 signed), mirrors, and imports block private/reserved/blocked CIDRs after DNS resolution (`http.curloptResolve` pinned for git), forbid redirects/proxies, and sanitize `.git*` paths and `.gitmodules`/`.gitattributes` via git validation. Repository hooks never run. A webhook's secret has to be entered again (or removed) when its address leads to another server. Eight deliveries are sent at once, two per account. Up to 500 (or 16 MiB of them) wait for a webhook, further ones are listed as not sent, and switching it off stops those that wait.
- **Pushes**: `keel hook pre-receive` checks each push at the moment it takes effect, against the database as it is then: the pusher's access and credentials, branch rules (`*` within a path segment, `**` across them), verified commits, at most 10,000 branches and tags per push, and commits and tags of at most 4 MiB each. `replace` refs are disabled.
- **Connection & process bounds**:
  - HTTP: max 1024 connections (256 waiting, header/body/stall timeouts), max 32 git processes (16 anonymous, 8/acct; one per 128 MiB of memory if that's fewer; 64 MiB gzip cap, `fsckObjects` on fetch/receive, `--max-push-size`), max 4 concurrent archives (3 anonymous, 2/acct) and 2 browser uploads (1/acct), max 1/2 CPUs each for code search, blame (20 s timeout), comparisons, and histories (the last three half of that per account), and as many searches for words in issues (5 s). Names of servers that people give are looked up one at a time per account. When others wait, clients slower than 16 KiB/s (git) or 64 KiB/s (archives, uploads) lose their turn.
  - SSH: max 512 connections (128/addr, 64/account), 30 s pre-auth timeout, 10 min idle timeout, max 32 git ops (8/acct, 16/addr; fewer with little memory, as for HTTP), `git-upload-pack` / `git-receive-pack` / `git-lfs-authenticate` only, per-command & 60 s account re-check.
  - Quotas & LFS: optional `--quota` and `--max-repos` checked before writes/syncs, counting uploads, pushes, forks, and downloads under way; LFS files verified by SHA-256 and authorized per repository via HMAC tokens that last 1 h, or until the password, token, or key they were given for ends. A repository can have 10,000 LFS locks.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build && scripts/smoke-test.sh
RUST_LOG=debug cargo run -- serve --data-dir /tmp/keel-dev
```

SQLite migrations live in `crates/keel-core/migrations/` and run automatically at startup.
