use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Router,
};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use codex_sentinel::claude_client::ClaudeClient;
use codex_sentinel::config::Config;
use codex_sentinel::github_client::GitHubClient;
use codex_sentinel::review_engine::ReviewEngine;

type HmacSha256 = Hmac<Sha256>;

struct AppState {
    config: Config,
    review_engine: ReviewEngine,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = Config::from_env()?;
    let port = config.port;

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()?;

    let github = GitHubClient::new(http.clone(), config.github_token.clone());
    let claude = ClaudeClient::new(
        http,
        config.anthropic_api_key.clone(),
        config.claude_model.clone(),
    );
    let review_engine = ReviewEngine::new(github, claude);

    let state = Arc::new(AppState {
        config,
        review_engine,
    });

    let app = Router::new()
        .route("/", get(health_check))
        .route("/webhook/github", post(github_webhook))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!("codex-sentinel listening on port {port}");
    axum::serve(listener, app).await?;

    Ok(())
}

async fn health_check() -> &'static str {
    "codex-sentinel is running"
}

// constant-time compare so we're not leaking timing info on the signature check
fn verify_signature(secret: &str, body: &[u8], signature_header: &str) -> bool {
    let Some(sig_hex) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    let expected = mac.finalize().into_bytes();

    expected.ct_eq(&sig_bytes).into()
}

async fn github_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, (StatusCode, String)> {
    let signature = headers
        .get("X-Hub-Signature-256")
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing signature".to_string()))?;

    if !verify_signature(&state.config.github_webhook_secret, &body, signature) {
        return Err((StatusCode::UNAUTHORIZED, "invalid signature".to_string()));
    }

    let event_type = headers
        .get("X-GitHub-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string();

    let payload: Value = serde_json::from_slice(&body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    if event_type != "pull_request" {
        tracing::debug!(event_type, "ignoring non-pull_request event");
        return Ok(StatusCode::OK);
    }

    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    if !matches!(action, "opened" | "synchronize" | "reopened") {
        tracing::debug!(action, "ignoring pull_request action we don't review on");
        return Ok(StatusCode::OK);
    }

    let owner = payload["repository"]["owner"]["login"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let repo = payload["repository"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let pr_number = payload["pull_request"]["number"].as_u64().unwrap_or(0);
    let head_sha = payload["pull_request"]["head"]["sha"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    if owner.is_empty() || repo.is_empty() || pr_number == 0 || head_sha.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "could not extract repo/PR info from payload".to_string(),
        ));
    }

    // Record this as the latest known commit for the PR *before* spawning, so a
    // slower earlier review can detect it's been superseded once this one lands.
    state
        .review_engine
        .note_incoming(&owner, &repo, pr_number, &head_sha);

    // don't make github wait on the review, it'll retry if we're slow
    let engine_state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = engine_state
            .review_engine
            .review_pull_request(&owner, &repo, pr_number, &head_sha)
            .await
        {
            tracing::error!(error = %e, owner, repo, pr_number, "review failed");
        }
    });

    Ok(StatusCode::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_a_correctly_signed_payload() {
        let secret = "my_webhook_secret";
        let body = br#"{"action":"opened"}"#;

        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));

        assert!(verify_signature(secret, body, &signature));
    }

    #[test]
    fn rejects_a_signature_from_the_wrong_secret() {
        let body = br#"{"action":"opened"}"#;

        let mut mac = HmacSha256::new_from_slice(b"wrong_secret").unwrap();
        mac.update(body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));

        assert!(!verify_signature("my_webhook_secret", body, &signature));
    }

    #[test]
    fn rejects_a_signature_for_a_tampered_body() {
        let secret = "my_webhook_secret";
        let original_body = br#"{"action":"opened"}"#;

        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(original_body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));

        let tampered_body = br#"{"action":"closed"}"#;
        assert!(!verify_signature(secret, tampered_body, &signature));
    }

    #[test]
    fn rejects_malformed_signature_headers() {
        let secret = "my_webhook_secret";
        let body = br#"{"action":"opened"}"#;

        assert!(!verify_signature(secret, body, "not-a-valid-header"));
        assert!(!verify_signature(secret, body, "sha256=not-hex"));
    }
}
