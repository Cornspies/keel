#!/usr/bin/env bash
# End-to-end smoke test: starts keel in a temporary directory and drives it
# with real git, ssh and curl. Usage: scripts/smoke-test.sh [path/to/keel]
# Set SMOKE_KEEP=<dir> to keep the resulting data directory for inspection.
set -uo pipefail

BIN=${1:-target/debug/keel}
BIN=$(realpath "$BIN")
T=$(mktemp -d)
HTTP_PORT=$((20000 + RANDOM % 10000))
SSH_PORT=$((HTTP_PORT + 1))
B=http://127.0.0.1:$HTTP_PORT
O="Origin: $B"
FAILED=0

cleanup() {
    [ -n "${PID:-}" ] && kill "$PID" 2>/dev/null && wait "$PID" 2>/dev/null
    [ -n "${SMTP_PID:-}" ] && kill "$SMTP_PID" 2>/dev/null
    [ -n "${OIDC_PID:-}" ] && kill "$OIDC_PID" 2>/dev/null
    if [ -n "${SMOKE_KEEP:-}" ]; then
        rm -rf "$SMOKE_KEEP" && cp -r "$T/data" "$SMOKE_KEEP"
    fi
    rm -rf "$T"
}
trap cleanup EXIT

check() { # check <description> <command...>
    local desc=$1
    shift
    if "$@" >"$T/out" 2>&1; then
        echo "PASS  $desc"
    else
        echo "FAIL  $desc"
        sed 's/^/      /' "$T/out" | tail -5
        FAILED=1
    fi
}
status() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
is() { [ "$1" = "$2" ] || { echo "expected '$2', got '$1'"; return 1; }; }
contains() { grep -q -- "$2" <<<"$1" || { echo "missing '$2'"; return 1; }; }

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0
export GIT_AUTHOR_NAME=Ada GIT_AUTHOR_EMAIL=ada@example.com
export GIT_COMMITTER_NAME=Ada GIT_COMMITTER_EMAIL=ada@example.com
ssh-keygen -q -t ed25519 -N "" -C ada@test -f "$T/key"
export GIT_SSH_COMMAND="ssh -i $T/key -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"

# An SMTP server that saves each message to $T/mail/<n>.eml.
SMTP_PORT=$((HTTP_PORT + 3))
mkdir -p "$T/mail"
python3 - "$SMTP_PORT" "$T/mail" <<'PY' &
import email, socketserver, sys, itertools
port, out = int(sys.argv[1]), sys.argv[2]
n = itertools.count()
class H(socketserver.StreamRequestHandler):
    def handle(self):
        say = lambda s: self.wfile.write(s.encode() + b"\r\n")
        say("220 smoke ESMTP")
        while line := self.rfile.readline().decode():
            cmd = line.strip().upper()
            if cmd.startswith("DATA"):
                say("354 go ahead")
                data = []
                while (l := self.rfile.readline().decode()).rstrip("\r\n") != ".":
                    data.append(l)
                # Save headers and the decoded body (lines may be quoted-printable).
                msg = email.message_from_string("".join(data))
                text = "".join(f"{k}: {v}\n" for k, v in msg.items()) + "\n"
                text += msg.get_payload(decode=True).decode()
                open(f"{out}/{next(n)}.eml", "w").write(text)
                say("250 queued")
            elif cmd.startswith("QUIT"):
                say("221 bye"); return
            else:
                say("250 ok")
socketserver.ThreadingTCPServer.allow_reuse_address = True
socketserver.ThreadingTCPServer(("127.0.0.1", port), H).serve_forever()
PY
SMTP_PID=$!
for _ in $(seq 1 50); do (exec 3<>/dev/tcp/127.0.0.1/$SMTP_PORT) 2>/dev/null && break; sleep 0.1; done

# An OpenID Connect provider for single sign-on: it signs in whoever
# $T/idp_user.json says, and checks the client secret and PKCE. They've been
# signed in there since yesterday, unless keel wants them to do so again.
OIDC_PORT=$((HTTP_PORT + 6))
python3 - "$OIDC_PORT" "$T/idp_user.json" <<'PY' &
import base64, hashlib, http.server, json, secrets, sys, time, urllib.parse
port, user_file = int(sys.argv[1]), sys.argv[2]
issuer = f"http://127.0.0.1:{port}"
codes = {}
b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
class H(http.server.BaseHTTPRequestHandler):
    def send(self, status, body=b"", headers=()):
        self.send_response(status)
        for k, v in headers: self.send_header(k, v)
        self.end_headers(); self.wfile.write(body)
    def do_GET(self):
        url = urllib.parse.urlparse(self.path); q = dict(urllib.parse.parse_qsl(url.query))
        if url.path == "/.well-known/openid-configuration":
            doc = {"issuer": issuer, "authorization_endpoint": issuer + "/authorize", "token_endpoint": issuer + "/token",
                   "userinfo_endpoint": issuer + "/userinfo", "token_endpoint_auth_methods_supported": ["client_secret_basic"]}
            return self.send(200, json.dumps(doc).encode(), [("Content-Type", "application/json")])
        if url.path == "/authorize":
            if q.get("client_id") != "keel" or q.get("code_challenge_method") != "S256" or "openid" not in q.get("scope", ""):
                return self.send(400, b"bad request")
            code = secrets.token_urlsafe(16)
            codes[code] = dict(q, user=json.load(open(user_file)))
            sep = "&" if "?" in q["redirect_uri"] else "?"
            loc = q["redirect_uri"] + sep + urllib.parse.urlencode({"code": code, "state": q["state"]})
            return self.send(302, headers=[("Location", loc)])
        if url.path == "/userinfo":
            c = codes.get(self.headers.get("Authorization", "").removeprefix("Bearer at-"))
            return self.send(200, json.dumps(c["user"]).encode(), [("Content-Type", "application/json")]) if c else self.send(401)
        self.send(404)
    def do_POST(self):
        form = dict(urllib.parse.parse_qsl(self.rfile.read(int(self.headers["Content-Length"])).decode()))
        if self.headers.get("Authorization") != "Basic " + base64.b64encode(b"keel:s3cret").decode():
            return self.send(401, b'{"error":"invalid_client"}')
        c = codes.pop(form.get("code", ""), None)
        if not c or form.get("redirect_uri") != c["redirect_uri"] or b64(hashlib.sha256(form.get("code_verifier", "").encode()).digest()) != c["code_challenge"]:
            return self.send(400, b'{"error":"invalid_grant"}')
        codes["used-" + form["code"]] = c
        now = int(time.time())
        claims = {"iss": issuer, "aud": "keel", "exp": now + 300, "iat": now, "nonce": c["nonce"],
                  "auth_time": now if c.get("prompt") == "login" else now - 86400, **c["user"]}
        if claims.pop("userinfo_only", False):
            for k in ("email", "email_verified"): claims.pop(k, None)
        token = b64(b'{"alg":"RS256"}') + "." + b64(json.dumps(claims).encode()) + ".c2ln"
        body = {"access_token": "at-used-" + form["code"], "token_type": "Bearer", "id_token": token}
        self.send(200, json.dumps(body).encode(), [("Content-Type", "application/json")])
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
PY
OIDC_PID=$!

serve() { # serve [option...]: starts keel, and waits until it answers
    # A relative --data-dir, as by default: paths derived from it (such as the
    # hooks that enforce branch protection) must still work.
    (cd "$T" && exec "$BIN" serve --data-dir data --http-addr "127.0.0.1:$HTTP_PORT" \
        --ssh-addr "127.0.0.1:$SSH_PORT" --base-url "$B" --webhook-allow-private \
        --smtp-url "smtp://127.0.0.1:$SMTP_PORT" \
        --metrics-token smoke-metrics --max-push-size 2 \
        --oidc-issuer "http://127.0.0.1:$OIDC_PORT" --oidc-client-id keel --oidc-client-secret s3cret --oidc-name "Example ID" --oidc-link-by-email \
        "$@" >>"$T/server.log" 2>&1) &
    PID=$!
    for _ in $(seq 1 100); do curl -s -o /dev/null "$B/" && break; sleep 0.1; done
}
serve --mail-from "keel <git@example.com>"

signup() { # signup <user> <cookie jar>
    curl -s -c "$2" -o /dev/null -H "$O" -d "username=$1&email=$1@example.com&password=password-$1" "$B/register"
}
form() { # form <data...>: as options for curl, in FORM
    local field
    FORM=()
    for field in "$@"; do FORM+=(--data-urlencode "$field"); done
}
post() { # post <jar> <path> <data...>
    form "${@:3}"
    curl -s -b "$1" -c "$1" -o /dev/null -w '%{http_code}' -H "$O" "${FORM[@]}" "$B$2"
}
posted() { # posted <jar> <path> <data...>: the page that answers
    form "${@:3}"
    curl -s -b "$1" -H "$O" "${FORM[@]}" "$B$2"
}
accept() { # accept <jar>: the invitation on top of their notifications
    local form
    form=$(curl -s -b "$1" "$B/notifications" | grep -o 'action="/notifications/invitations/[0-9]*/accept"><input type="hidden" name="role" value="[a-z]*"' | head -1)
    post "$1" "$(cut -d'"' -f2 <<<"$form")" "role=$(cut -d'"' -f8 <<<"$form")"
}

echo "== accounts"
CODE=$(grep -o 'setup code [A-Z0-9-]*' "$T/server.log" | cut -d' ' -f3)
check "the setup code is printed at startup" is "${#CODE}" 19
check "the first account needs it" contains "$(curl -s -H "$O" -d "username=eve&email=eve@example.com&password=password-eve" "$B/register")" "setup code"
check "a wrong one is refused" contains "$(curl -s -H "$O" -d "username=eve&email=eve@example.com&password=password-eve&setup_code=AAAA-AAAA-AAAA-AAAA" "$B/register")" "setup code"
curl -s -c "$T/ada" -o /dev/null -H "$O" -d "username=ada&email=ada@example.com&password=password-ada&setup_code=$CODE" "$B/register"
check "with it, the first account is the administrator" is "$(status -b "$T/ada" "$B/admin")" 200
signup bob "$T/bob"
check "later sign-ups don't need it" is "$(status -b "$T/bob" "$B/settings/tokens")" 200
check "an address with a name around it isn't an address" contains "$(curl -s -H "$O" --data-urlencode "username=mal" --data-urlencode "email=mal <ada@example.com>" --data-urlencode "password=password-mal" "$B/register")" "valid email address"
check "signing in redirects to local paths only" is "$(curl -s -o /dev/null -w '%{redirect_url}' -H "$O" -d "login=bob&password=password-bob&next=/%09/evil.example" "$B/login")" "$B/"
check "non-ASCII ones are encoded" is "$(curl -s -o /dev/null -w '%{redirect_url}' -H "$O" --data-urlencode "login=bob" --data-urlencode "password=password-bob" --data-urlencode "next=/ada/é" "$B/login")" "$B/ada/%C3%A9"
check "cross-origin POST is rejected" is "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Origin: http://evil.example' -d x=1 "$B/new")" 403
check "so is one saying nothing about where it's from" is "$(curl -s -o /dev/null -w '%{http_code}' -X POST -d x=1 "$B/new")" 403
check "and one the browser says is cross-site" is "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H "$O" -H 'Sec-Fetch-Site: cross-site' -d x=1 "$B/new")" 403
check "create public repo" is "$(post "$T/ada" /new name=engine)" 303
check "create private repo" is "$(post "$T/ada" /new name=secret private=on)" 303
check "private repo is hidden" is "$(status -b "$T/bob" "$B/ada/secret")" 404

echo "== git over HTTP"
W=$T/work
git init -q -b main "$W"
mkdir -p "$W/src" && printf 'fn main() {}\n' >"$W/src/main.rs" && printf '# Engine\n' >"$W/README.md"
git -C "$W" add -A && git -C "$W" commit -qm "Initial commit"
check "push with password" git -C "$W" push -q "http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/engine.git" main
check "anonymous clone" git clone -q "$B/ada/engine.git" "$T/c1"
check "anonymous push is refused" bash -c "! git -C '$W' push -q '$B/ada/engine.git' main"
python3 -c 'import gzip, sys; sys.stdout.buffer.write(gzip.compress(b"0" * (65 << 20)))' >"$T/bomb.gz"
check "oversized gzip requests are refused" is "$(status -H 'Content-Encoding: gzip' -H 'Content-Type: application/x-git-upload-pack-request' --data-binary "@$T/bomb.gz" "$B/ada/engine.git/git-upload-pack")" 413
check "small ones aren't" is "$(printf 0000 | gzip | status -H 'Content-Encoding: gzip' -H 'Content-Type: application/x-git-upload-pack-request' --data-binary @- "$B/ada/engine.git/git-upload-pack")" 200
head -c $((3 << 20)) /dev/urandom >"$T/big.bin"
git init -q -b main "$T/big" && cp "$T/big.bin" "$T/big/" && git -C "$T/big" add -A && git -C "$T/big" commit -qm big
check "pushes over --max-push-size are refused" bash -c "! git -C '$T/big' push -q 'http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/engine.git' main:big 2>/dev/null"
check "and leave nothing behind" bash -c "! git ls-remote '$B/ada/engine.git' | grep -q refs/heads/big"
check "bob cannot push" bash -c "! git -C '$W' push -q 'http://bob:password-bob@127.0.0.1:$HTTP_PORT/ada/engine.git' main"
partial() { # partial <what to leave out> <repository>: how many objects that a clone knows of it didn't get
    rm -rf "$T/partial"
    git clone -q --bare --filter="$1" "$2" "$T/partial" && git -C "$T/partial" rev-list --objects --all --missing=print | grep -c '^?'
}
check "clones can leave out files" is "$(partial blob:none "$B/ada/engine.git")" 2
check "or only large ones" is "$(partial blob:limit=12 "$B/ada/engine.git")" 1
check "or folders as well" is "$(partial tree:0 "$B/ada/engine.git")" 1
check "but not what takes long to find" contains "$(git clone -q --bare --filter=tree:9 "$B/ada/engine.git" "$T/deep" 2>&1)" "tree filter allows max depth 0"

echo "== access tokens"
page=$(curl -s -b "$T/ada" -H "$O" --data-urlencode "name=ci" --data-urlencode "expires=30" --data-urlencode "password=password-ada" "$B/settings/tokens")
RO=$(grep -o 'value="keel_[A-Za-z0-9_-]*"' <<<"$page" | cut -d'"' -f2)
page=$(curl -s -b "$T/ada" -H "$O" --data-urlencode "name=laptop" --data-urlencode "write=on" --data-urlencode "password=password-ada" "$B/settings/tokens")
RW=$(grep -o 'value="keel_[A-Za-z0-9_-]*"' <<<"$page" | cut -d'"' -f2)
check "creating tokens needs the password" contains "$(curl -s -b "$T/ada" -H "$O" -d name=x "$B/settings/tokens")" "Enter your password"
check "so does changing the email" contains "$(curl -s -b "$T/ada" -H "$O" -d email=evil@example.com -d password=wrong "$B/settings/account/email")" "password is incorrect"
check "tokens are shown once" bash -c "[ -n '$RO' ] && [ -n '$RW' ] && ! curl -s -b '$T/ada' '$B/settings/tokens' | grep -q '$RW'"
check "read-only token clones private repo" git clone -q "http://ada:$RO@127.0.0.1:$HTTP_PORT/ada/secret.git" "$T/c2"
echo change >>"$W/README.md" && git -C "$W" commit -qam "Second"
check "read-only token cannot push" bash -c "! git -C '$W' push -q 'http://ada:$RO@127.0.0.1:$HTTP_PORT/ada/engine.git' main"
check "write token pushes (token as username)" git -C "$W" push -q "http://$RW:x@127.0.0.1:$HTTP_PORT/ada/engine.git" main
check "wrong token is refused" bash -c "! git ls-remote -q 'http://ada:keel_nope@127.0.0.1:$HTTP_PORT/ada/secret.git'"

echo "== git over SSH"
check "adding SSH keys needs the password" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "key=$(cat "$T/key.pub")" --data-urlencode password=wrong "$B/settings/keys")" "password is incorrect"
check "add SSH key" is "$(post "$T/ada" /settings/keys "key=$(cat "$T/key.pub")" password=password-ada)" 303
echo ssh >>"$W/README.md" && git -C "$W" commit -qam "Over SSH"
check "push over SSH" git -C "$W" push -q "ssh://git@127.0.0.1:$SSH_PORT/ada/engine.git" main
check "clones over SSH can leave out files too" bash -c "[ '$(partial blob:none "ssh://git@127.0.0.1:$SSH_PORT/ada/engine.git")' -gt 0 ]"

echo "== blame"
page=$(curl -s "$B/ada/engine/blame/main/README.md")
check "blame names each line's commit" contains "$page" '>Initial commit</a>'
check "for every commit that changed it" contains "$page" '>Over SSH</a>'
check "and links to the blame before it" contains "$page" 'class="blame-prior" href="/ada/engine/blame/'
check "files link to their blame" contains "$(curl -s "$B/ada/engine/blob/main/README.md")" '/ada/engine/blame/main/README.md'
check "directories go to the tree" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/blame/main/src")" "$B/ada/engine/tree/main/src"
check "private repositories stay hidden" is "$(status "$B/ada/secret/blame/main/README.md")" 404

echo "== file view"
check "files show the file tree" contains "$(curl -s "$B/ada/engine/blob/main/src/main.rs")" 'class="file-tree"'
check "with the file marked" contains "$(curl -s "$B/ada/engine/blob/main/src/main.rs")" 'main.rs</a>' 
check "folders load when opened" contains "$(curl -s "$B/ada/engine/tree-list/main/src")" '"name":"main.rs"'
check "raw files download" contains "$(curl -sI "$B/ada/engine/raw/main/README.md?download=1" | tr -d '\r')" 'attachment; filename="README.md"'
check "authors link to their commits" contains "$(curl -s "$B/ada/engine/commits/main")" '/ada/engine/commits/main?author='
check "a file's history, with a slash too many" contains "$(curl -s "$B/ada/engine/commits/main//README.md")" "commit-summary"
check "but not of what can't be there" is "$(for p in main/%2e%2e main/a%00b 'main?author=a%00b'; do status "$B/ada/engine/commits/$p"; echo; done | paste -sd' ')" "404 404 404"
check "which shows only theirs" contains "$(curl -s "$B/ada/engine/commits/main?author=ada@example.com")" 'Commits by'
check "and nobody else's" bash -c "! curl -s '$B/ada/engine/commits/main?author=nobody@example.com' | grep -q commit-summary"
check "the front page counts branches and tags" contains "$(curl -s "$B/ada/engine")" 'class="ref-count" href="/ada/engine/branches"'
CSS=$(curl -s "$B/" | grep -o '/static/style.css?v=[0-9a-f]*')
check "static files come compressed once" contains "$(curl -s -o /dev/null -D - -H 'Accept-Encoding: br' "$B$CSS" | tr -d '\r')" 'content-encoding: br'
check "or not, for clients that don't ask" is "$(curl -s "$B$CSS" | head -c 7)" '/* keel'
check "favicon.ico leads to the icon" is "$(status "$B/favicon.ico")" 308
check "pages say which links to load ahead" contains "$(curl -sI "$B/ada/engine" | tr -d '\r')" 'speculation-rules: "/static/speculation-rules.json'
check "the rules are JSON" bash -c "curl -s '$B/static/speculation-rules.json' | python3 -c 'import json,sys; json.load(sys.stdin)'"
check "people describe themselves" is "$(post "$T/ada" /settings/profile/about full_name="Ada Lovelace" bio="Writes programs." location=London website=https://ada.example.com)" 303
check "on their profile" contains "$(curl -s "$B/ada")" '<span class="person-name">Ada Lovelace</span>'
check "with a contribution calendar" contains "$(curl -s "$B/ada")" 'contributions in the last year'
check "websites are links only with https" contains "$(curl -s -b "$T/ada" -H "$O" -d website=javascript:alert -d full_name=x "$B/settings/profile/about")" 'starting with https://'
check "the API says so too" contains "$(curl -s "$B/api/v1/users/ada")" '"location":"London"'
check "the repositories tab lists them" contains "$(curl -s "$B/ada?tab=repositories")" 'href="/ada/engine"'
check "folders show the file tree" contains "$(curl -s "$B/ada/engine/tree/main/src")" 'class="file-tree"'
check "branches link their authors" contains "$(curl -s "$B/ada/engine/branches")" '/ada/engine/commits?author='
check "pages below the tabs don't repeat the description" bash -c "! curl -s '$B/ada/engine/issues' | grep -q 'repo-desc'"
check "clone over SSH" git clone -q "ssh://git@127.0.0.1:$SSH_PORT/ada/engine.git" "$T/c3"

echo "== collaborators"
signup eve "$T/eve"
check "bob can't see ada/secret" is "$(status -b "$T/bob" "$B/ada/secret")" 404
check "bob can't open settings" is "$(status -b "$T/bob" "$B/ada/engine/settings")" 403
check "invite bob as a reader" is "$(post "$T/ada" /ada/secret/collaborators username=bob role=read)" 303
check "who isn't in yet" is "$(status -b "$T/bob" "$B/ada/secret")" 404
INBOX=$(curl -s -b "$T/bob" "$B/notifications")
check "but hears of it" contains "$INBOX" 'invited you to <strong>ada/secret</strong> with read access'
check "also next to the bell" contains "$INBOX" '<span class="unread-count">1</span>'
check "he accepts" is "$(accept "$T/bob")" 303
check "unknown collaborator is rejected" contains "$(curl -s -b "$T/ada" -H "$O" -d "username=nobody&role=read" "$B/ada/secret/collaborators")" "no user named"
check "reader sees private repo" is "$(status -b "$T/bob" "$B/ada/secret")" 200
check "reader clones private repo" git clone -q "http://bob:password-bob@127.0.0.1:$HTTP_PORT/ada/secret.git" "$T/c4"
check "reader can't push" bash -c "! git -C '$W' push -q 'http://bob:password-bob@127.0.0.1:$HTTP_PORT/ada/secret.git' main"
check "make bob a writer" is "$(post "$T/ada" /ada/secret/collaborators username=bob role=write)" 303
check "writer pushes" git -C "$W" push -q "http://bob:password-bob@127.0.0.1:$HTTP_PORT/ada/secret.git" main
check "writer can't open settings" is "$(status -b "$T/bob" "$B/ada/secret/settings")" 403
check "eve still can't see it" is "$(status -b "$T/eve" "$B/ada/secret")" 404

echo "== organizations"
check "create org" is "$(post "$T/ada" /org/new name=acme)" 303
check "org page" contains "$(curl -s "$B/acme")" 'class="org-head"'
check "org name is taken for users" contains "$(curl -s -H "$O" -d "username=acme&email=x@example.com&password=password-x" "$B/register")" "taken"
check "org can't sign in" contains "$(curl -s -H "$O" -d "login=acme&password=" "$B/login")" "Incorrect"
check "create private org repo" is "$(post "$T/ada" /new owner=acme name=tool private=on)" 303
check "non-member can't create org repos" is "$(post "$T/eve" /new owner=acme name=evil)" 403
check "non-member can't see private org repo" is "$(status -b "$T/eve" "$B/acme/tool")" 404
check "invite eve as a member, who accepts" is "$(post "$T/ada" /org/acme/members username=eve role=member)$(accept "$T/eve")" 303303
check "member sees org repo" is "$(status -b "$T/eve" "$B/acme/tool")" 200
check "member pushes to org repo" git -C "$W" push -q "http://eve:password-eve@127.0.0.1:$HTTP_PORT/acme/tool.git" main
check "member can't administer org" is "$(status -b "$T/eve" "$B/org/acme/settings")" 403
check "member can't change repo settings" is "$(status -b "$T/eve" "$B/acme/tool/settings")" 403
check "last owner can't leave" contains "$(curl -s -b "$T/ada" -H "$O" -X POST "$B/org/acme/members/1/remove")" "at least one owner"
check "org with repos can't be deleted" contains "$(curl -s -b "$T/ada" -H "$O" -X POST "$B/org/acme/delete")" "repositories first"
check "home lists org repos for members" contains "$(curl -s -b "$T/eve" "$B/")" "acme/<strong>tool"
check "owners describe the org" is "$(post "$T/ada" /org/acme/settings/profile/about full_name="Acme Inc" bio="We make tools." location=Berlin website=https://acme.example.com)" 303
check "members can't" is "$(post "$T/eve" /org/acme/settings/profile/about full_name=Evil)" 403
curl -s "$B/acme" >"$T/org.html"
check "the org page shows who it is" bash -c "grep -q 'Acme Inc' '$T/org.html' && grep -q 'We make tools.' '$T/org.html' && grep -q 'acme.example.com' '$T/org.html'"
check "anonymous visitors don't see its projects" bash -c "! grep -q '/org/acme/projects' '$T/org.html'"
check "members do" contains "$(curl -s -b "$T/eve" "$B/acme")" 'href="/org/acme/projects"'
check "the projects page has the org's tabs" contains "$(curl -s -b "$T/eve" "$B/org/acme/projects")" 'class="tabs org-tabs"'
check "the people tab lists members" contains "$(curl -s "$B/acme?tab=people")" 'href="/eve"'
check "the overview has its people" contains "$(curl -s "$B/acme")" 'class="org-people"'
check "org repositories can be searched" contains "$(curl -s -b "$T/eve" "$B/acme?tab=repositories&q=too")" "acme/<strong>tool"
check "with nothing found" contains "$(curl -s -b "$T/eve" "$B/acme?tab=repositories&q=zzz")" "No repositories match"
check "and by type" contains "$(curl -s -b "$T/eve" "$B/acme?tab=repositories&type=forks")" "No repositories match"
check "people's repositories too" contains "$(curl -s "$B/ada?tab=repositories&q=eng&sort=name")" "ada/<strong>engine"
check "eve makes an organization" is "$(post "$T/eve" /org/new name=many)" 303
made=$(for i in $(seq 10 41); do post "$T/eve" /new owner=many name="part-$i" private=on; done)
check "with many repositories" is "$made" "$(printf '303%.0s' $(seq 32))"
check "30 of them fit on a page" is "$(curl -s -b "$T/eve" "$B/many?tab=repositories&q=part&sort=name" | grep -c 'class="repo-link"')" 30
check "which leads to the next" contains "$(curl -s -b "$T/eve" "$B/many?tab=repositories&q=part&sort=name")" 'q=part&#38;sort=name&#38;page=2">Next'
check "with the rest" is "$(curl -s -b "$T/eve" "$B/many?tab=repositories&q=part&sort=name&page=2" | grep -o 'many/<strong>part-[0-9]*' | tr '\n' ' ')" "many/<strong>part-40 many/<strong>part-41 "
check "the API describes the org" contains "$(curl -s "$B/api/v1/orgs/acme")" '"description":"We make tools."'
check "users aren't orgs there" is "$(status "$B/api/v1/orgs/ada")" 404

echo "== issues"
check "anonymous can't open issues" is "$(status "$B/ada/engine/issues/new")" 303
check "bob opens an issue" is "$(post "$T/bob" /ada/engine/issues title="It crashes" body="Steps: run it. cc @ada")" 303
check "issue page" contains "$(curl -s "$B/ada/engine/issues/1")" "It crashes"
check "mentions are linked" contains "$(curl -s "$B/ada/engine/issues/1")" 'href="/ada"'
check "ada comments referencing it" is "$(post "$T/ada" /ada/engine/issues/1/comments body="Duplicate of #1?" action=comment)" 303
check "references are linked" contains "$(curl -s "$B/ada/engine/issues/1")" 'href="/ada/engine/issues/1"'
check "eve can't close bob's issue" is "$(post "$T/eve" /ada/engine/issues/1/comments action=close)" 403
check "eve can't edit it" is "$(status -b "$T/eve" "$B/ada/engine/issues/1/edit")" 403
check "author closes with a comment" is "$(post "$T/bob" /ada/engine/issues/1/comments body=Fixed action=close)" 303
check "closed issue is listed as closed" contains "$(curl -s "$B/ada/engine/issues?state=closed")" "It crashes"
check "timeline shows the close event" contains "$(curl -s "$B/ada/engine/issues/1")" "closed this"
check "owner reopens" is "$(post "$T/ada" /ada/engine/issues/1/comments action=reopen)" 303
check "author edits title" is "$(post "$T/bob" /ada/engine/issues/1/edit title="It crashes on start" body=Steps)" 303
check "open count in tab" contains "$(curl -s "$B/ada/engine")" '<span class="count">1</span>'
check "issues of private repos stay hidden" is "$(status -b "$T/eve" "$B/ada/secret/issues")" 404

