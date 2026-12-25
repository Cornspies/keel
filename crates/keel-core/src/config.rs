use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

#[derive(Clone)]
pub struct Config {
    /// Holds the database, repositories and SSH host key.
    pub data_dir: PathBuf,
    /// Public URL of the web UI without a trailing slash, used for clone URLs.
    pub base_url: String,
    /// `None` when the built-in SSH server is disabled.
    pub ssh: Option<SshConfig>,
    /// Whether anyone may sign up. The first account can always be created
    /// and becomes the administrator.
    pub open_registration: bool,
    pub site_name: String,
    /// Whether webhooks may target loopback and private network addresses
    /// (off by default, so repository admins can't probe the server's
    /// network).
    pub webhook_allow_private: bool,
    /// `None` when no mail server is configured: no email is sent and
    /// password resets are unavailable.
    pub mail: Option<MailConfig>,
    /// The largest file Git LFS accepts, in bytes.
    pub lfs_max_bytes: u64,
    /// Bearer token for `/metrics`; without one, metrics are off.
    pub metrics_token: Option<String>,
    /// The first account (the administrator) needs the one-time setup code
    /// keel logs when it starts without accounts. `keel serve` turns this
    /// on; without it, whoever signs up first owns the server.
    pub require_setup_code: bool,
    /// The largest push accepted, in bytes (git's `receive.maxInputSize`).
    pub max_push_bytes: u64,
    /// Storage per account (its repositories with their wikis, Git LFS
    /// files and release files), in bytes; administrators have none.
    pub quota_bytes: Option<u64>,
    /// Repositories per account; administrators have no limit.
    pub max_repos: Option<u64>,
    /// Networks webhooks, mirrors and imports may not reach, besides the
    /// private ones (e.g. the server's own public addresses).
    pub blocked_networks: Vec<Network>,
    /// The key secrets in the database are encrypted with (see
    /// `secrets`); `secret.key` in the data directory by default.
    pub secret_key_file: Option<PathBuf>,
    /// Signing in with an OpenID Connect provider, if configured.
    pub oidc: Option<OidcConfig>,
    /// keel's own program (see [`own_program`](crate::own_program)), which
    /// git runs as a hook for every push. Without it, nothing can check
    /// pushes, so repositories with branch rules take none.
    pub program: Option<PathBuf>,
}

/// Single sign-on with an OpenID Connect provider (Keycloak, Authentik,
/// Google, Microsoft Entra, …), registered there as a confidential client
/// with the redirect URI `<base URL>/login/oidc/callback`.
#[derive(Clone)]
pub struct OidcConfig {
    /// The provider's issuer URL, e.g. `https://id.example.com/realms/main`;
    /// its configuration is at `/.well-known/openid-configuration` below it.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// The sign-in button says "Sign in with <name>".
    pub name: String,
    /// Create accounts for whoever the provider signs in, even when sign-ups
    /// are closed: for a provider that only has your own people.
    pub allow_signup: bool,
    /// Sign in to an existing account with the same address when both the
    /// provider and keel verified it, connecting it. Off by default: it
    /// trusts the provider's `email_verified` with every account. Never for
    /// site administrators or accounts with two-factor authentication, which
    /// connect from Settings → Security.
    pub link_by_email: bool,
}

/// An IP network, like `203.0.113.7/32` or `2001:db8::/48`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    pub addr: IpAddr,
    pub prefix: u8,
}

fn unwrap_embedded_v4(ip: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V6(v6) = ip else { return None };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let s = v6.segments();
    let [.., a, b, c, d] = v6.octets();
    // IPv4-compatible (`::w.x.y.z`, excluding `::` and `::1`).
    if s[..6] == [0; 6] && !(a == 0 && b == 0 && c == 0 && d <= 1) {
        return Some(Ipv4Addr::new(a, b, c, d));
    }
    // NAT64 well-known (`64:ff9b::/96`) and local-use (`64:ff9b:1::/48`).
    if s[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] || s[..3] == [0x0064, 0xff9b, 0x0001] {
        return Some(Ipv4Addr::new(a, b, c, d));
    }
    // 6to4 (`2002::/16`).
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8));
    }
    None
}

