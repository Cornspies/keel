//! Looking up the names of servers that people give: to mirror or import
//! from, for a webhook, or where a picture is.
//!
//! The system does that, on the threads that read files and repositories
//! otherwise. It takes as long as whoever answers for a name likes, and goes
//! on when nobody waits for the answer any more. So only some of the threads
//! are for this, and each is taken until it's done.

use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

use crate::upkeep::Turns;

/// How many names are looked up at once for people who fill in a form, one
/// for each account, and how long they wait for that.
const AT_ONCE: usize = 32;
const WAIT: Duration = Duration::from_secs(10);
/// How long they wait for the answer then.
pub(crate) const LOOKUP_TIME: Duration = Duration::from_secs(15);

/// Turns for those.
pub(crate) fn turns() -> Turns {
    Turns::new(AT_ONCE, WAIT, "Many addresses are being looked up at the moment. Try again in a few seconds.")
}

/// The addresses of `host`. What's given as `turn` is let go once the system
/// is done, however long somebody waits for this.
pub async fn look_up(host: &str, port: u16, turn: impl Send + 'static) -> std::io::Result<Vec<SocketAddr>> {
    let host = host.to_owned();
    until_done(turn, move || (host.as_str(), port).to_socket_addrs().map(Iterator::collect)).await
}

async fn until_done<T: Send + 'static>(
    turn: impl Send + 'static,
    ask: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    let asked = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        ask()
    });
    asked.await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Core, Error, User};

    /// Each account has one name looked up at a time, also if it doesn't wait
    /// for the answer.
    #[tokio::test]
    async fn slow_names() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let org = core.create_org(&ada, "engines").await.unwrap();
        let repo = core.create_repo(&org, "tool", "", false).await.unwrap();
        let soon = Duration::from_millis(100);
        let (answer, asked) = std::sync::mpsc::channel::<()>();
        let slow = until_done(core.lookups.turn(ada.id).await.unwrap(), move || asked.recv().map_err(std::io::Error::other));
        assert!(tokio::time::timeout(soon, slow).await.is_err());

        // This name is known everywhere.
        const NAME: &str = "http://localhost/octo/engine";
        let private = |refused: Error| assert!(matches!(&refused, Error::Invalid(why) if why.contains("private")), "{refused}");
        let mirror = async |owner: &User, url| core.create_mirror(owner, "m", "", false, url, "", "", 3600).await.unwrap_err();
        let source = crate::import_source(NAME).unwrap();
        let options = crate::ImportOptions { issues: true, releases: true, wiki: true };
        let import = async |by: &User| core.create_import(by, by, "i", "", false, &source, "", options).await.unwrap_err();
        let push = async || core.add_push_mirror(repo.id, NAME, "", "").await.unwrap_err();
        assert!(tokio::time::timeout(soon, mirror(&ada, NAME)).await.is_err());
        assert!(tokio::time::timeout(soon, mirror(&org, NAME)).await.is_err());
        assert!(tokio::time::timeout(soon, import(&ada)).await.is_err());
        assert!(tokio::time::timeout(soon, push()).await.is_err());
        // Others don't wait for it, and addresses aren't looked up.
        private(mirror(&bob, NAME).await);
        private(import(&bob).await);
        private(mirror(&ada, "http://127.0.0.1/octo/engine").await);
        answer.send(()).unwrap();
        private(mirror(&ada, NAME).await);
        private(import(&ada).await);
        private(push().await);
    }
}
