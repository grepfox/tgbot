use serde::Deserialize;
use std::env;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "TG_TOKEN")]
    tg_token: Option<String>,
    #[serde(rename = "OWNER_USERNAME")]
    owner_username: Option<String>,
    #[serde(rename = "LASTFM_API_KEY")]
    lastfm_api_key: Option<String>,
    #[serde(rename = "LASTFM_USERNAME")]
    lastfm_username: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub tg_token: String,
    pub owner_username: String,
    pub lastfm_api_key: String,
    pub lastfm_username: String,
    /// Set when the local Bot API server answered at startup.
    pub local_bot_api_url: Option<String>,
    pub cookies_file: Option<PathBuf>,
}

/// A non-empty value from `credentials.json`, else the environment variable.
fn pick(from_file: Option<String>, env_var: &str, default: &str) -> String {
    from_file
        .filter(|s| !s.is_empty())
        .or_else(|| env::var(env_var).ok())
        .unwrap_or_else(|| default.to_string())
}

const LOCAL_BOT_API: &str = "http://localhost:8081";

impl Config {
    pub async fn load() -> Self {
        let creds = tokio::fs::read_to_string("credentials.json")
            .await
            .ok()
            .and_then(|c| serde_json::from_str::<CredentialsFile>(&c).ok());
        let (tg_token, owner_username, lastfm_api_key, lastfm_username) = match creds {
            Some(c) => (c.tg_token, c.owner_username, c.lastfm_api_key, c.lastfm_username),
            None => (None, None, None, None),
        };

        let cookies_path = Path::new("cookies.txt");
        let cookies_file = cookies_path.exists().then(|| cookies_path.to_path_buf());

        // Any HTTP answer at all means the local server is up.
        let probe = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(1))
            .build()
            .unwrap_or_default();
        let local_bot_api_url = probe
            .get(LOCAL_BOT_API)
            .send()
            .await
            .ok()
            .map(|_| LOCAL_BOT_API.to_string());

        Self {
            tg_token: pick(tg_token, "TG_TOKEN", ""),
            owner_username: pick(owner_username, "OWNER_USERNAME", "grepfox"),
            lastfm_api_key: pick(lastfm_api_key, "LASTFM_API_KEY", ""),
            lastfm_username: pick(lastfm_username, "LASTFM_USERNAME", ""),
            local_bot_api_url,
            cookies_file,
        }
    }

    pub fn is_local_api(&self) -> bool {
        self.local_bot_api_url.is_some()
    }
}
