// Integration tests for the review pipeline, using wiremock to stand in for
// the real GitHub and Claude APIs. These exercise the parts of the system that
// the pure signature-verification unit tests don't touch: HTTP error handling,
// pagination, retries, and the comment update-vs-create logic.

use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use codex_sentinel::claude_client::ClaudeClient;
use codex_sentinel::github_client::GitHubClient;
use codex_sentinel::review_engine::ReviewEngine;

fn sample_pr_file(filename: &str, patch: &str) -> serde_json::Value {
    json!({
        "filename": filename,
        "status": "modified",
        "additions": 3,
        "deletions": 1,
        "changes": 4,
        "patch": patch
    })
}

fn claude_success_body(text: &str) -> serde_json::Value {
    json!({
        "content": [{ "type": "text", "text": text }]
    })
}

#[tokio::test]
async fn posts_a_new_comment_when_none_exists() {
    let github_server = MockServer::start().await;
    let claude_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/files"))
        .and(query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(vec![sample_pr_file("src/lib.rs", "+ fn new() {}")]),
        )
        .mount(&github_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Vec::<serde_json::Value>::new()))
        .mount(&github_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 1})))
        .mount(&github_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(claude_success_body("Looks good overall.")),
        )
        .mount(&claude_server)
        .await;

    let http = reqwest::Client::new();
    let github = GitHubClient::with_base_url(http.clone(), "tok".into(), github_server.uri());
    let claude = ClaudeClient::with_base_url(
        http,
        "key".into(),
        "claude-sonnet-4-6".into(),
        claude_server.uri(),
    );
    let engine = ReviewEngine::new(github, claude);

    let result = engine
        .review_pull_request("acme", "widgets", 42, "abc123")
        .await;

    assert!(result.is_ok(), "expected review to succeed: {result:?}");
}

#[tokio::test]
async fn updates_existing_comment_instead_of_duplicating() {
    let github_server = MockServer::start().await;
    let claude_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/7/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(vec![sample_pr_file("src/main.rs", "+ println!()")]),
        )
        .mount(&github_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/7/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![json!({
            "id": 555,
            "body": "## 🤖 Codex Sentinel Review\n\nold review"
        })]))
        .mount(&github_server)
        .await;

    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&github_server)
        .await;

    // If the engine incorrectly POSTs a new comment instead of PATCHing, this
    // mock is absent and wiremock will fail the request with a 404, which
    // surfaces as an Err from review_pull_request.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(claude_success_body("Updated review.")),
        )
        .mount(&claude_server)
        .await;

    let http = reqwest::Client::new();
    let github = GitHubClient::with_base_url(http.clone(), "tok".into(), github_server.uri());
    let claude = ClaudeClient::with_base_url(
        http,
        "key".into(),
        "claude-sonnet-4-6".into(),
        claude_server.uri(),
    );
    let engine = ReviewEngine::new(github, claude);

    let result = engine
        .review_pull_request("acme", "widgets", 7, "def456")
        .await;

    assert!(result.is_ok(), "expected update to succeed: {result:?}");
}

#[tokio::test]
async fn drops_stale_review_when_a_newer_push_lands_mid_review() {
    let github_server = MockServer::start().await;
    let claude_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/9/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(vec![sample_pr_file("src/lib.rs", "+ fn old() {}")]),
        )
        .mount(&github_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(claude_success_body("Stale review body.")),
        )
        .mount(&claude_server)
        .await;

    // Deliberately no mocks for GET/POST on issues/comments: if the engine tries
    // to post despite being stale, the unmatched request causes a failure.

    let http = reqwest::Client::new();
    let github = GitHubClient::with_base_url(http.clone(), "tok".into(), github_server.uri());
    let claude = ClaudeClient::with_base_url(
        http,
        "key".into(),
        "claude-sonnet-4-6".into(),
        claude_server.uri(),
    );
    let engine = ReviewEngine::new(github, claude);

    // Simulate a newer webhook arriving (a later push) before the review of the
    // *older* commit finishes.
    engine.note_incoming("acme", "widgets", 9, "old_sha");
    engine.note_incoming("acme", "widgets", 9, "new_sha");

    let result = engine
        .review_pull_request("acme", "widgets", 9, "old_sha")
        .await;

    assert!(
        result.is_ok(),
        "stale review should be dropped quietly, not error: {result:?}"
    );
}

#[tokio::test]
async fn retries_on_transient_5xx_then_succeeds() {
    let github_server = MockServer::start().await;
    let claude_server = MockServer::start().await;

    // First call fails with 503, second succeeds -- exercises the backoff retry path.
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/3/files"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&github_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/3/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(vec![sample_pr_file("src/lib.rs", "+ fn retrying() {}")]),
        )
        .mount(&github_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/3/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Vec::<serde_json::Value>::new()))
        .mount(&github_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/3/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 2})))
        .mount(&github_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(claude_success_body("Recovered fine.")),
        )
        .mount(&claude_server)
        .await;

    let http = reqwest::Client::new();
    let github = GitHubClient::with_base_url(http.clone(), "tok".into(), github_server.uri());
    let claude = ClaudeClient::with_base_url(
        http,
        "key".into(),
        "claude-sonnet-4-6".into(),
        claude_server.uri(),
    );
    let engine = ReviewEngine::new(github, claude);

    let result = engine
        .review_pull_request("acme", "widgets", 3, "sha1")
        .await;

    assert!(result.is_ok(), "expected retry to recover: {result:?}");
}

#[tokio::test]
async fn gives_up_after_repeated_5xx_instead_of_hanging() {
    let github_server = MockServer::start().await;
    let claude_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/4/files"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&github_server)
        .await;

    let http = reqwest::Client::new();
    let github = GitHubClient::with_base_url(http.clone(), "tok".into(), github_server.uri());
    let claude = ClaudeClient::with_base_url(
        http,
        "key".into(),
        "claude-sonnet-4-6".into(),
        claude_server.uri(),
    );
    let engine = ReviewEngine::new(github, claude);

    let result = engine
        .review_pull_request("acme", "widgets", 4, "sha1")
        .await;

    assert!(
        result.is_err(),
        "persistent 503s should eventually surface as an error, not hang forever"
    );
}
