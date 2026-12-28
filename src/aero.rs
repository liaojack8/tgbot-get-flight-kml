//! FlightAware AeroAPI v4 client（只包含用得到的端點）。

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, Offset, SecondsFormat, Utc};
use reqwest::{StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::VecDeque, fmt};
use tokio::sync::Mutex;

use crate::request::split_designator;

/// `/flights/*` 只提供最近 10 天；更早的 `/history/*` 需付費方案，因此本程式完全不使用。
pub const RECENT_DAYS: i64 = 10;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Airport {
    pub code: Option<String>,
    pub code_icao: Option<String>,
    pub timezone: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Flight {
    pub fa_flight_id: String,
    pub ident: String,
    pub ident_iata: Option<String>,
    pub atc_ident: Option<String>,
    pub registration: Option<String>,
    pub aircraft_type: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub diverted: bool,
    pub progress_percent: Option<i64>,
    pub origin: Option<Airport>,
    pub destination: Option<Airport>,
    pub scheduled_out: Option<DateTime<Utc>>,
    pub scheduled_off: Option<DateTime<Utc>>,
    pub actual_out: Option<DateTime<Utc>>,
    pub actual_off: Option<DateTime<Utc>>,
    pub estimated_on: Option<DateTime<Utc>>,
    pub actual_on: Option<DateTime<Utc>>,
    pub actual_in: Option<DateTime<Utc>>,
}

impl Flight {
    pub fn completed(&self) -> bool {
        self.departed() && (self.actual_in.is_some() || self.actual_on.is_some() || self.progress_percent == Some(100))
    }
    pub fn departed(&self) -> bool {
        self.actual_out.is_some() || self.actual_off.is_some()
    }
    /// 表定出發時間；沒有表定資料（如私人飛機）時用實際時間。
    pub fn departure(&self) -> Option<DateTime<Utc>> {
        self.scheduled_out.or(self.scheduled_off).or(self.actual_out).or(self.actual_off)
    }
    pub fn origin_icao(&self) -> Option<&str> {
        self.origin.as_ref()?.code_icao.as_deref()
    }
    pub fn destination_icao(&self) -> Option<&str> {
        self.destination.as_ref()?.code_icao.as_deref()
    }
    pub fn origin_tz(&self) -> chrono_tz::Tz {
        self.origin.as_ref().and_then(|a| a.timezone.as_deref()).and_then(|t| t.parse().ok()).unwrap_or(chrono_tz::UTC)
    }
    pub fn local_departure(&self) -> Option<DateTime<FixedOffset>> {
        self.departure().map(|t| {
            let local = t.with_timezone(&self.origin_tz());
            local.with_timezone(&local.offset().fix())
        })
    }
    pub fn local_date(&self) -> Option<NaiveDate> {
        self.local_departure().map(|t| t.date_naive())
    }
    pub fn route(&self) -> String {
        let code = |a: &Option<Airport>| {
            a.as_ref().and_then(|a| a.code_icao.clone().or(a.code.clone())).unwrap_or_else(|| "未知".into())
        };
        format!("{} → {}", code(&self.origin), code(&self.destination))
    }
    pub fn name(&self) -> &str {
        self.ident_iata.as_deref().unwrap_or(&self.ident)
    }
    /// 例：`JX10 05/30 20:05 RCTP → KSFO`（出發地當地時間）
    pub fn label(&self) -> String {
        let t = self.local_departure().map(|t| t.format("%m/%d %H:%M").to_string()).unwrap_or_default();
        format!("{} {t} {}", self.name(), self.route())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Position {
    pub latitude: f64,
    pub longitude: f64,
    pub timestamp: Option<DateTime<Utc>>,
    /// 百呎
    pub altitude: Option<f64>,
    /// 節
    pub groundspeed: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Scheduled {
    pub ident: String,
    pub ident_icao: Option<String>,
    /// 共掛班號時，實際執飛的班號
    pub actual_ident_icao: Option<String>,
    pub scheduled_out: DateTime<Utc>,
    pub origin_icao: Option<String>,
    pub destination_icao: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub total_calls: u64,
    #[serde(default)]
    pub total_pages: u64,
    #[serde(default)]
    pub total_cost: f64,
}

#[derive(Debug)]
pub enum AeroError {
    Status(StatusCode, String),
    /// 為避免產生費用而主動拒絕
    Budget(String),
    Other(String),
}

impl AeroError {
    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Status(s, _) if [401, 402, 403].contains(&s.as_u16()))
    }
}

impl fmt::Display for AeroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(s, _) if s.as_u16() == 429 => write!(f, "AeroAPI 請求過於頻繁或額度已用完 (429)，請稍後再試。"),
            Self::Status(s, _) if self.is_denied() => write!(f, "AeroAPI 拒絕存取 ({})，請檢查 API Key 或方案權限。", s.as_u16()),
            Self::Status(s, detail) => write!(f, "AeroAPI 回應錯誤 ({}) {detail}", s.as_u16()),
            Self::Budget(e) => write!(f, "{e}"),
            Self::Other(e) => write!(f, "無法連線至 AeroAPI：{e}"),
        }
    }
}
impl std::error::Error for AeroError {}

