use askama::Template;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

pub use crate::send::html;

#[derive(Debug)]
pub enum AppError {
    NotFound,
    /// There's something here, but only for forms.
    NotAPage,
    Forbidden,
    BadRequest(String),
    /// Something in a repository is too large to be shown.
    TooLarge(String),
    Conflict(String),
    /// There's no room for this now, but there will be soon.
    Busy(String),
    Internal(anyhow::Error),
}

/// After how many seconds to try again what the server was too busy for.
pub const RETRY_AFTER: HeaderValue = HeaderValue::from_static("5");

impl AppError {
    /// Many others are given large pages.
    pub fn busy() -> Self {
        Self::Busy("The server is busy with many large pages. Try again in a few seconds.".into())
    }
}

impl From<keel_core::Error> for AppError {
    fn from(e: keel_core::Error) -> Self {
        match e {
            keel_core::Error::NotFound => Self::NotFound,
            keel_core::Error::Invalid(msg) => Self::BadRequest(msg),
            keel_core::Error::Conflict(msg) => Self::Conflict(msg),
            keel_core::Error::Busy(msg) => Self::Busy(msg),
            keel_core::Error::Internal(e) => Self::Internal(e),
        }
    }
}

impl From<keel_git::Error> for AppError {
    fn from(e: keel_git::Error) -> Self {
        match e {
            keel_git::Error::TooLarge(why) => Self::TooLarge(keel_core::sentence(&why)),
            e => keel_core::Error::from(e).into(),
        }
    }
}

macro_rules! internal_from {
    ($($t:ty),*) => {$(
        impl From<$t> for AppError {
            fn from(e: $t) -> Self {
                Self::Internal(e.into())
            }
        }
    )*};
}
internal_from!(anyhow::Error, askama::Error, tokio::task::JoinError, std::io::Error);

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage<'a> {
    css_url: &'static str,
    /// From the theme cookie; the account isn't known here.
    theme: &'static str,
    status: u16,
    title: &'a str,
    message: &'a str,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, title, message) = match &self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "Not found",
                "This page doesn’t exist, or you don’t have access to it.",
            ),
            Self::NotAPage => (
                StatusCode::METHOD_NOT_ALLOWED,
                "Not a page",
                "This address only takes what a form sends. Go back to the page that the form is on.",
            ),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                "Forbidden",
                "You don’t have permission to do that.",
            ),
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, "Bad request", msg.as_str()),
            Self::TooLarge(msg) => (StatusCode::UNPROCESSABLE_ENTITY, "Too large to show", msg.as_str()),
            Self::Conflict(msg) => (StatusCode::CONFLICT, "Conflict", msg.as_str()),
            Self::Busy(msg) => (StatusCode::SERVICE_UNAVAILABLE, "Busy", msg.as_str()),
            Self::Internal(e) => {
                tracing::error!("internal error: {e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Something went wrong",
                    "An internal error occurred. It has been logged.",
                )
            }
        };
        let page = ErrorPage {
            css_url: crate::assets::css_url(),
            theme: crate::theme::current(None),
            status: status.as_u16(),
            title,
            message,
        };
        let mut response = match page.render() {
            Ok(html) => (status, Html(html)).into_response(),
            Err(_) => (status, title.to_owned()).into_response(),
        };
        if matches!(self, Self::Busy(_)) {
            response.headers_mut().insert(header::RETRY_AFTER, RETRY_AFTER);
        }
        response
    }
}

pub type AppResult<T = Response> = Result<T, AppError>;
