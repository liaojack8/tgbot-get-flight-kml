//! adsb.lol 每日全球 ADS-B 封存（GitHub Releases，ODbL 授權，免費）。
//!
//! 每天一份約 3 GB 的 tar，內含每架飛機一個 gzip 壓縮的 readsb trace JSON。
//! 這裡邊下載邊掃描，不寫入磁碟。

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{self, Read},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

use crate::{aero::Position, request::split_designator};

const RAW: &str = "https://raw.githubusercontent.com/adsblol";
/// 低於此高度（呎）視為接近機場，軌跡已完整
const LOW_FT: f64 = 6000.0;

#[derive(Debug, Clone)]
pub struct Query {
    /// 可能的呼號（ICAO 格式）或註冊編號
    pub names: Vec<String>,
    pub date: NaiveDate,
    /// 預期起飛時間；有的話可提早結束並排除前後一天的同班機
    pub expected: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct Found {
    pub hex: String,
    pub registration: Option<String>,
    pub aircraft_type: Option<String>,
    pub positions: Vec<Position>,
}

/// 掃描進度與取消旗標；`Found` 之前隨時可從另一個執行緒取消。
#[derive(Default)]
pub struct Progress {
    pub bytes: AtomicU64,
    pub cancelled: AtomicBool,
}

/// JX10 → [SJX10]；ICAO 呼號與註冊編號維持原樣。
pub fn callsigns(ident: &str) -> Vec<String> {
    static AIRLINES: &str = include_str!("../data/airlines.csv");
    let mapped: Vec<String> = match split_designator(ident) {
        Some((airline, number)) if airline.len() == 2 => AIRLINES
            .lines()
            .filter_map(|l| l.split_once(','))
            .filter(|(iata, _)| *iata == airline)
            .map(|(_, icao)| format!("{icao}{number}"))
            .collect(),
        _ => vec![],
    };
    // 不認識的航空公司代碼也原樣保留，讓使用者自行指定航線時仍可嘗試
    if mapped.is_empty() { vec![ident.to_owned()] } else { mapped }
}

// ---------- 下載 ----------

fn client() -> Result<reqwest::blocking::Client> {
    // timeout 只限制連線與單次讀取，不限制整體下載時間
    Ok(reqwest::blocking::Client::builder()
        .user_agent("flight-kml-bot")
        .connect_timeout(std::time::Duration::from_secs(20))
        .timeout(None)
        .tcp_keepalive(std::time::Duration::from_secs(30))
        .build()?)
}

/// 找出某天的下載網址；大檔會被切成 .aa/.ab…，需依序接起來。
fn release_urls(http: &reqwest::blocking::Client, date: NaiveDate) -> Result<Option<Vec<String>>> {
    let tag = date.format("/v%Y.%m.%d-planes-readsb-").to_string();
    // 年底的資料有時放在隔年的 repo
    for year in [date.year(), date.year() + 1] {
        for list in ["PREFERRED_RELEASES.txt", "ALL_RELEASES.txt"] {
            let res = http.get(format!("{RAW}/globe_history_{year}/main/{list}")).send()?;
            if res.status().as_u16() == 404 {
                break;
            }
            let text = res.error_for_status()?.text()?;
            let line = text
                .lines()
                .filter(|l| l.contains(&tag) && !l.contains("mlatonly"))
                .min_by_key(|l| !l.contains("-prod-"));
            if let Some(line) = line {
                return Ok(Some(line.split(',').map(|u| u.trim().to_owned()).collect()));
            }
        }
    }
    Ok(None)
}

/// 依序串接多個分割檔，連線中斷時從斷點續傳。
struct Download<'a> {
    http: &'a reqwest::blocking::Client,
    urls: std::vec::IntoIter<String>,
    current: Option<(String, u64)>,
    body: Option<reqwest::blocking::Response>,
    retries: u32,
    progress: &'a Progress,
}

impl<'a> Download<'a> {
    fn new(http: &'a reqwest::blocking::Client, urls: Vec<String>, progress: &'a Progress) -> Self {
        Self { http, urls: urls.into_iter(), current: None, body: None, retries: 0, progress }
    }
}

