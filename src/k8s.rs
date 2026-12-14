//! Access to the Kubernetes API.

use std::error::Error;
use std::time::Duration;

use kube::{Client, Config};

/// Connects with the service account of the pod.
pub fn client() -> Result<Client, String> {
    crate::tls::provider();
    let config = Config::incluster().map_err(|e| {
        format!(
            "--auto requires running inside a Kubernetes cluster: {}",
            chain(&e)
        )
    })?;
    Client::try_from(config).map_err(|e| format!("creating Kubernetes client: {}", chain(&e)))
}

/// Limits a request, in case the connection is dead without anybody noticing.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Why a request failed.
#[derive(Clone, Debug)]
pub struct RequestError {
    pub text: String,
    /// The object does not exist.
    pub not_found: bool,
    /// The role does not allow it.
    pub forbidden: bool,
}

/// Waits for the answer to a request.
pub async fn request<T>(
    request: impl Future<Output = Result<T, kube::Error>>,
) -> Result<T, RequestError> {
    match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
        Ok(result) => result.map_err(RequestError::from),
        Err(_) => Err(RequestError {
            text: "the Kubernetes API does not answer".into(),
            not_found: false,
            forbidden: false,
        }),
    }
}

impl From<kube::Error> for RequestError {
    fn from(e: kube::Error) -> RequestError {
        match e {
            kube::Error::Api(status) => RequestError {
                text: match (status.message.as_str(), status.reason.as_str()) {
                    ("", "") => format!("the Kubernetes API answered with status {}", status.code),
                    ("", reason) => reason.into(),
                    (message, _) => message.into(),
                },
                not_found: status.is_not_found(),
                forbidden: status.is_forbidden(),
            },
            e => RequestError {
                text: chain(&e),
                not_found: false,
                forbidden: false,
            },
        }
    }
}

/// The texts of `error` and of everything that caused it.
fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    text
}