echo "== pull requests"
ADA_HTTP="http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/engine.git"
git -C "$W" pull -q "$ADA_HTTP" main
git -C "$W" checkout -q -b feature/fast
echo "fast" >"$W/fast.txt" && git -C "$W" add -A && git -C "$W" commit -qm "Add fast path"
echo "faster" >>"$W/fast.txt" && git -C "$W" commit -qam "Make it faster"
git -C "$W" push -q "$ADA_HTTP" feature/fast
check "compare shows commits" contains "$(curl -s "$B/ada/engine/compare/main...feature/fast")" "Make it faster"
check "readers can't open one for somebody else's branch" contains "$(curl -s -b "$T/bob" -H "$O" -d "base=main&head=feature/fast&title=x" "$B/ada/engine/pulls")" "Only people who can push to ada/engine can open"
check "and are told so before" contains "$(curl -s -b "$T/bob" "$B/ada/engine/compare/main...feature/fast")" "push them to a fork"
check "ada opens a pull request" is "$(post "$T/ada" /ada/engine/pulls base=main head=feature/fast title="Fast path" body="Speeds things up")" 303
PR=$(curl -s "$B/ada/engine/pulls" | grep -o 'href="/ada/engine/pull/[0-9]*"' | head -1 | grep -o '[0-9]*')
check "pull request page" contains "$(curl -s "$B/ada/engine/pull/$PR")" "wants to merge 2 commits"
check "files tab" contains "$(curl -s "$B/ada/engine/pull/$PR/files")" "fast.txt"
check "duplicate pull request is refused" contains "$(curl -s -b "$T/ada" -H "$O" -d "base=main&head=feature/fast&title=x" "$B/ada/engine/pulls")" "already open"
check "issue URL redirects to pull" is "$(status "$B/ada/engine/issues/$PR")" 303
check "and the other way round" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/pull/1/files")" "$B/ada/engine/issues/1"
check "pull ref is fetchable" git -C "$T/c1" fetch -q origin "refs/pull/$PR/head"
check "pushing to pull refs is refused" bash -c "! git -C '$W' push -q '$ADA_HTTP' HEAD:refs/pull/$PR/head"
git -C "$W" replace "$(git -C "$W" rev-parse HEAD~1)" HEAD
check "pushing replace refs is refused" bash -c "! git -C '$W' push -q '$ADA_HTTP' 'refs/replace/*:refs/replace/*'"
git -C "$W" replace -d "$(git -C "$W" rev-parse HEAD~1)"
check "merge box offers merging" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PR")" "no conflicts"
check "bob can't merge" is "$(post "$T/bob" /ada/engine/pull/$PR/merge style=merge)" 403
check "ada squash-merges" is "$(post "$T/ada" /ada/engine/pull/$PR/merge style=squash delete_branch=on)" 303
check "pull request is merged" contains "$(curl -s "$B/ada/engine/pull/$PR")" "merged 2 commits into"
check "main has the change" is "$(curl -s "$B/ada/engine/raw/main/fast.txt" | tail -1)" faster
check "branch was deleted" is "$(git ls-remote "$B/ada/engine.git" refs/heads/feature/fast | wc -l)" 0
check "merged files tab still works" contains "$(curl -s "$B/ada/engine/pull/$PR/files")" "fast.txt"

git -C "$W" checkout -q main && git -C "$W" pull -q "$ADA_HTTP" main
git -C "$W" checkout -q -b conflict && echo "theirs" >"$W/README.md" && git -C "$W" commit -qam "Rewrite readme"
git -C "$W" push -q "$ADA_HTTP" conflict
git -C "$W" checkout -q main && echo "ours" >"$W/README.md" && git -C "$W" commit -qam "Also rewrite readme"
git -C "$W" push -q "$ADA_HTTP" main
check "open conflicting pull request" is "$(post "$T/ada" /ada/engine/pulls base=main head=conflict title=Conflict)" 303
PR2=$((PR + 1))
check "conflicts are reported" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PR2")" "README.md"
check "conflicting merge is refused" contains "$(curl -s -b "$T/ada" -H "$O" -d style=merge "$B/ada/engine/pull/$PR2/merge")" "There are conflicts with main"
git -C "$W" push -q "$ADA_HTTP" "$(git -C "$W" commit-tree -m "Another start" "HEAD^{tree}"):refs/heads/apart"
check "branches with nothing in common compare" contains "$(curl -s -b "$T/ada" "$B/ada/engine/compare/main...apart")" "Another start"
check "but can't be merged" contains "$(curl -s -b "$T/ada" -H "$O" -d "base=main&head=apart&title=x" "$B/ada/engine/pulls")" "have no commit in common"
git -C "$W" push -q "$ADA_HTTP" :apart

git -C "$W" checkout -q -b manual && echo "manual" >"$W/manual.txt" && git -C "$W" add -A && git -C "$W" commit -qm "Manual"
git -C "$W" push -q "$ADA_HTTP" manual
check "open pull request to merge by hand" is "$(post "$T/ada" /ada/engine/pulls base=main head=manual title=Manual)" 303
MANUAL=$(curl -s "$B/ada/engine/pulls" | grep -o 'href="/ada/engine/pull/[0-9]*"' | head -1 | grep -o '[0-9]*')
PR3=$((PR + 2))
git -C "$W" push -q "$ADA_HTTP" manual:main
merged() { for _ in $(seq 1 50); do curl -s "$B/ada/engine/pull/$PR3" | grep -q "merged 1 commit" && return 0; sleep 0.1; done; return 1; }
check "merging with git push is detected" merged

