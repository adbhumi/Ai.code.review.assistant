# Codex Sentinel

![CI](https://github.com/adbhumi/Ai.code.review.assistant/actions/workflows/ci.yml/badge.svg)

AI-powered code review for GitHub pull requests. Goes beyond linting — looks at
architecture, security, bugs, and cross-file consistency using the Claude API.

## How it works

GitHub sends a `pull_request` webhook to `/webhook/github` on open/reopen/sync.
The signature gets verified (HMAC-SHA256, constant-time compare), then
`ReviewEngine` pulls the changed files + diffs from the GitHub API (paginated,
since a single page tops out at 100 files), skips the noise (lockfiles,
binaries), and sends the rest to Claude with a review-focused system prompt.
The response gets posted back as a PR comment — or, if Codex Sentinel already
commented on this PR, that comment gets updated in place instead of piling up
a new one on every push.

The handler returns 200 immediately and does the actual review in a background
task — GitHub retries webhooks that take too long to respond. Both the GitHub
and Claude API calls retry transient failures (5xx, 429) with exponential
backoff before giving up.

If two pushes land close together, the review for the older commit is dropped
once it notices a newer one has superseded it — so a burst of commits doesn't
produce a burst of stale reviews.

## Layout

```
src/
  lib.rs            re-exports the modules below as a library
  main.rs           binary entry point: server + webhook route + signature check
  config.rs         env config
  github_client.rs  GitHub API client (paginated file fetch, retries, comment CRUD)
  claude_client.rs  Anthropic Messages API client (retries, prompt-injection guard)
  review_engine.rs  diff filtering, staleness check, orchestration
tests/
  review_engine_test.rs   integration tests against wiremock-mocked GitHub/Claude
```

Split into a lib + thin bin on purpose — it's what lets the integration tests
drive `ReviewEngine` against fake HTTP servers instead of hitting real APIs.

## Setup

```
cp .env.example .env
# fill in GITHUB_WEBHOOK_SECRET, GITHUB_TOKEN, ANTHROPIC_API_KEY
cargo run
```

For local testing, tunnel it out (`ngrok http 8000`) and point a webhook at
`https://<host>/webhook/github`, content type `application/json`, event:
Pull requests.

### Docker

```
docker build -t codex-sentinel .
docker run -p 8000:8000 --env-file .env codex-sentinel
```

## Tests

```
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

9 tests total: 4 unit tests on signature verification, 5 integration tests
(wiremock) covering new-comment-vs-update, retry-then-succeed,
give-up-after-repeated-failure, and the stale-review drop.

CI runs all of the above on every push/PR via GitHub Actions.

## Known limitations

- Auth is a personal access token, not a GitHub App — fine for a single-repo
  demo, but a GitHub App with installation tokens would scope permissions
  properly for multi-repo use.
- Reviews are free-form Markdown, not structured/line-level PR comments. GitHub
  supports posting comments attached to specific diff lines; this project
  currently posts one summary comment per PR instead.
- No durable job queue — if the process restarts mid-review, that review is
  lost (though a subsequent push will trigger a fresh one).
- The "context-aware" review only sees the diff, not the full repository —
  no README/architecture docs, unchanged surrounding code, or dependency graph.

## Roadmap

- [x] Webhook + signature verification
- [x] Claude review generation
- [x] Cross-file diff context
- [x] Pagination for large PRs
- [x] Retry/backoff on both API clients
- [x] Update existing review comment instead of duplicating
- [x] Integration tests with mocked APIs
- [x] Dockerfile + CI
- [ ] Structured JSON findings + real line-level PR comments
- [ ] GitHub App auth instead of PAT
- [ ] Durable job queue with delivery-ID dedup
- [ ] Deterministic scanners (clippy/cargo-audit/Semgrep) fused with the LLM review
- [ ] Evaluation harness against a labeled set of sample PRs
- [ ] Custom fine-tuned model (later)
