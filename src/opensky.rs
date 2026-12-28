//! OpenSky Network：免費、非商業用途。軌跡僅保留 30 天，需要（免費）註冊的 API client。

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::{aero::Position, config::Config};

pub const TRACK_DAYS: i64 = 30;

pub struct OpenSky {
    http: reqwest::Client,
    api: String,
    auth: String,
    id: String,
    secret: String,
    token: Mutex<Option<(String, DateTime<Utc>)>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Departure {
    pub icao24: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub callsign: Option<String>,
}

impl Departure {
    pub fn takeoff(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(self.first_seen, 0).unwrap_or_default()
    }

    /// 由實際起飛時間推估表定離場時間：扣掉約 15 分鐘滑行，對齊到 5 分鐘。
    pub fn likely_schedule(&self) -> DateTime<Utc> {
        let t = self.first_seen - 15 * 60;
        DateTime::from_timestamp(t - t.rem_euclid(300), 0).unwrap_or_default()
    }
}

impl OpenSky {
    /// 沒有設定帳號時回傳 None。
    pub fn new(cfg: &Config) -> Result<Option<Self>> {
        let Some((id, secret)) = cfg.opensky.clone() else { return Ok(None) };
        let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build()?;
        Ok(Some(Self { http, api: cfg.opensky_url.clone(), auth: cfg.opensky_auth_url.clone(), id, secret, token: Mutex::default() }))
    }

    async fn token(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: Option<i64>,
        }
        let mut cached = self.token.lock().await;
        if let Some((t, _)) = cached.as_ref().filter(|(_, exp)| *exp > Utc::now()) {
            return Ok(t.clone());
        }
        let form = [("grant_type", "client_credentials"), ("client_id", &self.id), ("client_secret", &self.secret)];
        let res = self.http.post(&self.auth).form(&form).send().await?.error_for_status().context("OpenSky 登入失敗")?;
        let t: Token = res.json().await?;
        *cached = Some((t.access_token.clone(), Utc::now() + Duration::seconds(t.expires_in.unwrap_or(1800) - 60)));
        Ok(t.access_token)
    }

    /// 查無資料時 OpenSky 回傳 404，對應為 None。
    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<Option<T>> {
        let token = self.token().await?;
        let res = self.http.get(format!("{}{path}", self.api)).bearer_auth(token).query(query).send().await?;
        tracing::info!(path, status = %res.status(), "OpenSky request");
        match res.status().as_u16() {
            404 => Ok(None),
            429 => bail!("OpenSky 今日免費額度已用完"),
            _ => Ok(Some(res.error_for_status()?.json().await?)),
        }
    }

    /// 區間內（最長 2 天）從 `airport` 起飛且呼號相符的航班，由舊到新。
    pub async fn departures(&self, airport: &str, names: &[String], begin: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<Departure>> {
        let query = [("airport", airport.to_owned()), ("begin", begin.timestamp().to_string()), ("end", end.timestamp().to_string())];
        let list: Vec<Departure> = self.get("/flights/departure", &query).await?.unwrap_or_default();
        let mut list: Vec<_> = list.into_iter().filter(|d| d.callsign.as_ref().is_some_and(|c| names.iter().any(|n| n == c.trim()))).collect();
        list.sort_by_key(|d| d.first_seen);
        Ok(list)
    }

    pub async fn track(&self, d: &Departure) -> Result<Vec<Position>> {
        #[derive(Deserialize)]
        struct Track {
            path: Vec<Vec<Value>>,
        }
        let time = (d.first_seen + d.last_seen) / 2;
        let track: Option<Track> = self.get("/tracks/all", &[("icao24", d.icao24.clone()), ("time", time.to_string())]).await?;
        // path 欄位：[time, latitude, longitude, baro_altitude(m), true_track, on_ground]
        let point = |r: Vec<Value>| {
            let n = |i: usize| r.get(i).and_then(Value::as_f64);
            Some(Position {
                timestamp: DateTime::from_timestamp(n(0)? as i64, 0),
                latitude: n(1)?,
                longitude: n(2)?,
                altitude: n(3).map(|m| m / 0.3048 / 100.0),
                groundspeed: None,
            })
        };
        Ok(track.map(|t| t.path.into_iter().filter_map(point).collect()).unwrap_or_default())
    }
}
