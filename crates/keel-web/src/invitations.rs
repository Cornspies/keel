//! Invitations to organizations and repositories. Whoever is invited answers
//! on their notifications page; those who may invite see them in the
//! settings there, and can withdraw them.

use axum::Form;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect};
use keel_core::{Error, Invitation, Place};
use serde::Deserialize;

use crate::AppState;
use crate::error::AppResult;
use crate::extract::Path;
use crate::notifications::{InboxQuery, inbox_page, on_with_inbox};
use crate::render::{datetime, relative_time};
use crate::session::SignedIn;

pub(crate) struct InvitationView {
    pub id: i64,
    pub username: String,
    pub inviter: String,
    /// `invited you {to} {place}{with}`.
    pub to: &'static str,
    pub place: String,
    pub with: &'static str,
    /// What they'd agree to.
    pub means: &'static str,
    /// Before they accept, its page is as if there weren't any.
    pub is_private: bool,
    pub role: String,
    pub declined: bool,
    pub when: String,
    pub when_full: String,
}

impl From<Invitation> for InvitationView {
    fn from(i: Invitation) -> Self {
        let (to, with) = keel_core::invited_to(&i.role);
        Self {
            to,
            with,
            means: match i.role.as_str() {
                "member" => "Members can push to all of its repositories. Your profile will show that you’re one.",
                "owner" => "Owners manage its people and repositories, and the last one can’t leave. Your profile will show it.",
                _ => "",
            },
            place: i.place(),
            id: i.id,
            username: i.username,
            inviter: i.inviter,
            is_private: i.is_private,
            role: i.role,
            declined: i.declined,
            when: relative_time(i.since),
            when_full: datetime(i.since),
        }
    }
}

/// Who's invited to `place`, for its settings.
pub(crate) async fn to_place(state: &AppState, place: Place) -> AppResult<Vec<InvitationView>> {
    Ok(state.core.invitations_to(place).await?.into_iter().map(InvitationView::from).collect())
}

#[derive(Deserialize)]
pub struct AcceptForm {
    /// The one that the page showed.
    role: String,
}

pub async fn accept(State(state): State<AppState>, SignedIn(user): SignedIn, Path(id): Path<i64>, Form(f): Form<AcceptForm>) -> AppResult {
    match state.core.accept_invitation(user.id, id, &f.role).await {
        Ok(invitation) => Ok(Redirect::to(&format!("/{}", invitation.place())).into_response()),
        Err(Error::Conflict(why)) => inbox_page(&state, user, InboxQuery::default(), Some(why)).await,
        Err(e) => Err(e.into()),
    }
}

pub async fn decline(State(state): State<AppState>, SignedIn(user): SignedIn, Path(id): Path<i64>, headers: HeaderMap) -> AppResult {
    match state.core.decline_invitation(user.id, id).await {
        Ok(()) => Ok(on_with_inbox(&state, &headers)),
        Err(Error::Conflict(why)) => inbox_page(&state, user, InboxQuery::default(), Some(why)).await,
        Err(e) => Err(e.into()),
    }
}

pub async fn decline_all(State(state): State<AppState>, SignedIn(user): SignedIn) -> AppResult {
    state.core.decline_all_invitations(user.id).await?;
    Ok(Redirect::to("/notifications").into_response())
}

#[cfg(test)]
mod tests {
    use keel_core::{Access, Place};

    use crate::tests::Site;

