use std::env;

#[derive(Clone, Debug)]
pub struct Config {
    pub github_webhook_secret: String,
    pub github_token: String,
    pub anthropic_api_key: String,
    pub claude_model: String,
    pub port: u16,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        dotenvy::dotenv().ok();

        let github_webhook_secret = env::var("GITHUB_WEBHOOK_SECRET")
            .map_err(|_| anyhow::anyhow!("GITHUB_WEBHOOK_SECRET is not set"))?;
        let github_token =
            env::var("GITHUB_TOKEN").map_err(|_| anyhow::anyhow!("GITHUB_TOKEN is not set"))?;
        let anthropic_api_key = env::var("ANTHROPIC_API_KEY")
            .map_err(|_| anyhow::anyhow!("ANTHROPIC_API_KEY is not set"))?;
        let claude_model =
            env::var("CLAUDE_MODEL").unwrap_or_else(|_| "claude-sonnet-4-6".to_string());
        let port = env::var("PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8000);

        Ok(Self {
            github_webhook_secret,
            github_token,
            anthropic_api_key,
            claude_model,
            port,
        })
    }
}
