//! What pages get from their addresses, as with axum's extractors, which
//! answer with a line of their own if they can't read one. These answer with
//! the site's pages. (The API has its own, see [`crate::api`].)

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use crate::AppError;

/// The parts of the address. If there's a word where a number goes, or
/// something that isn't UTF-8, there's no such page.
pub struct Path<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Path<T> {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, AppError> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(found)) => Ok(Self(found)),
            Err(e) if e.status().is_client_error() => Err(AppError::NotFound),
            // The route doesn't have what its handler wants.
            Err(e) => Err(AppError::Internal(anyhow::anyhow!(e.body_text()))),
        }
    }
}

/// What comes after the `?`.
pub struct Query<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, AppError> {
        match axum::extract::Query::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Query(found)) => Ok(Self(found)),
            Err(_) => Err(AppError::BadRequest("Something after the “?” in this address isn’t right.".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use crate::tests::Site;

    #[tokio::test]
    async fn addresses_that_nobody_reads() {
        let site = Site::start("addresses", |_| {}).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        core.create_repo(&ada, "x", "", false).await.unwrap();
        let mut browser = site.browser();
        for page in ["ada/x/issues/abc", "ada/x/issues/99999999999999999999", "ada/x/tree/main/%FC", "%FF", "nobody/nothing"] {
            let answer = browser.get(&format!("/{page}")).await;
            assert_eq!(answer.status, 404, "{page}");
            answer.has(&["<!doctype html>", "This page doesn’t exist"]);
        }
        let answer = browser.get("/ada/x/issues?page=two").await;
        assert_eq!(answer.status, 400);
        answer.has(&["<!doctype html>", "Something after the “?” in this address isn’t right."]);

        let (_, token) = core.create_token(ada.id, "t", true, false, false, None).await.unwrap();
        for (method, page, status, why) in [
            (Method::GET, "/repos/ada/x/issues/abc", 404, "Not Found"),
            (Method::PATCH, "/repos/ada/x/issues/abc", 404, "Not Found"),
            (Method::GET, "/repos/ada/%FF", 404, "Not Found"),
            (Method::PUT, "/repos/ada/x", 405, "Method Not Allowed"),
            (Method::DELETE, "/version", 405, "Method Not Allowed"),
            (Method::GET, "/nothing/here", 404, "Not Found"),
        ] {
            let answer = browser.api(method.clone(), page, &token, &serde_json::json!({})).await;
            assert_eq!((answer.status, answer.text.as_str()), (status, format!(r#"{{"message":"{why}"}}"#).as_str()), "{method} {page}");
            if status == 405 {
                assert!(answer.headers.contains_key("allow"), "{method} {page}");
            }
        }
    }
}