impl Read for Download<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.progress.cancelled.load(Relaxed) {
                return Err(io::Error::other("cancelled"));
            }
            if self.current.is_none() {
                match self.urls.next() {
                    Some(u) => self.current = Some((u, 0)),
                    None => return Ok(0),
                }
            }
            let (url, pos) = self.current.as_mut().unwrap();
            let step = (|| -> Result<usize> {
                if self.body.is_none() {
                    let res = self.http.get(&*url).header("Range", format!("bytes={pos}-")).send()?.error_for_status()?;
                    if *pos > 0 && res.status().as_u16() != 206 {
                        bail!("server does not support resuming");
                    }
                    self.body = Some(res);
                }
                Ok(self.body.as_mut().unwrap().read(buf)?)
            })();
            match step {
                Ok(0) => {
                    self.current = None;
                    self.body = None;
                }
                Ok(n) => {
                    *pos += n as u64;
                    self.retries = 0;
                    self.progress.bytes.fetch_add(n as u64, Relaxed);
                    return Ok(n);
                }
                Err(e) if self.retries < 5 => {
                    self.retries += 1;
                    self.body = None;
                    tracing::warn!(error = %e, pos, "archive download interrupted, resuming");
                    std::thread::sleep(std::time::Duration::from_secs(1 << self.retries));
                }
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
        }
    }
}

// ---------- trace 解析 ----------

#[derive(Deserialize)]
struct Trace {
    icao: String,
    r: Option<String>,
    t: Option<String>,
    timestamp: f64,
    #[serde(default)]
    trace: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Default)]
struct Leg {
    callsign: Option<String>,
    positions: Vec<Position>,
}

impl Leg {
    fn start(&self) -> DateTime<Utc> {
        self.positions[0].timestamp.unwrap()
    }
    fn starts_high(&self) -> bool {
        self.positions[0].altitude.is_none_or(|a| a * 100.0 > LOW_FT)
    }
    fn ends_high(&self) -> bool {
        self.positions.last().unwrap().altitude.is_none_or(|a| a * 100.0 > LOW_FT)
    }
}

fn legs(t: &Trace) -> Vec<Leg> {
    let mut out: Vec<Leg> = vec![Leg::default()];
    let mut last_alt: Option<f64> = None;
    for row in &t.trace {
        let num = |i: usize| row.get(i).and_then(Value::as_f64);
        let (Some(dt), Some(lat), Some(lon)) = (num(0), num(1), num(2)) else { continue };
        let ground = row.get(3).and_then(Value::as_str) == Some("ground");
        let alt = if ground { Some(0.0) } else { num(3) };
        let callsign = row.get(8).and_then(|a| a["flight"].as_str()).map(str::trim).filter(|s| !s.is_empty());
        // 只在低空採信「新航段」旗標，避免跨洋空窗被誤判成兩段
        let new_leg = num(6).unwrap_or(0.0) as i64 & 2 != 0 && alt.or(last_alt).is_none_or(|a| a < LOW_FT);
        let leg = out.last().unwrap();
        let renamed = callsign.is_some() && leg.callsign.is_some() && callsign != leg.callsign.as_deref();
        if (new_leg || renamed) && !leg.positions.is_empty() {
            out.push(Leg::default());
        }
        let leg = out.last_mut().unwrap();
        if leg.callsign.is_none() {
            leg.callsign = callsign.map(str::to_owned);
        }
        last_alt = alt.or(last_alt);
        let Some(timestamp) = DateTime::from_timestamp_millis(((t.timestamp + dt) * 1000.0) as i64) else { continue };
        leg.positions.push(Position { latitude: lat, longitude: lon, timestamp: Some(timestamp), altitude: alt.map(|a| a / 100.0), groundspeed: num(4) });
    }
    // 沒離開過地面的片段（滑行、停機）不是航班
    out.retain(|l| l.positions.len() > 1 && l.positions.iter().any(|p| p.altitude.is_some_and(|a| a > 0.0)));
    out
}

fn gunzip(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() * 6);
    flate2::read::GzDecoder::new(raw).read_to_end(&mut out).ok()?;
    Some(out)
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    memchr::memmem::find(haystack, needle.as_bytes()).is_some()
}

struct Hit {
    trace: Trace,
    legs: Vec<Leg>,
    index: usize,
}

impl Hit {
    fn leg(&self) -> &Leg {
        &self.legs[self.index]
    }
    fn distance(&self, expected: DateTime<Utc>) -> Duration {
        (self.leg().start() - expected).abs()
    }
}