echo "== code search"
eventually_contains() { # <url> <text>: retries for up to 5s (indexing is asynchronous)
    for _ in $(seq 1 50); do curl -s "$1" | grep -q -- "$2" && return 0; sleep 0.1; done
    echo "missing '$2' in $1"
    return 1
}
eventually_contains_as() { # <cookies> <url> <text>: the same, signed in
    for _ in $(seq 1 50); do curl -s -b "$1" "$2" | grep -q -- "$3" && return 0; sleep 0.1; done
    echo "missing '$3' in $2"
    return 1
}
check "repo search finds content" eventually_contains "$B/ada/engine/search?q=faster" "fast.txt"
check "matches are highlighted" contains "$(curl -s "$B/ada/engine/search?q=faster")" "<mark>faster</mark>"
check "search is case-insensitive" contains "$(curl -s "$B/ada/engine/search?q=FN+MAIN")" "src/main.rs"
check "global search finds public code" contains "$(curl -s -b "$T/eve" "$B/search?q=fn+main")" "ada/engine"
check "long searches are refused" contains "$(curl -s "$B/search?q=$(printf 'abc%.0s' $(seq 100))")" "at most 256 characters"
check "global search hides private repos" bash -c "! curl -s -b '$T/eve' '$B/search?q=fn+main' | grep -q 'ada/secret'"
check "collaborators find private code" contains "$(curl -s -b "$T/bob" "$B/search?q=fn+main")" "ada/secret"
check "short queries are explained" contains "$(curl -s "$B/search?q=fn")" "at least 3"
git -C "$W" checkout -q -b searchable main
printf 'let zebra_marker = 42;\n' >"$W/zoo.rs" && git -C "$W" add -A && git -C "$W" commit -qm "Add zoo"
git -C "$W" push -q "$ADA_HTTP" searchable && git -C "$W" checkout -q main
check "other branches are searchable" contains "$(curl -s "$B/ada/engine/search?q=zebra_marker&ref=searchable")" "zoo.rs"
check "the default branch doesn't have it" contains "$(curl -s "$B/ada/engine/search?q=zebra_marker")" "No code matches"
check "and still finds the rest on the branch" contains "$(curl -s "$B/ada/engine/search?q=fn+main&ref=searchable")" "src/main.rs"
check "regular expressions" contains "$(curl -s "$B/ada/engine/search?q=zebra_%5Cw%2B+%3D+%5Cd%2B&regex=1&ref=searchable")" "<mark>zebra_marker = 42</mark>"
check "written /like this/" contains "$(curl -s "$B/ada/engine/search?q=%2Ffn%5Cs%2Bmain%2F")" "src/main.rs"
check "without literal text in one repository" contains "$(curl -s "$B/ada/engine/search?q=%5Cd%7B2%7D&regex=1&ref=searchable")" "zoo.rs"
check "invalid expressions are explained" contains "$(curl -s "$B/ada/engine/search?q=(&regex=1")" "valid regular expression"
check "global regular expressions" contains "$(curl -s "$B/search?q=fn%5Cs%2Bmain&regex=1")" "src/main.rs"
check "need literal text" contains "$(curl -s "$B/search?q=%5Cd%2B&regex=1")" "literal text"

echo "== forks"
check "bob forks ada/engine" is "$(post "$T/bob" /ada/engine/fork owner=bob name=engine)" 303
check "fork names its parent" contains "$(curl -s "$B/bob/engine")" "forked from"
check "it has the same branches and tags" is "$(git ls-remote --heads --tags "$B/bob/engine.git")" "$(git ls-remote --heads --tags "$B/ada/engine.git")"
check "forks are listed" contains "$(curl -s "$B/ada/engine/forks")" "bob/<strong>engine"
check "can't fork into the same account" contains "$(curl -s -b "$T/bob" -H "$O" -d "owner=bob&name=engine2" "$B/bob/engine/fork")" "forked into the account"
check "fork a private repo" is "$(post "$T/bob" /ada/secret/fork owner=bob name=secret)" 303
check "forks of private repos are private" is "$(status -b "$T/eve" "$B/bob/secret")" 404
check "and stay private" contains "$(curl -s -b "$T/bob" -H "$O" -d "description=" "$B/bob/secret/settings")" "stay private"
BOB_FORK="http://bob:password-bob@127.0.0.1:$HTTP_PORT/bob/engine.git"
BOB_GIT="git -C $T/fork -c user.name=Bob -c user.email=bob@example.com"
check "clone the fork" git clone -q "$BOB_FORK" "$T/fork"
echo "from bob" >"$T/fork/bob.txt" && $BOB_GIT add -A && $BOB_GIT commit -qm "Add bob.txt"
check "push a branch to the fork" $BOB_GIT push -q origin HEAD:topic
check "compare across forks" contains "$(curl -s "$B/ada/engine/compare/main...bob/engine:topic")" "Add bob.txt"
check "compare form picks the fork" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/compare?base=main&head_repo=bob/engine&head=topic")" "$B/ada/engine/compare/main...bob/engine:topic"
check "open a pull request from the fork" is "$(post "$T/bob" /ada/engine/pulls base=main head=bob/engine:topic title="From the fork")" 303
FPR=$(curl -s "$B/ada/engine/pulls" | grep -o 'href="/ada/engine/pull/[0-9]*"' | head -1 | grep -o '[0-9]*')
check "pull request names the fork's branch" contains "$(curl -s "$B/ada/engine/pull/$FPR")" "bob:topic"
echo "more" >>"$T/fork/bob.txt" && $BOB_GIT commit -qam "More from bob"
$BOB_GIT push -q origin HEAD:topic
check "pushing to the fork updates the pull request" eventually_contains "$B/ada/engine/pull/$FPR/commits" "More from bob"
check "and its conversation says who did" eventually_contains "$B/ada/engine/pull/$FPR" "bob</a> pushed new commits"
check "ada closes it" is "$(post "$T/ada" /ada/engine/issues/$FPR/comments action=close)" 303
check "it still shows its changes" contains "$(curl -s "$B/ada/engine/pull/$FPR/files")" "from bob"
check "bob, whom she refused, can't reopen it" is "$(post "$T/bob" /ada/engine/issues/$FPR/comments action=reopen body=Please)" 403
check "nor is it offered" bash -c "! curl -s -b '$T/bob' '$B/ada/engine/pull/$FPR' | grep -q 'value=\"reopen\"'"
check "ada can" is "$(post "$T/ada" /ada/engine/issues/$FPR/comments action=reopen)" 303
check "the fork's commits are fetchable from the base" git -C "$T/c1" fetch -q origin "refs/pull/$FPR/head"
THEIRS=$(git -C "$T/fork" rev-parse HEAD)
check "their pages there say where they come from" contains "$(curl -s "$B/ada/engine/commit/$THEIRS")" "This commit comes from pull request <a href=\"/ada/engine/pull/$FPR\">"
check "not in the fork" bash -c "! curl -s '$B/bob/engine/commit/$THEIRS' | grep -q 'comes from pull request'"
EVE_ID=$(curl -s "$B/api/v1/users/eve" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
post "$T/bob" /bob/secret/collaborators username=eve role=read >/dev/null && accept "$T/eve" >/dev/null
check "someone who reads a private fork" is "$(status -b "$T/eve" "$B/bob/secret")" 200
check "isn't told a parent they can't see" bash -c "! curl -s -b '$T/eve' '$B/bob/secret' | grep -q 'forked from'"
check "its owner, who can, is" contains "$(curl -s -b "$T/bob" "$B/bob/secret")" "forked from"
post "$T/bob" "/bob/secret/collaborators/$EVE_ID/remove" x=1 >/dev/null
check "eve forks ada/engine too" is "$(post "$T/eve" /ada/engine/fork owner=eve name=engine)" 303
check "and makes her fork private" is "$(post "$T/eve" /eve/engine/settings description= private=on)" 303
git clone -q "$B/ada/engine.git" "$T/hush" && echo hush >"$T/hush/hush.txt" && git -C "$T/hush" add -A && git -C "$T/hush" commit -qm "Private work"
git -C "$T/hush" push -q "http://eve:password-eve@127.0.0.1:$HTTP_PORT/eve/engine.git" HEAD:hush
check "its branches compare with the public parent" contains "$(curl -s -b "$T/eve" "$B/ada/engine/compare/main...eve/engine:hush")" "Private work"
check "but a pull request would publish them" contains "$(curl -s -b "$T/eve" "$B/ada/engine/compare/main...eve/engine:hush")" "would make these commits public"
check "so it's refused" contains "$(curl -s -b "$T/eve" -H "$O" -d base=main -d head=eve/engine:hush -d title=Oops "$B/ada/engine/pulls")" "eve/engine is private"
check "and they stay out of the public repository" bash -c "! git ls-remote '$B/ada/engine.git' | grep -q $(git -C "$T/hush" rev-parse HEAD)"

echo "== labels and assignees"
check "repos start with labels" contains "$(curl -s "$B/ada/engine/labels")" "good first issue"
check "readers can't create labels" is "$(post "$T/bob" /ada/engine/labels name=perf color=orange)" 403
check "create a label" is "$(post "$T/ada" /ada/engine/labels name=perf color=orange description=Speed)" 303
check "unknown colors are rejected" contains "$(curl -s -b "$T/ada" -H "$O" -d "name=x&color=chartreuse" "$B/ada/engine/labels")" "Choose one of the colors"
LBUG=$(curl -s -b "$T/ada" "$B/ada/engine/labels" | grep -o 'labels/[0-9]*/delete' | head -1 | grep -o '[0-9]*')
check "readers can't label issues" is "$(post "$T/bob" /ada/engine/issues/1/labels "label=$LBUG")" 403
check "label an issue" is "$(post "$T/ada" /ada/engine/issues/1/labels "label=$LBUG")" 303
check "label shows on the issue" contains "$(curl -s "$B/ada/engine/issues/1")" 'class="label label-red"'
check "labeling is in the timeline" contains "$(curl -s "$B/ada/engine/issues/1")" "added"
check "filter by label" contains "$(curl -s "$B/ada/engine/issues?state=open&label=bug")" "It crashes on start"
check "filter leaves others out" bash -c "! curl -s '$B/ada/engine/issues?label=question' | grep -q 'It crashes'"
ADA_ID=$(curl -s -b "$T/ada" "$B/ada/engine/issues/1" | grep -o 'name="user" value="[0-9]*"' | head -1 | grep -o '[0-9]*')
check "ada self-assigns" is "$(post "$T/ada" /ada/engine/issues/1/assignees "user=$ADA_ID")" 303
check "assignment is in the timeline" contains "$(curl -s "$B/ada/engine/issues/1")" "self-assigned this"
check "filter by assignee" contains "$(curl -s "$B/ada/engine/issues?assignee=ada")" "It crashes on start"

echo "== code review"
FILES=$(curl -s -b "$T/ada" "$B/ada/engine/pull/$FPR/files")
HEAD=$(grep -o 'name="head" value="[0-9a-f]*"' <<<"$FILES" | head -1 | cut -d'"' -f4)
check "diff lines offer comments" contains "$FILES" 'class="add-comment"'
check "comment on a line" is "$(post "$T/ada" /ada/engine/pull/$FPR/comments path=bob.txt side=new line=1 "head=$HEAD" body="Why bob?")" 303
check "comment shows in the diff" contains "$(curl -s "$B/ada/engine/pull/$FPR/files")" "Why bob?"
check "and in the conversation, with context" contains "$(curl -s "$B/ada/engine/pull/$FPR")" "from bob"
STALE=$(posted "$T/ada" /ada/engine/pull/$FPR/comments path=bob.txt side=new line=1 head=0000000000000000000000000000000000000000 "body=Older than that")
check "comments on a stale diff are refused" contains "$STALE" "New commits were pushed while you were writing"
check "with the comment on its line again" contains "$STALE" "^Older than that</textarea>"
check "comments outside the diff are refused" contains "$(posted "$T/ada" /ada/engine/pull/$FPR/comments path=README.md side=new line=1 "head=$HEAD" "body=Off the diff")" "^Off the diff</textarea>"
THREAD=$(curl -s "$B/ada/engine/pull/$FPR" | grep -o 'id="thread-[0-9]*"' | head -1 | grep -o '[0-9]*')
check "reply in the thread" is "$(post "$T/bob" /ada/engine/pull/$FPR/comments/$THREAD/reply body="Because." back=files)" 303
check "reply shows in the diff" contains "$(curl -s "$B/ada/engine/pull/$FPR/files")" "Because."
check "authors can't approve their own pull request" contains "$(posted "$T/bob" /ada/engine/pull/$FPR/review verdict=approve "body=Looks great")" "^Looks great</textarea>"
check "nor is that saved" bash -c "! curl -s '$B/ada/engine/pull/$FPR' | grep -q 'Looks great'"
check "request changes" is "$(post "$T/ada" /ada/engine/pull/$FPR/review verdict=request_changes body="Needs a test")" 303
check "review is in the conversation" contains "$(curl -s "$B/ada/engine/pull/$FPR")" "requested changes"
review_is() { # <outdated|current>: what ada's review is shown as
    local shown; shown=$(curl -s "$B/ada/engine/pull/$FPR" | grep '<strong>ada</strong> ')
    if grep -q "newer commits since" <<<"$shown"; then [ "$1" = outdated ]; else [ -n "$shown" ] && [ "$1" = current ]; fi
}
check "it's about the newest commit" review_is current
echo "changed" >"$T/fork/bob.txt" && $BOB_GIT commit -qam "Change bob.txt"
$BOB_GIT push -q origin HEAD:topic
check "changing the line outdates the comment" eventually_contains "$B/ada/engine/pull/$FPR" 'class="thread outdated"'
check "and the review" review_is outdated
check "approve" is "$(post "$T/ada" /ada/engine/pull/$FPR/review verdict=approve)" 303
check "approval shows in the merge box" contains "$(curl -s "$B/ada/engine/pull/$FPR")" "approved these changes"
check "for the newest commit" review_is current
chmod +x "$T/fork/bob.txt" && $BOB_GIT commit -qam "Change bob.txt" --amend
$BOB_GIT push -qf origin HEAD:topic
check "force pushes are announced as such" eventually_contains "$B/ada/engine/pull/$FPR" "bob</a> replaced the branch with a force push"
check "files that become executable say so" contains "$(curl -s "$B/ada/engine/pull/$FPR/files")" '<span class="badge">executable</span>'
check "merge the fork's pull request" is "$(post "$T/ada" /ada/engine/pull/$FPR/merge style=merge delete_branch=on)" 303
check "it is merged" contains "$(curl -s "$B/ada/engine/pull/$FPR")" "merged 3 commits into"
check "main has the fork's change" is "$(curl -s "$B/ada/engine/raw/main/bob.txt")" changed
# ada is the site admin (the first account), but nobody gave her the fork.
check "the fork's branch is bob's to delete" is "$(git ls-remote "$BOB_FORK" refs/heads/topic 2>/dev/null | wc -l)" 1

echo "== webhooks"
# A receiver that saves each request's event, signature and body, and
# serves an image and a page for the image proxy.
HOOK_PORT=$((HTTP_PORT + 2))
mkdir -p "$T/hooks"
python3 - "$HOOK_PORT" "$T/hooks" <<'PY' &
import http.server, sys, itertools
port, out = int(sys.argv[1]), sys.argv[2]
n = itertools.count()
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        i = next(n)
        open(f"{out}/{i}.json", "wb").write(body)
        open(f"{out}/{i}.hdr", "w").write(f"{self.headers['X-GitHub-Event']} {self.headers.get('X-Hub-Signature-256', '')}\n")
        self.send_response(200); self.end_headers(); self.wfile.write(b"thanks")
    def do_GET(self):
        kind, body = {"/dot.png": ("image/png", bytes.fromhex("89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d4944415478da63f8ffff3f0005fe02fea7d6a4b70000000049454e44ae426082")),
                      "/page.html": ("text/html", b"<script>alert(1)</script>")}.get(self.path, ("text/plain", b"hi"))
        self.send_response(200); self.send_header("Content-Type", kind); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
PY
HOOK_PID=$!
for _ in $(seq 1 50); do curl -s -o /dev/null "http://127.0.0.1:$HOOK_PORT/" && break; sleep 0.1; done
received() { # received <event> <text>: waits up to 5s for a delivery of <event> containing <text>
    for _ in $(seq 1 50); do
        for h in "$T"/hooks/*.hdr; do
            [ -e "$h" ] || continue
            if grep -q "^$1 " "$h" && grep -q -- "$2" "${h%.hdr}.json"; then echo "${h%.hdr}"; return 0; fi
        done
        sleep 0.1
    done
    echo "no $1 delivery containing '$2'"
    return 1
}
check "readers can't manage webhooks" is "$(status -b "$T/bob" "$B/ada/engine/settings/hooks")" 403
check "add a webhook" is "$(post "$T/ada" /ada/engine/settings/hooks "url=http://127.0.0.1:$HOOK_PORT/hook" secret=s3cret which=all active=on)" 303
check "it gets pinged" received ping '"zen"'
git -C "$W" checkout -q main && git -C "$W" fetch -q "$ADA_HTTP" main && git -C "$W" reset -q --hard FETCH_HEAD
echo "hooked" >>"$W/README.md" && git -C "$W" commit -qam "Hooked commit"
git -C "$W" push -q "$ADA_HTTP" main
check "push is delivered" received push '"message":"Hooked commit"'
D=$(received push '"message":"Hooked commit"')
check "deliveries are signed" is "$(cut -d' ' -f2 "$D.hdr")" "sha256=$(openssl dgst -sha256 -hmac s3cret -r "$D.json" | cut -d' ' -f1)"
check "opening an issue is delivered" is "$(post "$T/bob" /ada/engine/issues title="Hook me" body="cc @eve")" 303
check "issues event" received issues '"title":"Hook me"'
HOOK_ISSUE=$(curl -s "$B/ada/engine/issues" | grep -o 'href="/ada/engine/issues/[0-9]*"' | head -1 | grep -o '[0-9]*')
check "bob comments on it" is "$(post "$T/bob" "/ada/engine/issues/$HOOK_ISSUE/comments" body="Hook this")" 303
check "the event says what he is to the repository" received issue_comment '"author_association":"NONE"'
HOOK=$(curl -s -b "$T/ada" "$B/ada/engine/settings/hooks" | grep -o 'settings/hooks/[0-9]*' | head -1 | grep -o '[0-9]*$')
logged() { for _ in $(seq 1 50); do curl -s -b "$T/ada" "$B/ada/engine/settings/hooks/$HOOK" | grep -q "HTTP 200" && return 0; sleep 0.1; done; return 1; }
check "delivery log shows the response" logged
DELIVERY=$(curl -s -b "$T/ada" "$B/ada/engine/settings/hooks/$HOOK" | grep -o 'deliveries/[0-9]*/redeliver' | head -1 | grep -o '[0-9]*')
BEFORE=$(ls "$T"/hooks/*.json | wc -l)
check "redeliver" is "$(post "$T/ada" "/ada/engine/settings/hooks/$HOOK/deliveries/$DELIVERY/redeliver" x=1)" 303
redelivered() { for _ in $(seq 1 50); do [ "$(ls "$T"/hooks/*.json | wc -l)" -gt "$BEFORE" ] && return 0; sleep 0.1; done; return 1; }
check "redelivery arrives" redelivered
check "invalid URLs are rejected" contains "$(curl -s -b "$T/ada" -H "$O" -d "url=ftp://x&which=push" "$B/ada/engine/settings/hooks")" "start with http"
check "another server doesn't get the secret unasked" contains "$(posted "$T/ada" "/ada/engine/settings/hooks/$HOOK" "url=http://localhost:$HOOK_PORT/hook" which=all active=on)" "enter the secret again, or remove it"
check "org owners add organization webhooks" is "$(post "$T/ada" /org/acme/settings/hooks "url=http://127.0.0.1:$HOOK_PORT/org" which=push active=on)" 303
check "members can't" is "$(status -b "$T/eve" "$B/org/acme/settings/hooks")" 403
git -C "$W" push -q -f "http://ada:password-ada@127.0.0.1:$HTTP_PORT/acme/tool.git" main
check "pushes to its repositories reach it" received push '"full_name":"acme/tool"'
check "wiki edits are delivered" is "$(post "$T/ada" /ada/engine/wiki title=Home "text=Welcome to the [[Getting Started]] guide.")" 303
check "as gollum events" received gollum '"page_name":"Home"'
check "stars are delivered" is "$(post "$T/bob" /ada/engine/star to=on)" 303
check "as star events" received star '"action":"created"'
check "unstar" is "$(post "$T/bob" /ada/engine/star to=off)" 303

echo "== images from other servers"
check "pages only load keel's images" contains "$(curl -sI "$B/ada/engine/issues/1" | tr -d '\r')" "img-src 'self' data:"
post "$T/bob" /ada/engine/issues/1/comments action=comment \
    body="![dot](http://127.0.0.1:$HOOK_PORT/dot.png) <img src=\"http://127.0.0.1:$HOOK_PORT/page.html\">" >/dev/null
page=$(curl -s "$B/ada/engine/issues/1")
IMG=$(grep -o '/_image?url=[^"]*dot\.png[^"]*' <<<"$page" | head -1 | sed 's/&amp;/\&/g')
NOTIMG=$(grep -o '/_image?url=[^"]*page\.html[^"]*' <<<"$page" | head -1 | sed 's/&amp;/\&/g')
check "go through keel" is "$(curl -s -o /dev/null -w '%{http_code} %{content_type}' "$B$IMG")" "200 image/png"
check "sandboxed" contains "$(curl -sI "$B$IMG" | tr -d '\r')" "sandbox"
check "only with keel's signature" is "$(status "$B${IMG%sig=*}sig=00000000000000000000000000000000")" 404
check "and only images" is "$(status "$B$NOTIMG")" 404
kill "$HOOK_PID" 2>/dev/null

echo "== notifications"
HOOKED=$(curl -s "$B/ada/engine/issues" | grep -o 'href="/ada/engine/issues/[0-9]*">Hook me' | grep -o '[0-9]*')
check "watchers hear about new issues" contains "$(curl -s -b "$T/ada" "$B/notifications")" "Hook me"
check "unread count in the header" contains "$(curl -s -b "$T/ada" "$B/")" 'class="unread-count"'
check "mentioned people hear too" contains "$(curl -s -b "$T/eve" "$B/notifications")" "Mentioned"
check "viewing the issue marks it read" bash -c "curl -s -b '$T/ada' '$B/ada/engine/issues/$HOOKED' >/dev/null; ! curl -s -b '$T/ada' '$B/notifications' | grep -q 'Hook me'"
check "ada comments" is "$(post "$T/ada" "/ada/engine/issues/$HOOKED/comments" body="On it" action=comment)" 303
check "the author hears about comments" contains "$(curl -s -b "$T/bob" "$B/notifications")" "ada commented"
check "eve unsubscribes" is "$(post "$T/eve" "/ada/engine/issues/$HOOKED/subscription" to=off)" 303
check "mark all read" is "$(post "$T/eve" /notifications/read x=1)" 303
check "ada comments again" is "$(post "$T/ada" "/ada/engine/issues/$HOOKED/comments" body="Done" action=comment)" 303
check "unsubscribed people don't" contains "$(curl -s -b "$T/eve" "$B/notifications")" "All caught up"
check "eve watches the repository" is "$(post "$T/eve" /ada/engine/watch to=on)" 303
check "watch button reflects it" contains "$(curl -s -b "$T/eve" "$B/ada/engine")" "Unwatch"
check "private repos don't notify outsiders" bash -c "! curl -s -b '$T/eve' '$B/notifications?all=1' | grep -q 'ada/secret'"

echo "== account"
check "wrong current password is rejected" contains "$(curl -s -b "$T/bob" -H "$O" -d "current=nope&new=password-new&confirm=password-new" "$B/settings/account/password")" "incorrect"
check "change password" is "$(post "$T/bob" /settings/account/password current=password-bob new=password-new confirm=password-new)" 303
check "still signed in after password change" contains "$(curl -s -b "$T/bob" "$B/settings/account")" "bob@example.com"

echo "== email"
mail_to() { # mail_to <address> <text>: waits up to 5s for a message to <address> containing <text>
    for _ in $(seq 1 50); do
        for m in "$T"/mail/*.eml; do
            [ -e "$m" ] || continue
            if grep -qi "^To: .*$1" "$m" && grep -q -- "$2" "$m"; then echo "$m"; return 0; fi
        done
        sleep 0.1
    done
    echo "no mail to $1 containing '$2'"
    return 1
}
check "signing up sends a verification link" mail_to ada@example.com "/email/verify#token="
VERIFY=$(grep -o '/email/verify#token=[A-Za-z0-9_-]*' "$(mail_to ada@example.com /email/verify)" | head -1 | cut -d= -f2)
check "opening it verifies nothing yet" bash -c "! curl -s '$B/email/verify' | grep -q 'is verified'"
check "signed out, it takes signing in" is "$(curl -s -o /dev/null -w '%{redirect_url}' -H "$O" --data-urlencode "token=$VERIFY" "$B/email/verify")" "$B/login?next=/email/verify%3Ftoken%3D$VERIFY"
check "to the account it's for" contains "$(curl -s -b "$T/bob" -H "$O" --data-urlencode "token=$VERIFY" "$B/email/verify")" "for another account"
check "confirming there does" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "token=$VERIFY" "$B/email/verify")" "is verified"
check "account settings show it" contains "$(curl -s -b "$T/ada" "$B/settings/account")" "Verified"
check "email everything" is "$(post "$T/ada" /settings/notifications email=all)" 303
check "bob opens an issue" is "$(post "$T/bob" /ada/engine/issues title="Mail me" body="Watch this")" 303
check "watchers get notification emails" mail_to ada@example.com "Subject: \[ada/engine\] Mail me"
check "threaded by issue" bash -c "grep -q '^References: <ada/engine/issues/' '$(mail_to ada@example.com 'Mail me')'"
check "unverified addresses get none" bash -c "! grep -l 'Mail me' '$T'/mail/*.eml | xargs grep -qi '^To: .*eve@'"
check "login offers password resets" contains "$(curl -s "$B/login")" "Forgot your password?"
check "unknown addresses look the same" contains "$(curl -s -H "$O" -d "email=nobody@example.com" "$B/password/forgot")" "Check your email"
check "request a reset" contains "$(curl -s -H "$O" -d "email=eve@example.com" "$B/password/forgot")" "Check your email"
check "reset links keep the token out of requests" mail_to eve@example.com "/password/reset#token="
RESET=$(grep -o 'token=[A-Za-z0-9_-]*' "$(mail_to eve@example.com /password/reset)" | head -1 | cut -d= -f2)
check "reset form" is "$(status "$B/password/reset")" 200
check "links from before still work" contains "$(curl -s "$B/password/reset?token=$RESET")" "value=\"$RESET\""
check "set a new password" is "$(curl -s -o /dev/null -w '%{http_code}' -c "$T/eve2" -H "$O" --data-urlencode "token=$RESET" -d "new=password-reset&confirm=password-reset" "$B/password/reset")" 303
check "bob makes a token" contains "$(curl -s -b "$T/bob" -H "$O" -d name=old -d password=password-new "$B/settings/tokens")" "Your new token"
check "without mail to an address that he didn't verify" is "$(grep -l 'access token was created' "$T"/mail/*.eml | xargs -r grep -li '^To: .*bob@')" ""
sqlite3 "$T/data/keel.db" "UPDATE users SET email_verified_at = 1 WHERE username = 'bob'"
curl -s -o /dev/null -H "$O" -d "email=bob@example.com" "$B/password/forgot"
RESET=$(grep -o 'token=[A-Za-z0-9_-]*' "$(mail_to bob@example.com /password/reset)" | head -1 | cut -d= -f2)
check "a reset shows what else has access" is "$(curl -s -o /dev/null -w '%{redirect_url}' -c "$T/bob" -H "$O" --data-urlencode "token=$RESET" -d "new=password-new&confirm=password-new" "$B/password/reset")" "$B/settings/security?saved=reset"
check "the owner is told" mail_to bob@example.com "Your password was changed"
check "with what still works, such as that token" contains "$(curl -s -b "$T/bob" "$B/settings/security?saved=reset")" "1 access token</a>"
check "which all can be removed at once" is "$(post "$T/bob" /settings/security/remove-access x=1)" 303
check "then there's none" contains "$(curl -s -b "$T/bob" "$B/settings/security")" "You have none."
sqlite3 "$T/data/keel.db" "UPDATE users SET email_verified_at = NULL WHERE username = 'bob'"
check "signed in afterwards" contains "$(curl -s -b "$T/eve2" "$B/settings/account")" "eve@example.com"
check "old sessions are signed out" is "$(status -b "$T/eve" "$B/settings/account")" 303
check "the new password works" contains "$(curl -s -H "$O" -d "login=eve&password=password-reset" -o /dev/null -w '%{http_code}' "$B/login")" 303
check "links work once" contains "$(curl -s "$B/password/reset?token=$RESET")" "expired"

echo "== single sign-on"
sso() { # sso <jar> <identity json>: signs in with the provider; prints where it ended
    echo "$2" >"$T/idp_user.json"
    curl -s -L -b "$1" -c "$1" -o "$T/sso.html" -w '%{url_effective}' "$B/login/oidc?next=/explore"
}
check "sign-in offers the provider" contains "$(curl -s "$B/login")" "Sign in with Example ID"
check "a new person gets an account" is "$(sso "$T/sam" '{"sub":"u1","email":"sam@example.com","email_verified":true,"preferred_username":"sam"}')" "$B/explore"
check "named as the provider says" contains "$(curl -s -b "$T/sam" "$B/settings/account")" "sam@example.com"
check "and verified" contains "$(curl -s -b "$T/sam" "$B/settings/account")" "Verified"
check "with no password" contains "$(curl -s -b "$T/sam" "$B/settings/account")" "Your account has no password"
check "signing in again finds it" is "$(sso "$T/sam2" '{"sub":"u1","email":"sam@example.com","email_verified":true}')" "$B/explore"
check "the same account" is "$(sqlite3 "$T/data/keel.db" "SELECT COUNT(*) FROM users WHERE email = 'sam@example.com'")" 1
again() { # again <jar>: signs in at the provider once more, to confirm a change
    curl -s -L -b "$1" -c "$1" -o "$T/sso.html" -w '%{url_effective}' "$B/login/oidc?confirm=1&next=/settings/tokens"
}
check "that they were signed in there confirms no changes" contains "$(curl -s -b "$T/sam" -H "$O" -d name=ci -d expires=30 "$B/settings/tokens")" "Sign in with Example ID again first"
check "signing in there again" is "$(again "$T/sam")" "$B/settings/tokens"
check "does" contains "$(curl -s -b "$T/sam" -H "$O" -d name=ci -d expires=30 "$B/settings/tokens")" "Your new token"
check "and sets a first password" is "$(post "$T/sam" /settings/account/password new=password-sam confirm=password-sam)" 303
check "which then works" is "$(curl -s -o /dev/null -w '%{http_code}' -H "$O" -d "login=sam&password=password-sam" "$B/login")" 303
check "the address may come from userinfo" is "$(sso "$T/uma" '{"sub":"u3","email":"uma@example.com","email_verified":true,"userinfo_only":true}')" "$B/explore"
check "verified addresses connect existing accounts" is "$(sso "$T/eve-sso" '{"sub":"u5","email":"eve@example.com","email_verified":true}')" "$B/explore"
check "as their owner" contains "$(curl -s -b "$T/eve-sso" "$B/settings/account")" 'value="eve@example.com"'
check "who are told by email" mail_to eve@example.com "Example ID was connected to your account"
check "but never administrators'" contains "$(sso "$T/ada-sso" '{"sub":"u2","email":"ada@example.com","email_verified":true}'; cat "$T/sso.html")" "An account with the address ada@example.com exists"
check "unverified ones don't" contains "$(sso "$T/bob-sso" '{"sub":"u4","email":"bob@example.com","email_verified":false}'; cat "$T/sso.html")" "An account with the address bob@example.com exists"
echo '{"sub":"u2","email":"ada@example.com","email_verified":true}' >"$T/idp_user.json"
check "connecting in settings asks for the password" contains "$(curl -s -b "$T/ada" -H "$O" -d password=wrong "$B/settings/security/sso")" "Your password is incorrect"
ON=$(curl -s -o /dev/null -D - -b "$T/ada" -c "$T/ada" -H "$O" -d password=password-ada "$B/settings/security/sso" | tr -d '\r' | sed -n 's/^refresh: 0; url=//Ip')
check "then the page goes on to the provider" contains "$ON" "^http://127.0.0.1:$OIDC_PORT/authorize?"
check "and that works" contains "$(curl -s -b "$T/ada" -c "$T/ada" -L "$ON")" "connected to Example ID"
check "settings show the connection" contains "$(curl -s -b "$T/ada" "$B/settings/security")" "connected to Example ID as <strong>ada@example.com</strong>"
check "the owner is told" mail_to ada@example.com "Example ID was connected to your account"
check "disconnecting SSO needs the password" contains "$(curl -s -b "$T/ada" -H "$O" -d x=1 "$B/settings/security/sso/delete")" "Enter your password"
check "which can be undone" is "$(post "$T/ada" /settings/security/sso/delete password=password-ada)" 303
curl -s -c "$T/half" -o /dev/null "$B/login/oidc"
check "a forged state is refused" contains "$(curl -s -b "$T/half" "$B/login/oidc/callback?code=x&state=forged")" "match the one started here"
check "so is a callback without a sign-in" contains "$(curl -s "$B/login/oidc/callback?code=x&state=y")" "took too long"
check "refusals without the state aren't shown" contains "$(curl -s -b "$T/half" "$B/login/oidc/callback?error=access_denied&error_description=Call+us")" "match the one started here"
STATE=$(python3 -I -c 'import base64,json,sys
v=[l.split("\t")[-1].strip() for l in open(sys.argv[1]) if "\tkeel_oidc\t" in l][0].rsplit(".",1)[0]
print(json.loads(base64.urlsafe_b64decode(v+"="*(-len(v)%4)))["state"])' "$T/half")
check "the provider's refusals are shown" contains "$(curl -s -b "$T/half" "$B/login/oidc/callback?state=$STATE&error=access_denied&error_description=Not+allowed")" "Example ID said: Not allowed"
sqlite3 "$T/data/keel.db" "UPDATE users SET disabled_at = 1 WHERE username = 'uma'"
check "disabled accounts stay out" contains "$(sso "$T/uma2" '{"sub":"u3","email":"uma@example.com","email_verified":true}'; cat "$T/sso.html")" "disabled"

echo "== branch protection"
check "readers can't manage branch rules" is "$(status -b "$T/eve2" "$B/ada/engine/settings/branches")" 403
check "protect main" is "$(post "$T/ada" /ada/engine/settings/branches pattern=main require_pull=on required_approvals=1 dismiss_stale=on)" 303
check "bad patterns are rejected" contains "$(curl -s -b "$T/ada" -H "$O" -d "pattern=refs/heads/x&required_approvals=0" "$B/ada/engine/settings/branches")" "pattern like"
check "branches page marks it" contains "$(curl -s "$B/ada/engine/branches")" "badge-protected"
git -C "$W" checkout -q main && git -C "$W" fetch -q "$ADA_HTTP" main && git -C "$W" reset -q --hard FETCH_HEAD
MAIN=$(git -C "$W" rev-parse HEAD)
printf 'speed = 1\nsize = 1\n' >"$W/config.txt" && git -C "$W" add -A && git -C "$W" commit -qm "Add config"
check "direct pushes are refused" bash -c "git -C '$W' push '$ADA_HTTP' main 2>&1 | grep -q 'must be made through a pull request'"
check "over SSH too" bash -c "git -C '$W' push 'ssh://git@127.0.0.1:$SSH_PORT/ada/engine.git' main 2>&1 | grep -q 'protected'"
check "main didn't move" is "$(git ls-remote "$B/ada/engine.git" refs/heads/main | cut -f1)" "$MAIN"
check "deleting it is refused" bash -c "git -C '$W' push '$ADA_HTTP' :main 2>&1 | grep -q \"can't be deleted\""
check "other branches can be pushed" git -C "$W" push -q "$ADA_HTTP" main:tune
check "open a pull request into it" is "$(post "$T/ada" /ada/engine/pulls base=main head=tune title="Tune speed")" 303
PP=$(curl -s "$B/ada/engine/pulls" | grep -o 'href="/ada/engine/pull/[0-9]*"' | head -1 | grep -o '[0-9]*')
check "merge box explains the rule" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP")" "Merging is blocked"
check "merging without approval is refused" contains "$(curl -s -b "$T/ada" -H "$O" -d style=merge "$B/ada/engine/pull/$PP/merge")" "main is protected"

echo "== review requests and suggestions"
check "make bob a writer" is "$(post "$T/ada" /ada/engine/collaborators username=bob role=write)$(accept "$T/bob")" 303303
BOB_ID=$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP" | grep -A3 '/reviewers"' | grep -o 'name="user" value="[0-9]*"' | head -1 | grep -o '[0-9]*')
check "eve can't request reviews" is "$(post "$T/eve2" /ada/engine/issues/$PP/reviewers "user=$BOB_ID")" 403
check "ask bob to review" is "$(post "$T/ada" /ada/engine/issues/$PP/reviewers "user=$BOB_ID")" 303
check "the request is in the timeline" contains "$(curl -s "$B/ada/engine/pull/$PP")" "requested a review from"
check "bob is notified" contains "$(curl -s -b "$T/bob" "$B/notifications")" "Review requested"
check "filter by review requests" contains "$(curl -s "$B/ada/engine/pulls?review_requested=bob")" "Tune speed"
FILES=$(curl -s -b "$T/bob" "$B/ada/engine/pull/$PP/files")
HEAD=$(grep -o 'name="head" value="[0-9a-f]*"' <<<"$FILES" | head -1 | cut -d'"' -f4)
check "lines offer suggestions" contains "$FILES" "Suggest a change"
check "bob suggests a change" is "$(post "$T/bob" /ada/engine/pull/$PP/comments path=config.txt side=new line=1 "head=$HEAD" body=$'Faster:\n```suggestion\n# Fast\nspeed = 2\n```')" 303
check "and another one" is "$(post "$T/bob" /ada/engine/pull/$PP/comments path=config.txt side=new line=2 "head=$HEAD" body=$'```suggestion\nsize = 2\n```')" 303
check "it shows as a change" contains "$(curl -s "$B/ada/engine/pull/$PP/files")" "Suggested change"
check "readers can't apply it" bash -c "! curl -s -b '$T/eve2' '$B/ada/engine/pull/$PP/files' | grep -q 'Apply suggestion'"
FILES_VIEW=$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP/files")
APPLY=$(grep -o 'pull/[0-9]*/comments/[0-9]*/apply' <<<"$FILES_VIEW" | head -1)
EXPECTED=$(grep -o 'name="expected" value="[0-9a-f]*"' <<<"$FILES_VIEW" | head -1 | cut -d'"' -f4)
APPLY2=$(grep -o 'pull/[0-9]*/comments/[0-9]*/apply' <<<"$FILES_VIEW" | tail -1)
EXPECTED2=$(grep -o 'name="expected" value="[0-9a-f]*"' <<<"$FILES_VIEW" | tail -1 | cut -d'"' -f4)
SEEN=version=$(grep -o 'name="version" value="[0-9a-f]*"' <<<"$FILES_VIEW" | head -1 | cut -d'"' -f4)
check "wrong expected digest doesn't apply it" contains "$(curl -s -b "$T/ada" -H "$O" -d expected=0000000000000000000000000000000000000000000000000000000000000000 "$B/ada/engine/$APPLY")" "edited"
check "and leaves the branch unchanged" bash -c "! curl -s '$B/ada/engine/raw/tune/config.txt' | grep -q 'speed = 2'"
check "ada applies it" is "$(post "$T/ada" "/ada/engine/$APPLY" "expected=$EXPECTED" "$SEEN")" 303
check "the branch has the change" is "$(curl -s "$B/ada/engine/raw/tune/config.txt" | tr '\n' ' ')" "# Fast speed = 2 size = 1 "
check "applying it to a file that changed is refused" contains "$(curl -s -b "$T/ada" -H "$O" -d "expected=$EXPECTED2" -d "$SEEN" "$B/ada/engine/$APPLY2")" "The file changed since you loaded the page"
check "the conversation leads to where it belongs now" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP")" "files?file=config.txt&amp;at="
FILES_VIEW=$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP/files")
SEEN=version=$(grep -o 'name="version" value="[0-9a-f]*"' <<<"$FILES_VIEW" | head -1 | cut -d'"' -f4)
check "applying twice is refused" contains "$(curl -s -b "$T/ada" -H "$O" -d "expected=$EXPECTED" -d "$SEEN" "$B/ada/engine/$APPLY")" "The line changed since"
check "the other one moved along with its line" is "$(grep -o 'comments/[0-9]*/apply' <<<"$FILES_VIEW")" "${APPLY2#pull/*/}"
check "and can be applied, too" is "$(post "$T/ada" "/ada/engine/$APPLY2" "expected=$EXPECTED2" "$SEEN")" 303
check "the branch has both" is "$(curl -s "$B/ada/engine/raw/tune/config.txt" | tr '\n' ' ')" "# Fast speed = 2 size = 2 "
check "stale head is rejected on web review" contains "$(curl -s -b "$T/bob" -H "$O" -d verdict=approve -d head=0000000000000000000000000000000000000000 "$B/ada/engine/pull/$PP/review")" "New commits were pushed"
check "bob approves" is "$(post "$T/bob" /ada/engine/pull/$PP/review verdict=approve)" 303
check "the request is done" bash -c "! curl -s '$B/ada/engine/pulls?review_requested=bob' | grep -q 'Tune speed'"
check "merge box counts the approval" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP")" "1 approving review"
DISMISS=$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP" | grep -o "/ada/engine/pull/$PP/reviews/[0-9]*/dismiss" | head -1)
check "readers can't dismiss it" contains "$(curl -s -b "$T/eve2" -H "$O" -d x=1 "$B$DISMISS")" "Only people with write access can dismiss reviews"
check "ada dismisses it" is "$(post "$T/ada" "$DISMISS" x=1)" 303
check "then it doesn't count" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$PP")" "(0 so far)"
check "bob approves again" is "$(post "$T/bob" /ada/engine/pull/$PP/review verdict=approve)" 303
check "merge it" is "$(post "$T/ada" /ada/engine/pull/$PP/merge style=squash delete_branch=on)" 303
check "main has the suggestions" is "$(curl -s "$B/ada/engine/raw/main/config.txt" | tr '\n' ' ')" "# Fast speed = 2 size = 2 "

echo "== milestones"
check "readers can't create milestones" is "$(post "$T/eve2" /ada/engine/milestones title=v1)" 403
check "create a milestone" is "$(post "$T/ada" /ada/engine/milestones title=v1.0 due_on=2030-01-01 description="First release")" 303
check "bad dates are rejected" contains "$(curl -s -b "$T/ada" -H "$O" -d "title=x&due_on=soon" "$B/ada/engine/milestones")" "YYYY-MM-DD"
MS=$(curl -s -b "$T/ada" "$B/ada/engine/milestones" | grep -o 'milestones/[0-9]*/edit' | head -1 | grep -o '[0-9]*')
check "milestones are listed" contains "$(curl -s "$B/ada/engine/milestones")" "Due by 2030-01-01"
check "add an issue to it" is "$(post "$T/ada" /ada/engine/issues/1/milestone "milestone=$MS")" 303
check "the issue shows it" contains "$(curl -s "$B/ada/engine/issues/1")" "added this to the"
check "progress counts it" contains "$(curl -s "$B/ada/engine/milestones")" "1 open"
check "filter by milestone" contains "$(curl -s "$B/ada/engine/issues?milestone=v1.0")" "It crashes on start"
check "close the issue" is "$(post "$T/ada" /ada/engine/issues/1/comments action=close)" 303
check "progress moves" contains "$(curl -s "$B/ada/engine/milestones")" "<strong>100%</strong>"
check "close the milestone" is "$(post "$T/ada" /ada/engine/milestones/$MS/state to=closed)" 303
check "closed milestones are listed apart" contains "$(curl -s "$B/ada/engine/milestones?state=closed")" "v1.0"

echo "== API"
API=$B/api/v1
api() { # api <token> <method> <path> [curl args...]: prints the body
    local tok=$1 m=$2 p=$3
    shift 3
    curl -s -X "$m" -H "Authorization: Bearer $tok" -H "Content-Type: application/json" "$@" "$API$p"
}
api_status() { # api_status <token> <method> <path> [curl args...]
    local tok=$1 m=$2 p=$3
    shift 3
    curl -s -o /dev/null -w '%{http_code}' -X "$m" -H "Authorization: Bearer $tok" -H "Content-Type: application/json" "$@" "$API$p"
}
field() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
check "version needs authentication" is "$(status "$API/version")" 401
check "version" contains "$(api "$RO" GET /version)" '"version"'
check "API sets nosniff and no-store" bash -c "hdr=\$(curl -s -D - -o /dev/null -H 'Authorization: Bearer $RO' '$API/version'); grep -iq '^x-content-type-options: nosniff' <<<\"\$hdr\" && grep -iq '^cache-control: private, no-store' <<<\"\$hdr\""
check "HTML sets nosniff and stays private" bash -c "hdr=\$(curl -s -D - -o /dev/null '$B/explore'); grep -iq '^x-content-type-options: nosniff' <<<\"\$hdr\" && grep -iq '^cache-control: private, no-cache' <<<\"\$hdr\""
check "browsers keep it for whom it was for" contains "$(curl -s -D - -o /dev/null "$B/ada/engine" | tr -d '\r' | tr A-Z a-z)" 'vary: cookie'
check "but no pages with tokens" contains "$(curl -s -D - -o /dev/null -b "$T/ada" "$B/settings/tokens" | tr -d '\r')" 'private, no-store'
check "or with passwords" contains "$(curl -s -D - -o /dev/null "$B/login" | tr -d '\r')" 'private, no-store'
check "anonymous /user needs a token" is "$(status "$API/user")" 401
check "bad tokens are refused" contains "$(api keel_nope GET /user)" "Bad credentials"
check "passwords don't work" is "$(curl -s -o /dev/null -w '%{http_code}' -u ada:password-ada "$API/user")" 401
check "the token's user" is "$(api "$RW" GET /user | field '["login"]')" ada
check "repository" is "$(curl -s "$API/repos/ada/engine" | field '["default_branch"]')" main
check "private repositories are hidden" is "$(status "$API/repos/ada/secret")" 404
check "read-only tokens read them" is "$(api_status "$RO" GET /repos/ada/secret)" 200
check "but can't write" contains "$(api "$RO" POST /repos/ada/engine/issues -d '{"title":"x"}')" "read-only"
check "create an issue" is "$(api_status "$RW" POST /repos/ada/engine/issues -d '{"title":"From the API","body":"Hi","labels":["bug"]}')" 201
AI=$(api "$RW" GET "/repos/ada/engine/issues?labels=bug" | field '[0]["number"]')
check "an unknown label is refused" contains "$(api "$RW" POST /repos/ada/engine/issues -d '{"title":"From nowhere","labels":["nope"]}')" "No label named “nope”"
check "so is an unknown state, among other changes" is "$(api_status "$RW" PATCH "/repos/ada/engine/issues/$AI" -d '{"title":"From nowhere","labels":[],"state":"gone"}')" 422
check "and nothing of it was made" is "$(curl -s "$API/search/issues?q=nowhere+repo:ada/engine" | field '["total_count"]')" 0
check "list issues by label" is "$(api "$RW" GET "/repos/ada/engine/issues?labels=bug" | field '[0]["title"]')" "From the API"
check "comment on it" is "$(api_status "$RW" POST "/repos/ada/engine/issues/$AI/comments" -d '{"body":"Via curl"}')" 201
check "comments are listed" is "$(curl -s "$API/repos/ada/engine/issues/$AI/comments" | field '[0]["body"]')" "Via curl"
check "close it" is "$(api "$RW" PATCH "/repos/ada/engine/issues/$AI" -d '{"state":"closed","milestone":null}' | field '["state"]')" closed
check "file contents" is "$(curl -s "$API/repos/ada/engine/contents/config.txt" | field '["content"]' | base64 -d)" $'# Fast\nspeed = 2\nsize = 2'
check "directory listings" contains "$(curl -s "$API/repos/ada/engine/contents")" '"README.md"'
check "branches say what's protected" is "$(curl -s "$API/repos/ada/engine/branches/main" | field '["protected"]')" True
check "commits are paged with Link headers" contains "$(curl -s -D - -o /dev/null "$API/repos/ada/engine/commits?per_page=1")" 'rel="next"'
check "JSON without a content type is fine" is "$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $RW" -d '{"body":"No header"}' "$API/repos/ada/engine/issues/$AI/comments")" 201
check "invalid JSON is explained" contains "$(api "$RW" POST "/repos/ada/engine/issues/$AI/comments" -d '{"body":')" "Invalid JSON"
check "unknown endpoints are JSON 404s" contains "$(curl -s "$API/nope")" '"message"'
check "words for numbers too" is "$(curl -s "$API/repos/ada/engine/issues/one" | field '["message"]')" "Not Found"
check "and methods that there aren't" is "$(api "$RW" DELETE /repos/ada/engine/branches | field '["message"]')" "Method Not Allowed"
check "reviews are listed" is "$(curl -s "$API/repos/ada/engine/pulls/$FPR/reviews" | python3 -c 'import json,sys; print(*[r["state"] for r in json.load(sys.stdin)])')" "CHANGES_REQUESTED APPROVED"
check "and comments on lines" is "$(curl -s "$API/repos/ada/engine/pulls/$FPR/comments" | field '[0]["path"]')" bob.txt
git -C "$W" checkout -q -b api-change main~1 2>/dev/null || git -C "$W" checkout -q -b api-change
git -C "$W" fetch -q "$ADA_HTTP" main && git -C "$W" reset -q --hard FETCH_HEAD
echo "api" >"$W/api.txt" && git -C "$W" add -A && git -C "$W" commit -qm "Add api.txt"
git -C "$W" push -q "$ADA_HTTP" api-change
check "open a pull request" is "$(api_status "$RW" POST /repos/ada/engine/pulls -d '{"title":"API change","head":"api-change","base":"main"}')" 201
AP=$(api "$RW" GET /repos/ada/engine/pulls | field '[0]["number"]')
check "it says why it can't be merged yet" contains "$(curl -s "$API/repos/ada/engine/pulls/$AP" | field '["merge_blocked_by"]')" "approving review"
check "merging is refused" is "$(api_status "$RW" PUT "/repos/ada/engine/pulls/$AP/merge" -d '{}')" 405
page=$(curl -s -b "$T/bob" -H "$O" --data-urlencode "name=api" --data-urlencode "write=on" --data-urlencode "password=password-new" "$B/settings/tokens")
BOBTOK=$(grep -o 'value="keel_[A-Za-z0-9_-]*"' <<<"$page" | cut -d'"' -f2)
check "stale commit_id is rejected on API review" is "$(api_status "$BOBTOK" POST "/repos/ada/engine/pulls/$AP/reviews" -d '{"event":"APPROVE","commit_id":"0000000000000000000000000000000000000000"}')" 409
REVIEW=$(api "$BOBTOK" POST "/repos/ada/engine/pulls/$AP/reviews" -d '{"event":"APPROVE"}')
check "bob approves through the API" is "$(field '["state"]' <<<"$REVIEW")" APPROVED
check "ada dismisses that" is "$(api "$RW" PUT "/repos/ada/engine/pulls/$AP/reviews/$(field '["id"]' <<<"$REVIEW")/dismissals" -d '{"message":"Too soon"}' | field '["state"]')" DISMISSED
check "so it's blocked again" contains "$(curl -s "$API/repos/ada/engine/pulls/$AP" | field '["merge_blocked_by"]')" "approving review"
check "bob approves again" is "$(api_status "$BOBTOK" POST "/repos/ada/engine/pulls/$AP/reviews" -d '{"event":"APPROVE"}')" 201
check "stale sha is rejected on API merge" is "$(api_status "$RW" PUT "/repos/ada/engine/pulls/$AP/merge" -d '{"sha":"0000000000000000000000000000000000000000"}')" 409
check "merge through the API" is "$(api "$RW" PUT "/repos/ada/engine/pulls/$AP/merge" -d '{"merge_method":"squash","delete_branch":true}' | field '["merged"]')" True
check "main has it" is "$(curl -s "$B/ada/engine/raw/main/api.txt")" api
check "create a repository" is "$(api_status "$RW" POST /user/repos -d '{"name":"from-api","private":true}')" 201
check "it's private" is "$(status "$API/repos/ada/from-api")" 404
check "delete it" is "$(api_status "$RW" DELETE /repos/ada/from-api)" 204
ssh-keygen -q -t ed25519 -N "" -C api -f "$T/apikey"
NEWKEY="{\"title\":\"api\",\"key\":\"$(cat "$T/apikey.pub")\"}"
check "everyday tokens can't add SSH keys" contains "$(api "$RW" POST /user/keys -d "$NEWKEY")" "can't change SSH or GPG keys"
check "nor GPG keys" is "$(api_status "$RW" POST /user/gpg_keys -d '{"armored_public_key":"x"}')" 403
check "tokens that manage keys must be able to push" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "name=keys" --data-urlencode "keys=on" --data-urlencode "password=password-ada" "$B/settings/tokens")" "needs to allow pushing"
check "admin key-managing tokens also need administration" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "name=keys" --data-urlencode "write=on" --data-urlencode "keys=on" --data-urlencode "password=password-ada" "$B/settings/tokens")" "site administration"
page=$(curl -s -b "$T/ada" -H "$O" --data-urlencode "name=keys" --data-urlencode "write=on" --data-urlencode "admin=on" --data-urlencode "keys=on" --data-urlencode "password=password-ada" "$B/settings/tokens")
KEYTOK=$(grep -o 'value="keel_[A-Za-z0-9_-]*"' <<<"$page" | cut -d'"' -f2)
check "a token made for it adds them" is "$(api_status "$KEYTOK" POST /user/keys -d "$NEWKEY")" 201
KID=$(api "$RW" GET /user/keys | python3 -c 'import json,sys; print([k["id"] for k in json.load(sys.stdin) if k["title"] == "api"][0])')
check "everyday tokens can't remove them either" is "$(api_status "$RW" DELETE "/user/keys/$KID")" 403
check "the token made for it can" is "$(api_status "$KEYTOK" DELETE "/user/keys/$KID")" 204

echo "== deploy keys"
ssh-keygen -q -t ed25519 -N "" -C ci@build -f "$T/deploy"
ssh-keygen -q -t ed25519 -N "" -C pusher -f "$T/deploy2"
DEPLOY_SSH="ssh -i $T/deploy -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -p $SSH_PORT"
DEPLOY2_SSH="ssh -i $T/deploy2 -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -p $SSH_PORT"
SSH_URL="ssh://git@127.0.0.1:$SSH_PORT"
check "unknown keys get nowhere" bash -c "! GIT_SSH_COMMAND='$DEPLOY_SSH' git ls-remote '$SSH_URL/ada/engine.git' 2>/dev/null"
check "admins add deploy keys" is "$(post "$T/ada" /ada/engine/settings/keys title=ci "key=$(cat "$T/deploy.pub")")" 303
check "and see them" contains "$(curl -s -b "$T/ada" "$B/ada/engine/settings/keys")" "read-only"
check "others can't" is "$(status -b "$T/bob" "$B/ada/engine/settings/keys")" 403
check "a deploy key clones its repository" bash -c "GIT_SSH_COMMAND='$DEPLOY_SSH' git clone -q '$SSH_URL/ada/engine.git' '$T/deployed'"
check "read-only ones can't push" contains "$(cd "$T/deployed" && git checkout -q -b from-ci && GIT_SSH_COMMAND="$DEPLOY_SSH" git push origin from-ci 2>&1)" "deploy key is read-only"
check "nor reach other repositories" contains "$(GIT_SSH_COMMAND="$DEPLOY_SSH" git ls-remote "$SSH_URL/ada/secret.git" 2>&1)" "not found"
check "or the wiki" contains "$(GIT_SSH_COMMAND="$DEPLOY_SSH" git ls-remote "$SSH_URL/ada/engine.wiki.git" 2>&1)" "not found"
check "the greeting names the key" contains "$($DEPLOY_SSH -T git@127.0.0.1 2>&1)" "deploy key “ci”"
check "Git LFS works with them" contains "$($DEPLOY_SSH git@127.0.0.1 git-lfs-authenticate ada/engine download 2>&1)" '"Bearer lfs2.'
LFS_TOKEN=$($DEPLOY_SSH git@127.0.0.1 git-lfs-authenticate ada/engine download | field '["header"]["Authorization"]')
check "for downloads" is "$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: $LFS_TOKEN" -H "Content-Type: application/vnd.git-lfs+json" -d '{"operation":"download","objects":[]}' "$B/ada/engine.git/info/lfs/objects/batch")" 200
check "not uploads, read-only" contains "$($DEPLOY_SSH git@127.0.0.1 git-lfs-authenticate ada/engine upload 2>&1)" "read-only"
check "everyday tokens can't add deploy keys" is "$(api_status "$RW" POST /repos/ada/engine/keys -d "{\"title\":\"nope\",\"key\":\"$(cat "$T/deploy2.pub")\"}")" 403
check "a person's key can't be one" is "$(api_status "$KEYTOK" POST /repos/ada/engine/keys -d "{\"key\":\"$(cat "$T/key.pub")\"}")" 422
check "the API adds keys that push" is "$(api "$KEYTOK" POST /repos/ada/engine/keys -d "{\"title\":\"pusher\",\"key\":\"$(cat "$T/deploy2.pub")\",\"read_only\":false}" | field '["read_only"]')" False
check "and lists them" is "$(api "$RW" GET /repos/ada/engine/keys | field '[1]["title"]')" pusher
check "a writing key pushes" bash -c "cd '$T/deployed' && GIT_SSH_COMMAND='$DEPLOY2_SSH' git push -q origin from-ci"
check "the branch is there" contains "$(git ls-remote "$B/ada/engine.git")" refs/heads/from-ci
echo ci >"$T/deployed/ci.txt" && git -C "$T/deployed" add -A && git -C "$T/deployed" -c user.name=CI -c user.email=ci@example.com commit -qm "From CI"
check "branch protection still applies" contains "$(cd "$T/deployed" && GIT_SSH_COMMAND="$DEPLOY2_SSH" git push origin HEAD:main 2>&1)" "protected"
DK=$(api "$RW" GET /repos/ada/engine/keys | field '[1]["id"]')
check "everyday tokens can't delete deploy keys" is "$(api_status "$RW" DELETE "/repos/ada/engine/keys/$DK")" 403
check "deleting a key" is "$(api_status "$KEYTOK" DELETE "/repos/ada/engine/keys/$DK")" 204
check "stops it working" bash -c "! GIT_SSH_COMMAND='$DEPLOY2_SSH' git ls-remote '$SSH_URL/ada/engine.git' 2>/dev/null"

