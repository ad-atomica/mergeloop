//! Checks a workspace's API key with its provider before it is stored, so a typo fails in the
//! dashboard and not in a rebase.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use mergepatrol_core::Provider;
use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub enum KeyCheck {
    Valid,
    /// Who rejected the key and why, as the caller is told.
    Invalid(String),
}

/// Asks `provider` whether `key` works, with the cheapest call it has. `root`, without `/v1`,
/// is another API that serves the provider's, such as a LiteLLM proxy for OpenAI's. What it says
/// goes back to the caller, so its own words never name `root`, which may be an internal host;
/// the API's own error message is passed on as it is.
pub async fn check_api_key(provider: Provider, key: &str, root: Option<&str>) -> Result<KeyCheck> {
    let (default_root, path) = match provider {
        Provider::Anthropic => ("https://api.anthropic.com", "/v1/models?limit=1"),
        Provider::OpenAi => ("https://api.openai.com", "/v1/models"),
        Provider::OpenRouter => ("https://openrouter.ai/api", "/v1/key"),
    };
    let req = reqwest::Client::new().get(format!("{}{path}", root.unwrap_or(default_root)));
    let req = match provider {
        Provider::Anthropic => req
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        Provider::OpenAi | Provider::OpenRouter => req.bearer_auth(key),
    };
    let (api, who) = match root {
        Some(_) => {
            let api = format!("the API that serves {}'s", provider.name());
            (api.clone(), api)
        }
        None => (
            format!("the {} API", provider.name()),
            provider.name().to_owned(),
        ),
    };
    let res = match req.timeout(Duration::from_secs(15)).send().await {
        Ok(res) => res,
        // Its errors name the URL, and their causes may name the host.
        Err(e) if root.is_some() => {
            let error = format!("{:#}", anyhow::Error::from(e));
            tracing::warn!(%error, "could not reach {api}");
            bail!("could not reach {api}: the server's log says why");
        }
        Err(e) => return Err(e).with_context(|| format!("could not reach {api}")),
    };
    let status = res.status();
    if status.is_success() {
        return Ok(KeyCheck::Valid);
    }
    let body: Value = res.json().await.unwrap_or_default();
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or("rejected")
        .to_owned();
    match status.as_u16() {
        401 | 403 => Ok(KeyCheck::Invalid(format!(
            "{who} rejected the key: {message}"
        ))),
        _ => bail!("{api} answered {status}: {message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unreachable_root_is_not_named() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let root = format!("http://127.0.0.1:{port}");
        let err = check_api_key(Provider::OpenAi, "k", Some(&root))
            .await
            .unwrap_err();
        let said = format!("{err:#}");
        assert!(
            said.starts_with("could not reach the API that serves OpenAI's"),
            "{said}"
        );
        assert!(!said.contains(&port.to_string()), "{said}");
    }
}