fn matches(raw: &[u8], q: &Query) -> Vec<Hit> {
    let Some(json) = gunzip(raw) else { return vec![] };
    // 先做便宜的字串比對，只有極少數檔案需要完整解析
    if !q.names.iter().any(|n| contains(&json, &format!("\"{n} ")) || contains(&json, &format!("\"{n}\""))) {
        return vec![];
    }
    let Ok(trace) = serde_json::from_slice::<Trace>(&json) else { return vec![] };
    let legs = legs(&trace);
    let by_reg = trace.r.as_ref().is_some_and(|r| q.names.contains(r));
    (0..legs.len())
        .filter(|&i| by_reg || legs[i].callsign.as_ref().is_some_and(|c| q.names.contains(c)))
        .map(|index| Hit {
            trace: Trace { trace: vec![], icao: trace.icao.clone(), r: trace.r.clone(), t: trace.t.clone(), ..trace },
            legs: legs.clone(),
            index,
        })
        .collect()
}

// ---------- 搜尋 ----------

/// 逐一讀出 tar 內的 trace 檔；`stop` 設為 true 後停止下載。
fn scan<T: Send>(
    http: &reqwest::blocking::Client,
    date: NaiveDate,
    progress: &Progress,
    check: impl Fn(&str, &[u8]) -> Option<T> + Sync,
    enough: impl Fn(&T) -> bool + Sync,
) -> Result<Option<Vec<T>>> {
    let Some(urls) = release_urls(http, date)? else { return Ok(None) };
    tracing::info!(%date, "scanning adsb.lol archive");
    let mut archive = tar::Archive::new(Download::new(http, urls, progress));
    let stop = AtomicBool::new(false);
    let hits = std::sync::Mutex::new(Vec::new());
    let mut failure = None;
    // tar 只能循序讀取，解壓與比對則分給多個執行緒
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get());
    let (tx, rx) = std::sync::mpsc::sync_channel::<(String, Vec<u8>)>(workers * 4);
    let rx = std::sync::Mutex::new(rx);
    std::thread::scope(|scope| -> Result<()> {
        // tx 必須在此 closure 結束時釋放，worker 才會收工
        let tx = tx;
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let next = rx.lock().unwrap().recv();
                    let Ok((name, data)) = next else { break };
                    if let Some(hit) = check(&name, &data) {
                        if enough(&hit) {
                            stop.store(true, Relaxed);
                        }
                        hits.lock().unwrap().push(hit);
                    }
                }
            });
        }
        for entry in archive.entries()? {
            if stop.load(Relaxed) {
                break;
            }
            let read = entry.and_then(|mut e| {
                let name = e.path()?.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut data = Vec::new();
                if name.starts_with("trace_full_") {
                    e.read_to_end(&mut data)?;
                }
                Ok((name, data))
            });
            match read {
                Ok((_, data)) if data.is_empty() => {}
                Ok(file) => {
                    let _ = tx.send(file);
                }
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        Ok(())
    })?;
    let hits = hits.into_inner().unwrap();
    if let Some(e) = failure
        && !hits.iter().any(&enough)
    {
        return Err(e).context("下載 adsb.lol 封存失敗");
    }
    Ok(Some(hits))
}

/// 取得同一架飛機在另一天的航段。
fn day_legs(http: &reqwest::blocking::Client, date: NaiveDate, hex: &str, progress: &Progress) -> Result<Vec<Leg>> {
    let file = format!("trace_full_{hex}.json");
    let found = scan(http, date, progress, |name, raw| (name == file).then(|| serde_json::from_slice::<Trace>(&gunzip(raw)?).ok()).flatten(), |_| true)?;
    Ok(found.and_then(|v| v.into_iter().next()).map(|t| legs(&t)).unwrap_or_default())
}