echo "== administration"
check "others don't see it" is "$(status -b "$T/bob" "$B/admin")" 404
check "overview" contains "$(curl -s -b "$T/ada" "$B/admin")" "accounts"
check "admin settings require confirmation" contains "$(curl -s -b "$T/ada" -H "$O" -d registration_closed=on -d banner=x "$B/admin/settings")" "password"
check "close sign-ups and post a notice" is "$(post "$T/ada" /admin/settings registration_closed=on banner="Maintenance tonight" password=password-ada)" 303
check "the notice shows everywhere" contains "$(curl -s "$B/ada/engine")" "Maintenance tonight"
check "sign-ups are closed" contains "$(curl -s -H "$O" -d "username=yan&email=yan@example.com&password=password-yan" "$B/register")" "closed"
check "admins still create accounts" is "$(post "$T/ada" /admin/users username=zed email=zed@example.com password=password-zed confirm_password=password-ada)" 303
check "the new account signs in" is "$(curl -s -o /dev/null -w '%{http_code}' -c "$T/zed" -H "$O" -d "login=zed&password=password-zed" "$B/login")" 303
Z=$(curl -s -b "$T/ada" "$B/admin/users?q=zed" | grep -o 'admin/users/[0-9]*/disable' | head -1 | grep -o '[0-9]*')
ssh-keygen -q -t ed25519 -N "" -C zed -f "$T/zedkey"
post "$T/zed" /settings/keys "key=$(cat "$T/zedkey.pub")" password=password-zed >/dev/null
ZED_SSH="ssh -i $T/zedkey -S $T/zed.sock -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -p $SSH_PORT"
$ZED_SSH -M -N -f git@127.0.0.1
check "an SSH connection it keeps open works" bash -c "GIT_SSH_COMMAND='$ZED_SSH' git ls-remote '$SSH_URL/ada/engine.git' >/dev/null"
check "disable it" is "$(post "$T/ada" "/admin/users/$Z/disable" to=on password=password-ada)" 303
check "which signs it out" is "$(status -b "$T/zed" "$B/settings/account")" 303
check "also from SSH connections that were open" contains "$(GIT_SSH_COMMAND="$ZED_SSH" git ls-remote "$SSH_URL/ada/engine.git" 2>&1)" "no longer accepted"
$ZED_SSH -O exit git@127.0.0.1 2>/dev/null
check "and keeps it out" contains "$(curl -s -H "$O" -d "login=zed&password=password-zed" "$B/login")" "Incorrect"
check "the last admin stays" contains "$(curl -s -b "$T/ada" -H "$O" -d to=off -d password=password-ada "$B/admin/users/1/admin")" "at least one administrator"
check "delete the account" is "$(post "$T/ada" "/admin/users/$Z/delete" password=password-ada)" 303
check "it's gone" is "$(status "$B/zed")" 404
check "admins invite people" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" -d "username=ivy&email=ivy@example.com&password=password-ada" "$B/admin/users/invite")" "$B/admin/users?invited=ivy"
check "who get a link to choose a password" mail_to ivy@example.com "ada made you an account"
INVITE=$(grep -o 'token=[A-Za-z0-9_-]*' "$(mail_to ivy@example.com 'made you an account')" | head -1 | cut -d= -f2)
check "and choose one" is "$(curl -s -o /dev/null -w '%{http_code}' -c "$T/ivy" -H "$O" --data-urlencode "token=$INVITE" -d "new=password-ivy&confirm=password-ivy" "$B/password/reset")" 303
check "then sign in with it" is "$(curl -s -o /dev/null -w '%{http_code}' -H "$O" -d "login=ivy&password=password-ivy" "$B/login")" 303
check "the system page shows the database's connections" contains "$(curl -s -b "$T/ada" "$B/admin/system")" "of 16 ("
check "the system page shows memory and storage" contains "$(curl -s -b "$T/ada" "$B/admin/system")" "Machine memory"
check "with the repositories' share" contains "$(curl -s -b "$T/ada" "$B/admin/system")" "<th scope=\"row\">Repositories</th>"
check "for administrators only" is "$(status -b "$T/bob" "$B/admin/system")" 404
check "reopen sign-ups" is "$(post "$T/ada" /admin/settings banner= password=password-ada)" 303
check "the notice is gone" bash -c "! curl -s '$B/' | grep -q 'Maintenance tonight'"

echo "== confirming it's you"
ten_minutes_later() { sqlite3 "$T/data/keel.db" "UPDATE sessions SET confirmed_at = confirmed_at - 601"; }
ten_minutes_later
share() { # share [more data]: ada wants to make bob an administrator of ada/engine
    curl -s -b "$T/ada" -H "$O" -e "$B/ada/engine/settings" -d "username=bob&role=admin${1:-}" "$B/ada/engine/collaborators"
}
role() { sqlite3 "$T/data/keel.db" "SELECT c.role FROM collaborators c JOIN users u ON u.id = c.user_id JOIN repositories r ON r.id = c.repo_id WHERE u.username = 'bob' AND r.name = 'engine'"; }
ASK=$(share)
check "sharing a repository takes the password" contains "$ASK" "Confirm it’s you"
check "the page sends the form again" contains "$ASK" '<input type="hidden" name="role" value="admin">'
check "or goes back" contains "$ASK" '<a href="/ada/engine/settings">Cancel</a>'
check "a wrong one doesn't do" contains "$(share "&confirm_password=wrong")" "Your password is incorrect"
check "bob is what he was" is "$(role)" write
check "the right one does" is "$(share "&confirm_password=password-ada")$(role)" admin
check "for ten minutes" is "$(post "$T/ada" /ada/engine/collaborators username=bob role=write)$(role)" 303write
check "removed commits can be deleted at once" is "$(post "$T/ada" /ada/secret/settings/unused x=1)" 303
check "which takes a while" contains "$(curl -s -b "$T/ada" "$B/ada/secret/settings")" "They’re being deleted"
ten_minutes_later
for path in /ada/engine/settings/keys /ada/engine/settings/push-mirrors /ada/engine/settings/hooks /org/acme/settings/hooks /ada/engine/settings/unused /ada/engine/transfer /ada/engine/delete /org/acme/members /org/acme/delete; do
    check "so do changes at $path" contains "$(curl -s -b "$T/ada" -H "$O" -d x=1 "$B$path")" "Confirm it’s you"
done
check "taking access away doesn't" is "$(post "$T/ada" "/ada/engine/collaborators/$EVE_ID/remove" x=1)" 303
check "people leave repositories by themselves" is "$(post "$T/ada" /ada/secret/collaborators username=eve role=read confirm_password=password-ada; accept "$T/eve2"; post "$T/eve2" "/ada/secret/collaborators/$EVE_ID/remove" x=1; status -b "$T/eve2" "$B/ada/secret")" 303303303404
check "and organizations" is "$(post "$T/eve2" "/org/acme/members/$EVE_ID/remove" x=1; status -b "$T/eve2" "$B/acme/tool")" 303404
check "they can be invited back" is "$(post "$T/ada" /org/acme/members username=eve role=member)" 303
check "which is also sent by email" mail_to eve@example.com "Subject: \[keel\] ada invited you to acme"
check "and accept" is "$(accept "$T/eve2")" 303

echo "== signed out"
check "pages that need an account come back, with their query" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/issues/new?title=Broken")" "$B/login?next=/ada/engine/issues/new%3Ftitle%3DBroken"
check "so does the page that somebody signs in from" contains "$(curl -s -e "$B/ada/engine/issues?q=mail" "$B/login")" 'name="next" value="/ada/engine/issues?q=mail"'
LOST=$(curl -s -w '%{http_code}' -H "$O" -e "$B/ada/engine/issues/1" --data-urlencode "body=Many <thoughts>" -d action=comment "$B/ada/engine/issues/1/comments")
check "what they wrote is shown to them" contains "$LOST" "Many &#60;thoughts&#62;</textarea>"
check "with the page to go on from" contains "$LOST" 'href="/login?next=/ada/engine/issues/1"'
check "as nothing was saved" contains "$LOST" '</html>403$'
check "addresses that take only forms say so" contains "$(curl -s -w '%{http_code}' "$B/logout")" "Not a page"

echo "== texts that several people change"
check "a repository to talk in" is "$(post "$T/ada" /new name=talk)$(post "$T/ada" /ada/talk/collaborators username=bob role=write confirm_password=password-ada)$(accept "$T/bob")" 303303303
check "with a webhook" is "$(post "$T/ada" /ada/talk/settings/hooks "url=http://127.0.0.1:$HOOK_PORT/talk" which=all active=on)" 303
told() { # told <event> <action>: what that webhook got last
    sqlite3 "$T/data/keel.db" "SELECT d.payload FROM webhook_deliveries d JOIN webhooks h ON h.id = d.hook_id
        WHERE h.url LIKE '%/talk' AND d.event = '$1' AND d.action = '$2' ORDER BY d.id DESC LIMIT 1"
}
was() { grep -o 'name="was" value="[^"]*"' <<<"$1" | head -1 | cut -d'"' -f4; } # was <page>: what stands for the text that its form began with
TALK=/ada/talk/issues/1
check "eve opens an issue" is "$(post "$T/eve2" /ada/talk/issues title="It lags" body="Since *Monday*")" 303
EVES=$(was "$(curl -s -b "$T/eve2" "$B$TALK/edit")")
check "bob changes what she wrote" is "$(post "$T/bob" $TALK/edit title="It hangs" body="Since *Tuesday*" "was=$EVES")" 303
PAGE=$(curl -s -b "$T/eve2" "$B$TALK")
check "the issue says that he did" contains "$PAGE" 'edited by <a href="/bob">bob</a>'
check "and what the title was" contains "$PAGE" 'changed the title from <strong>It lags</strong> to <strong>It hangs</strong>'
check "she's told" contains "$(curl -s -b "$T/eve2" "$B/notifications?all=1")" "changed the title and your description"
check "webhooks get what it said before" is "$(told issues edited | field '["changes"]["body"]["from"]')" "Since *Monday*"
check "the API says who it was, too" is "$(curl -s "$API/repos/ada/talk/issues/1" | field '["edited_by"]["login"]')" bob
PAGE=$(posted "$T/eve2" $TALK/edit title="It lags" body="Since *Sunday*" "was=$EVES")
check "she can't replace his change unseen" contains "$PAGE" "This was changed while you were writing"
check "but gets what she wrote" contains "$PAGE" '^Since \*Sunday\*</textarea>'
check "and what it says now" contains "$PAGE" '^Since \*Tuesday\*</textarea>'
check "saving again does it" is "$(post "$T/eve2" $TALK/edit title="It lags" body="Since *Sunday*" "was=$(was "$PAGE")")" 303
COMMENT=$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/eve2" -H "$O" -d "body=Here too" "$B$TALK/comments" | grep -o '[0-9]*$')
check "deleting asks first" contains "$(curl -s -b "$T/bob" "$B$TALK")" "comments/$COMMENT/delete\" class=\"dropdown-menu ask\">"
check "bob deletes her comment" is "$(post "$T/bob" "$TALK/comments/$COMMENT/delete" x=1)" 303
check "which can be seen" contains "$(curl -s "$B$TALK")" 'deleted a comment by <a'
check "webhooks get what it was" is "$(told issue_comment deleted | field '["comment"]["body"]')" "Here too"
LABELS=($(sqlite3 "$T/data/keel.db" "SELECT l.id FROM labels l JOIN repositories r ON r.id = l.repo_id WHERE r.name = 'talk' ORDER BY l.id LIMIT 2"))
check "two people add a label at once" is "$(post "$T/ada" $TALK/labels had= "label=${LABELS[0]}")$(post "$T/bob" $TALK/labels had= "label=${LABELS[1]}")" 303303
check "the issue has both" is "$(curl -s "$API/repos/ada/talk/issues/1" | field '["labels"].__len__()')" 2
python3 -c 'print("x" * 70000 + "<end>")' >"$T/long-comment.txt"
PAGE=$(posted "$T/bob" $TALK/comments "body@$T/long-comment.txt" action=close)
check "a comment that's too long is asked about" contains "$PAGE" "That comment is too long"
check "with the comment" contains "$PAGE" "x&#60;end&#62;"
check "and doesn't close the issue" is "$(curl -s "$API/repos/ada/talk/issues/1" | field '["state"]')" open
check "error pages give back what was written, too" contains "$(posted "$T/eve2" /ada/talk/labels name=slow "description=Takes too long")" "^Takes too long</textarea>"
check "a refused label keeps its fields" contains "$(posted "$T/ada" /ada/talk/labels name=bug color=teal "description=Takes too long")" 'value="Takes too long"'
check "and a refused webhook, but its secret" is "$(posted "$T/ada" /ada/talk/settings/hooks url=ftp://example.com secret=s3cret-hook which=all | grep -c 's3cret-hook\|value="ftp://example.com"')" 1

echo "== deleting pull requests"
check "there's something to improve" is "$(post "$T/ada" /ada/talk/new/main path=notes.txt text=Hi)" 303
check "eve forks it" is "$(post "$T/eve2" /ada/talk/fork owner=eve name=talk)" 303
check "and adds what she didn't mean to" is "$(post "$T/eve2" /eve/talk/new/main path=.env text=hunter2)" 303
check "she opens a pull request" is "$(post "$T/eve2" /ada/talk/pulls base=main head=eve/talk:main title="My notes" body="All of them")" 303
LEAK=$(git ls-remote "$B/eve/talk.git" refs/heads/main | cut -f1)
check "its commits are in ada's repository" is "$(git ls-remote "$B/ada/talk.git" 'refs/pull/*' | cut -f1)" "$LEAK"
check "ada closes it" is "$(post "$T/ada" /ada/talk/issues/2/comments action=close)" 303
check "and deletes it" is "$(post "$T/ada" /ada/talk/pull/2/delete confirm_password=password-ada)" 303
check "links to it say so" contains "$(curl -s -w '%{http_code}' "$B/ada/talk/pull/2" | tr -d '\n')" "Pull request #2 was deleted.*</html>410$"
check "nothing keeps its commits" is "$(git ls-remote "$B/ada/talk.git" 'refs/pull/*' | wc -l)" 0
check "webhooks hear of it" is "$(told pull_request deleted | field '["pull_request"]["head"]["sha"]')" "$LEAK"
check "eve gets back what she wrote" grep -q "^All of them" "$(mail_to eve@example.com "ada deleted pull request #2 in ada/talk")"
check "its number isn't given out again" is "$(api "$RW" POST /repos/ada/talk/issues -d '{"title":"Next"}' | field '["number"]')" 3

echo "== commit statuses"
MAIN=$(git ls-remote "$B/ada/engine.git" refs/heads/main | cut -f1)
check "read-only tokens can't set statuses" is "$(api_status "$RO" POST "/repos/ada/engine/statuses/$MAIN" -d '{"state":"success"}')" 403
check "unknown states are refused" is "$(api_status "$RW" POST "/repos/ada/engine/statuses/$MAIN" -d '{"state":"great"}')" 422
check "CI reports a build" is "$(api_status "$RW" POST "/repos/ada/engine/statuses/$MAIN" -d '{"state":"pending","context":"ci/build","target_url":"https://ci.example.com/1","description":"Building"}')" 201
check "the combined state" is "$(curl -s "$API/repos/ada/engine/commits/main/status" | field '["state"]')" pending
check "and its result" is "$(api_status "$RW" POST "/repos/ada/engine/statuses/$MAIN" -d '{"state":"success","context":"ci/build","target_url":"https://ci.example.com/1"}')" 201
check "commit lists show it" contains "$(curl -s "$B/ada/engine/commits/main")" "ci-success"
check "so do branches" contains "$(curl -s "$B/ada/engine/branches")" "ci-success"
check "the commit lists its checks" contains "$(curl -s "$B/ada/engine/commit/$MAIN")" "https://ci.example.com/1"
RULE=$(curl -s -b "$T/ada" "$B/ada/engine/settings/branches" | grep -o 'settings/branches/[0-9]*/delete' | head -1 | grep -o '[0-9]*')
check "require the check on main" is "$(post "$T/ada" "/ada/engine/settings/branches/$RULE" pattern=main require_pull=on required_approvals=0 required_checks=ci/build)" 303
git -C "$W" checkout -q -b checked main && git -C "$W" fetch -q "$ADA_HTTP" main && git -C "$W" reset -q --hard FETCH_HEAD
echo "checked" >"$W/checked.txt" && git -C "$W" add -A && git -C "$W" commit -qm "Add checked.txt"
git -C "$W" push -q "$ADA_HTTP" checked
CHECKED=$(git -C "$W" rev-parse HEAD)
check "open a pull request" is "$(api_status "$RW" POST /repos/ada/engine/pulls -d '{"title":"Checked","head":"checked","base":"main"}')" 201
CP=$(api "$RW" GET /repos/ada/engine/pulls | field '[0]["number"]')
check "it waits for the check" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$CP")" "ci/build hasn&#39;t reported"
check "merging is refused" is "$(api_status "$RW" PUT "/repos/ada/engine/pulls/$CP/merge")" 405
check "CI fails it" is "$(api_status "$RW" POST "/repos/ada/engine/statuses/$CHECKED" -d '{"state":"failure","context":"ci/build"}')" 201
check "the list shows the failure" contains "$(curl -s "$B/ada/engine/pulls")" "ci-failure"
check "the merge box too" contains "$(curl -s -b "$T/ada" "$B/ada/engine/pull/$CP")" "ci/build failed"
check "CI passes it" is "$(api_status "$RW" POST "/repos/ada/engine/statuses/$CHECKED" -d '{"state":"success","context":"ci/build"}')" 201
check "now it merges" is "$(api "$RW" PUT "/repos/ada/engine/pulls/$CP/merge" | field '["merged"]')" True