impl Network {
    /// Parses `addr/prefix`, or a lone address (the whole address).
    pub fn parse(s: &str) -> Option<Self> {
        let (addr, prefix) = match s.trim().split_once('/') {
            Some((a, p)) => (a.parse::<IpAddr>().ok()?, Some(p.parse::<u8>().ok()?)),
            None => (s.trim().parse::<IpAddr>().ok()?, None),
        };
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        (prefix <= max).then_some(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let cidr_match = |net_addr: IpAddr, prefix: u8, cand: IpAddr| -> bool {
            if cand.is_ipv4() != net_addr.is_ipv4() {
                return false;
            }
            let bits = |a: IpAddr| -> u128 {
                match a {
                    IpAddr::V4(v4) => u128::from(u32::from(v4)) << 96,
                    IpAddr::V6(v6) => u128::from(v6),
                }
            };
            // IPv4 bits sit at the top, so prefixes count from there either way.
            let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - u32::from(prefix)) };
            bits(cand) & mask == bits(net_addr) & mask
        };
        if cidr_match(self.addr, self.prefix, ip) {
            return true;
        }
        let ip_v4 = unwrap_embedded_v4(ip).map(IpAddr::V4);
        let net_v4 = if self.prefix >= 96 {
            unwrap_embedded_v4(self.addr).map(|v4| (IpAddr::V4(v4), self.prefix - 96))
        } else {
            None
        };
        match (net_v4, ip_v4) {
            (Some((na, np)), Some(c)) => cidr_match(na, np, c),
            (Some((na, np)), None) => cidr_match(na, np, ip),
            (None, Some(c)) => cidr_match(self.addr, self.prefix, c),
            (None, None) => false,
        }
    }
}

#[derive(Clone)]
pub struct MailConfig {
    /// e.g. `smtps://user:password@smtp.example.com` (TLS),
    /// `smtp://user:password@smtp.example.com:587?tls=required` (STARTTLS)
    /// or `smtp://localhost:25` (a local relay).
    pub smtp_url: String,
    /// The From address, e.g. `keel <git@example.com>`.
    pub from: String,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("data_dir", &self.data_dir)
            .field("base_url", &self.base_url)
            .field("ssh", &self.ssh)
            .field("open_registration", &self.open_registration)
            .field("site_name", &self.site_name)
            .field("webhook_allow_private", &self.webhook_allow_private)
            .field("mail", &self.mail)
            .field("lfs_max_bytes", &self.lfs_max_bytes)
            .field("metrics_token", &self.metrics_token.as_ref().map(|_| "[REDACTED]"))
            .field("require_setup_code", &self.require_setup_code)
            .field("max_push_bytes", &self.max_push_bytes)
            .field("quota_bytes", &self.quota_bytes)
            .field("max_repos", &self.max_repos)
            .field("blocked_networks", &self.blocked_networks)
            .field("secret_key_file", &self.secret_key_file)
            .field("oidc", &self.oidc)
            .field("program", &self.program)
            .finish()
    }
}

impl fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("name", &self.name)
            .field("allow_signup", &self.allow_signup)
            .field("link_by_email", &self.link_by_email)
            .finish()
    }
}

impl fmt::Debug for MailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailConfig")
            .field("smtp_url", &"[REDACTED]")
            .field("from", &self.from)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct SshConfig {
    /// Host and port users connect to (may differ from the listen address,
    /// e.g. behind NAT).
    pub public_host: String,
    pub public_port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: "data".into(),
            base_url: "http://localhost:3000".into(),
            ssh: None,
            open_registration: true,
            site_name: "keel".into(),
            webhook_allow_private: false,
            lfs_max_bytes: 2 << 30,
            metrics_token: None,
            mail: None,
            require_setup_code: false,
            max_push_bytes: 4 << 30,
            quota_bytes: None,
            max_repos: None,
            blocked_networks: Vec::new(),
            secret_key_file: None,
            oidc: None,
            program: None,
        }
    }
}

/// `url` as a [`Config::base_url`], if it can be one: pages link to others
/// from the top of their site, so keel can't be below a path.
pub fn parse_base_url(url: &str) -> Result<String, String> {
    let right = |url: &url::Url| {
        matches!(url.scheme(), "http" | "https")
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    };
    let parsed = url::Url::parse(url.trim()).ok().filter(right);
    parsed.map(|url| url.origin().ascii_serialization()).ok_or_else(|| "it has to look like https://git.example.com".into())
}