type Result<T> = std::result::Result<T, AeroError>;
type Query = Vec<(&'static str, String)>;

/// 官方用量每 10 分鐘才更新，這段時間內的呼叫由本機自行估算。
const USAGE_LAG: Duration = Duration::minutes(20);
/// 單次呼叫的保守估價（高於已知單價），只用於上述空窗期。
const ASSUMED_COST: f64 = 0.02;

#[derive(Default)]
struct Ledger {
    reported: f64,
    checked_at: Option<DateTime<Utc>>,
    recent_calls: VecDeque<DateTime<Utc>>,
}

pub struct Aero {
    http: reqwest::Client,
    base: String,
    enabled: bool,
    budget: f64,
    ledger: Mutex<Ledger>,
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl Aero {
    pub fn new(base: &str, key: Option<&str>, budget: f64) -> anyhow::Result<Self> {
        let mut value = header::HeaderValue::from_str(key.unwrap_or_default())?;
        value.set_sensitive(true);
        let http = reqwest::Client::builder()
            .default_headers(header::HeaderMap::from_iter([(header::HeaderName::from_static("x-apikey"), value)]))
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self { http, base: base.to_owned(), enabled: key.is_some(), budget, ledger: Mutex::default() })
    }

    /// 額度保險絲：本月用量接近上限、或無法確認用量時，一律不呼叫。
    async fn reserve(&self) -> Result<()> {
        let mut ledger = self.ledger.lock().await;
        let now = Utc::now();
        if ledger.checked_at.is_none_or(|t| now - t > Duration::minutes(10) || t.month() != now.month()) {
            let usage = self.usage().await.map_err(|e| match e {
                AeroError::Budget(_) => e,
                AeroError::Status(s, _) if s.as_u16() != 429 => e,
                e => AeroError::Budget(format!("無法確認 AeroAPI 免費額度用量，為避免產生費用已停止呼叫。（{e}）")),
            })?;
            ledger.reported = usage.total_cost;
            ledger.checked_at = Some(now);
        }
        while ledger.recent_calls.front().is_some_and(|t| now - *t > USAGE_LAG) {
            ledger.recent_calls.pop_front();
        }
        let projected = ledger.reported + (ledger.recent_calls.len() + 1) as f64 * ASSUMED_COST;
        if projected > self.budget {
            return Err(AeroError::Budget(format!(
                "AeroAPI 本月免費額度即將用完（已用 ${:.2}，上限設為 ${:.2}），為避免產生費用已停止呼叫。",
                ledger.reported, self.budget
            )));
        }
        ledger.recent_calls.push_back(now);
        Ok(())
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &Query) -> Result<T> {
        self.reserve().await?;
        self.send(path, query).await
    }

    async fn send<T: DeserializeOwned>(&self, path: &str, query: &Query) -> Result<T> {
        let other = |e: reqwest::Error| AeroError::Other(e.without_url().to_string());
        let mut attempt = 0;
        loop {
            attempt += 1;
            tracing::info!(path, "AeroAPI request");
            let res = self.http.get(format!("{}{path}", self.base)).query(query).send().await.map_err(other)?;
            let status = res.status();
            if status.is_success() {
                return res.json().await.map_err(other);
            }
            if status.as_u16() == 429 && attempt < 3 {
                let wait = res.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(20u64);
                tracing::warn!(wait, "AeroAPI rate limited, retrying");
                tokio::time::sleep(std::time::Duration::from_secs(wait.clamp(1, 60))).await;
                continue;
            }
            let body: serde_json::Value = res.json().await.unwrap_or_default();
            let detail = body["detail"].as_str().unwrap_or_default().to_owned();
            tracing::warn!(path, %status, detail, "AeroAPI error");
            return Err(AeroError::Status(status, detail));
        }
    }

    pub async fn flights(&self, ident: &str, window: Option<(DateTime<Utc>, DateTime<Utc>)>) -> Result<Vec<Flight>> {
        #[derive(Deserialize)]
        struct Body {
            flights: Vec<Flight>,
        }
        let mut query = Query::new();
        // API 預設會優先把代號當成註冊編號，明確指定可避免誤判
        if split_designator(ident).is_some() {
            query.push(("ident_type", "designator".into()));
        }
        let now = Utc::now();
        let (start, end) = match window {
            Some((s, e)) => (Some(s.max(recent_limit())), e.min(now + Duration::hours(47))),
            // 排除未來班次，避免第一頁被佔滿
            None => (None, now + Duration::hours(1)),
        };
        if let Some(s) = start {
            query.push(("start", iso(s)));
        }
        query.push(("end", iso(end)));
        Ok(self.get::<Body>(&format!("/flights/{ident}"), &query).await?.flights)
    }

    pub async fn flight_by_id(&self, id: &str) -> Result<Option<Flight>> {
        #[derive(Deserialize)]
        struct Body {
            flights: Vec<Flight>,
        }
        let query = vec![("ident_type", "fa_flight_id".to_owned())];
        let flights = self.get::<Body>(&format!("/flights/{id}"), &query).await?.flights;
        Ok(pick_leg(flights))
    }

    pub async fn track(&self, flight: &Flight) -> Result<Vec<Position>> {
        #[derive(Deserialize)]
        struct Body {
            positions: Vec<Position>,
        }
        Ok(self.get::<Body>(&format!("/flights/{}/track", flight.fa_flight_id), &Query::new()).await?.positions)
    }

    pub async fn schedules(&self, airline: &str, number: &str, window: (DateTime<Utc>, DateTime<Utc>)) -> Result<Vec<Scheduled>> {
        #[derive(Deserialize)]
        struct Body {
            scheduled: Vec<Scheduled>,
        }
        let query = vec![("airline", airline.to_owned()), ("flight_number", number.to_owned())];
        let path = format!("/schedules/{}/{}", iso(window.0), iso(window.1));
        Ok(self.get::<Body>(&path, &query).await?.scheduled)
    }

    /// 本月（UTC）用量。
    pub async fn usage(&self) -> Result<Usage> {
        if !self.enabled {
            return Err(AeroError::Budget("未設定 AEROAPI_KEY，只使用其他免費來源。".into()));
        }
        let start = Utc::now().format("%Y-%m-01T00:00:00Z").to_string();
        // 同一帳號若有多把 key 共用免費額度，要一起計入
        self.send("/account/usage", &vec![("start", start), ("all_keys", "true".into())]).await
    }
}

pub fn recent_limit() -> DateTime<Utc> {
    Utc::now() - Duration::days(RECENT_DAYS) + Duration::minutes(5)
}

/// 轉降航班會有多筆相同的 fa_flight_id，優先取已完成的那一筆。
fn pick_leg(flights: Vec<Flight>) -> Option<Flight> {
    flights.into_iter().max_by_key(|f| (f.completed(), f.departed()))
}

pub fn dedup(flights: Vec<Flight>) -> Vec<Flight> {
    let mut out: Vec<Flight> = Vec::new();
    for f in flights {
        match out.iter_mut().find(|o| o.fa_flight_id == f.fa_flight_id) {
            Some(o) if (f.completed(), f.departed()) > (o.completed(), o.departed()) => *o = f,
            Some(_) => {}
            None => out.push(f),
        }
    }
    out
}
