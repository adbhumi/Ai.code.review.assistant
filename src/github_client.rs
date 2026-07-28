use std::time::Duration;

use anyhow::{Context, Result};
use backoff::future::retry;
use backoff::ExponentialBackoffBuilder;
use serde::{Deserialize, Serialize};

const USER_AGENT: &str = "codex-sentinel";
const PER_PAGE: u32 = 100;
// GitHub docs: pulls/files can return up to 3000 changed files across pages.
const MAX_PAGES: u32 = 30;

#[derive(Clone)]
pub struct GitHubClient {
    http: reqwest::Client,
    token: String,
    // Overridable so tests can point this at a wiremock server instead of api.github.com.
    base_url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PullRequestFile {
    pub filename: String,
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
    pub changes: u32,
    pub patch: Option<String>,
}

#[derive(Debug, Serialize)]
struct CreateCommentBody<'a> {
    body: &'a str,
}

#[derive(Debug, Deserialize)]
struct IssueComment {
    id: u64,
    body: String,
}

// Body text we look for to recognize our own past comments on a PR.
const REVIEW_MARKER: &str = "Codex Sentinel Review";

impl GitHubClient {
    pub fn new(http: reqwest::Client, token: String) -> Self {
        Self {
            http,
            token,
            base_url: "https://api.github.com".to_string(),
        }
    }

    pub fn with_base_url(http: reqwest::Client, token: String, base_url: String) -> Self {
        Self {
            http,
            token,
            base_url,
        }
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn backoff_policy() -> backoff::ExponentialBackoff {
        ExponentialBackoffBuilder::new()
            .with_initial_interval(Duration::from_millis(250))
            .with_max_interval(Duration::from_secs(5))
            .with_max_elapsed_time(Some(Duration::from_secs(20)))
            .build()
    }

    /// Fetches every page of changed files for a PR. GitHub returns at most
    /// `per_page` (100) entries per call, so a large PR needs multiple requests.
    pub async fn get_pull_request_files(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PullRequestFile>> {
        let mut all_files = Vec::new();

        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}/repos/{owner}/{repo}/pulls/{pr_number}/files?per_page={PER_PAGE}&page={page}",
                self.base_url
            );

            let page_files = self.fetch_files_page(&url).await?;
            let got = page_files.len() as u32;
            all_files.extend(page_files);

            if got < PER_PAGE {
                break;
            }
        }

        Ok(all_files)
    }

    async fn fetch_files_page(&self, url: &str) -> Result<Vec<PullRequestFile>> {
        let result = retry(Self::backoff_policy(), || async {
            let response = self
                .http
                .get(url)
                .header("Authorization", self.auth_header())
                .header("User-Agent", USER_AGENT)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|e| backoff::Error::transient(anyhow::anyhow!(e)))?;

            let status = response.status();

            if status.is_server_error() || status.as_u16() == 429 {
                let body = response.text().await.unwrap_or_default();
                return Err(backoff::Error::transient(anyhow::anyhow!(
                    "GitHub API error ({status}): {body}"
                )));
            }

            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(backoff::Error::permanent(anyhow::anyhow!(
                    "GitHub API error ({status}): {body}"
                )));
            }

            response
                .json::<Vec<PullRequestFile>>()
                .await
                .map_err(|e| backoff::Error::permanent(anyhow::anyhow!(e)))
        })
        .await
        .context("failed to fetch PR files from GitHub after retries")?;

        Ok(result)
    }

    pub async fn post_review_comment(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{owner}/{repo}/issues/{pr_number}/comments",
            self.base_url
        );

        retry(Self::backoff_policy(), || async {
            let response = self
                .http
                .post(&url)
                .header("Authorization", self.auth_header())
                .header("User-Agent", USER_AGENT)
                .header("Accept", "application/vnd.github+json")
                .json(&CreateCommentBody { body })
                .send()
                .await
                .map_err(|e| backoff::Error::transient(anyhow::anyhow!(e)))?;

            let status = response.status();

            if status.is_server_error() || status.as_u16() == 429 {
                let text = response.text().await.unwrap_or_default();
                return Err(backoff::Error::transient(anyhow::anyhow!(
                    "GitHub API error ({status}): {text}"
                )));
            }

            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                return Err(backoff::Error::permanent(anyhow::anyhow!(
                    "GitHub API error ({status}): {text}"
                )));
            }

            Ok(())
        })
        .await
        .context("failed to post comment to GitHub after retries")?;

        Ok(())
    }

    /// Looks for a comment Codex Sentinel already posted on this PR, so a repeated
    /// review (e.g. from a follow-up push) can update it instead of piling up a new
    /// comment every time.
    pub async fn find_existing_review_comment(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Option<u64>> {
        let url = format!(
            "{}/repos/{owner}/{repo}/issues/{pr_number}/comments?per_page=100",
            self.base_url
        );

        let comments: Vec<IssueComment> = retry(Self::backoff_policy(), || async {
            let response = self
                .http
                .get(&url)
                .header("Authorization", self.auth_header())
                .header("User-Agent", USER_AGENT)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|e| backoff::Error::transient(anyhow::anyhow!(e)))?;

            let status = response.status();
            if status.is_server_error() || status.as_u16() == 429 {
                let body = response.text().await.unwrap_or_default();
                return Err(backoff::Error::transient(anyhow::anyhow!(
                    "GitHub API error ({status}): {body}"
                )));
            }
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(backoff::Error::permanent(anyhow::anyhow!(
                    "GitHub API error ({status}): {body}"
                )));
            }

            response
                .json::<Vec<IssueComment>>()
                .await
                .map_err(|e| backoff::Error::permanent(anyhow::anyhow!(e)))
        })
        .await
        .context("failed to list PR comments from GitHub after retries")?;

        Ok(comments
            .into_iter()
            .find(|c| c.body.contains(REVIEW_MARKER))
            .map(|c| c.id))
    }

    pub async fn update_comment(
        &self,
        owner: &str,
        repo: &str,
        comment_id: u64,
        body: &str,
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{owner}/{repo}/issues/comments/{comment_id}",
            self.base_url
        );

        retry(Self::backoff_policy(), || async {
            let response = self
                .http
                .patch(&url)
                .header("Authorization", self.auth_header())
                .header("User-Agent", USER_AGENT)
                .header("Accept", "application/vnd.github+json")
                .json(&CreateCommentBody { body })
                .send()
                .await
                .map_err(|e| backoff::Error::transient(anyhow::anyhow!(e)))?;

            let status = response.status();
            if status.is_server_error() || status.as_u16() == 429 {
                let text = response.text().await.unwrap_or_default();
                return Err(backoff::Error::transient(anyhow::anyhow!(
                    "GitHub API error ({status}): {text}"
                )));
            }
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                return Err(backoff::Error::permanent(anyhow::anyhow!(
                    "GitHub API error ({status}): {text}"
                )));
            }

            Ok(())
        })
        .await
        .context("failed to update PR comment on GitHub after retries")?;

        Ok(())
    }
}