    #[tokio::test]
    async fn answering() {
        let site = Site::start("invited", |_| ()).await;
        let core = &site.state.core;
        // (ada is the administrator.)
        core.register("eve", "eve@example.com", "password1").await.unwrap();
        let (bob, eve) = (site.user("bob").await, site.user("eve").await);
        core.create_org(&eve, "acme").await.unwrap();
        let tool = core.create_repo(&eve, "tool", "Very secret", true).await.unwrap();
        let mut hers = site.signed_in("eve", 0).await;
        let form = [("username", "bob"), ("role", "owner")];
        assert_eq!(hers.post("/org/acme/members", &form).await.to(), "/org/acme/settings#invitations");
        let form = [("username", "bob"), ("role", "write")];
        assert_eq!(hers.post("/eve/tool/collaborators", &form).await.to(), "/eve/tool/settings#collaborators");

        // He's told what he'd agree to, and nothing else about it.
        let mut his = site.signed_in("bob", 9999).await;
        let page = his.get("/notifications").await;
        page.has(&[
            r#"<a href="/eve">eve</a> invited you to be an owner of <a href="/acme"><strong>acme</strong></a>"#,
            "the last one can’t leave",
            r#"<a href="/eve">eve</a> invited you to <strong>eve/tool</strong> with write access <span class="badge">Private</span>"#,
            r#"<span class="unread-count">2</span>"#,
            "Your profile will show it. Invited <time",
        ]);
        assert!(!page.text.contains("secret") && !page.text.contains("All caught up"));
        assert_eq!((his.get("/eve/tool").await.status, his.get("/org/acme/settings").await.status), (404, 403));
        assert!(!his.get("/bob").await.text.contains("acme"));

        let ids: Vec<i64> = core.invitations_of(bob.id, false, 0, 9).await.unwrap().iter().map(|i| i.id).collect();
        let to = |id: usize, answer: &str| format!("/notifications/invitations/{}/{answer}", ids[id]);
        // Somebody else's looks like one that doesn't work any more.
        let mut others = site.signed_in("ada", 0).await;
        let gone = ["<h1>Notifications</h1>", "This invitation doesn’t work any more"];
        others.post(&to(0, "accept"), &[("role", "write")]).await.has(&gone);
        others.post(&to(0, "decline"), &[]).await.has(&gone);
        // Changed since he loaded the page.
        core.add_collaborator(&tool, &eve, "bob", Access::Admin).await.unwrap();
        his.post(&to(0, "accept"), &[("role", "write")]).await.has(&["was changed since", "with admin access", r#"name="role" value="admin""#]);
        assert_eq!(his.post(&to(0, "accept"), &[("role", "admin")]).await.to(), "/eve/tool");
        assert_eq!(his.get("/eve/tool/settings").await.status, 200);
        // Declined, it's only on the page with everything.
        his.on = "/notifications?all=1".into();
        assert_eq!(his.post(&to(1, "decline"), &[]).await.to(), "/notifications?all=1");
        let page = his.get("/notifications").await;
        page.has(&["All caught up"]);
        assert!(!page.text.contains("acme") && !page.text.contains("unread-count") && !page.text.contains("you declined"));
        // Below what else there is: strangers can't have theirs on top.
        core.create_issue(tool.id, &eve, "Look at this", "@bob").await.unwrap();
        let page = his.get("/notifications?all=1").await;
        page.has(&["Look at this", "You declined <time", &to(1, "accept")]);
        assert!(page.text.find("Look at this") < page.text.find("You declined <time"));
        assert!(!page.text.contains(&to(1, "decline")) && page.text.matches("card-row unread").count() == 1);
        hers.get("/org/acme/settings").await.has(&["declined <time"]);
        assert_eq!(his.post(&to(1, "accept"), &[("role", "owner")]).await.to(), "/acme");
        assert_eq!(his.get("/org/acme/settings").await.status, 200);
        // He's in now, so another role is his at once.
        assert_eq!(hers.post("/org/acme/members", &[("username", "bob"), ("role", "member")]).await.to(), "/org/acme/settings");
        // Only with a form, and signed in.
        assert_eq!(his.get(&to(1, "accept")).await.status, 405);
        assert_eq!(site.browser().post(&to(1, "accept"), &[("role", "owner")]).await.status, 403);
    }

    /// Strangers can send somebody more than they'd want to go through.
    #[tokio::test]
    async fn very_many() {
        let site = Site::start("invited-often", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let mut his = site.signed_in("bob", 0).await;
        for i in 0..12 {
            if i == 10 {
                assert!(!his.get("/notifications").await.text.contains("Decline all"));
                assert_eq!(his.get("/notifications?page=2").await.to(), "/notifications?page=1");
            }
            let repo = core.create_repo(&ada, &format!("r{i}"), "", false).await.unwrap();
            core.add_collaborator(&repo, &ada, "bob", Access::Read).await.unwrap();
        }
        // The newest ones, and the others a page further.
        let page = his.get("/notifications").await;
        page.has(&[r#"Unread <span class="count">12</span>"#, r#"Invitations <span class="count">12</span>"#, "/r11<", "/r2<", "page=2"]);
        page.has(&["</strong></a> with read access"]);
        assert!(!page.text.contains("/r1<"));
        his.get("/notifications?page=2").await.has(&["/r1<", "/r0<", r#"action="/notifications/invitations/decline""#]);
        assert_eq!(his.post("/notifications/invitations/decline", &[]).await.to(), "/notifications");
        let page = his.get("/notifications").await;
        page.has(&["All caught up"]);
        assert!(!page.text.contains("/r1<") && !page.text.contains(r#"class="count""#));
        assert_eq!(his.get("/notifications?page=2").await.to(), "/notifications?page=1");
        // He can still change his mind about each of them.
        let page = his.get("/notifications?all=1&page=2").await;
        page.has(&["/r0<", "You declined <time", "/accept"]);
        assert!(!page.text.contains("Decline all") && !page.text.contains("No notifications yet"));
        // What isn't an invitation has a heading of its own then.
        let repo = core.repo("ada", "r0").await.unwrap().unwrap();
        core.create_issue(repo.id, &ada, "Look at this", "@bob").await.unwrap();
        let page = his.get("/notifications").await;
        assert!(page.text.contains("Look at this") && !page.text.contains("<h2>"));
        let repo = core.create_repo(&ada, "r12", "", false).await.unwrap();
        core.add_collaborator(&repo, &ada, "bob", Access::Read).await.unwrap();
        let page = his.get("/notifications").await;
        page.has(&["/r12<", "<h2>Issues and pull requests</h2>"]);
        assert!(page.text.find("/r12<") < page.text.find("<h2>Issues") && page.text.find("<h2>Issues") < page.text.find("Look at this"));
    }

    #[tokio::test]
    async fn withdrawing() {
        let site = Site::start("withdrawn", |_| ()).await;
        let core = &site.state.core;
        core.register("eve", "eve@example.com", "password1").await.unwrap();
        let (bob, eve) = (site.user("bob").await, site.user("eve").await);
        let acme = core.create_org(&eve, "acme").await.unwrap();
        // He can see it, but not manage it.
        let tool = core.create_repo(&eve, "tool", "", false).await.unwrap();
        core.add_org_member(&acme, &eve, "bob", keel_core::OrgRole::Member).await.unwrap();
        core.add_collaborator(&tool, &eve, "bob", Access::Read).await.unwrap();
        let to_acme = core.invitations_to(Place::Org(acme.id)).await.unwrap()[0].id;
        let to_tool = core.invitations_to(Place::Repo(tool.id)).await.unwrap()[0].id;
        let mut hers = site.signed_in("eve", 9999).await;
        let mut his = site.signed_in("bob", 0).await;
        his.get("/notifications").await.has(&["to be a member of", "Members can push to all of its repositories."]);
        hers.get("/eve/tool/settings").await.has(&[r#"<strong>bob</strong></a> <span class="badge">read</span>"#]);
        for (settings, path, back, other) in [
            ("/org/acme/settings", format!("/org/acme/invitations/{to_acme}/withdraw"), "/org/acme/settings", to_tool),
            ("/eve/tool/settings", format!("/eve/tool/invitations/{to_tool}/withdraw"), "/eve/tool/settings#collaborators", to_acme),
        ] {
            hers.get(settings).await.has(&[r#"id="invitations""#, "invited by eve <time", &format!(r#"action="{path}""#)]);
            assert_eq!(his.post(&path, &[]).await.status, 403);
            // One of another place.
            let mixed = path.replace(&format!("/{}/", path.rsplit('/').nth(1).unwrap()), &format!("/{other}/"));
            hers.post(&mixed, &[]).await.has(&["flash-error", "This invitation doesn’t work any more"]);
            assert_eq!(hers.post(&path, &[]).await.to(), back);
            hers.post(&path, &[]).await.has(&["flash-error", "This invitation doesn’t work any more"]);
            assert!(!hers.get(settings).await.text.contains(r#"id="invitations""#));
        }
        assert!(core.invitations_of(bob.id, true, 0, 9).await.unwrap().is_empty());
        his.get("/notifications").await.has(&["All caught up"]);
    }
}
