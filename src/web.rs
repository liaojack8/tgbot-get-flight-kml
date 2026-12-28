//! 從 FlightAware 網站下載原始 KML。網址需要精確的表定時間，不確定時以 5 分鐘為單位往兩側嘗試。

use chrono::{DateTime, Duration, Utc};
use reqwest::header;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, ops::RangeInclusive};

use crate::config::Config;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Candidate {
    pub ident: String,
    pub time: DateTime<Utc>,
    pub origin: String,
    pub destination: String,
}

pub enum Fetch {
    Kml(String),
    Miss,
    /// 被限制或封鎖，應立即停止
    Blocked(u16),
}

pub struct Web {
    http: reqwest::Client,
    base: String,
}

impl Web {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(&cfg.web_user_agent)
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Self { http, base: cfg.web_url.clone() })
    }

    pub fn url(&self, c: &Candidate) -> String {
        format!("{}/live/flight/{}/history/{}/{}/{}/google_earth", self.base, c.ident, c.time.format("%Y%m%d/%H%MZ"), c.origin, c.destination)
    }

    pub async fn fetch(&self, c: &Candidate) -> reqwest::Result<Fetch> {
        let res = self.http.get(self.url(c)).send().await?;
        let status = res.status().as_u16();
        let kind = res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_lowercase();
        tracing::info!(time = %c.time, status, kind, "FlightAware KML attempt");
        if matches!(status, 401 | 403 | 429) {
            return Ok(Fetch::Blocked(status));
        }
        if status != 200 || !kind.contains("kml") {
            return Ok(Fetch::Miss);
        }
        Ok(Fetch::Kml(res.text().await?))
    }
}

/// 一般嘗試範圍（分鐘）
pub const NEAR: RangeInclusive<i64> = 0..=60;
/// 使用者按下「擴大範圍」後的嘗試範圍
pub const FAR: RangeInclusive<i64> = 65..=180;

/// 每個種子以 5 分鐘為單位由近到遠往兩側展開：0, +5, -5, +10, -10 …
pub fn probe_order(seeds: &[Candidate], range: RangeInclusive<i64>, max: usize) -> Vec<Candidate> {
    let offsets = range.step_by(5).flat_map(|m| [m, -m]);
    let mut seen = HashSet::new();
    offsets
        .flat_map(|m| seeds.iter().map(move |s| Candidate { time: s.time + Duration::minutes(m), ..s.clone() }))
        .filter(|c| seen.insert(c.clone()))
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_roll_over_midnight_and_dedupe() {
        let c = |t: &str| Candidate { ident: "SJX10".into(), time: t.parse().unwrap(), origin: "RCTP".into(), destination: "KONT".into() };
        let order = probe_order(&[c("2026-05-30T23:58:00Z")], NEAR, 100);
        assert_eq!(order.len(), 25);
        assert_eq!(order[1].time.format("%Y%m%d%H%M").to_string(), "202605310003");
        assert_eq!(order[2].time.format("%Y%m%d%H%M").to_string(), "202605302353");
        // 相差 5 分鐘的兩個種子，重疊的時間只試一次
        assert_eq!(probe_order(&[c("2026-05-30T10:00:00Z"), c("2026-05-30T10:05:00Z")], NEAR, 100).len(), 26);
        let far = probe_order(&[c("2026-05-30T10:00:00Z")], FAR, 100);
        assert_eq!((far.len(), far[0].time.format("%H%M").to_string()), (48, "1105".into()));
    }
}