echo "== two-factor authentication"
signup tia "$T/tia"
check "setting up 2FA needs the password" contains "$(curl -s -b "$T/tia" -H "$O" -d x=1 "$B/settings/security/setup")" "password"
check "set it up" is "$(post "$T/tia" /settings/security/setup password=password-tia)" 303
SECRET=$(curl -s -b "$T/tia" "$B/settings/security" | grep -o 'class="mono secret">[A-Z2-7 ]*' | cut -d'>' -f2 | tr -d ' ')
totp() { # totp <steps from now>: the code for $SECRET
    python3 -c 'import base64,hmac,hashlib,struct,sys,time
k = base64.b32decode(sys.argv[1] + "=" * (-len(sys.argv[1]) % 8))
h = hmac.new(k, struct.pack(">Q", int(time.time()) // 30 + int(sys.argv[2])), hashlib.sha1).digest()
o = h[19] & 15
print("%06d" % ((struct.unpack(">I", h[o:o + 4])[0] & 0x7fffffff) % 1000000))' "$SECRET" "${1:-0}"
}
check "the page shows a key" is "${#SECRET}" 32
check "a wrong code doesn't turn it on" contains "$(curl -s -b "$T/tia" -H "$O" -d password=password-tia -d code=00000x "$B/settings/security/enable")" "isn"
page=$(curl -s -b "$T/tia" -H "$O" -d password=password-tia -d "code=$(totp 0)" "$B/settings/security/enable")
check "the right one does" contains "$page" "Your recovery codes"
RCODE=$(grep -o '<li>[a-z2-7]\{5\}-[a-z2-7]\{5\}</li>' <<<"$page" | head -1 | sed 's/<[^>]*>//g')
check "signing in asks for a code" is "$(curl -s -o /dev/null -w '%{redirect_url}' -c "$T/tia2" -H "$O" -d "login=tia&password=password-tia" "$B/login")" "$B/login/2fa?next=%2F"
check "without one there's no session" is "$(status -b "$T/tia2" "$B/settings/account")" 303
check "wrong codes are refused" contains "$(curl -s -b "$T/tia2" -H "$O" -d code=000000 "$B/login/2fa")" "isn"
check "the next code signs in" is "$(curl -s -b "$T/tia2" -c "$T/tia2" -o /dev/null -w '%{http_code}' -H "$O" -d "code=$(totp 1)" "$B/login/2fa")" 303
check "signed in" contains "$(curl -s -b "$T/tia2" "$B/settings/account")" "tia@example.com"
curl -s -o /dev/null -c "$T/tia3" -H "$O" -d "login=tia&password=password-tia" "$B/login"
check "so does a recovery code" is "$(curl -s -b "$T/tia3" -c "$T/tia3" -o /dev/null -w '%{http_code}' -H "$O" -d "code=$RCODE" "$B/login/2fa")" 303
check "once" bash -c "curl -s -o /dev/null -c '$T/tia4' -H '$O' -d 'login=tia&password=password-tia' '$B/login'; curl -s -b '$T/tia4' -H '$O' -d 'code=$RCODE' '$B/login/2fa' | grep -q 'isn'"
check "create a private repository" is "$(post "$T/tia2" /new name=box private=on)" 303
check "git refuses the password" bash -c "! git ls-remote -q 'http://tia:password-tia@127.0.0.1:$HTTP_PORT/tia/box.git' 2>/dev/null"
check "turning it off needs a code too" contains "$(curl -s -b "$T/tia2" -H "$O" -d password=password-tia "$B/settings/security/disable")" "Enter a code"
check "a wrong one doesn't do" contains "$(curl -s -b "$T/tia2" -H "$O" -d password=password-tia -d code=000000 "$B/settings/security/disable")" "isn"
check "so it's still on" contains "$(curl -s -b "$T/tia2" "$B/settings/security")" "<strong>on</strong>"
TIA=$(curl -s -b "$T/ada" "$B/admin/users?q=tia" | grep -o 'admin/users/[0-9]*/2fa' | head -1 | cut -d/ -f3)
check "admins can turn it off" is "$(post "$T/ada" "/admin/users/$TIA/2fa" password=password-ada)" 303
check "then the password is enough" is "$(curl -s -o /dev/null -w '%{redirect_url}' -H "$O" -d "login=tia&password=password-tia" "$B/login")" "$B/"

echo "== mirrors"
check "only http(s) URLs" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "name=m0" --data-urlencode "mirror_url=file:///etc" "$B/new")" "http://"
check "mirror a repository" is "$(post "$T/ada" /new name=engine-mirror "mirror_url=$B/ada/engine.git" mirror_interval=3600)" 303
synced() { # synced <repo> <ref> <commit>: waits up to 10s for the mirror to have it
    for _ in $(seq 1 100); do [ "$(git ls-remote "$B/ada/$1.git" "$2" | cut -f1)" = "$3" ] && return 0; sleep 0.1; done
    echo "$1 doesn't have $2 at $3"; return 1
}
SRC_MAIN=$(git ls-remote "$B/ada/engine.git" refs/heads/main | cut -f1)
check "it copies the branches" synced engine-mirror refs/heads/main "$SRC_MAIN"
check "the page says so" contains "$(curl -s "$B/ada/engine-mirror")" "mirror of"
check "and the default branch" is "$(curl -s "$API/repos/ada/engine-mirror" | field '["default_branch"]')" main
check "pushing to it is refused" bash -c "git -C '$W' push 'http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/engine-mirror.git' HEAD:refs/heads/x 2>&1 | grep -q mirror"
check "so are pull requests into it" contains "$(curl -s -b "$T/ada" -H "$O" -d "base=main&head=checked&title=x" "$B/ada/engine-mirror/pulls")" "mirror"
git -C "$W" checkout -q -b later main && echo later >"$W/later.txt" && git -C "$W" add -A && git -C "$W" commit -qm Later
git -C "$W" push -q "$ADA_HTTP" later
check "sync now" is "$(post "$T/ada" /ada/engine-mirror/mirror/sync x=1)" 303
check "brings new branches" synced engine-mirror refs/heads/later "$(git -C "$W" rev-parse HEAD)"
git -C "$W" push -q "$ADA_HTTP" :later
check "and deletions" bash -c "post() { :; }; curl -s -o /dev/null -b '$T/ada' -H '$O' -d x=1 '$B/ada/engine-mirror/mirror/sync'; for _ in \$(seq 1 100); do [ -z \"\$(git ls-remote '$B/ada/engine-mirror.git' refs/heads/later)\" ] && exit 0; sleep 0.1; done; exit 1"
check "private sources need credentials" is "$(post "$T/ada" /new name=vault-mirror private=on "mirror_url=$B/ada/secret.git")" 303
failed() { # failed <repo> <why>
    for _ in $(seq 1 100); do curl -s -b "$T/ada" "$B/ada/$1" | grep -q "Last sync failed: .*$2" && return 0; sleep 0.1; done
    return 1
}
check "without them it fails, and says why" failed vault-mirror "username and password"
check "and can be tried again" contains "$(curl -s -b "$T/ada" "$B/ada/vault-mirror")" "Sync now"
check "add a token" is "$(post "$T/ada" /ada/vault-mirror/settings/mirror "url=$B/ada/secret.git" username=ada "password=$RO" interval=3600)" 303
check "then it syncs" bash -c "curl -s -o /dev/null -b '$T/ada' -H '$O' -d x=1 '$B/ada/vault-mirror/mirror/sync'; for _ in \$(seq 1 100); do git ls-remote 'http://ada:$RO@127.0.0.1:$HTTP_PORT/ada/vault-mirror.git' refs/heads/main | grep -q . && exit 0; sleep 0.1; done; exit 1"
check "the token isn't shown" bash -c "! curl -s -b '$T/ada' '$B/ada/vault-mirror/settings' | grep -q '$RO'"
# A web server that has a repository's files, but isn't a git server.
PLAIN="http://127.0.0.1:$((HTTP_PORT + 4))"
git clone -q --bare "$B/ada/engine.git" "$T/plain/engine.git" && git --git-dir "$T/plain/engine.git" update-server-info
python3 -m http.server --bind 127.0.0.1 --directory "$T/plain" "$((HTTP_PORT + 4))" >/dev/null 2>&1 &
PLAIN_PID=$!
for _ in $(seq 1 50); do curl -s -o /dev/null "$PLAIN/" && break; sleep 0.1; done
check "mirror plain files" is "$(post "$T/ada" /new name=plain-mirror "mirror_url=$PLAIN/engine.git")" 303
check "nothing would check those, so they aren't fetched" failed plain-mirror "only fetches from git servers"
kill "$PLAIN_PID" 2>/dev/null
check "stop mirroring" is "$(post "$T/ada" /ada/engine-mirror/settings/mirror/stop x=1)" 303
check "then it takes pushes" git -C "$W" push -q "http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/engine-mirror.git" HEAD:refs/heads/x

echo "== Git LFS"
LFS_URL="$B/ada/engine.git/info/lfs"
batch() { # batch <token or ""> <repo> <json>
    local auth=()
    [ -n "$1" ] && auth=(-u "ada:$1")
    curl -s "${auth[@]}" -H "Accept: application/vnd.git-lfs+json" -H "Content-Type: application/vnd.git-lfs+json" -d "$3" "$B/ada/$2.git/info/lfs/objects/batch"
}
printf 'large\n' >"$T/large.txt"
OID=$(sha256sum "$T/large.txt" | cut -d' ' -f1)
REQ='{"operation":"upload","transfers":["basic"],"objects":[{"oid":"'$OID'","size":6}]}'
check "anonymous uploads are refused" contains "$(batch "" engine "$REQ")" "Authentication required"
check "read-only tokens can't upload" contains "$(batch "$RO" engine "$REQ")" "read-only"
UP=$(batch "$RW" engine "$REQ")
check "uploads are offered" contains "$UP" '"upload"'
HREF=$(field '["objects"][0]["actions"]["upload"]["href"]' <<<"$UP")
AUTH=$(field '["objects"][0]["actions"]["upload"]["header"]["Authorization"]' <<<"$UP")
check "content that doesn't match is refused" is "$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: $AUTH" --data-binary 'other' "$HREF")" 422
check "upload with the batch's token" is "$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: $AUTH" --data-binary @"$T/large.txt" "$HREF")" 200
check "large files are served without guessing their type" contains "$(curl -s -D - -o /dev/null -H "Authorization: $AUTH" "$HREF" | tr -d '\r' | tr 'A-Z' 'a-z')" "x-content-type-options: nosniff"
check "then it's already there" bash -c "! grep -q '\"actions\"' <<<'$(batch "$RW" engine "$REQ")'"
DOWN=$(batch "" engine '{"operation":"download","objects":[{"oid":"'$OID'","size":6}]}')
check "public repositories' files download anonymously" is "$(curl -s "$(field '["objects"][0]["actions"]["download"]["href"]' <<<"$DOWN")")" large
check "from where a download stopped" is "$(curl -s -r 2- "$(field '["objects"][0]["actions"]["download"]["href"]' <<<"$DOWN")")" rge
check "other repositories can't read it" contains "$(batch "$RW" engine-mirror '{"operation":"download","objects":[{"oid":"'$OID'","size":6}]}')" "does not exist"
FORGED=$(sed -E 's/(lfs2\.[^.]+\.[0-9]+\.[01])\.[0-9]+/\1.9999999999/' <<<"$AUTH")
check "tokens made to last longer are refused" is "$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: $FORGED" "$HREF")" 401
check "locks are answered" contains "$(curl -s -u "ada:$RW" -H "Content-Type: application/vnd.git-lfs+json" -d '{}' "$LFS_URL/locks/verify")" '"ours"'
if command -v git-lfs >/dev/null; then
    L=$T/lfs-work
    git clone -q "http://ada:$RW@127.0.0.1:$HTTP_PORT/ada/engine.git" "$L"
    git -C "$L" lfs install --local >/dev/null
    git -C "$L" lfs track "*.bin" >/dev/null
    head -c 3000000 /dev/urandom >"$L/data.bin"
    BIN_SUM=$(sha256sum "$L/data.bin" | cut -d' ' -f1)
    git -C "$L" add -A && git -C "$L" commit -qm "Add data.bin"
    check "git lfs push" bash -c "git -C '$L' push -q origin HEAD:refs/heads/lfs 2>&1 | grep -v -i 'uploading' | grep -qi 'error' && exit 1 || exit 0"
    check "the pointer is in the repository" contains "$(curl -s "$B/ada/engine/blob/lfs/data.bin")" 'blob-note">Git LFS ('
    check "raw serves the file" is "$(curl -s "$B/ada/engine/raw/lfs/data.bin" | sha256sum | cut -d' ' -f1)" "$BIN_SUM"
    check "settings count it" contains "$(curl -s -b "$T/ada" "$B/ada/engine/settings")" ">2 files, "
    GIT_LFS_SKIP_SMUDGE=1 git clone -q -b lfs "http://ada:$RW@127.0.0.1:$HTTP_PORT/ada/engine.git" "$T/lfs-clone"
    check "git lfs pull over HTTP" bash -c "cd '$T/lfs-clone' && git lfs install --local >/dev/null && git lfs pull >/dev/null 2>&1 && [ \"\$(sha256sum data.bin | cut -d' ' -f1)\" = '$BIN_SUM' ]"
    GIT_LFS_SKIP_SMUDGE=1 git clone -q -b lfs "ssh://git@127.0.0.1:$SSH_PORT/ada/engine.git" "$T/lfs-ssh"
    check "and over SSH" bash -c "cd '$T/lfs-ssh' && git lfs install --local >/dev/null && git lfs pull >/dev/null 2>&1 && [ \"\$(sha256sum data.bin | cut -d' ' -f1)\" = '$BIN_SUM' ]"
else
    echo "SKIP  git lfs client checks (git-lfs isn't installed)"
fi

echo "== LFS locks and mirrors"
locks() { curl -s -u "$1" -H "Accept: application/vnd.git-lfs+json" -H "Content-Type: application/vnd.git-lfs+json" "${@:2}"; }
check "lock a file" is "$(locks "ada:$RW" -o /dev/null -w '%{http_code}' -d '{"path":"large.txt"}' "$LFS_URL/locks")" 201
check "others can't lock it too" contains "$(locks "bob:$BOBTOK" -d '{"path":"large.txt"}' "$LFS_URL/locks")" "already created lock"
check "locks are listed" contains "$(locks "bob:$BOBTOK" "$LFS_URL/locks?path=large.txt")" '"name":"ada"'
check "verify says whose they are" is "$(locks "bob:$BOBTOK" -d '{}' "$LFS_URL/locks/verify" | field '["theirs"][0]["path"]')" large.txt
LOCK=$(locks "ada:$RW" "$LFS_URL/locks" | field '["locks"][0]["id"]')
check "others can't unlock it" is "$(locks "bob:$BOBTOK" -o /dev/null -w '%{http_code}' -d '{}' "$LFS_URL/locks/$LOCK/unlock")" 403
check "the owner can" is "$(locks "ada:$RW" -o /dev/null -w '%{http_code}' -d '{}' "$LFS_URL/locks/$LOCK/unlock")" 200
if command -v git-lfs >/dev/null; then
    check "git lfs lock" bash -c "cd '$L' && git lfs lock data.bin >/dev/null 2>&1 && git lfs locks | grep -q 'data.bin.*ada'"
    check "shows on the file" contains "$(curl -s "$B/ada/engine/blob/lfs/data.bin")" "locked by ada"
    check "and in settings" contains "$(curl -s -b "$T/ada" "$B/ada/engine/settings")" "Locked files"
    GIT_LFS_SKIP_SMUDGE=1 git clone -q -b lfs "http://bob:$BOBTOK@127.0.0.1:$HTTP_PORT/ada/engine.git" "$T/bob-lfs"
    (cd "$T/bob-lfs" && git lfs install --local >/dev/null && git lfs pull >/dev/null 2>&1)
    head -c 1000 /dev/urandom >"$T/bob-lfs/data.bin"
    git -C "$T/bob-lfs" -c user.name=Bob -c user.email=bob@example.com commit -qam "Change data.bin"
    check "git lfs refuses to push changes to others' locked files" bash -c "git -C '$T/bob-lfs' push origin HEAD:refs/heads/bob-change 2>&1 | grep -qi 'locked'"
    check "git lfs unlock" bash -c "cd '$L' && git lfs unlock data.bin >/dev/null 2>&1 && ! git lfs locks | grep -q data.bin"
fi
# A commit pointing to the LFS file uploaded above, without needing git-lfs.
git -C "$W" checkout -q -b lfs-pointer main
printf 'version https://git-lfs.github.com/spec/v1\noid sha256:%s\nsize 6\n' "$OID" >"$W/large.txt"
git -C "$W" add -A && git -C "$W" commit -qm "Add large.txt with LFS"
git -C "$W" push -q "$ADA_HTTP" lfs-pointer
# And a branch where it replaced another one.
printf 'older\n' >"$T/older.txt"
OLDER=$(sha256sum "$T/older.txt" | cut -d' ' -f1)
UP=$(batch "$RW" engine '{"operation":"upload","objects":[{"oid":"'$OLDER'","size":6}]}')
curl -s -o /dev/null -X PUT -H "Authorization: $(field '["objects"][0]["actions"]["upload"]["header"]["Authorization"]' <<<"$UP")" \
    --data-binary @"$T/older.txt" "$(field '["objects"][0]["actions"]["upload"]["href"]' <<<"$UP")"
git -C "$W" checkout -q -b lfs-versions main
for oid in "$OLDER" "$OID"; do
    printf 'version https://git-lfs.github.com/spec/v1\noid sha256:%s\nsize 6\n' "$oid" >"$W/versions.txt"
    git -C "$W" add -A && git -C "$W" commit -qm "Change versions.txt"
done
git -C "$W" push -q "$ADA_HTTP" lfs-versions
git -C "$W" checkout -q lfs-pointer
older_arrived() { for _ in $(seq 1 100); do batch "$RW" "$1" '{"operation":"download","objects":[{"oid":"'$OLDER'","size":6}]}' | grep -q '"download"' && return 0; sleep 0.1; done; echo "no older LFS file in $1"; return 1; }
check "pull mirrors bring LFS files" is "$(post "$T/ada" /new name=lfs-mirror "mirror_url=$B/ada/engine.git" mirror_interval=3600)" 303
lfs_arrived() { for _ in $(seq 1 100); do [ "$(curl -s "$B/ada/$1/raw/lfs-pointer/large.txt")" = large ] && return 0; sleep 0.1; done; echo "no LFS file in $1"; return 1; }
check "the file is there" lfs_arrived lfs-mirror
check "and the version before it" older_arrived lfs-mirror
check "create a repository to push to" is "$(post "$T/ada" /new name=engine-backup)" 303
check "add a push mirror" is "$(post "$T/ada" /ada/engine/settings/push-mirrors "url=$B/ada/engine-backup.git" username=ada "password=$RW" confirm_password=password-ada)" 303
check "it gets the branches" synced engine-backup refs/heads/lfs-pointer "$(git -C "$W" rev-parse HEAD)"
check "and the LFS files" lfs_arrived engine-backup
check "in every version" older_arrived engine-backup
check "the settings show it" contains "$(curl -s -b "$T/ada" "$B/ada/engine/settings")" "pushed"
git -C "$W" checkout -q -b pushed-later lfs-pointer && echo later >"$W/later2.txt" && git -C "$W" add -A && git -C "$W" commit -qm "Later"
git -C "$W" push -q "$ADA_HTTP" pushed-later
check "new pushes follow by themselves" synced engine-backup refs/heads/pushed-later "$(git -C "$W" rev-parse HEAD)"

echo "== backups and health"
check "health" is "$(curl -s "$B/healthz" | field '["status"]')" ok
check "without telling strangers the version" bash -c "! curl -s '$B/healthz' | grep -q version"
check "but telling monitoring" contains "$(curl -s -H 'Authorization: Bearer smoke-metrics' "$B/healthz")" '"version"'
check "backup a running server" bash -c "'$BIN' backup --data-dir '$T/data' '$T/backup' | grep -q 'Backed up'"
check "the copy has the repositories" git clone -q "$T/backup/repos/1.git" "$T/restored"
check "with their branches" is "$(git -C "$T/restored" rev-parse HEAD 2>/dev/null)" "$(git --git-dir "$T/data/repos/1.git" rev-parse HEAD)"
check "and the database" is "$(sqlite3 "$T/backup/keel.db" "SELECT COUNT(*) FROM users WHERE username = 'ada'")" 1
check "and the large files" bash -c "[ -f '$T/backup/lfs/${OID:0:2}/${OID:2:2}/$OID' ]"
check "and the wikis" is "$(git --git-dir "$T/backup/repos/1.wiki.git" show HEAD:Home.md 2>/dev/null)" "Welcome to the [[Getting Started]] guide."
check "metrics need the token" is "$(status "$B/metrics")" 401
METRICS=$(curl -s -H "Authorization: Bearer smoke-metrics" "$B/metrics")
check "metrics count requests by route" contains "$METRICS" 'keel_http_requests_total{method="GET",route="/{owner}/{repo}",status="200"}'
check "and git over SSH" contains "$METRICS" 'keel_git_operations_total{service="upload-pack",transport="ssh"}'
check "and mirror runs" contains "$METRICS" 'keel_mirror_runs_total{kind="push",outcome="ok"}'
check "and stored LFS files" contains "$METRICS" "keel_lfs_files "
check "and room on the disk" contains "$METRICS" "keel_disk_free_bytes [1-9]"
check "it won't overwrite" bash -c "! '$BIN' backup --data-dir '$T/data' '$T/backup' 2>/dev/null"

echo "== downloads, releases and activity"
zipped() { python3 -c 'import io,sys,zipfile; print("\n".join(zipfile.ZipFile(io.BytesIO(sys.stdin.buffer.read())).namelist()))'; }
check "download a branch as .zip" contains "$(curl -s "$B/ada/engine/archive/main.zip" | zipped)" "engine-main/README.md"
check "and as .tar.gz" contains "$(curl -s "$B/ada/engine/archive/main.tar.gz" | tar -tz)" "engine-main/README.md"
check "named after repository and branch" contains "$(curl -s -D - -o /dev/null "$B/ada/engine/archive/main.zip")" 'filename="engine-main.zip"'
check "private repositories need access" is "$(status "$B/ada/secret/archive/main.zip")" 404
check "unknown revisions are 404" is "$(status "$B/ada/engine/archive/nope.zip")" 404
check "the clone menu offers downloads" contains "$(curl -s "$B/ada/engine")" "archive/main.zip"
check "readers can't create releases" is "$(post "$T/eve2" /ada/engine/releases tag=v9 target=main action=publish)" 403
REL_URL=$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" --data-urlencode tag=v1.0 --data-urlencode target=main --data-urlencode "title=First release" --data-urlencode "notes=**Hello**" -d action=draft "$B/ada/engine/releases")
REL=$(grep -o 'releases/[0-9]*/edit' <<<"$REL_URL" | grep -o '[0-9]*')
check "draft a release" bash -c "[ -n '$REL' ]"
check "drafts are hidden" bash -c "! curl -s '$B/ada/engine/releases' | grep -q 'First release'"
check "the tag waits for publishing" is "$(git ls-remote "$B/ada/engine.git" refs/tags/v1.0 | wc -l)" 0
check "attach a file" is "$(curl -s -o /dev/null -w '%{http_code}' -b "$T/ada" -H "$O" -F "file=@$T/large.txt;filename=engine-linux.bin" "$B/ada/engine/releases/$REL/assets")" 303
check "the same name twice is refused" contains "$(curl -s -b "$T/ada" -H "$O" -F "file=@$T/large.txt;filename=engine-linux.bin" "$B/ada/engine/releases/$REL/assets")" "already has a file"
check "publish it" is "$(post "$T/ada" "/ada/engine/releases/$REL/edit" "title=First release" "notes=**Hello**" action=publish)" 303
check "which creates the tag" is "$(git ls-remote "$B/ada/engine.git" refs/tags/v1.0 | wc -l)" 1
RELPAGE=$(curl -s "$B/ada/engine/releases/tag/v1.0")
check "the release page" contains "$RELPAGE" "<strong>Hello</strong>"
check "lists the file" contains "$RELPAGE" "engine-linux.bin"
check "download the file" is "$(curl -s "$B/ada/engine/releases/download/v1.0/engine-linux.bin")" large
check "downloads are counted" contains "$(curl -s -b "$T/ada" "$B/ada/engine/releases/$REL/edit")" "1 download"
check "source code of the tag" contains "$(curl -s "$B/ada/engine/archive/v1.0.tar.gz" | tar -tz)" "engine-v1.0/README.md"
check "releases through the API" is "$(api_status "$RW" POST /repos/ada/engine/releases -d '{"tag_name":"v1.1","name":"Next","body":"Fixes"}')" 201
API_REL=$(api "$RW" GET /repos/ada/engine/releases/latest | field '["id"]')
check "the latest release" is "$(api "$RW" GET /repos/ada/engine/releases/latest | field '["tag_name"]')" v1.1
check "upload a file through the API" is "$(api "$RW" POST "/repos/ada/engine/releases/$API_REL/assets?name=notes.txt" --data-binary "release notes" | field '["size"]')" 13
check "it downloads" is "$(curl -s "$B/ada/engine/releases/download/v1.1/notes.txt")" "release notes"
ASSET=$(api "$RW" GET "/repos/ada/engine/releases/$API_REL" | field '["assets"][0]["id"]')
SREL=$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" -d tag=s1 -d target=main -d action=draft "$B/ada/secret/releases" | grep -o 'releases/[0-9]*/edit' | grep -o '[0-9]*')
check "other repositories' release files can't be deleted" is "$(post "$T/ada" "/ada/secret/releases/$SREL/assets/$ASSET/delete" x=1)" 404
check "so the file is still there" is "$(curl -s "$B/ada/engine/releases/download/v1.1/notes.txt")" "release notes"
SREL=$(api "$RW" POST /repos/ada/secret/releases -d '{"tag_name":"s2","name":"Quiet"}' | field '["id"]')
check "files of private releases" is "$(api_status "$RW" POST "/repos/ada/secret/releases/$SREL/assets?name=quiet.txt" --data-binary "for few")" 201
check "need access" is "$(status "$B/ada/secret/releases/download/s2/quiet.txt")" 404
check "for which a token is enough" is "$(curl -s -H "Authorization: Bearer $RW" "$B/ada/secret/releases/download/s2/quiet.txt")" "for few"
check "the tab counts releases" contains "$(curl -s "$B/ada/engine")" 'Releases <span class="count">2</span>'
HOME_FEED=$(curl -s -b "$T/ada" "$B/")
check "the home page shows activity" contains "$HOME_FEED" "released"
check "including pushes" contains "$HOME_FEED" "pushed"
feed_has() { # feed_has <text>: in ada's feed, following "Older" links
    local url="/"
    for _ in $(seq 1 20); do
        local page
        page=$(curl -s -b "$T/ada" "$B$url")
        grep -q -- "$1" <<<"$page" && return 0
        url=$(grep -o 'href="/?before=[0-9]*"' <<<"$page" | head -1 | cut -d'"' -f2)
        [ -z "$url" ] && break
    done
    echo "no '$1' in the feed"; return 1
}
check "and issues" feed_has "opened issue"
check "and merged pull requests" feed_has "merged pull request"
check "profiles show recent activity" contains "$(curl -s "$B/ada")" "Recent activity"
check "private activity stays private" bash -c "! curl -s -b '$T/eve2' '$B/ada' | grep -q 'ada/secret'"
check "older activity pages" contains "$(curl -s -b "$T/ada" "$B/?before=999999")" "Activity"

echo "== topics and explore"
check "set topics" is "$(post "$T/ada" /ada/engine/settings "description=A small engine" "topics=Rust, git cli")" 303
check "the header shows them" contains "$(curl -s "$B/ada/engine")" 'href="/explore?topic=rust"'
check "bad topics are refused" contains "$(curl -s -b "$T/ada" -H "$O" -d "topics=-bad" "$B/ada/engine/settings")" "valid topic"
check "explore by topic" contains "$(curl -s "$B/explore?topic=git")" 'href="/ada/engine"'
check "only those with it" bash -c "! curl -s '$B/explore?topic=git' | grep -q 'href=\"/bob/engine\"'"
check "explore everything" contains "$(curl -s "$B/explore?q=bob/engine")" 'href="/bob/engine"'
check "but not private repositories" bash -c "! curl -s '$B/explore?q=ada/secret' | grep -q 'href=\"/ada/secret\"'"
check "unless you can see them" contains "$(curl -s -b "$T/ada" "$B/explore?q=ada/secret")" 'href="/ada/secret"'
check "search" contains "$(curl -s "$B/explore?q=small+eng")" 'href="/ada/engine"'
check "popular topics" contains "$(curl -s "$B/explore")" 'topic-count'
check "topics in the API" is "$(curl -s "$API/repos/ada/engine/topics" | field '["names"]')" "['cli', 'git', 'rust']"
check "set them with the API" is "$(api "$RW" PUT /repos/ada/engine/topics -d '{"names":["rust","engine"]}' | field '["names"]')" "['engine', 'rust']"
check "search repositories with the API" is "$(curl -s "$API/search/repositories?q=topic:engine" | field '["items"][0]["full_name"]')" ada/engine

echo "== wikis"
check "empty wikis explain themselves" contains "$(curl -s -b "$T/ada" "$B/ada/engine-backup/wiki")" "Create the first page"
check "readers only see wikis that exist" bash -c "! curl -s -b '$T/eve2' '$B/ada/engine-backup' | grep -q 'engine-backup/wiki\"'"
check "the wiki tab" contains "$(curl -s -b "$T/eve2" "$B/ada/engine")" '/ada/engine/wiki"'
WIKI=$(curl -s "$B/ada/engine/wiki")
check "the front page" contains "$WIKI" "Welcome to the"
check "wiki links" contains "$WIKI" 'href="/ada/engine/wiki/Getting-Started"'
check "writers are offered to create missing pages" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" "$B/ada/engine/wiki/Getting-Started")" "$B/ada/engine/wiki/_new?title=Getting+Started"
check "others get a 404" is "$(status "$B/ada/engine/wiki/Getting-Started")" 404
check "readers can't edit" is "$(post "$T/eve2" /ada/engine/wiki title=Nope text=x)" 403
check "create a page" is "$(post "$T/ada" /ada/engine/wiki "title=Getting Started" "text=Run **cargo build**. See [[Home]].")" 303
check "it renders" contains "$(curl -s "$B/ada/engine/wiki/Getting-Started")" "<strong>cargo build</strong>"
check "names ignore case" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/wiki/getting-started")" "$B/ada/engine/wiki/Getting-Started"
check "titles are unique" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "title=getting started" -d text=x "$B/ada/engine/wiki")" "already is a page"
check "and checked" contains "$(curl -s -b "$T/ada" -H "$O" -d "title=_pages&text=x" "$B/ada/engine/wiki")" "Only _Sidebar"
WBASE=$(curl -s -b "$T/ada" "$B/ada/engine/wiki/Getting-Started/edit" | grep -o 'name="base" value="[0-9a-f]*"' | cut -d'"' -f4)
check "edit it" is "$(post "$T/ada" /ada/engine/wiki/Getting-Started/edit "title=Getting Started" "text=Run **cargo test** too." "base=$WBASE")" 303
check "edits based on an old version are caught" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "title=Getting Started" -d "text=Mine&base=$WBASE" "$B/ada/engine/wiki/Getting-Started/edit")" "Someone else changed this page"
WHIST=$(curl -s "$B/ada/engine/wiki/Getting-Started/history")
check "history" contains "$WHIST" "Update Getting Started"
WOLD=$(grep -o 'rev=[0-9a-f]*' <<<"$WHIST" | tail -1 | cut -d= -f2)
check "old versions" contains "$(curl -s "$B/ada/engine/wiki/Getting-Started?rev=$WOLD")" "cargo build"
check "rename it" is "$(post "$T/ada" /ada/engine/wiki/Getting-Started/edit "title=Setup" "text=Run **cargo test** too.")" 303
check "the old name is gone" is "$(status "$B/ada/engine/wiki/Getting-Started")" 404
check "add a sidebar" is "$(post "$T/ada" /ada/engine/wiki title=_Sidebar "text=[[Setup]]")" 303
check "it's shown with pages" contains "$(curl -s "$B/ada/engine/wiki")" 'wiki-sidebar'
check "list pages" contains "$(curl -s "$B/ada/engine/wiki/_pages")" '>Setup</a>'
check "clone the wiki" git clone -q "http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/engine.wiki.git" "$T/wiki"
check "pages are Markdown files" is "$(cat "$T/wiki/Setup.md" 2>/dev/null)" "Run **cargo test** too."
mkdir -p "$T/wiki/guides" "$T/wiki/images"
printf '# Deploying\n\n![diagram](images/d.svg)\n' >"$T/wiki/guides/Deploying.md"
echo '<svg xmlns="http://www.w3.org/2000/svg"/>' >"$T/wiki/images/d.svg"
git -C "$T/wiki" add -A && git -C "$T/wiki" commit -qm "Add a deploying guide"
check "push to it" git -C "$T/wiki" push -q origin HEAD
WDEPLOY=$(curl -s "$B/ada/engine/wiki/Deploying")
check "pushed pages appear" contains "$WDEPLOY" "<h1"
check "with their images" contains "$WDEPLOY" 'src="/ada/engine/wiki/_raw/images/d.svg"'
check "which are sandboxed" contains "$(curl -s -D - -o /dev/null "$B/ada/engine/wiki/_raw/images/d.svg")" "sandbox"
check "pushes show in the feed" feed_has 'wiki/Deploying">Deploying'
printf 'Since 2026' >"$T/wiki/Why C#?.md"
git -C "$T/wiki" add -A && git -C "$T/wiki" commit -qm "Ask a question" && git -C "$T/wiki" push -q origin HEAD
WHY=/ada/engine/wiki/Why%20C%23%3F
check "pushed pages have any name" contains "$(curl -s "$B$WHY")" "Since 2026"
check "and keep it when they're edited" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" --data-urlencode "title=Why C#?" -d "text=For years" "$B$WHY/edit")" "$B$WHY"
check "titles keep their hyphens" is "$(curl -s -L -b "$T/ada" -H "$O" -d "title=Notes - 2026" -d text=x "$B/ada/engine/wiki" | grep -c '<h1.*Notes - 2026')" 1
check "clone over SSH" git clone -q "ssh://git@127.0.0.1:$SSH_PORT/ada/engine.wiki.git" "$T/wiki-ssh"
check "readers can't push" bash -c "! git -C '$T/wiki' push -q 'http://eve:password-reset@127.0.0.1:$HTTP_PORT/ada/engine.wiki.git' HEAD:refs/heads/x 2>/dev/null"
check "missing wikis can't be cloned" bash -c "! git clone -q '$B/ada/engine-backup.wiki.git' '$T/nowiki' 2>/dev/null"
check "private wikis stay private" is "$(status -b "$T/eve2" "$B/ada/secret/wiki")" 404
check "delete a page" is "$(post "$T/ada" /ada/engine/wiki/Setup/delete x=1)" 303
check "it's gone" is "$(status "$B/ada/engine/wiki/Setup")" 404
check "from clones too" bash -c "git -C '$T/wiki' pull -q && [ ! -e '$T/wiki/Setup.md' ]"