impl Config {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("keel.db")
    }

    /// Git hooks keel runs (see `pushes.rs`).
    pub fn hooks_dir(&self) -> PathBuf {
        self.data_dir.join("hooks")
    }

    pub fn secret_key_path(&self) -> PathBuf {
        self.secret_key_file.clone().unwrap_or_else(|| self.data_dir.join(crate::secrets::KEY_FILE))
    }

    pub fn repos_dir(&self) -> PathBuf {
        self.data_dir.join("repos")
    }

    pub fn ssh_host_key_path(&self) -> PathBuf {
        self.data_dir.join("ssh_host_ed25519_key")
    }

    /// Repositories live on disk by id, so renames never touch the
    /// filesystem and names never end up in paths.
    pub fn repo_path(&self, repo_id: i64) -> PathBuf {
        self.repos_dir().join(format!("{repo_id}.git"))
    }

    pub fn http_clone_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/{owner}/{repo}.git", self.base_url)
    }

    pub fn ssh_clone_url(&self, owner: &str, repo: &str) -> Option<String> {
        let ssh = self.ssh.as_ref()?;
        Some(if ssh.public_port == 22 {
            format!("git@{}:{owner}/{repo}.git", ssh.public_host)
        } else {
            format!("ssh://git@{}:{}/{owner}/{repo}.git", ssh.public_host, ssh.public_port)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls() {
        for (url, base) in [
            ("https://git.example.com", "https://git.example.com"),
            (" https://git.example.com/ ", "https://git.example.com"),
            ("https://Git.Example.com:443", "https://git.example.com"),
            ("https://git.example.com:8443", "https://git.example.com:8443"),
            ("http://localhost:3000", "http://localhost:3000"),
            ("http://[::1]:3000/", "http://[::1]:3000"),
            ("https://müller.example", "https://xn--mller-kva.example"),
        ] {
            assert_eq!(parse_base_url(url).as_deref(), Ok(base), "{url}");
        }
        for bad in [
            "",
            "git.example.com",
            "git.example.com:3000",
            "//git.example.com",
            "https://",
            "https://example.com/git",
            "https://example.com/?a",
            "https://example.com/#a",
            "https://ada@example.com",
            "https://ada:secret@example.com",
            "ssh://git.example.com",
            "file:///srv/git",
        ] {
            assert!(parse_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn networks() {
        let net = Network::parse("203.0.113.0/24").unwrap();
        assert!(net.contains("203.0.113.7".parse().unwrap()));
        assert!(net.contains("::ffff:203.0.113.7".parse().unwrap()));
        assert!(!net.contains("203.0.114.7".parse().unwrap()));
        assert!(!net.contains("2001:db8::1".parse().unwrap()));
        let one = Network::parse("198.51.100.9").unwrap();
        assert!(one.contains("198.51.100.9".parse().unwrap()) && !one.contains("198.51.100.10".parse().unwrap()));
        let v6 = Network::parse("2001:db8:1::/48").unwrap();
        assert!(v6.contains("2001:db8:1:ffff::1".parse().unwrap()));
        assert!(!v6.contains("2001:db8:2::1".parse().unwrap()));
        assert!(Network::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        for bad in ["", "nope", "1.2.3.4/33", "::1/129", "1.2.3.4/x"] {
            assert!(Network::parse(bad).is_none(), "{bad}");
        }
        // NAT64, 6to4, and IPv4-compatible addresses unwrap to their embedded IPv4.
        assert!(net.contains("64:ff9b::203.0.113.7".parse().unwrap()));
        assert!(net.contains("2002:cb00:7107::1".parse().unwrap()));
        assert!(net.contains("::203.0.113.7".parse().unwrap()));
        assert!(!net.contains("64:ff9b::203.0.114.7".parse().unwrap()));
        assert!(Network::parse("64:ff9b::203.0.113.0/120").unwrap().contains("203.0.113.9".parse().unwrap()));
        // Sensitive fields are redacted in Debug output.
        let cfg = Config {
            metrics_token: Some("secret-metrics".into()),
            mail: Some(MailConfig { smtp_url: "smtps://user:pw@mail.example".into(), from: "k@e".into() }),
            oidc: Some(OidcConfig {
                issuer: "https://id.example".into(),
                client_id: "cid".into(),
                client_secret: "secret-oidc".into(),
                name: "SSO".into(),
                allow_signup: false,
                link_by_email: false,
            }),
            ..Config::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secret-metrics") && !dbg.contains("user:pw") && !dbg.contains("secret-oidc"));
    }
}
