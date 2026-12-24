use std::path::Path;
use std::process::Command;

/// The two server-side git programs behind clone/fetch and push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    UploadPack,
    ReceivePack,
}

impl Service {
    /// Parses `git-upload-pack` / `git-receive-pack` as used in HTTP query
    /// strings and SSH commands (`git upload-pack` with a space is accepted
    /// too, as some clients send that).
    pub fn parse(s: &str) -> Option<Self> {
        match s.strip_prefix("git-").or_else(|| s.strip_prefix("git "))? {
            "upload-pack" => Some(Self::UploadPack),
            "receive-pack" => Some(Self::ReceivePack),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::UploadPack => "git-upload-pack",
            Self::ReceivePack => "git-receive-pack",
        }
    }

    fn subcommand(self) -> &'static str {
        match self {
            Self::UploadPack => "upload-pack",
            Self::ReceivePack => "receive-pack",
        }
    }

    pub fn is_write(self) -> bool {
        self == Self::ReceivePack
    }
}

/// What git may do for a clone or fetch.
///
/// Looking for new differences between files takes most of the time where
/// what's already packed can't be sent as it is, as for a clone of just the
/// newest commit, and each thread that looks takes memory. With fewer files
/// to compare each one with (10 by default), that takes a third less time,
/// and what's sent gets 1 to 3 % larger.
///
/// Clients can leave out files, or files and folders, which git knows the
/// answer to from its index. Other filters make it go through all of the
/// history and its folders, or compare each path with a list of patterns
/// from the repository.
const UPLOAD_PACK: &[&str] = &[
    "pack.window=3",
    "uploadpackfilter.allow=false",
    "uploadpackfilter.blob:none.allow=true",
    "uploadpackfilter.blob:limit.allow=true",
    "uploadpackfilter.object:type.allow=true",
    "uploadpackfilter.tree.maxDepth=0",
];

/// Threads for a clone or fetch, and for a push, if there are as many
/// processors.
const UPLOAD_PACK_THREADS: usize = 2;
const RECEIVE_PACK_THREADS: usize = 8;

/// Settings, for `git -c`, that keep git within the memory it may use when
/// it packs objects or unpacks them, with up to `threads` threads. It looks
/// for differences between files by having them in memory, up to 512 MiB
/// each and any number of them. Here it's fewer if there's little memory,
/// and larger files are read and written piece by piece, as a whole.
pub(crate) fn sparing(threads: usize) -> [String; 3] {
    // git only knows how many processors there are, not how many it may use.
    let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
    let memory = crate::memory::git_limit().unwrap_or(4 << 30);
    [
        format!("pack.threads={}", processors.min(threads)),
        format!("pack.windowMemory={}", (memory / 8).min(256 << 20)),
        format!("core.bigFileThreshold={}", (memory / 16).min(512 << 20)),
    ]
}

/// Builds the command that serves `service` for the repository at `path`.
///
/// - `stateless`: HTTP mode (`--stateless-rpc`), one request per round.
/// - `advertise`: only print the ref advertisement (HTTP `info/refs`).
/// - `protocol`: the client's `GIT_PROTOCOL` value, enabling protocol v2.
pub fn git_command(
    service: Service,
    path: &Path,
    stateless: bool,
    advertise: bool,
    protocol: Option<&str>,
) -> Command {
    let mut cmd = crate::git();
    let (threads, more) = match service {
        Service::UploadPack => (UPLOAD_PACK_THREADS, UPLOAD_PACK),
        Service::ReceivePack => (RECEIVE_PACK_THREADS, &[][..]),
    };
    for setting in sparing(threads).iter().map(String::as_str).chain(more.iter().copied()) {
        cmd.args(["-c", setting]);
    }
    cmd.arg(service.subcommand());
    if stateless {
        cmd.arg("--stateless-rpc");
    }
    if advertise {
        cmd.arg("--advertise-refs");
    }
    cmd.arg(path)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // See `crate::command`.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env(crate::ONE_ARENA.0, crate::ONE_ARENA.1)
        .env("GIT_TERMINAL_PROMPT", "0");
    // Unlike `crate::command`, the service account's global config applies:
    // settings such as `safe.directory` (for a data directory owned by
    // another user) are only read from there.
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    if let Some(p) = protocol.filter(|p| is_valid_protocol(p)) {
        cmd.env("GIT_PROTOCOL", p);
    }
    cmd
}

/// `GIT_PROTOCOL` is a colon-separated list of `key=value` pairs, e.g.
/// `version=2`. Anything else is dropped rather than passed to git.
fn is_valid_protocol(p: &str) -> bool {
    p.len() < 256
        && p.split(':').all(|kv| {
            !kv.is_empty()
                && kv
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"=-_.".contains(&b))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_services() {
        assert_eq!(Service::parse("git-upload-pack"), Some(Service::UploadPack));
        assert_eq!(Service::parse("git receive-pack"), Some(Service::ReceivePack));
        assert_eq!(Service::parse("git-upload-archive"), None);
        assert_eq!(Service::parse("upload-pack"), None);
    }

    #[test]
    fn protocol_validation() {
        assert!(is_valid_protocol("version=2"));
        assert!(is_valid_protocol("version=2:object-format=sha1"));
        assert!(!is_valid_protocol("version=2\nfoo"));
        assert!(!is_valid_protocol(""));
    }
}