echo "== changing files in the browser"
check "create a repository" is "$(post "$T/ada" /new name=tracker)" 303
check "empty repositories offer adding files" contains "$(curl -s -b "$T/ada" "$B/ada/tracker")" '/ada/tracker/new/main'
check "create the first file" is "$(post "$T/ada" /ada/tracker/new/main path=README.md "text=# Tracker" summary=)" 303
check "it's committed" is "$(curl -s "$B/ada/tracker/raw/main/README.md")" "# Tracker"
check "with a default message" contains "$(curl -s "$B/ada/tracker/commits/main")" "Create README.md"
check "files offer editing" contains "$(curl -s -b "$T/ada" "$B/ada/tracker/blob/main/README.md")" '/ada/tracker/edit/main/README.md'
check "but not to readers" bash -c "! curl -s -b '$T/eve2' '$B/ada/tracker/blob/main/README.md' | grep -q '/edit/main'"
check "readers can't edit" is "$(status -b "$T/eve2" "$B/ada/tracker/edit/main/README.md")" 403
TB1=$(git ls-remote "$B/ada/tracker.git" refs/heads/main | cut -f1)
check "edit it" is "$(post "$T/ada" /ada/tracker/edit/main/README.md path=README.md "text="$'# Tracker\r\nAll the issues\r\n' "base=$TB1" "summary=Describe it")" 303
check "browsers' line endings are fixed" is "$(curl -s "$B/ada/tracker/raw/main/README.md" | od -c | grep -c '\\r')" 0
check "edits based on old versions are refused" contains "$(curl -s -b "$T/ada" -H "$O" -d path=README.md -d text=x -d "base=$TB1" "$B/ada/tracker/edit/main/README.md")" "README.md changed while you were working. What it says now is below"
check "names Windows takes for .git are refused" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "path=.git./config" -d text=x "$B/ada/tracker/new/main")" "a valid path"
check "and names macOS does" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode "path=$(printf '.g\xe2\x80\x8cit')/config" -d text=x "$B/ada/tracker/new/main")" "a valid path"
TB2=$(git ls-remote "$B/ada/tracker.git" refs/heads/main | cut -f1)
check "rename it" is "$(post "$T/ada" /ada/tracker/edit/main/README.md path=docs/README.md "text=# Tracker" "base=$TB2")" 303
check "it moved" is "$(curl -s "$B/ada/tracker/raw/main/docs/README.md")" "# Tracker"
check "files and folders don't mix" contains "$(curl -s -b "$T/ada" -H "$O" -d path=docs -d text=x "$B/ada/tracker/new/main")" "is a folder"
check "add issue templates" is "$(post "$T/ada" /ada/tracker/new/main path=.github/ISSUE_TEMPLATE/bug.md "text="$'---\nname: Bug report\nabout: Something is broken\ntitle: "[Bug] "\nlabels: bug\n---\nWhat happened?\n')" 303
check "two of them" is "$(post "$T/ada" /ada/tracker/new/main path=.github/ISSUE_TEMPLATE/idea.md "text="$'---\nname: Idea\n---\nWhat would help?')" 303
check "and a pull request template" is "$(post "$T/ada" /ada/tracker/new/main path=.github/pull_request_template.md "text=## What changed")" 303
check "upload files" is "$(curl -s -o /dev/null -w '%{http_code}' -b "$T/ada" -H "$O" -F "files=@$T/large.txt;filename=data.txt" -F "files=@$T/large.txt;filename=copy.txt" -F summary="Add data" "$B/ada/tracker/upload/main/assets")" 303
check "they're there" is "$(curl -s "$B/ada/tracker/raw/main/assets/data.txt")" large
check "folders offer adding files" contains "$(curl -s -b "$T/ada" "$B/ada/tracker/tree/main/assets")" '/ada/tracker/upload/main/assets'
check "delete a file" is "$(post "$T/ada" /ada/tracker/delete/main/assets/copy.txt summary=)" 303
check "it's gone" is "$(status "$B/ada/tracker/raw/main/assets/copy.txt")" 404
check "web commits show in the feed" feed_has 'pushed 1 commit to <a href="/ada/tracker/tree/main">main</a>'
check "protected branches need a pull request" contains "$(curl -s -b "$T/ada" -H "$O" -d path=README.md -d text=x -d target=direct "$B/ada/engine/edit/main/README.md")" "protected"
check "also as a \"new branch\" named like it" contains "$(curl -s -b "$T/ada" -H "$O" -d path=README.md -d text=x -d target=branch -d new_branch=main "$B/ada/engine/edit/main/README.md")" "protected"
check "so commit to a new branch" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" -d path=README.md -d text=Edited -d target=branch -d new_branch=ada-readme "$B/ada/engine/edit/main/README.md")" "$B/ada/engine/compare/main...ada-readme"
check "which starts a pull request" contains "$(curl -s -b "$T/ada" "$B/ada/engine/compare/main...ada-readme")" "Create pull request"
TB3=$(git ls-remote "$B/ada/tracker.git" refs/heads/main | cut -f1)
check "on any branch" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" -d path=docs/README.md -d text=Fixed -d "base=$TB3" -d target=branch -d new_branch=fix "$B/ada/tracker/edit/main/docs/README.md")" "$B/ada/tracker/compare/main...fix"
check "pull requests start with the template" contains "$(curl -s -b "$T/ada" "$B/ada/tracker/compare/main...fix")" "## What changed"
post "$T/ada" /new name=links >/dev/null
git init -q -b main "$T/links" && mkdir "$T/links/docs"
echo '[more](more.md)' >"$T/links/docs/intro.md"
ln -s docs/intro.md "$T/links/README.md"
printf 'if (admin) { /*\xe2\x80\xae } \xe2\x81\xa6 always */\n' >"$T/links/trick.c"
printf '[submodule "engine"]\n\tpath = engine\n\turl = ../engine.git\n' >"$T/links/.gitmodules"
EMAIN=$(git ls-remote "$B/ada/engine.git" refs/heads/main | cut -f1)
git -C "$T/links" add -A && git -C "$T/links" update-index --add --cacheinfo "160000,$EMAIN,engine" && git -C "$T/links" commit -qm "Link here and there"
check "push links" git -C "$T/links" push -q "http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/links.git" HEAD:main
check "they say where they lead to" contains "$(curl -s "$B/ada/links/blob/main/README.md")" 'Symbolic link to <a class="mono" href="/ada/links/blob/main/docs/intro.md">'
check "and aren't edited as texts" is "$(status -b "$T/ada" "$B/ada/links/edit/main/README.md")" 400
LINKS=$(curl -s "$B/ada/links")
check "a README can be one" contains "$LINKS" 'href="/ada/links/blob/main/docs/more.md"'
check "submodules lead to their repository" contains "$LINKS" "href=\"/ada/engine/tree/$EMAIN\""
check "characters that turn text around are named" contains "$(curl -s "$B/ada/links/blob/main/trick.c")" 'data-c="U+202E"'

echo "== issue templates"
check "choose a template" contains "$(curl -s -b "$T/bob" "$B/ada/tracker/issues/new")" "Something is broken"
check "or none" contains "$(curl -s -b "$T/bob" "$B/ada/tracker/issues/new")" "Open a blank issue"
check "templates fill in the form" contains "$(curl -s -b "$T/bob" "$B/ada/tracker/issues/new?template=bug.md")" "What happened?"
check "open an issue from one" is "$(post "$T/bob" /ada/tracker/issues "title=[Bug] Crash" "body=It crashed" template=bug.md)" 303
check "it gets the template's labels" contains "$(curl -s "$B/ada/tracker/issues/1")" '>bug</a>'
check "blank issues" contains "$(curl -s -b "$T/bob" "$B/ada/tracker/issues/new?template=blank")" 'name="title" value=""'

