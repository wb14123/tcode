//! Access token callbacks, token providers, and HTTP 401 renewal.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use reqwest::StatusCode;

use super::sse::{self, CheckError};

/// Function type for getting an access token. Called before each API request.
/// For static tokens, returns the same token. For OAuth, may trigger refresh.
pub type GetTokenFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// Function type for renewing a rejected access token. The argument is the
/// access token that the provider API rejected with HTTP 401.
pub type RenewTokenFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync,
>;

/// Trait for types that can provide an access token (e.g. OAuth token managers).
/// Implement this to use [`Claude::with_token_provider`](crate::llm::Claude::with_token_provider)
/// or [`OpenAI::with_token_provider`](crate::llm::OpenAI::with_token_provider).
pub trait TokenProvider: Send + Sync {
    fn get_access_token(&self) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;

    /// Get a new access token after the provider API rejected `rejected_token`.
    ///
    /// The default method calls [`TokenProvider::get_access_token`]. Override it
    /// when the provider can renew a rejected token with more steps.
    fn renew_access_token(
        &self,
        rejected_token: &str,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        let _ = rejected_token;
        self.get_access_token()
    }
}

/// Why a request stopped before a successful response.
pub(crate) enum RequestError {
    /// Token renewal failed. The message contains the renewal failure and the
    /// original HTTP error.
    Renewal(String),
    /// The request failed. Use the normal provider error and rate-limit handling.
    Check(CheckError),
}

/// Renew `rejected_token` after HTTP 401.
///
/// `original_error` is included in a failure message.
pub(crate) async fn renew_after_unauthorized(
    renew: &RenewTokenFn,
    rejected_token: &str,
    original_error: &str,
) -> Result<String, String> {
    match renew(rejected_token.to_string()).await {
        Ok(new_token) if new_token != rejected_token => Ok(new_token),
        Ok(_) => Err(format!(
            "{original_error}; token renewal returned the same access token"
        )),
        Err(error) => Err(format!("{original_error}; token renewal failed: {error}")),
    }
}

/// Send a request with `initial_token`. On HTTP 401, renew the token one time
/// and send the request again.
pub(crate) async fn send_with_token_renewal<F>(
    renew_token: Option<&RenewTokenFn>,
    initial_token: &str,
    mut build_request: F,
) -> Result<reqwest::Response, RequestError>
where
    F: FnMut(&str) -> reqwest::RequestBuilder,
{
    let mut token = initial_token.to_string();
    let mut retried = false;
    loop {
        let result = sse::check_response(build_request(&token).send().await).await;
        match result {
            Ok(response) => return Ok(response),
            Err(CheckError::Http(http)) if http.status == StatusCode::UNAUTHORIZED && !retried => {
                let Some(renew) = renew_token else {
                    return Err(RequestError::Check(CheckError::Http(http)));
                };
                match renew_after_unauthorized(renew, &token, &http.to_string()).await {
                    Ok(new_token) => {
                        token = new_token;
                        retried = true;
                    }
                    Err(message) => return Err(RequestError::Renewal(message)),
                }
            }
            Err(error) => return Err(RequestError::Check(error)),
        }
    }
}