/// `Ok(Err(理由))` 表示正常執行但沒有結果。
pub fn search(q: &Query, progress: &Arc<Progress>) -> Result<std::result::Result<Found, String>> {
    let http = client()?;
    let close = |h: &Hit| q.expected.is_some_and(|t| h.distance(t) < Duration::hours(6));
    let hits = scan(&http, q.date, progress, |_, raw| Some(matches(raw, q)).filter(|v| !v.is_empty()), |v| v.iter().any(close))?;
    let Some(hits) = hits else {
        return Ok(Err(format!("adsb.lol 沒有 {} 的封存（最早約 2023 年 2 月，最新通常為前一天）。", q.date)));
    };
    let hits = hits.into_iter().flatten();
    let best = match q.expected {
        // 同班機前一天的尾段也會出現，故限制在合理範圍；跨日航班只會看到當天部分，放寬到 18 小時
        Some(t) => hits.filter(|h| h.distance(t) < Duration::hours(18)).min_by_key(|h| h.distance(t)),
        None => hits.max_by_key(|h| h.leg().positions.len()),
    };
    let Some(Hit { trace, legs: all, index }) = best else {
        return Ok(Err(format!("adsb.lol 於 {} (UTC) 的封存中找不到 {}，可能是當時沒有地面站收到訊號，或廣播的呼號與航班號不同。", q.date, q.names.join("、"))));
    };
    let last = index + 1 == all.len();
    let leg = all.into_iter().nth(index).unwrap();
    let same = |l: &Leg| l.callsign.is_none() || l.callsign == leg.callsign;
    let mut positions = leg.positions.clone();
    // 航班跨越 UTC 午夜時，另一半在相鄰日期的檔案裡
    if index == 0 && leg.starts_high() {
        let prev = day_legs(&http, q.date - Duration::days(1), &trace.icao, progress)?;
        if let Some(p) = prev.into_iter().next_back().filter(|l| same(l) && l.ends_high()) {
            positions.splice(0..0, p.positions);
        }
    }
    if last && leg.ends_high() {
        let next = day_legs(&http, q.date + Duration::days(1), &trace.icao, progress)?;
        if let Some(n) = next.into_iter().next().filter(|l| same(l) && l.starts_high()) {
            positions.extend(n.positions);
        }
    }
    Ok(Ok(Found { hex: trace.icao, registration: trace.r, aircraft_type: trace.t, positions }))
}

/// 確保 future 被取消（/cancel）時，背景執行緒也會停止下載。
struct StopOnDrop(Arc<Progress>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Relaxed);
    }
}

pub async fn search_async(q: Query, progress: Arc<Progress>) -> Result<std::result::Result<Found, String>> {
    // 一次只掃描一份，避免塞滿頻寬與 CPU
    static ONE: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| tokio::sync::Semaphore::new(1));
    let _permit = ONE.acquire().await?;
    let _stop = StopOnDrop(progress.clone());
    tokio::task::spawn_blocking(move || search(&q, &progress)).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn trace(rows: Value) -> Trace {
        serde_json::from_value(json!({"icao": "899123", "r": "B-58502", "t": "A359", "timestamp": 1780000000.0, "trace": rows})).unwrap()
    }

    #[test]
    fn maps_iata_to_icao() {
        assert_eq!(callsigns("JX10"), ["SJX10"]);
        assert_eq!(callsigns("SJX10"), ["SJX10"]);
        assert_eq!(callsigns("B-58502"), ["B-58502"]);
        assert_eq!(callsigns("ZZ9"), ["ZZ9"]);
    }

    #[test]
    fn splits_legs_on_the_ground_only() {
        let f = |s: &str| json!({"flight": s});
        let l = legs(&trace(json!([
            [0, 25.0, 121.0, "ground", 10, 0, 0, null, f("SJX9    ")],
            [10, 25.1, 121.1, 5000, 200, 0, 0, null, null],
            [100, 25.2, 121.2, "ground", 10, 0, 2, null, f("SJX10   ")],
            [200, 25.3, 121.3, 3000, 200, 0, 0, null, null],
            [9000, 40.0, 170.0, 35000, 500, 0, 2, null, null],
            [9100, 40.0, 171.0, null, 500, 0, 0, null, null]
        ])));
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].callsign.as_deref(), Some("SJX10"));
        assert_eq!(l[1].positions.len(), 4, "跨洋空窗不應切斷航段");
        assert!(!l[1].starts_high() && l[1].ends_high());
    }

    #[test]
    fn callsign_match_is_exact() {
        use std::io::Write;
        let gz = |s: &str| {
            let mut e = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
            let body = json!({"icao": "899123", "timestamp": 0.0, "trace": [[0, 1.0, 1.0, 100, 1, 0, 0, null, {"flight": s}], [1, 1.0, 1.1, 100, 1, 0, 0, null, null]]});
            e.write_all(body.to_string().as_bytes()).unwrap();
            e.finish().unwrap()
        };
        let q = Query { names: vec!["SJX10".into()], date: NaiveDate::MIN, expected: None };
        assert_eq!(matches(&gz("SJX10   "), &q).len(), 1);
        assert_eq!(matches(&gz("SJX101  "), &q).len(), 0);
    }
}