echo "== stars and reactions"
check "star a repository" is "$(post "$T/bob" /ada/engine/star to=on)" 303
check "the header counts stars" contains "$(curl -s "$B/ada/engine")" 'aria-label="Stars: 1"'
check "the page's own requests get the new state, not a page" is "$(curl -s -b "$T/eve2" -H "$O" -H 'Accept: application/json' -d to=on "$B/ada/engine/star")" '{"count":2,"on":true}'
check "and unstar" is "$(curl -s -b "$T/eve2" -H "$O" -H 'Accept: application/json' -d to=off "$B/ada/engine/star")" '{"count":1,"on":false}'
check "watching too" contains "$(curl -s -b "$T/eve2" -H "$O" -H 'Accept: application/json' -d to=on "$B/ada/engine/watch")" '"on":true'
check "the front page has a sidebar" contains "$(curl -s "$B/ada/engine")" 'aria-label="About this repository"'
check "with the languages" contains "$(curl -s "$B/ada/engine")" '<strong>Rust</strong>'
check "and contributors" contains "$(curl -s "$B/ada/engine")" '/graphs/contributors">Contributors</a>'
check "other directories don't" bash -c "! curl -s '$B/ada/engine/tree/main/src' | grep -q 'repo-side'"
check "stargazers" contains "$(curl -s "$B/ada/engine/stargazers")" '<strong>bob</strong>'
check "profiles list stars" contains "$(curl -s "$B/bob?tab=stars")" 'href="/ada/engine"'
check "starring shows in the feed" contains "$(curl -s "$B/bob")" 'starred <a href="/ada/engine">'
check "explore sorts by stars" is "$(curl -s "$B/explore?sort=stars" | grep -o 'class="repo-link" href="[^"]*"' | head -1)" 'class="repo-link" href="/ada/engine"'
check "star with the API" is "$(api_status "$RW" PUT /user/starred/ada/tracker)" 204
check "check a star" is "$(api_status "$RW" GET /user/starred/ada/tracker)" 204
check "your stars" is "$(api "$RW" GET /user/starred | field '[0]["full_name"]')" ada/tracker
check "stargazers in the API" is "$(curl -s "$API/repos/ada/engine/stargazers" | field '[0]["login"]')" bob
check "star counts in the API" is "$(curl -s "$API/repos/ada/engine" | field '["stargazers_count"]')" 1
check "unstar with the API" is "$(api_status "$RW" DELETE /user/starred/ada/tracker)" 204
check "not starred any more" is "$(api_status "$RW" GET /user/starred/ada/tracker)" 404
RI=$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/bob" -H "$O" -d "title=React to me&body=Hi" "$B/ada/engine/issues" | grep -o '[0-9]*$')
check "react to an issue" is "$(post "$T/ada" "/ada/engine/issues/$RI/reactions" content=+1)" 303
check "reactions show" contains "$(curl -s "$B/ada/engine/issues/$RI")" "ada reacted with 👍"
check "reacting again takes it back" is "$(post "$T/ada" "/ada/engine/issues/$RI/reactions" content=+1)" 303
check "it's gone" bash -c "! curl -s '$B/ada/engine/issues/$RI' | grep -q 'reacted with'"
RC=$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/bob" -H "$O" -d "body=Me too" "$B/ada/engine/issues/$RI/comments" | grep -o '[0-9]*$')
check "readers react to comments" is "$(post "$T/eve2" "/ada/engine/issues/$RI/reactions" content=heart "comment=$RC")" 303
check "unknown reactions are refused" is "$(post "$T/ada" "/ada/engine/issues/$RI/reactions" content=party)" 400
check "react with the API" is "$(api_status "$RW" POST "/repos/ada/engine/issues/$RI/reactions" -d '{"content":"rocket"}')" 201
check "twice is the same" is "$(api_status "$RW" POST "/repos/ada/engine/issues/$RI/reactions" -d '{"content":"rocket"}')" 200
check "issues count reactions" is "$(curl -s "$API/repos/ada/engine/issues/$RI" | field '["reactions"]["rocket"]')" 1
check "comment reactions in the API" is "$(curl -s "$API/repos/ada/engine/issues/comments/$RC/reactions" | field '[0]["user"]["login"]')" eve
check "and on comments" is "$(curl -s "$API/repos/ada/engine/issues/$RI/comments" | field '[0]["reactions"]["heart"]')" 1
RR=$(curl -s "$API/repos/ada/engine/issues/$RI/reactions" | field '[0]["id"]')
check "delete your reaction" is "$(api_status "$RW" DELETE "/repos/ada/engine/issues/$RI/reactions/$RR")" 204

echo "== issue search"
check "search a repository's issues" contains "$(curl -s "$B/ada/engine/issues?q=hook")" "Hook me"
check "with qualifiers" contains "$(curl -s "$B/ada/engine/issues?q=is:open+author:bob+hook")" "Hook me"
check "whatever the case" contains "$(curl -s "$B/ada/engine/issues?q=HOOK")" "Hook me"
check "and the state, which is counted" contains "$(curl -s "$B/ada/engine/issues?q=is:closed+hook+author:bob" | tr -d '\n')" "1 Open.*0 Closed.*Nothing matches"
check "that narrow it down" contains "$(curl -s "$B/ada/engine/issues?q=author:ada+hook")" "Nothing matches"
check "across repositories" contains "$(curl -s "$B/issues?q=is:issue+hook")" 'issue-repo" href="/ada/engine"'
check "your issues" contains "$(curl -s -b "$T/bob" "$B/issues")" "Hook me"
check "overlong searches are refused" is "$(status "$API/search/issues?q=$(printf 'a%.0s' $(seq 300))")" 422
check "search issues with the API" is "$(curl -s "$API/search/issues?q=hook+repo:ada/engine" | field '["items"][0]["title"]')" "Hook me"
check "private issues stay private" is "$(curl -s "$API/search/issues?q=repo:ada/secret" | field '["total_count"]')" 0

echo "== avatars and pins"
check "a name nobody has gets one too" is "$(status "$B/avatars/a%0Ab")" 200
check "a generated avatar" is "$(curl -s -o /dev/null -w '%{content_type}' "$B/avatars/ada")" "image/svg+xml"
printf '\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\1\0\0\0\1' >"$T/a.png"
check "upload a picture" is "$(curl -s -o /dev/null -w '%{http_code}' -b "$T/ada" -H "$O" -F "avatar=@$T/a.png;type=image/png" "$B/settings/profile/avatar")" 303
check "it's served" is "$(curl -s "$B/avatars/ada" | cmp - "$T/a.png" && echo same)" same
ETAG=$(curl -s -D - -o /dev/null "$B/avatars/ada" | grep -i '^etag' | cut -d' ' -f2 | tr -d '\r')
check "and cached" is "$(curl -s -o /dev/null -w '%{http_code}' -H "If-None-Match: $ETAG" "$B/avatars/ada")" 304
check "only images" contains "$(curl -s -b "$T/ada" -H "$O" -F "avatar=@$T/large.txt" "$B/settings/profile/avatar")" "must be PNG"
check "remove it" is "$(post "$T/ada" /settings/profile/avatar/delete x=1)" 303
check "the pattern is back" is "$(curl -s -o /dev/null -w '%{content_type}' "$B/avatars/ada")" "image/svg+xml"
EID=$(curl -s "$API/repos/ada/engine" | field '["id"]')
SID=$(curl -s -b "$T/ada" "$B/settings/profile" | grep -o 'value="[0-9]*"> secret' | grep -o '[0-9]*')
check "pin repositories" is "$(post "$T/ada" /settings/profile/pins "repo=$SID" "repo=$EID")" 303
check "the profile shows them" contains "$(curl -s -b "$T/ada" "$B/ada")" 'pinned-card"><div><a class="repo-link" href="/ada/secret"'
check "private ones only to those who can see them" bash -c "curl -s -b '$T/eve2' '$B/ada' | grep -q 'pinned-card\"><div><a class=\"repo-link\" href=\"/ada/engine\"' && ! curl -s -b '$T/eve2' '$B/ada' | grep -q 'href=\"/ada/secret\"'"
check "at most six" contains "$(curl -s -b "$T/ada" -H "$O" -d "repo=1&repo=2&repo=3&repo=4&repo=5&repo=6&repo=7" "$B/settings/profile/pins")" "At most 6"
check "organizations have pictures too" is "$(status -b "$T/ada" "$B/org/acme/settings/profile")" 200

echo "== importing"
GITEA_PORT=$((HTTP_PORT + 5))
SRC_MAIN=$(git ls-remote "$B/ada/engine.git" refs/heads/main | cut -f1)
python3 - "$GITEA_PORT" "$HTTP_PORT" "$SRC_MAIN" <<'PY' &
import http.client, http.server, json, sys
port, keel, sha = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
web = f"http://127.0.0.1:{port}"
user = lambda login: {"login": login, "html_url": f"{web}/{login}"}
t = "2024-01-02T03:04:05Z"
api = {
    "labels": [{"name": "bug", "color": "ee0701", "description": "Broken"}, {"name": "perf", "color": "0075ca", "description": ""}],
    "milestones": [{"title": "v2", "description": "", "state": "open", "due_on": None, "created_at": t}],
    "pulls": [{"number": 2, "title": "Faster start", "body": "Speeds it up", "state": "closed", "user": user("octo"),
               "created_at": t, "updated_at": t, "closed_at": t, "merged_at": t, "merge_commit_sha": sha,
               "base": {"ref": "main", "repo": {"id": 1}}, "head": {"ref": "fast", "sha": sha, "repo": {"id": 1}}, "labels": [{"name": "perf"}]}],
    "issues": [{"number": 1, "title": "Crash on start", "body": "It crashes", "state": "open", "user": user("octo"),
                "created_at": t, "updated_at": t, "labels": [{"name": "bug"}], "milestone": {"title": "v2"}, "pull_request": None}],
    "issues/comments": [{"issue_url": f"{web}/octo/engine/issues/1", "body": "Same here", "user": user("hubot"), "created_at": t}],
    "pulls/2/reviews": [{"state": "APPROVED", "body": "Nice", "user": user("hubot"), "submitted_at": t, "commit_id": sha}],
    "releases": [{"tag_name": "v1.0", "name": "Imported release", "body": "Notes", "draft": False, "prerelease": False,
                  "author": user("octo"), "created_at": t, "published_at": t,
                  "assets": [{"id": 1, "name": "notes.txt", "size": 5, "content_type": "text/plain",
                              "browser_download_url": f"{web}/dl/notes.txt"}]}],
}
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def reply(self, code, body, kind="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def proxy(self):
        # git (and Git LFS) go to keel's ada/engine.
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else None
        path = self.path.replace("/octo/engine", "/ada/engine", 1)
        c = http.client.HTTPConnection("127.0.0.1", keel)
        headers = {k: v for k, v in self.headers.items() if k.lower() not in ("host", "content-length")}
        c.request(self.command, path, body=body, headers=headers)
        r = c.getresponse()
        data = r.read()
        self.send_response(r.status)
        for k, v in r.getheaders():
            if k.lower() not in ("transfer-encoding", "content-length", "connection"):
                self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_GET(self):
        path, _, query = self.path.partition("?")
        prefix = "/api/v1/repos/octo/engine/"
        if path.startswith(prefix):
            key = path[len(prefix):]
            first = "page=1" in query or "page=" not in query
            return self.reply(200, json.dumps(api.get(key, []) if first else []).encode())
        if path == "/dl/notes.txt":
            return self.reply(200, b"hello", "text/plain")
        self.proxy()
    do_POST = proxy
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
PY
GITEA_PID=$!
for _ in $(seq 1 50); do curl -s -o /dev/null "http://127.0.0.1:$GITEA_PORT/api/v1/repos/octo/engine/labels" && break; sleep 0.1; done
check "the import page" contains "$(curl -s -b "$T/ada" "$B/new/import")" "Import a repository"
check "only from real addresses" contains "$(curl -s -b "$T/ada" -H "$O" -d "url=not a url" "$B/new/import")" "flash-error"
check "start an import" is "$(post "$T/ada" /new/import "url=http://127.0.0.1:$GITEA_PORT/octo/engine" name=imported issues=on releases=on wiki=on)" 303
imported() { for _ in $(seq 1 300); do s=$(curl -s "$API/repos/ada/imported/import" | field '["status"]' 2>/dev/null); [ "$s" = done ] || [ "$s" = failed ] && break; sleep 0.1; done; curl -s -H "Authorization: Bearer $RW" "$API/repos/ada/imported/import"; }
IMPORT=$(imported)
check "it finishes" is "$(field '["status"]' <<<"$IMPORT")" done
check "without problems" is "$(field '["error"]' <<<"$IMPORT")" None
check "with the branches" is "$(git ls-remote "$B/ada/imported.git" refs/heads/main | cut -f1)" "$SRC_MAIN"
check "and Git LFS files" lfs_arrived imported
IISSUE=$(curl -s "$B/ada/imported/issues/1")
check "issues keep their numbers" contains "$IISSUE" "Crash on start"
check "authors link to where they are" contains "$IISSUE" "href=\"http://127.0.0.1:$GITEA_PORT/octo\""
check "and are named with that server" contains "$IISSUE" ">octo@127.0.0.1:$GITEA_PORT</a> opened this"
check "comments come along" contains "$IISSUE" "Same here"
check "marked as imported" contains "$IISSUE" ">imported</span>"
check "with labels" contains "$IISSUE" '>bug</a>'
check "and milestones" contains "$IISSUE" "v2"
IPULL=$(curl -s "$B/ada/imported/pull/2")
check "pull requests too" contains "$IPULL" "Faster start"
check "merged ones stay merged" contains "$IPULL" "state-merged"
check "with reviews" contains "$IPULL" ">hubot@127.0.0.1:$GITEA_PORT</a> approved these changes"
check "and what they changed" contains "$IPULL" 'Files changed <span class="count">'
IRELEASES=$(curl -s "$B/ada/imported/releases")
check "releases" contains "$IRELEASES" "Imported release"
check "by those who made them" contains "$IRELEASES" ">octo@127.0.0.1:$GITEA_PORT</a> released this"
check "with their files" is "$(curl -s "$B/ada/imported/releases/download/v1.0/notes.txt")" hello
check "and the wiki" contains "$(curl -s "$B/ada/imported/wiki")" "Welcome to the"
check "new issues continue the numbering" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" -d "title=After the import" "$B/ada/imported/issues")" "$B/ada/imported/issues/3"
check "nobody was notified" bash -c "! curl -s -b '$T/ada' '$B/notifications' | grep -q 'Crash on start'"
check "imports with the API" is "$(api_status "$RW" POST /repos/migrate -d "{\"clone_addr\":\"http://127.0.0.1:$GITEA_PORT/octo/engine\",\"repo_name\":\"imported2\",\"issues\":false,\"releases\":false,\"wiki\":false}")" 201
kill "$GITEA_PID" 2>/dev/null
check "from another keel" is "$(post "$T/ada" /new/import "url=$B/ada/engine" name=moved issues=on releases=on wiki=on)" 303
moved() { for _ in $(seq 1 300); do s=$(curl -s "$API/repos/ada/moved/import" | field '["status"]' 2>/dev/null); [ "$s" = done ] || [ "$s" = failed ] && break; sleep 0.1; done; curl -s -H "Authorization: Bearer $RW" "$API/repos/ada/moved/import"; }
check "it all arrives" is "$(moved | field '["status"]')" done
check "without problems" is "$(moved | field '["error"]')" None
total() { curl -s "$API/search/issues?q=repo:ada/$1+$2" | field '["total_count"]'; } # total <repository> <is:issue|is:pr>
check "as many issues" is "$(total moved is:issue)" "$(total engine is:issue)"
check "and pull requests" is "$(total moved is:pr)" "$(total engine is:pr)"
MPULL=$(curl -s "$B/ada/moved/pull/$FPR")
check "with reviews" contains "$MPULL" ">ada@127.0.0.1:$HTTP_PORT</a> approved these changes"
check "and comments on lines" contains "$MPULL" "Why bob?"
check "those from forks say so" contains "$MPULL" "unknown:topic"
check "and their commits are there" is "$(git ls-remote "$B/ada/moved.git" "refs/pull/$FPR/head" | cut -f1)" "$(git ls-remote "$B/ada/engine.git" "refs/pull/$FPR/head" | cut -f1)"
changes() { # changes <repository>: the number, commits and files of each pull request of ada/engine as they are there
    for n in $(curl -s "$API/repos/ada/engine/pulls?state=all&per_page=100" | python3 -c 'import json,sys; print(*(p["number"] for p in json.load(sys.stdin)))'); do
        echo "$n" $(curl -s "$B/ada/$1/pull/$n" | grep -oE "/pull/$n/(commits|files)\">[A-Za-z ]+<span class=\"count\">[0-9]+" | grep -oE '[0-9]+$')
    done
}
CHANGES=$(changes engine)
check "all of them show what they change" bash -c "! grep -vE '^[0-9]+ [0-9]+ [0-9]+$' <<<'$CHANGES'"
check "and it's the same there" is "$(changes moved)" "$CHANGES"
sqlite3 "$T/data/keel.db" "UPDATE pull_requests SET base_commit = NULL WHERE issue_id IN
    (SELECT i.id FROM issues i JOIN repositories r ON r.id = i.repo_id WHERE r.name = 'moved' AND i.state != 'open')"
check "also after an import by an earlier version" is "$(changes moved)" "$(sed "s/^$MANUAL .*/$MANUAL/" <<<"$CHANGES")"
check "unless nothing tells" contains "$(curl -s "$B/ada/moved/pull/$MANUAL")" "known which commit it branched off from"
check "with files of releases" is "$(curl -s "$B/ada/moved/releases/download/v1.1/notes.txt")" "release notes"

echo "== drafts and auto-merge"
check "create a repository for it" is "$(post "$T/ada" /new name=flow)" 303
FLOW="http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/flow.git"
FW=$T/flow
git init -q -b main "$FW" && echo one >"$FW/a.txt" && git -C "$FW" add -A && git -C "$FW" commit -qm one && git -C "$FW" push -q "$FLOW" main
git -C "$FW" checkout -q -b wip && echo two >"$FW/b.txt" && git -C "$FW" add -A && git -C "$FW" commit -qm two --author="Cam <cam@example.com>" && git -C "$FW" push -q "$FLOW" wip
WIP=$(git -C "$FW" rev-parse HEAD)
check "open a draft" is "$(post "$T/ada" /ada/flow/pulls base=main head=wip title="Work in progress" draft=1)" 303
check "it says so" contains "$(curl -s -b "$T/ada" "$B/ada/flow/pull/1")" "still a draft"
check "lists mark it" contains "$(curl -s "$B/ada/flow/pulls")" "state-draft"
check "search finds drafts" contains "$(curl -s "$B/ada/flow/pulls?q=is:draft")" "Work in progress"
check "drafts can't be merged" contains "$(curl -s -b "$T/ada" -H "$O" -d style=merge "$B/ada/flow/pull/1/merge")" "still a draft"
check "the API says it's a draft" is "$(curl -s "$API/repos/ada/flow/pulls/1" | field '["draft"]')" True
check "bob can't mark it ready" contains "$(curl -s -b "$T/bob" -H "$O" -d x=1 "$B/ada/flow/pull/1/ready")" "Only the author"
check "ada marks it ready" is "$(post "$T/ada" /ada/flow/pull/1/ready x=1)" 303
check "the timeline shows it" contains "$(curl -s "$B/ada/flow/pull/1")" "marked this pull request as ready for review"
check "require a check" is "$(post "$T/ada" /ada/flow/settings/branches pattern=main require_pull=on required_approvals=0 required_checks=ci)" 303
check "auto-merge is offered" contains "$(curl -s -b "$T/ada" "$B/ada/flow/pull/1")" "Enable auto-merge"
check "turn it on" is "$(post "$T/ada" /ada/flow/pull/1/auto-merge style=squash delete_branch=on)" 303
check "it waits for the check" contains "$(curl -s "$B/ada/flow/pull/1")" "Auto-merge is on"
check "the API shows it" is "$(curl -s "$API/repos/ada/flow/pulls/1" | field '["auto_merge"]["merge_method"]')" squash
check "CI passes" is "$(api_status "$RW" POST "/repos/ada/flow/statuses/$WIP" -d '{"state":"success","context":"ci"}')" 201
automerged() { for _ in $(seq 1 50); do curl -s "$B/ada/flow/pull/1" | grep -q "state-badge state-merged" && return 0; sleep 0.1; done; return 1; }
check "and it merges by itself" automerged
check "as whoever turned it on" contains "$(curl -s "$B/ada/flow/pull/1")" "<strong>ada</strong> merged"
git -C "$FW" fetch -q "$FLOW" main
check "squashed" is "$(git -C "$FW" log -1 --format=%s FETCH_HEAD)" "Work in progress (#1)"
check "with the contributor as the author" is "$(git -C "$FW" log -1 --format='%an <%ae>, %cn' FETCH_HEAD)" "Cam <cam@example.com>, ada"
check "and the branch is gone" is "$(git ls-remote "$B/ada/flow.git" refs/heads/wip | wc -l)" 0
git -C "$FW" checkout -q -b later FETCH_HEAD && echo three >"$FW/c.txt" && git -C "$FW" add -A && git -C "$FW" commit -qm three && git -C "$FW" push -q "$FLOW" later
check "open drafts with the API" is "$(api "$RW" POST /repos/ada/flow/pulls -d '{"title":"Later","head":"later","base":"main","draft":true}' | field '["draft"]')" True
check "turning it off again" bash -c "[ \"\$(curl -s -o /dev/null -w '%{http_code}' -b '$T/ada' -H '$O' -d x=1 '$B/ada/flow/pull/2/ready')\" = 303 ] && [ \"\$(curl -s -o /dev/null -w '%{http_code}' -b '$T/ada' -H '$O' -d style=merge '$B/ada/flow/pull/2/auto-merge')\" = 303 ] && [ \"\$(curl -s -o /dev/null -w '%{http_code}' -b '$T/ada' -H '$O' -d x=1 '$B/ada/flow/pull/2/auto-merge/disable')\" = 303 ]"
check "is in the timeline" contains "$(curl -s "$B/ada/flow/pull/2")" "disabled auto-merge"
check "turn it on once more" is "$(post "$T/ada" /ada/flow/pull/2/auto-merge style=merge)" 303
echo four >"$FW/c.txt" && git -C "$FW" commit -qam four && git -C "$FW" push -q "$FLOW" later
check "new commits turn it off, which says why" eventually_contains "$B/ada/flow/pull/2" "Auto-merge was turned off. New commits were pushed."
check "ada is told" eventually_contains_as "$T/ada" "$B/notifications" "Auto-merge was turned off"

echo "== another base branch"
git -C "$FW" push -q "$FLOW" FETCH_HEAD:refs/heads/next
check "strangers can't choose one" is "$(status -b "$T/bob" "$B/ada/flow/pull/2/base")" 403
check "ada can" is "$(post "$T/ada" /ada/flow/pull/2/base base=next)" 303
check "the timeline shows it" contains "$(curl -s "$B/ada/flow/pull/2")" 'from <span class="branch">main</span> to <span class="branch">next</span>'
check "whoever saw the old one can't merge" contains "$(curl -s -b "$T/ada" -H "$O" -d style=merge -d base=main "$B/ada/flow/pull/2/merge")" "The base branch was changed to next"
check "nor with the API" is "$(api_status "$RW" PUT /repos/ada/flow/pulls/2/merge -d '{"base":"main"}')" 409
check "which can change it, too" is "$(api "$RW" PATCH /repos/ada/flow/pulls/2 -d '{"base":"main"}' | field '["base"]["ref"]')" main
git -C "$FW" push -q "$FLOW" :next

echo "== repository templates"
check "make flow a template" is "$(post "$T/ada" /ada/flow/settings description=Starter template=on)" 303
check "people can use it" contains "$(curl -s -b "$T/bob" "$B/ada/flow")" "Use this template"
check "the form picks it" contains "$(curl -s -b "$T/bob" "$B/new?template=ada/flow")" "<option selected>ada/flow</option>"
check "bob starts from it" is "$(post "$T/bob" /new template=ada/flow name=myflow)" 303
check "with its files" is "$(curl -s "$B/bob/myflow/raw/main/b.txt")" two
git clone -q "$B/bob/myflow.git" "$T/myflow"
check "but not its history" is "$(git -C "$T/myflow" rev-list --count HEAD)" 1
check "nor its other branches" is "$(git -C "$T/myflow" branch -r | grep -vc HEAD)" 1
check "the commit is bob's" is "$(git -C "$T/myflow" log -1 --format='%an %s')" "bob Initial commit"
check "it says where it's from" contains "$(curl -s "$B/bob/myflow")" 'generated from <a href="/ada/flow">'
check "with the API, with all branches" is "$(api "$RW" POST /repos/ada/flow/generate -d '{"name":"flow2","include_all_branches":true}' | field '["full_name"]')" ada/flow2
check "which are all there" is "$(git ls-remote "$B/ada/flow2.git" 'refs/heads/*' | wc -l)" 2
check "other repositories aren't templates" is "$(api_status "$RW" POST /repos/ada/tracker/generate -d '{"name":"x"}')" 422
check "private templates stay private" is "$(post "$T/eve2" /new template=ada/secret name=peek)" 404

echo "== insights"
post "$T/ada" /new name=blank >/dev/null
check "contributors graph" contains "$(curl -s "$B/ada/engine/graphs/contributors")" '<svg class="chart"'
check "linked to accounts" contains "$(curl -s "$B/ada/engine/graphs/contributors")" '<a href="/ada">Ada</a>'
check "commit activity" contains "$(curl -s "$B/ada/engine/graphs/commit-activity")" "in the last year"
check "with a bar per week" contains "$(curl -s "$B/ada/engine/graphs/commit-activity")" "<title>"
check "empty repositories" contains "$(curl -s -b "$T/ada" "$B/ada/blank/graphs/contributors")" "No commits yet"
check "private ones are hidden" is "$(status "$B/ada/secret/graphs/contributors")" 404

echo "== theme"
check "pages follow the system" bash -c "! curl -s '$B/explore' | grep -q 'data-theme'"
check "visitors pick one" is "$(curl -s -o /dev/null -w '%{redirect_url}' -c "$T/visitor" -H "$O" -H "Referer: $B/explore" -d theme=dark "$B/theme")" "$B/explore"
check "it's remembered" contains "$(curl -s -b "$T/visitor" "$B/explore")" '<html lang="en" data-theme="dark">'
check "the switch shows it" contains "$(curl -s -b "$T/visitor" "$B/explore")" 'value="dark" aria-pressed="true"'
check "the script needs no redirect" is "$(curl -s -o /dev/null -w '%{http_code}' -H "$O" -d theme=light -d js=1 "$B/theme")" 204
check "accounts keep theirs" is "$(post "$T/bob" /theme theme=light)" 303
grep -v keel_theme "$T/bob" >"$T/bob-elsewhere"
check "on other devices too" contains "$(curl -s -b "$T/bob-elsewhere" "$B/")" 'data-theme="light"'
check "back to the system's" is "$(post "$T/bob" /theme theme=auto)" 303
CSS=$(curl -s "$B/" | grep -o 'href="/static/style.css[^"]*"' | cut -d'"' -f2)
check "the styles know both" bash -c "curl -s '$B$CSS' | grep -q ':root\[data-theme=\"dark\"\] .hd0 { color: #'"

echo "== rebase and merge"
check "a repository for it" is "$(post "$T/ada" /new name=linear)" 303
LIN="http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/linear.git"
LW=$T/linear
git init -q -b main "$LW" && echo one >"$LW/a.txt" && git -C "$LW" add -A && git -C "$LW" commit -qm one && git -C "$LW" push -q "$LIN" main
git -C "$LW" checkout -q -b topic && echo two >"$LW/b.txt" && git -C "$LW" add -A && git -C "$LW" commit -qm two
echo three >"$LW/c.txt" && git -C "$LW" add -A && git -C "$LW" commit -qm three && git -C "$LW" push -q "$LIN" topic
git -C "$LW" checkout -q main && echo moved >"$LW/m.txt" && git -C "$LW" add -A && git -C "$LW" commit -qm "main moves" && git -C "$LW" push -q "$LIN" main
check "open a pull request" is "$(post "$T/ada" /ada/linear/pulls base=main head=topic title=Topic)" 303
check "rebasing is offered" contains "$(curl -s -b "$T/ada" "$B/ada/linear/pull/1")" '<option value="rebase">Rebase and merge</option>'
check "rebase and merge" is "$(post "$T/ada" /ada/linear/pull/1/merge style=rebase)" 303
git -C "$LW" fetch -q "$LIN" main
check "the history is linear" is "$(git -C "$LW" log --format=%s FETCH_HEAD | tr '\n' ,)" "three,two,main moves,one,"
check "the commits are new" bash -c "[ \"\$(git -C '$LW' rev-parse FETCH_HEAD)\" != \"\$(git -C '$LW' rev-parse topic)\" ]"
check "it's merged" contains "$(curl -s "$B/ada/linear/pull/1")" "state-badge state-merged"
# Merges cleanly (the branch undoes its own change), but its first commit
# can't be replayed.
git -C "$LW" checkout -q -b undo FETCH_HEAD && echo mine >"$LW/a.txt" && git -C "$LW" commit -qam mine && echo one >"$LW/a.txt" && git -C "$LW" commit -qam undo
git -C "$LW" push -q "$LIN" undo
git -C "$LW" checkout -q -b theirs FETCH_HEAD && echo theirs >"$LW/a.txt" && git -C "$LW" commit -qam theirs && git -C "$LW" push -q "$LIN" theirs:main
check "another one" is "$(post "$T/ada" /ada/linear/pulls base=main head=undo title=Undo)" 303
check "says why it can't rebase" contains "$(curl -s -b "$T/ada" -H "$O" -d style=rebase "$B/ada/linear/pull/2/merge")" "conflicts in a.txt"
check "the API rebases too" contains "$(api "$RW" PUT /repos/ada/linear/pulls/2/merge -d '{"merge_method":"rebase"}')" "conflicts in a.txt"
check "and knows the methods" contains "$(api "$RW" PUT /repos/ada/linear/pulls/2/merge -d '{"merge_method":"octopus"}')" "merge, squash or rebase"

echo "== verified commits"
git -C "$LW" config gpg.format ssh && git -C "$LW" config user.signingkey "$T/key.pub"
git -C "$LW" checkout -q -b signed theirs && git -C "$LW" commit -S -q --allow-empty -m "signed with ada's key"
SIGNED=$(git -C "$LW" rev-parse HEAD)
ssh-keygen -q -t ed25519 -N "" -C stranger -f "$T/stranger"
git -C "$LW" -c user.signingkey="$T/stranger.pub" commit -S -q --allow-empty -m "signed with a stranger's key"
GIT_COMMITTER_EMAIL=bob@example.com git -C "$LW" commit -S -q --allow-empty -m "signed by ada, committed as bob"
git -C "$LW" push -q "$LIN" signed
check "signed commits are verified" contains "$(curl -s "$B/ada/linear/commits/signed")" '<span class="badge badge-verified" title="Signed with ada’s SSH key SHA256:'
check "unknown keys aren't" contains "$(curl -s "$B/ada/linear/commits/signed")" "which nobody here has added"
check "nor someone else's email" contains "$(curl -s "$B/ada/linear/commits/signed")" "the committer email isn’t their verified email"
check "unsigned ones show nothing" bash -c "! curl -s '$B/ada/linear/commit/$(git -C "$LW" rev-parse theirs)' | grep -q 'badge-verified\|badge-unverified'"
check "the commit page says how" contains "$(curl -s "$B/ada/linear/commit/$SIGNED")" "Signed with ada’s SSH key"
check "the API too" is "$(curl -s "$API/repos/ada/linear/commits/$SIGNED" | field '["commit"]["verification"]["reason"]')" valid
check "and lists" is "$(curl -s "$API/repos/ada/linear/commits?sha=signed&per_page=3" | field '[1]["commit"]["verification"]["reason"]')" unknown_key
check "SSH keys over the API" is "$(api "$RW" GET /user/keys | field '[0]["fingerprint"][:7]')" "SHA256:"
check "GPG keys page" contains "$(curl -s -b "$T/ada" "$B/settings/keys")" "GPG keys"
check "nonsense isn't a GPG key" contains "$(curl -s -b "$T/ada" -H "$O" --data-urlencode key=nonsense --data-urlencode password=password-ada "$B/settings/gpg-keys")" "doesn’t look like a GPG public key"
if command -v gpg >/dev/null; then
    export GNUPGHOME=$T/gnupg && mkdir -m 700 "$GNUPGHOME"
    gpg --batch --quiet --passphrase "" --quick-gen-key "Ada <ada@example.com>" ed25519 sign never
    check "add a GPG key" is "$(post "$T/ada" /settings/gpg-keys "key=$(gpg --armor --export ada@example.com)" password=password-ada)" 303
    check "it lists its emails" contains "$(curl -s -b "$T/ada" "$B/settings/keys")" "ada@example.com"
    git -C "$LW" -c gpg.format=openpgp -c user.signingkey=ada@example.com commit -S -q --allow-empty -m "signed with GPG"
    git -C "$LW" push -q "$LIN" signed
    check "GPG signatures verify" is "$(curl -s "$API/repos/ada/linear/commits/signed" | field '["commit"]["verification"]["reason"]')" valid
    check "the API lists GPG keys" is "$(api "$RW" GET /user/gpg_keys | field '[0]["emails"][0]["email"]')" ada@example.com
    gpgconf --kill gpg-agent
    unset GNUPGHOME
fi

echo "== commits signed by keel"
check "require verified commits on a branch" is "$(post "$T/ada" /ada/linear/settings/branches pattern=signed required_approvals=0 require_signed=on)" 303
git -C "$LW" commit -q --allow-empty -m "unsigned"
check "unsigned pushes are refused" bash -c "git -C '$LW' push '$LIN' signed 2>&1 | grep -q 'signed requires verified commits; not verified: .* (unsigned)'"
check "over SSH too" bash -c "git -C '$LW' push 'ssh://git@127.0.0.1:$SSH_PORT/ada/linear.git' signed 2>&1 | grep -q 'requires verified commits'"
git -C "$LW" reset -q --hard HEAD~1 && git -C "$LW" commit -S -q --allow-empty -m "signed again"
check "verified ones go through" git -C "$LW" push -q "$LIN" signed
check "edits in the browser are signed by keel" is "$(post "$T/ada" /ada/linear/new/signed path=keel.txt text=keel)" 303
check "and verified" contains "$(curl -s "$B/ada/linear/commits/signed")" 'title="Made on keel and signed with its key SHA256:'
check "releases need them too" is "$(post "$T/ada" /ada/linear/settings/branches "pattern=release/*" required_approvals=0 require_signed=on)" 303
check "so none starts from others in the browser" contains "$(curl -s -b "$T/ada" -H "$O" -d path=notes.txt -d text=x -d target=branch -d new_branch=release/1 "$B/ada/linear/new/undo")" "release/1 requires verified commits"
check "it isn't there" is "$(git ls-remote "$LIN" 'refs/heads/release/*' | wc -l)" 0
check "but from where they were checked" is "$(post "$T/ada" /ada/linear/new/signed path=notes.txt text=x target=branch new_branch=release/1)" 303
check "the public key is published" contains "$(curl -s "$B/signing-key.pub")" "ssh-ed25519 "
printf '* namespaces="git" %s\n' "$(curl -s "$B/signing-key.pub")" >"$T/allowed_signers"
git -C "$LW" pull -q "$LIN" signed
check "git verifies them too" git -C "$LW" -c gpg.ssh.allowedSignersFile="$T/allowed_signers" verify-commit HEAD

echo "== archiving"
check "a webhook for everything" is "$(post "$T/ada" /ada/linear/settings/hooks "url=http://127.0.0.1:$HOOK_PORT/linear" which=all active=on confirm_password=password-ada)" 303
LINHOOK=$(curl -s -b "$T/ada" "$B/ada/linear/settings/hooks" | grep -o 'settings/hooks/[0-9]*' | head -1 | grep -o '[0-9]*$')
queued() { curl -s -b "$T/ada" "$B/ada/linear/settings/hooks/$LINHOOK" | grep -c "<span class=\"mono\">$1</span>"; } # queued <event.action>
check "archive" is "$(post "$T/ada" /ada/linear/archive to=on)" 303
check "webhooks hear of it" is "$(queued repository.archived)" 1
check "it says so" contains "$(curl -s "$B/ada/linear")" "It is read-only"
check "pushes are refused" bash -c "git -C '$LW' push '$LIN' HEAD:refs/heads/late 2>&1 | grep -q 'archived'"
check "over SSH too" bash -c "git -C '$LW' push 'ssh://git@127.0.0.1:$SSH_PORT/ada/linear.git' HEAD:refs/heads/late 2>&1 | grep -q 'archived'"
check "no new issues" contains "$(curl -s -b "$T/bob" -H "$O" -d title=Hi "$B/ada/linear/issues")" "archived"
check "no comments" contains "$(curl -s -b "$T/bob" "$B/ada/linear/pull/2")" "closed to new comments"
check "nor merges" bash -c "! curl -s -b '$T/ada' '$B/ada/linear/pull/2' | grep -q 'name=\"style\"'"
check "the API refuses too" contains "$(api "$RW" POST /repos/ada/linear/issues -d '{"title":"x"}')" "archived"
check "settings still open" is "$(status -b "$T/ada" "$B/ada/linear/settings")" 200
check "out of the way on Explore" bash -c "! curl -s '$B/explore?q=linear' | grep -q 'href=\"/ada/linear\"'"
check "unless asked for" contains "$(curl -s "$B/explore?q=linear&archived=1")" 'href="/ada/linear"'
check "the API says so" is "$(curl -s "$API/repos/ada/linear" | field '["archived"]')" True
check "its deploy keys can still be managed" is "$(api_status "$KEYTOK" POST /repos/ada/linear/keys -d "{\"title\":\"late\",\"key\":\"$(cat "$T/deploy2.pub")\"}")" 201
check "unarchive with the API" is "$(api "$RW" PATCH /repos/ada/linear -d '{"archived":false}' | field '["archived"]')" False
check "writable again" git -C "$LW" push -q "$LIN" HEAD:refs/heads/late
check "and of that" is "$(queued repository.unarchived)" 1
# A description from before the 500-character limit.
sqlite3 "$T/data/keel.db" "UPDATE repositories SET description = printf('%.501c', 'x') WHERE name = 'linear'"
check "the API changes only what it's given" is "$(api "$RW" PATCH /repos/ada/linear -d '{"is_template":false}' | field '["description"].__len__()')" 501
sqlite3 "$T/data/keel.db" "UPDATE repositories SET description = '' WHERE name = 'linear'"

echo "== project boards"
check "a board" is "$(curl -s -b "$T/ada" -H "$O" -o /dev/null -w '%{redirect_url}' -d title=Roadmap -d kanban=on "$B/ada/linear/projects")" "$B/ada/linear/projects/1"
check "with columns" contains "$(curl -s "$B/ada/linear/projects/1")" "<h3>In progress</h3>"
TODO=$(api "$RW" GET /repos/ada/linear/projects/1 | field '["columns"][0]["id"]')
DONE=$(api "$RW" GET /repos/ada/linear/projects/1 | field '["columns"][2]["id"]')
check "add a pull request" is "$(post "$T/ada" /ada/linear/projects/1/cards "column=$TODO" "text=#2")" 303
check "and a note" is "$(post "$T/ada" /ada/linear/projects/1/cards "column=$TODO" "text=Write the **docs**")" 303
check "notes are Markdown" contains "$(curl -s "$B/ada/linear/projects/1")" "<strong>docs</strong>"
check "unknown numbers" contains "$(curl -s -b "$T/ada" -H "$O" -d "column=$TODO" -d "text=#99" "$B/ada/linear/projects/1/cards")" "no issue or pull request #99"
check "the pull request shows it" contains "$(curl -s "$B/ada/linear/pull/2")" "Roadmap</a> <span class=\"muted small\">· To do"
CARD=$(api "$RW" GET /repos/ada/linear/projects/1 | field '["columns"][0]["cards"][0]["id"]')
check "move a card" is "$(post "$T/ada" "/ada/linear/projects/1/cards/$CARD/move" "column=$DONE" position=0)" 303
check "the script's way" is "$(curl -s -b "$T/ada" -H "$O" -o /dev/null -w '%{http_code}' -d "column=$TODO" -d position=5 -d js=1 "$B/ada/linear/projects/1/cards/$CARD/move")" 204
check "closing moves it to Done" bash -c "[ \"\$(curl -s -o /dev/null -w '%{http_code}' -b '$T/ada' -H '$O' -d action=close -d body= '$B/ada/linear/issues/2/comments')\" = 303 ] && curl -s '$API/repos/ada/linear/projects/1' | python3 -c 'import json,sys; c=json.load(sys.stdin)[\"columns\"]; sys.exit(0 if c[2][\"cards\"] and c[2][\"cards\"][0][\"issue\"][\"number\"] == 2 else 1)'"
check "the list shows progress" contains "$(curl -s "$B/ada/linear/projects")" "<strong>100%</strong> done"
check "add a column" is "$(post "$T/ada" /ada/linear/projects/1/columns name=Review)" 303
check "bob can look" is "$(status -b "$T/bob" "$B/ada/linear/projects/1")" 200
check "but not change it" is "$(post "$T/bob" /ada/linear/projects/1/columns name=Mine)" 403
check "the API adds cards" is "$(api_status "$RW" POST /repos/ada/linear/projects/1/cards -d "{\"column_id\":$TODO,\"note\":\"From the API\"}")" 201
check "and moves them" is "$(api_status "$RW" POST "/repos/ada/linear/projects/1/cards/$CARD/moves" -d "{\"column_id\":$TODO}")" 204
check "the timeline says so" contains "$(curl -s "$B/ada/linear/pull/2")" 'added this to <strong>To do</strong> in'
check "also moves" contains "$(curl -s "$B/ada/linear/pull/2")" 'moved this from <strong>To do</strong> to <strong>Done</strong> in'
check "webhooks get cards" is "$(queued project_card.moved)" 4
check "and boards" is "$(queued project.created)" 1
check "close the board" is "$(post "$T/ada" /ada/linear/projects/1/state to=closed)" 303
check "it's under closed" contains "$(curl -s "$B/ada/linear/projects?state=closed")" "Roadmap"
check "search by board" is "$(curl -s "$API/search/issues?q=project:ada/linear/1" | field '["total_count"]')" 1

echo "== organization boards"
check "members see the organization's boards" contains "$(curl -s -b "$T/ada" "$B/acme")" '/org/acme/projects'
check "an organization board" is "$(curl -s -b "$T/ada" -H "$O" -o /dev/null -w '%{redirect_url}' -d title=Launch -d kanban=on "$B/org/acme/projects")" "$B/org/acme/projects/1"
check "it's for members" is "$(status -b "$T/bob" "$B/org/acme/projects/1")" 404
check "not anonymous people" is "$(status "$B/org/acme/projects")" 404
OISSUE=$(curl -s -b "$T/ada" -H "$O" -o /dev/null -w '%{redirect_url}' -d "title=Ship it" "$B/acme/tool/issues" | grep -o '[0-9]*$')
check "an issue in an organization repository" test -n "$OISSUE"
OTODO=$(api "$RW" GET /orgs/acme/projects/1 | field '["columns"][0]["id"]')
check "plain numbers need a repository" contains "$(curl -s -b "$T/ada" -H "$O" -d "column=$OTODO" -d "text=#1" "$B/org/acme/projects/1/cards")" "Write it like repo#1"
check "add it" is "$(post "$T/ada" /org/acme/projects/1/cards "column=$OTODO" "text=tool#$OISSUE")" 303
check "the card says where it's from" contains "$(curl -s -b "$T/ada" "$B/org/acme/projects/1")" "<span class=\"muted small\">tool#$OISSUE</span>"
check "not from elsewhere" contains "$(curl -s -b "$T/ada" -H "$O" -d "column=$OTODO" -d "text=ada/engine#1" "$B/org/acme/projects/1/cards")" "no issue or pull request ada/engine#1"
check "the issue shows the board to members" contains "$(curl -s -b "$T/ada" "$B/acme/tool/issues/$OISSUE")" 'href="/org/acme/projects/1">Launch</a>'
check "the API lists them" is "$(api "$RW" GET /orgs/acme/projects | field '[0]["html_url"]')" "$B/org/acme/projects/1"
check "and their cards' repositories" is "$(api "$RW" GET /orgs/acme/projects/1 | field '["columns"][0]["cards"][0]["issue"]["repository"]')" acme/tool
check "issue search finds them" is "$(api "$RW" GET "/search/issues?q=project:acme/1" | field '["total_count"]')" 1

echo "== pages"
for p in / /ada /acme /ada/engine /ada/engine/tree/main/src /ada/engine/blob/main/src/main.rs /ada/engine/blame/main/src/main.rs \
    /ada/engine/commits/main /ada/engine/branches /ada/engine/issues /ada/engine/issues/new \
    /ada/engine/settings /ada/engine/pulls "/ada/engine/pulls?state=closed" /ada/engine/compare/main...conflict \
    /notifications "/notifications?all=1" /ada/engine/settings/hooks /org/acme/settings/hooks /settings/notifications /ghost /ada/engine/labels /ada/engine/forks "/ada/engine/compare/main...bob/engine:main" "/ada/engine/pull/$FPR/files?comment=file-0-n1" \
    "/search?q=engine" "/ada/engine/search?q=engine" \
    /admin /admin/users /admin/repos /admin/system /ada/engine/milestones /ada/engine/milestones/new "/ada/engine/milestones/$MS/edit" /ada/engine/settings/branches \
    /ada/engine/releases /ada/engine/releases/new "/ada/engine/releases/$REL/edit" /settings/security /org/acme/settings /settings/account /settings/keys /settings/tokens \
    /explore "/explore?sort=name&page=2" /ada/engine/stargazers "/ada?tab=stars" /ada/tracker/issues/new /ada/tracker/new/main/docs \
    /ada/tracker/upload/main /ada/tracker/edit/main/docs/README.md /ada/tracker/delete/main/docs/README.md \
    /issues /pulls "/pulls?q=is:pr" "/ada/engine/pulls?q=is:closed" /settings/profile /new/import /ada/imported /ada/imported/pulls?q=is:merged \
    /ada/engine/graphs/contributors /ada/engine/graphs/commit-activity /ada/flow/pull/1 /ada/flow/pull/2 /ada/flow/pull/2/base "/new?template=ada/flow" \
    /ada/linear/projects /ada/linear/projects/new /ada/linear/projects/1 /ada/linear/projects/1/edit "/ada/linear/commits/signed" "/ada/linear/commit/$SIGNED" \
    /org/acme/projects /org/acme/projects/new /org/acme/projects/1 /org/acme/projects/1/edit "/org/acme/projects?state=closed" /signing-key.pub \
    /ada/engine/wiki /ada/engine/wiki/_pages /ada/engine/wiki/_new /ada/engine/wiki/Home/edit /ada/engine/wiki/Home/history /ada/engine/wiki/_Sidebar; do
    check "GET $p" is "$(status -b "$T/ada" "$B$p")" 200
done

echo "== renaming and transferring"
check "rename" is "$(post "$T/ada" /ada/engine/rename name=motor)" 303
check "old pages redirect" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/issues?state=closed")" "$B/ada/motor/issues?state=closed"
check "old clone URLs work" git ls-remote -q "$B/ada/engine.git"
check "and pushes" git -C "$W" push -q "$ADA_HTTP" HEAD:refs/heads/after-rename
check "so does SSH" git ls-remote -q "ssh://git@127.0.0.1:$SSH_PORT/ada/engine.git"
check "the API follows" is "$(curl -s "$API/repos/ada/engine" | field '["name"]')" motor
check "names can't clash" contains "$(curl -s -b "$T/ada" -H "$O" -d name=secret "$B/ada/motor/rename")" "already has"
check "rename a private one" is "$(post "$T/ada" /ada/secret/rename name=vault)" 303
check "outsiders don't learn the new name" is "$(status -b "$T/eve2" "$B/ada/secret")" 404
check "collaborators are redirected" is "$(status -b "$T/bob" "$B/ada/secret")" 307
check "transfers need confirming" contains "$(curl -s -b "$T/ada" -H "$O" -d "new_owner=acme&confirm=x&confirm_password=password-ada" "$B/ada/motor/transfer")" "exactly"
check "not to other people" contains "$(curl -s -b "$T/ada" -H "$O" -d "new_owner=bob&confirm=ada/motor&confirm_password=password-ada" "$B/ada/motor/transfer")" "move repositories to bob"
check "transfer to acme" is "$(post "$T/ada" /ada/motor/transfer new_owner=acme confirm=ada/motor confirm_password=password-ada)" 303
check "it's there" contains "$(curl -s "$B/acme/motor")" "acme"
check "with its wiki" contains "$(curl -s "$B/acme/motor/wiki")" "Welcome to the"
check "old wiki clone URLs work" git ls-remote -q "$B/ada/engine.wiki.git"
check "the oldest name still leads to it" is "$(curl -s -o /dev/null -w '%{redirect_url}' "$B/ada/engine/pulls")" "$B/acme/motor/pulls"
check "and keeps its pull requests" contains "$(curl -s "$B/acme/motor/pulls?state=closed")" "Checked"
check "move it back with the API" is "$(api_status "$RW" POST /repos/acme/motor/transfer -d '{"new_owner":"ada"}')" 202
check "and rename it" is "$(api "$RW" PATCH /repos/ada/motor -d '{"name":"engine"}' | field '["full_name"]')" ada/engine
check "the name is its own again" is "$(status "$B/ada/engine")" 200

echo "== large files, packs and refs"
check "create a repository" is "$(post "$T/ada" /new name=bulk)" 303
BW=$T/bulk
git init -q -b main "$BW"
# Two files over 1 MiB (sent as a stream rather than from memory), one
# binary and one text; enough small ones for git to keep the push as a pack.
head -c 1100000 /dev/urandom >"$BW/big.bin"
seq 1 200000 >"$BW/numbers.txt"
mkdir "$BW/many" && for i in $(seq 1 120); do echo "file $i" >"$BW/many/$i.txt"; done
echo "a public key" >"$BW/key.pub"
git -C "$BW" add -A && git -C "$BW" commit -qm "Large files"
for i in $(seq 1 40); do git -C "$BW" tag "v0.$i"; done
# A tag of a file rather than a commit, as git.git has.
git -C "$BW" tag -a keyfile -m "The key" "$(git -C "$BW" rev-parse HEAD:key.pub)"
check "push it" git -C "$BW" push -q "http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/bulk.git" main --tags
check "a large file comes whole" bash -c "curl -s '$B/ada/bulk/raw/main/big.bin' | cmp -s - '$BW/big.bin'"
BIG=$(curl -s -o /dev/null -D - -H 'Accept-Encoding: br, gzip' "$B/ada/bulk/raw/main/big.bin" | tr -d '\r')
check "with its length" contains "$BIG" 'content-length: 1100000'
check "as what it is" contains "$BIG" 'content-type: application/octet-stream'
plain() { ! grep -qi content-encoding <<<"$1" || { echo "compressed"; return 1; }; }
check "and not compressed again" plain "$BIG"
check "unchanged files aren't sent again" is "$(status -H "If-None-Match: \"$(git -C "$BW" rev-parse HEAD:big.bin)\"" "$B/ada/bulk/raw/main/big.bin")" 304
check "large text comes whole too" bash -c "curl -s '$B/ada/bulk/raw/main/numbers.txt' | cmp -s - '$BW/numbers.txt'"
check "and compressed for browsers" contains "$(curl -s -o /dev/null -D - -H 'Accept-Encoding: br' "$B/ada/bulk/raw/main/numbers.txt" | tr -d '\r')" 'content-encoding: br'
check "its page shows it" contains "$(curl -s "$B/ada/bulk/blob/main/numbers.txt")" '200000 lines'
check "binary files have a page" contains "$(curl -s "$B/ada/bulk/blob/main/big.bin")" 'Binary file not shown'
check "pages are compressed" contains "$(curl -s -o /dev/null -D - -H 'Accept-Encoding: br' "$B/ada/bulk" | tr -d '\r')" 'content-encoding: br'
check "archives aren't, again" plain "$(curl -s -o /dev/null -D - -H 'Accept-Encoding: br, gzip' "$B/ada/bulk/archive/main.tar.gz")"
check "they still unpack" contains "$(curl -s -H 'Accept-Encoding: br, gzip' "$B/ada/bulk/archive/main.tar.gz" | tar -tz)" "bulk-main/many/120.txt"
check "the switcher lists every tag" contains "$(curl -s "$B/ada/bulk")" 'href="/ada/bulk/tree/v0.40"'
check "one without a release leads to its code" is "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' "$B/ada/bulk/releases/tag/v0.40")" "303 $B/ada/bulk/tree/v0.40"
check "unless there's no such tag" is "$(status "$B/ada/bulk/releases/tag/v0.41")" 404
check "a tag of a file doesn't lose the push" feed_has 'created tag <a href="/ada/bulk/releases/tag/keyfile">keyfile</a>'
check "nor its branch" feed_has 'created branch <a href="/ada/bulk/tree/main">main</a>'
check "one entry says how many there were" feed_has 'pushed 42 branches and tags to <a href="/ada/bulk">ada/bulk</a>'
BULK=$T/data/repos/$(sqlite3 "$T/data/keel.db" "SELECT id FROM repositories WHERE name = 'bulk'").git
tidied() { for _ in $(seq 1 100); do ls "$BULK"/objects/pack/*.bitmap >/dev/null 2>&1 && [ -f "$BULK/packed-refs" ] && return 0; sleep 0.1; done; ls -R "$BULK/objects/pack" "$BULK/refs"; return 1; }
check "the pack gets a bitmap index, the refs one file" tidied
check "no ref is a file of its own" is "$(find "$BULK/refs" -type f | wc -l)" 0
check "nothing is left loose" is "$(find "$BULK/objects" -type f -path '*/objects/[0-9a-f][0-9a-f]/*' | wc -l)" 0
check "it still clones" git clone -q "$B/ada/bulk.git" "$T/bulk-clone"
check "with everything" is "$(git -C "$T/bulk-clone" rev-parse HEAD) $(git -C "$T/bulk-clone" tag | wc -l)" "$(git -C "$BW" rev-parse HEAD) 41"
check "and takes pushes" bash -c "cd '$BW' && echo more >more.txt && git add -A && git commit -qm More && git push -q 'http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/bulk.git' main"
check "which pages show" contains "$(curl -s "$B/ada/bulk")" 'more.txt'

echo "== long texts, lists and files"
check "create a repository" is "$(post "$T/ada" /new name=long)" 303
LONGW=$T/long
LONG="http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/long.git"
sql() { sqlite3 -cmd ".timeout 5000" "$T/data/keel.db" "$1"; } # what would take too long over HTTP
small() { [ "${#1}" -lt "$2" ] || { echo "${#1} characters"; return 1; }; } # small <text> <characters>
LONG_REPO=$(sql "SELECT id FROM repositories WHERE name = 'long'")
git init -q -b main "$LONGW"
yes line | head -60000 >"$LONGW/lines.txt"
# Formatting that's never closed is repeated in each paragraph.
python3 -c 'print("<p>" + "".join(f"<b title={i}>" for i in range(4000)) + "\n\n" + "<p>x\n\n" * 12000)' >"$LONGW/README.md"
python3 -c 'print("S" * 100000 + "\n\n" + "The end")' >"$T/message"
git -C "$LONGW" add -A && git -C "$LONGW" commit -qF "$T/message"
LONG_ID=$(git -C "$LONGW" rev-parse HEAD)
check "push a commit with a first line of 100,000 characters" git -C "$LONGW" push -q "$LONG" main
check "lists have the start of it" contains "$(curl -s "$B/ada/long/commits/main")" "SSS…"
check "not all" small "$(curl -s "$B/ada/long/commits/main")" 20000
check "the folder page neither" is "$(curl -s "$B/ada/long/tree/main/" | grep -c "$(printf 'S%.0s' $(seq 1 400))")" 0
check "nor the feed" is "$(sql "SELECT max(length(data)) < 2000 FROM events WHERE repo_id = $LONG_REPO")" 1
check "the commit's page has the rest" contains "$(curl -s "$B/ada/long/commit/$LONG_ID")" '<pre class="commit-body">…SSS'
check "up to a limit" is "$(curl -s "$API/repos/ada/long/commits/$LONG_ID" | field '["commit"]["message"]' | LC_ALL=C.UTF-8 wc -m)" 65538
python3 -c 'print("Large\n\n" + "x" * 5 * 1024 * 1024)' >"$T/message"
git -C "$LONGW" commit -q --allow-empty -F "$T/message"
check "commits of 5 MiB are refused" contains "$(git -C "$LONGW" push "$LONG" main:large 2>&1)" "takes 6 MiB, and commits and tags can have at most 4 MiB"
check "a README that's too complex is shown as it is" contains "$(curl -s -m 20 "$B/ada/long")" "too complex to show with its formatting"
check "a long file is shown in part" contains "$(curl -s "$B/ada/long/blob/main/lines.txt")" "Only the first 50000 of 60000 lines are shown"
check "so is its blame" contains "$(curl -s "$B/ada/long/blame/main/lines.txt")" "Only the first 20000 of 60000 lines are shown"

post "$T/ada" /ada/long/issues title=Long body=First >/dev/null
LONG_ISSUE=$(sql "SELECT id FROM issues WHERE repo_id = $LONG_REPO AND number = 1")
comments() { # comments <issue> <count> <text>
    sql "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < $2)
        INSERT INTO comments (issue_id, author_id, kind, body, created_at, updated_at) SELECT $1, 1, 'comment', $3, unixepoch(), unixepoch() FROM n;
        UPDATE issues SET comment_count = (SELECT count(*) FROM comments WHERE issue_id = $1) WHERE id = $1"
}
comments "$LONG_ISSUE" 300 "'number ' || i"
FIRST=$(sql "SELECT min(id) FROM comments WHERE issue_id = $LONG_ISSUE")
LONG_PAGE=$(curl -s "$B/ada/long/issues/1")
check "a long conversation starts with its beginning" contains "$LONG_PAGE" "id=\"comment-$((FIRST + 19))\""
check "ends with its end" contains "$LONG_PAGE" "id=\"comment-$((FIRST + 299))\""
check "and leaves out what's between" is "$(grep -c "id=\"comment-$((FIRST + 150))\"" <<<"$LONG_PAGE")" 0
check "with a link to it" contains "$LONG_PAGE" "href=\"?at=[0-9]*#here\">200 more comments and events"
check "it shows any comment asked for" contains "$(curl -s "$B/ada/long/issues/1?at=$((FIRST + 150))")" "id=\"comment-$((FIRST + 150))\""
check "editing one leads back to it" is "$(curl -s -o /dev/null -w '%{redirect_url}' -b "$T/ada" -H "$O" -d body=Changed "$B/ada/long/issues/1/comments/$((FIRST + 150))/edit")" "$B/ada/long/issues/1?at=$((FIRST + 150))#comment-$((FIRST + 150))"
comments "$LONG_ISSUE" 80 "replace(hex(zeroblob(32700)), '0', 'x')"
LONG_PAGE=$(curl -s "$B/ada/long/issues/1")
check "it isn't longer than that takes" small "$LONG_PAGE" 6000000
check "and says which comments are left out" contains "$LONG_PAGE" "data-left-out>This comment isn’t shown"
comments "$LONG_ISSUE" 2200 "'more'"
check "at some point there's no room for more" contains "$(curl -s -b "$T/bob" -H "$O" -d body=x "$B/ada/long/issues/1/comments")" "There are 2500 comments here, and no room for more"
check "but for people with write access" is "$(post "$T/ada" /ada/long/issues/1/comments body=x)" 303
comments "$LONG_ISSUE" 2500 "'even more'"
check "up to twice as many" contains "$(curl -s -b "$T/ada" -H "$O" -d body=x "$B/ada/long/issues/1/comments")" "There are 5000 comments here, and no room for more"
check "closing it still works" is "$(post "$T/ada" /ada/long/issues/1/comments body= action=close)" 303

sql "WITH RECURSIVE n(i) AS (SELECT 101 UNION ALL SELECT i + 1 FROM n WHERE i < 130)
    INSERT INTO milestones (repo_id, title, description, created_at) SELECT $LONG_REPO, 'M' || i, 'For #1', 1 FROM n"
check "milestones come in pages" is "$(curl -s "$B/ada/long/milestones" | grep -c 'class="milestone-title"') $(curl -s "$B/ada/long/milestones?page=2" | grep -c 'class="milestone-title"')" "25 5"
check "which lead to each other" contains "$(curl -s "$B/ada/long/milestones")" 'page=2">Next'
sql "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
    INSERT INTO labels (repo_id, name, color, created_at) SELECT $LONG_REPO, 'l' || i, 'blue', 1 FROM n
    WHERE (SELECT count(*) FROM labels WHERE repo_id = $LONG_REPO) + i <= 1000"
check "a repository can have 1000 labels" contains "$(curl -s -b "$T/ada" -H "$O" -d name=another -d color=blue -d description= "$B/ada/long/labels")" "at most 1000 labels"

echo "== many files, folders without end, and many branches"
check "create a repository" is "$(post "$T/ada" /new name=many)" 303
MANYW=$T/many
MANY="http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/many.git"
git init -q -b main "$MANYW" && mkdir "$MANYW/files"
for i in $(seq 1001 2500); do echo needle >"$MANYW/files/$i"; done
echo "Permission is hereby granted, free of charge. The above copyright notice and this permission notice shall be included." >"$MANYW/LICENSE-MIT"
printf 'Apache License\nVersion 2.0\n' >"$MANYW/LICENSE-APACHE"
git -C "$MANYW" add -A && git -C "$MANYW" commit -qm files && git -C "$MANYW" push -q "$MANY" main
page() { curl -s -m 20 "$B/ada/many$1"; }                 # page <path>
rows() { page "$1" | grep -c '<tr data-name='; }          # rows <path>: the files and folders it lists
check "a folder with 1500 files has two pages" is "$(rows /tree/main/files) $(rows "/tree/main/files?page=2")" "1000 500"
check "which lead to each other" contains "$(page /tree/main/files)" 'files?page=2">Next'
check "and there are no more" is "$(status "$B/ada/many/tree/main/files?page=3")" 404
check "beside a file is what there's room for" contains "$(page /blob/main/files/2500)" 'href="/ada/many/tree/main/files">[0-9]* more…'
check "with the file itself" contains "$(page /blob/main/files/2500)" 'files/2500" aria-current="page"'
check "opening the folder shows more" is "$(page /tree-list/main/files | field '["more"]')" 500
FILES=$API/repos/ada/many/contents/files
check "the API has pages, too" is "$(curl -s "$FILES" | field '[999]["name"]') $(curl -s "$FILES?page=2" | field '[499]["name"]')" "2000 2500"
check "linked as in other lists" contains "$(curl -s -D - -o /dev/null "$FILES")" 'page=2>; rel="next"'
check "as small as one likes" is "$(curl -s "$FILES?per_page=2&page=2" | field '[1]["name"]')" 1004
check "both licenses are named" contains "$(page "")" 'LICENSE-MIT">MIT</a>, <a href="/ada/many/blob/main/LICENSE-APACHE">Apache-2.0</a> licenses'

# Each folder has the one below it ten times: a few objects, and a billion
# files.
ITEM="100644 blob $(git -C "$MANYW" rev-parse HEAD:files/1001)"
for _ in $(seq 1 9); do
    ITEM="040000 tree $(for i in $(seq 0 9); do printf '%s\tf%s\n' "$ITEM" "$i"; done | git -C "$MANYW" mktree)"
done
ENDLESS=$(git -C "$MANYW" commit-tree -p main -m endless "${ITEM##* }")
check "push folders with a billion files" timeout 20 git -C "$MANYW" push -q "$MANY" "$ENDLESS:refs/heads/endless"
check "their pages work" is "$(rows /tree/endless) $(rows /tree/endless/f1/f2/f3) $(rows /tree/endless/f1/f2/f3/f4/f5/f6/f7/f8)" "10 10 10"
check "with their last commits" is "$(page "/last-commits/$ENDLESS/f1" | field '["f9"]["summary"]')" endless
check "the commit shows the first files" contains "$(page "/commit/$ENDLESS" | tr -d '\n')" "300 of [0-9,]*+ changed files.*The others are named below"
check "names others" contains "$(page "/commit/$ENDLESS" | tr -d '\n')" "Other files that changed.*?file=f0%2F.*There are more"
check "a comparison shows the first ones, too" contains "$(page /compare/main...endless | tr -d '\n')" "300 of [0-9,]*+ changed files.*The others are named below"
check "open a pull request" is "$(post "$T/ada" /ada/many/pulls title=Endless head=endless base=main)" 303
check "it shows them, too" contains "$(page /pull/1/files | tr -d '\n')" "300 of [0-9,]*+ changed files.*The others are named below"
check "one of the others has a page" contains "$(page "/pull/1/files$(page /pull/1/files | grep -o '?file=[^"]*#changes' | tail -1 | cut -d'#' -f1)" | tr -d '\n')" "1 of [0-9,]*+ changed files.*Show all changes"
check "a search finds the first ones" contains "$(page "/search?q=needle&ref=endless")" "Showing the first 50 files matching .*needle.* in .*endless"
check "there's no archive of them" contains "$(page /archive/endless.tar.gz)" "There are too many files for an archive"
git -C "$MANYW" push -q "$MANY" "$ENDLESS:main"
check "as the default branch, there's a front page" is "$(rows "") $(status "$B/ada/many/graphs/contributors")" "10 200"
indexed() { sqlite3 "$T/data/keel.db" "SELECT s.commit_id FROM search_index_state s JOIN repositories r ON r.id = s.repo_id WHERE r.name = 'many'"; }
for _ in $(seq 1 300); do [ "$(indexed)" = "$ENDLESS is too large" ] && break; sleep 0.2; done
check "but no search over all repositories" is "$(indexed)" "$ENDLESS is too large"
seq 1 350000 | awk -v id="$(git -C "$MANYW" rev-parse "$ENDLESS~1:files/1001")" '{ printf "100644 blob %s\tfile-%015d\n", id, $1 }' | git -C "$MANYW" mktree >"$T/huge"
HUGE=$(git -C "$MANYW" commit-tree -m huge "$(cat "$T/huge")")
check "a folder with 350,000 long names is refused" contains "$(git -C "$MANYW" push "$MANY" "$HUGE:refs/heads/huge" 2>&1)" "has too many files: listing them takes 17 MiB, and such lists can have at most 16 MiB"

for i in $(seq 1001 1250); do echo "create refs/heads/b$i main"; done | git -C "$MANYW" update-ref --stdin
git -C "$MANYW" push -q "$MANY" "refs/heads/b*:refs/heads/b*"
names() { page "$1" | grep -c '<a class="mono" href="/ada/many/tree/'; } # names <path>: the branches it lists
check "252 branches have three pages" is "$(names /branches) $(names "/branches?page=2") $(names "/branches?page=3") $(status "$B/ada/many/branches?page=4")" "100 100 52 404"
check "which say how many there are" contains "$(page /branches)" 'Branches <span class="count">252</span>'
check "one can look for names" is "$(names "/branches?q=B120")" 10
check "menus have some of them" contains "$(page "")" 'href="/ada/many/branches">All 252 branches…'
check "the API has all" is "$(for i in 1 2 3; do curl -s "$API/repos/ada/many/branches?per_page=100&page=$i" | field '.__len__()'; done | paste -sd' ')" "100 100 52"

echo "== what pushes may do, and what comes of them"
# Pushes as git's client wouldn't: `raw_push <user> <mode>` makes the
# updates it reads ("<old> <new> <ref>" a line) in ada/race, of objects that
# are there already, and prints the answer. In mode `park <file>`, it sends
# the start, and the rest once there's <file>; `leave <file>` then hangs up.
cat >"$T/raw_push.py" <<'PY'
import base64, os, socket, sys, time
port, user, mode = int(sys.argv[1]), sys.argv[2], sys.argv[3]
updates = [line.split(" ", 2) for line in sys.stdin.read().splitlines()]
commands, pack = b"", b""
for i, (old, new, ref) in enumerate(updates):
    line = f"{old} {new} {ref}" + ("\0report-status side-band-64k" if i == 0 else "")
    commands += f"{len(line) + 4:04x}{line}".encode()
if any(new != "0" * 40 for _, new, _ in updates):
    pack = b"PACK\0\0\0\2\0\0\0\0" + bytes.fromhex("029d08823bd8a8eab510ad6ac75c823cfd3ed31e")
who = base64.b64encode(f"{user}:password-{user}".encode()).decode()
length = len(commands) + 4 + len(pack)
s = socket.create_connection(("127.0.0.1", port))
s.sendall(f"POST /ada/race.git/git-receive-pack HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic {who}\r\n"
          f"Content-Type: application/x-git-receive-pack-request\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n".encode())
s.sendall(commands)
if mode != "now":
    open(sys.argv[4] + ".parked", "w").close()
    while not os.path.exists(sys.argv[4]): time.sleep(0.02)
s.sendall(b"0000" + pack)
if mode == "leave":
    s.close()
else:
    while data := s.recv(65536): sys.stdout.buffer.write(data)
PY
raw_push() { python3 "$T/raw_push.py" "$HTTP_PORT" "$@" 2>&1 | tr -d '\0'; }
parked() { for _ in $(seq 1 100); do [ -e "$1.parked" ] && break; sleep 0.05; done; sleep 0.5; } # parked <file>: git has the start
NONE=0000000000000000000000000000000000000000
RACE="http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/race.git"
RACEW=$T/race
check "create a repository" is "$(post "$T/ada" /new name=race)" 303
check "with another writer" is "$(post "$T/ada" /ada/race/collaborators username=tia role=write confirm_password=password-ada)$(accept "$T/tia2")" 303303
git init -q -b main "$RACEW" && git -C "$RACEW" commit -q --allow-empty -m one && git -C "$RACEW" push -q "$RACE" main main:release/1/hotfix main:topic
ONE=$(git -C "$RACEW" rev-parse HEAD)
git -C "$RACEW" commit -q --allow-empty -m two && git -C "$RACEW" push -q "$RACE" main
TWO=$(git -C "$RACEW" rev-parse HEAD)
at() { git ls-remote "$B/ada/race.git" "$1" | cut -f1; } # at <ref>
did() { # did <user> <what>: whether the feed says so, in a moment
    for _ in $(seq 1 100); do
        sqlite3 "$T/data/keel.db" "SELECT u.username || ' ' || e.kind || ' ' || COALESCE(e.ref_name, e.data) FROM events e JOIN users u ON u.id = e.actor_id
            JOIN repositories r ON r.id = e.repo_id WHERE r.name = 'race'" >"$T/did"
        grep -qxF "$1 $2" "$T/did" && return 0
        sleep 0.1
    done
    cat "$T/did"
    return 1
}
check "protect branches in folders" is "$(post "$T/ada" /ada/race/settings/branches "pattern=release/**" require_pull=on required_approvals=0)" 303
check "pushes to them are refused" contains "$(git -C "$RACEW" push "$RACE" main:release/1/hotfix 2>&1)" "must be made through a pull request"
check "so is deleting them" contains "$(git -C "$RACEW" push "$RACE" :release/1/hotfix 2>&1)" "can't be deleted"
check "also saying they aren't there" contains "$(raw_push tia now <<<"$NONE $NONE refs/heads/release/1/hotfix")" "changed since you last fetched"
check "or are something else" contains "$(raw_push tia now <<<"$(tr 0 1 <<<"$NONE") $NONE refs/heads/release/1/hotfix")" "changed since you last fetched"
check "they're still there" is "$(at refs/heads/release/1/hotfix)" "$ONE"
check "too many at once are refused" contains "$(for i in $(seq 0 10000); do echo "$NONE $ONE refs/tags/t$i"; done | raw_push tia now)" "at most 10000 branches and tags"
check "all of them" is "$(at 'refs/tags/*')" ""

# Tia's push starts; ada's comes and goes; hers arrives.
raw_push tia park "$T/go1" <<<"$NONE $TWO refs/heads/tias" >"$T/parked1" & PARKED=$!
parked "$T/go1"
check "pushing during another's push" git -C "$RACEW" push -q "$RACE" main:adas
touch "$T/go1"; wait $PARKED
check "both go through" contains "$(cat "$T/parked1")" "ok refs/heads/tias"
check "the feed says tia made hers" did tia "create_ref refs/heads/tias"
check "and ada her own" did ada "create_ref refs/heads/adas"
check "and neither the other's" is "$(grep -c 'refs/heads/tias\|refs/heads/adas' "$T/did")" 2

# A push that starts while it's allowed, and arrives when it no longer is.
raw_push tia park "$T/go2" <<<"$ONE $TWO refs/heads/topic" >"$T/parked2" & PARKED=$!
parked "$T/go2"
check "protect a branch during a push to it" is "$(post "$T/ada" /ada/race/settings/branches pattern=topic require_pull=on required_approvals=0)" 303
touch "$T/go2"; wait $PARKED
check "the push is refused" contains "$(cat "$T/parked2")" "must be made through a pull request"
raw_push tia park "$T/go3" <<<"$NONE $TWO refs/heads/late" >"$T/parked3" & PARKED=$!
parked "$T/go3"
check "take tia off during another" is "$(post "$T/ada" "/ada/race/collaborators/$TIA/remove" x=1)" 303
touch "$T/go3"; wait $PARKED
check "it's refused" contains "$(cat "$T/parked3")" "you can't push to this repository any more"
check "neither did anything" is "$(at refs/heads/topic) $(at refs/heads/late)" "$ONE "

# A client that hangs up before it's answered.
raw_push ada leave "$T/go4" <<<"$NONE $TWO refs/heads/unanswered" & PARKED=$!
parked "$T/go4"
touch "$T/go4"; wait $PARKED
check "a push counts though its client is gone" did ada "create_ref refs/heads/unanswered"
check "it's there" is "$(at refs/heads/unanswered)" "$TWO"

# As on a file system mounted with noexec, git can't run the hooks.
chmod 644 "$T/data/hooks/pre-receive"
check "without its hooks, git gets no pushes to check" contains "$(git -C "$RACEW" push "$RACE" main:unchecked 2>&1)" "403"
check "but the others" git -C "$BW" push -q "http://ada:password-ada@127.0.0.1:$HTTP_PORT/ada/bulk.git" main:unchecked
chmod 755 "$T/data/hooks/pre-receive"
check "with them, they work again" git -C "$RACEW" push -q "$RACE" main:checked
check "the administrator sees no problem" bash -c "! curl -s -b '$T/ada' '$B/admin' | grep -q \"can't run keel's hooks\""

# A lock that git left when it was killed, and part of a push.
RACE_DIR=$T/data/repos/$(sqlite3 "$T/data/keel.db" "SELECT id FROM repositories WHERE name = 'race'").git
touch -d '2 hours ago' "$RACE_DIR/refs/heads/checked.lock"
check "a lock left behind is in the way" bash -c "! git -C '$RACEW' push -q '$RACE' :checked"
check "of that branch only" git -C "$RACEW" push -q "$RACE" main:other
gone() { for _ in $(seq 1 100); do [ ! -e "$1" ] && return 0; sleep 0.1; done; ls -l "$1"; return 1; }
check "a push has it removed" gone "$RACE_DIR/refs/heads/checked.lock"
check "then the branch can go" git -C "$RACEW" push -q "$RACE" :checked
check "no notes on pushes are left" is "$(ls "$T/data/repos/tmp" 2>/dev/null | wc -l)" 0

echo "== stopping and starting again"
(cd "$T" && exec "$BIN" serve --data-dir no-ssh --no-ssh --http-addr "127.0.0.1:$((HTTP_PORT + 7))" >"$T/no-ssh.log" 2>&1) & NO_SSH=$!
for _ in $(seq 1 100); do grep -q "web UI listening" "$T/no-ssh.log" && break; sleep 0.1; done
kill $NO_SSH; wait $NO_SSH
check "without SSH, it stops as it should" is "$? $(grep -ci "panic" "$T/no-ssh.log")" "0 0"
check "a second keel waits for the first" contains "$(cd "$T" && timeout 2 "$BIN" serve --data-dir data --no-ssh --http-addr "127.0.0.1:$((HTTP_PORT + 7))" 2>&1)" "another keel uses data"
# Two pushes are under way when keel is told to stop: one over HTTP that has
# sent the start, and one over SSH whose client runs its hook just then.
raw_push ada park "$T/go5" <<<"$NONE $TWO refs/heads/last" >"$T/parked5" & PARKED=$!
parked "$T/go5"
mkdir "$T/client-hooks"
printf '#!/bin/sh\nkill %s; sleep 1; touch "%s"\n' "$PID" "$T/go5" >"$T/client-hooks/pre-push"
chmod +x "$T/client-hooks/pre-push"
check "pushes go on while keel stops" git -C "$RACEW" -c core.hooksPath="$T/client-hooks" push -q "ssh://git@127.0.0.1:$SSH_PORT/ada/race.git" main:stopping
wait $PARKED
check "over HTTP too" contains "$(cat "$T/parked5")" "ok refs/heads/last"
wait "$PID"
check "then it ends" is "$?" 0
check "the feed has the one" did ada "create_ref refs/heads/stopping"
check "and the other" did ada "create_ref refs/heads/last"
check "its log has no colors" bash -c "! grep -q $'\\033' '$T/server.log'"
echo broken >"$RACE_DIR/refs/heads/broken"
check "a backup says what's damaged" contains "$("$BIN" backup --data-dir "$T/data" "$T/backup2" 2>&1 || echo failed)" "ada/race .*is damaged"
check "and that it isn't complete" bash -c "! '$BIN' backup --data-dir '$T/data' '$T/backup3' 2>/dev/null"
check "but has the rest" is "$(git ls-remote "$T/backup2/repos/1.git" HEAD | cut -f1)" "$(git --git-dir "$T/data/repos/1.git" rev-parse HEAD)"
check "a public address needs its https://" contains "$("$BIN" serve --data-dir "$T/none" --base-url git.example.com 2>&1)" "it has to look like https://git.example.com"
KEEL_QUOTA='' KEEL_SSH_HOST='' KEEL_SITE_NAME='Acme, "Git" & Co.' serve
check "keel starts again, whatever its name, with settings left empty" contains "$(curl -s "$B/")" 'Acme, &#34;Git&#34; &#38; Co.'
curl -s -o /dev/null -H "$O" -d "email=tia@example.com" "$B/password/forgot"
MAIL=$(mail_to tia@example.com '^From: =?utf-8?b?')
check "it's in its mail" contains "$(python3 -c 'import email, email.policy, sys
print(email.message_from_file(open(sys.argv[1]), policy=email.policy.default)["from"])' "$MAIL" 2>&1)" '^"Acme, .*Git.* & Co\." <noreply@127.0.0.1>$'
check "the pushes are there" is "$(at refs/heads/stopping) $(at refs/heads/last)" "$TWO $TWO"

if [ $FAILED -ne 0 ]; then
    echo "--- server log"
    tail -20 "$T/server.log"
    exit 1
fi
echo "All checks passed."
