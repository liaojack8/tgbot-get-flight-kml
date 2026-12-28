//! 所有設定都來自環境變數，程式碼與映像檔中不含任何金鑰。

use crate::request::Formats;
use anyhow::{Context, Result};
use std::{env, path::PathBuf, str::FromStr, time::Duration};

pub struct Config {
    pub telegram_token: String,
    /// 自架 Bot API server 時才需要。
    pub telegram_api_url: Option<String>,
    pub allowed_users: Vec<u64>,
    /// 選填；沒有時只用其他免費來源
    pub aero_key: Option<String>,
    pub aero_budget: f64,
    pub aero_url: String,
    /// (client_id, client_secret)
    pub opensky: Option<(String, String)>,
    pub opensky_url: String,
    pub opensky_auth_url: String,
    pub web_url: String,
    pub web_user_agent: String,
    pub web_fallback: bool,
    pub web_probe_interval: Duration,
    pub web_probe_max: usize,
    /// 是否提供 adsb.lol 封存搜尋（每次約下載 3 GB，不落地）
    pub archive_search: bool,
    pub default_formats: Formats,
    pub fill_gaps: bool,
    pub data_dir: PathBuf,
}

/// 空字串視為未設定（docker compose 的 `KEY=` 會傳入空字串）。
fn var(key: &str) -> Option<String> {
    env::var(key).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn parsed<T: FromStr>(key: &str, default: T) -> Result<T> {
    match var(key) {
        None => Ok(default),
        Some(v) => v.parse().ok().with_context(|| format!("環境變數 {key} 的值無效：{v}")),
    }
}

fn required(key: &str) -> Result<String> {
    var(key).with_context(|| format!("缺少必要的環境變數 {key}"))
}

fn base_url(key: &str, default: &str) -> String {
    var(key).unwrap_or_else(|| default.to_owned()).trim_end_matches('/').to_owned()
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let allowed_users = var("ALLOWED_USER_IDS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().with_context(|| format!("ALLOWED_USER_IDS 含有無效的 ID：{s}")))
            .collect::<Result<_>>()?;
        let default_formats = var("DEFAULT_FORMAT").unwrap_or_else(|| "kml".into());
        let default_formats = Formats::parse(&default_formats).context("DEFAULT_FORMAT 只能是 kml、gpx 或 all")?;
        Ok(Self {
            telegram_token: required("TELEGRAM_BOT_TOKEN")?,
            telegram_api_url: var("TELEGRAM_API_URL"),
            allowed_users,
            aero_key: var("AEROAPI_KEY"),
            aero_budget: parsed("AEROAPI_MONTHLY_BUDGET_USD", 4.5)?,
            aero_url: base_url("AEROAPI_BASE_URL", "https://aeroapi.flightaware.com/aeroapi"),
            opensky: var("OPENSKY_CLIENT_ID").zip(var("OPENSKY_CLIENT_SECRET")),
            opensky_url: base_url("OPENSKY_BASE_URL", "https://opensky-network.org/api"),
            opensky_auth_url: base_url("OPENSKY_AUTH_URL", "https://auth.opensky-network.org/auth/realms/opensky-network/protocol/openid-connect/token"),
            web_url: base_url("WEB_BASE_URL", "https://zh-tw.flightaware.com"),
            web_user_agent: var("WEB_USER_AGENT").unwrap_or_else(|| "Mozilla/5.0".into()),
            web_fallback: parsed("WEB_FALLBACK", true)?,
            web_probe_interval: Duration::from_secs(parsed("WEB_PROBE_INTERVAL_SECS", 10)?),
            web_probe_max: parsed("WEB_PROBE_MAX", 50)?,
            archive_search: parsed("ARCHIVE_SEARCH", true)?,
            default_formats,
            fill_gaps: parsed("FILL_GAPS", true)?,
            data_dir: var("DATA_DIR").unwrap_or_else(|| "data".into()).into(),
        })
    }
}
