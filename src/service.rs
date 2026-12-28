//! 依序嘗試各個免費來源，把一個查詢變成檔案。

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
};

use crate::{
    aero::{Aero, AeroError, Flight, Position, dedup, recent_limit},
    archive,
    config::Config,
    export::{self, Point},
    opensky::{self, Departure, OpenSky},
    request::{Formats, Request, When, split_designator},
    routes,
    web::{self, Candidate, Fetch, Web, probe_order},
};

pub struct Files {
    pub files: Vec<(String, Vec<u8>)>,
    pub caption: String,
}

pub enum Outcome {
    Files(Files),
    /// 同一天有多班，請使用者選
    Choose(Vec<Flight>),
    /// 尚未完成（未起飛或飛行中），可以改為降落後通知
    Pending(Box<Flight>),
    /// 一般來源都找不到；有 query 時可改搜尋 adsb.lol 封存
    NotFound(String, Option<archive::Query>),
    /// 同上，但還可以擴大網址猜測的時間範圍
    TryWider(String, Candidate, Option<archive::Query>),
}

/// 回報進度給使用者。
pub trait Reporter: Send + Sync {
    fn report(&self, text: String) -> impl Future<Output = ()> + Send;
}

type Cached<T> = (DateTime<Utc>, T);

pub struct Service {
    pub cfg: Config,
    pub aero: Aero,
    web: Web,
    opensky: Option<OpenSky>,
    http: reqwest::Client,
    /// 快取航班資訊以節省 AeroAPI 免費額度
    flights: Mutex<HashMap<String, Flight>>,
    templates: Mutex<HashMap<String, Cached<Option<Flight>>>>,
    /// 成功下載過的精確時間，同航班下次優先使用
    learned: Mutex<Vec<Candidate>>,
}

fn matching(flights: Vec<Flight>, when: When) -> Vec<Flight> {
    match when {
        When::Latest => flights,
        When::LocalDate(d) => flights.into_iter().filter(|f| f.local_date() == Some(d)).collect(),
        When::Instant(t) => {
            let distance = |f: &Flight| {
                [f.scheduled_out, f.scheduled_off, f.actual_off].into_iter().flatten().map(|x| (x - t).abs()).min().unwrap_or(Duration::MAX)
            };
            flights.into_iter().min_by_key(distance).filter(|f| distance(f) <= Duration::hours(2)).into_iter().collect()
        }
    }
}

/// 把最近一班的「當地起飛時刻」套到指定日期，自動處理日光節約時間。
fn same_local_time_on(template: &Flight, date: NaiveDate) -> Option<DateTime<Utc>> {
    let tz = template.origin_tz();
    let time = template.departure()?.with_timezone(&tz).time();
    tz.from_local_datetime(&date.and_time(time)).earliest().map(|t| t.to_utc())
}

impl Service {
    pub fn new(cfg: Config) -> Result<Self> {
        Ok(Self {
            aero: Aero::new(&cfg.aero_url, cfg.aero_key.as_deref(), cfg.aero_budget)?,
            web: Web::new(&cfg)?,
            opensky: OpenSky::new(&cfg)?,
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?,
            flights: Mutex::default(),
            templates: Mutex::default(),
            learned: Mutex::new(std::fs::read(cfg.data_dir.join("learned.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()),
            cfg,
        })
    }

    fn remember(&self, flights: &[Flight]) {
        let mut cache = self.flights.lock().unwrap();
        if cache.len() > 500 {
            cache.clear();
        }
        cache.extend(flights.iter().map(|f| (f.fa_flight_id.clone(), f.clone())));
    }

    /// 最近的航班（新到舊）。
    pub async fn recent(&self, ident: &str) -> Result<Vec<Flight>, AeroError> {
        let flights = dedup(self.aero.flights(ident, None).await?);
        self.remember(&flights);
        Ok(flights)
    }

    pub async fn flight(&self, id: &str, fresh: bool) -> Result<Option<Flight>, AeroError> {
        let cached = self.flights.lock().unwrap().get(id).filter(|f| f.completed() && !fresh).cloned();
        if cached.is_some() {
            return Ok(cached);
        }
        let flight = self.aero.flight_by_id(id).await?;
        self.remember(flight.as_slice());
        Ok(flight)
    }

    /// 用來推測歷史航班航線與時刻的範本。
    async fn template(&self, ident: &str) -> Result<Option<Flight>, AeroError> {
        if let Some((at, f)) = self.templates.lock().unwrap().get(ident)
            && Utc::now() - *at < Duration::hours(6)
        {
            return Ok(f.clone());
        }
        let found = self.recent(ident).await?.into_iter().find(|f| f.origin_icao().is_some() && f.destination_icao().is_some());
        self.templates.lock().unwrap().insert(ident.to_owned(), (Utc::now(), found.clone()));
        Ok(found)
    }

    pub async fn fetch(&self, req: &Request, status: &impl Reporter) -> Outcome {
        let window = req.when.window();
        let mut notes = Vec::new();
        if window.is_some_and(|(start, _)| start > Utc::now() + Duration::days(2)) {
            return Outcome::NotFound("這個日期還沒到。".into(), None);
        }
        if window.is_none_or(|(_, end)| end > recent_limit()) {
            status.report(format!("🔎 正在向 AeroAPI 查詢 {}…", req.ident)).await;
            match self.aero.flights(&req.ident, window).await {
                Ok(flights) => {
                    let mut found = matching(dedup(flights), req.when);
                    self.remember(&found);
                    if req.when == When::Latest {
                        // 已完成的優先，否則取飛行中的
                        let pick = found.iter().position(Flight::completed).or_else(|| found.iter().position(Flight::departed));
                        found = pick.map(|i| found.swap_remove(i)).into_iter().collect();
                    }
                    match found.len() {
                        0 if window.is_none_or(|(start, _)| start >= recent_limit()) => {
                            return Outcome::NotFound(
                                format!("找不到 {} 的航班紀錄。\n日期以出發地當地時間為準；可用 /recent {} 查看最近的班次。", req.ident, req.ident),
                                None,
                            );
                        }
                        0 => {}
                        1 => {
                            let f = found.remove(0);
                            if f.cancelled && !f.departed() {
                                return Outcome::NotFound(format!("❌ {} 已取消。", f.label()), None);
                            }
                            if !f.completed() {
                                return Outcome::Pending(Box::new(f));
                            }
                            match self.export_flight(&f, req.formats).await {
                                Ok(files) => return Outcome::Files(files),
                                Err(e) => notes.push(e),
                            }
                        }
                        _ => return Outcome::Choose(found),
                    }
                }
                Err(e) => notes.push(e.to_string()),
            }
            if req.when == When::Latest {
                // AeroAPI 不可用時，改由 OpenSky 找出最近一班的日期
                if let Some(date) = self.latest_date(&req.ident, status).await {
                    return self.historic(&Request { when: When::LocalDate(date), ..req.clone() }, notes, status).await;
                }
                notes.push("可以改為指定日期，讓機器人使用其他免費來源，例如：JX10 20260530".into());
                return Outcome::NotFound(notes.join("\n"), None);
            }
        }
        self.historic(req, notes, status).await
    }

    /// 下載 AeroAPI 軌跡並轉檔。
    pub async fn export_flight(&self, f: &Flight, formats: Formats) -> Result<Files, String> {
        let positions = self.aero.track(f).await.map_err(|e| e.to_string())?;
        let date = f.local_date().map(|d| d.format("%Y%m%d").to_string()).unwrap_or_default();
        let stem = format!("{}_{}_{}_{date}", f.ident, f.origin_icao().unwrap_or("UNKNOWN"), f.destination_icao().unwrap_or("UNKNOWN"));
        let mut title = f.label();
        if f.diverted {
            title += "（轉降）";
        }
        let aircraft = [f.aircraft_type.as_deref(), f.registration.as_deref()];
        self.build(&stem, &title, aircraft, &positions, formats, "FlightAware AeroAPI")
    }

    fn build(&self, stem: &str, title: &str, aircraft: [Option<&str>; 2], positions: &[Position], formats: Formats, source: &str) -> Result<Files, String> {
        let raw = export::points(positions);
        if raw.len() < 2 {
            return Err(format!("{title} 有紀錄，但沒有座標點。"));
        }
        let stats = export::stats(positions, &raw);
        let (points, gaps) = if self.cfg.fill_gaps { export::fill_gaps(&raw) } else { (raw.clone(), 0) };
        let mut caption = format!("✅ {title}\n");
        let aircraft: Vec<_> = aircraft.into_iter().flatten().collect();
        if !aircraft.is_empty() {
            caption += &format!("機型：{}\n", aircraft.join(" / "));
        }
        if let (Some(a), Some(b)) = (raw[0].time, raw[raw.len() - 1].time) {
            let m = (b - a).num_minutes();
            caption += &format!("時間：{}Z – {}Z（{}h{:02}m）\n", a.format("%m/%d %H:%M"), b.format("%m/%d %H:%M"), m / 60, m % 60);
        }
        caption += &format!("距離：{:.0} km｜最高：{:.0} ft", stats.distance_km, stats.max_alt_ft);
        if stats.max_speed_kt > 0.0 {
            caption += &format!("｜最快：{:.0} kt", stats.max_speed_kt);
        }
        caption += &format!("\n軌跡點：{}", stats.points);
        if gaps > 0 {
            caption += &format!("（{gaps} 段收訊空窗以大圓航線補上）");
        }
        caption += &format!("\n來源：{source}");
        Ok(Files { files: render(stem, title, &points, formats), caption })
    }

    /// 不靠 AeroAPI 的航線範本（沒有時刻）。
    async fn free_template(&self, ident: &str) -> Option<Flight> {
        routes::lookup(&self.http, &archive::callsigns(ident)).await.unwrap_or_else(|e| {
            tracing::warn!("route lookup: {e:#}");
            None
        })
    }

    /// 最近一班已降落航班的當地出發日期；OpenSky 的航班資料每晚更新，故往回找 4 天。
    async fn latest_date(&self, ident: &str, status: &impl Reporter) -> Option<NaiveDate> {
        let sky = self.opensky.as_ref()?;
        status.report(format!("🔎 AeroAPI 無法使用，改向 OpenSky 查詢 {ident} 最近班次…")).await;
        let template = self.free_template(ident).await?;
        let now = Utc::now();
        for days in [0, 2] {
            let end = now - Duration::days(days);
            match sky.departures(template.origin_icao()?, std::slice::from_ref(&template.ident), end - Duration::days(2), end).await {
                Ok(list) => {
                    if let Some(d) = list.iter().rev().find(|d| d.last_seen < (now - Duration::hours(1)).timestamp()) {
                        return Some(d.takeoff().with_timezone(&template.origin_tz()).date_naive());
                    }
                }
                Err(e) => {
                    tracing::warn!("OpenSky: {e:#}");
                    return None;
                }
            }
        }
        None
    }

    /// 向 OpenSky 查詢指定日期（或時刻）的實際起飛紀錄。
    async fn locate(&self, sky: &OpenSky, req: &Request, names: &[String], template: &Flight) -> Result<Option<Departure>> {
        let Some(origin) = template.origin_icao() else { return Ok(None) };
        let (begin, end) = match req.when {
            When::Latest => return Ok(None),
            When::Instant(t) => (t - Duration::hours(3), t + Duration::hours(6)),
            When::LocalDate(d) => {
                let tz = template.origin_tz();
                let Some(start) = tz.from_local_datetime(&d.and_time(NaiveTime::MIN)).earliest() else { return Ok(None) };
                // 多抓 3 小時，涵蓋延誤到午夜後才起飛的班次
                (start.to_utc(), start.to_utc() + Duration::hours(27))
            }
        };
        if begin > Utc::now() {
            return Ok(None);
        }
        Ok(sky.departures(origin, names, begin, end.min(Utc::now())).await?.into_iter().next())
    }

    async fn historic(&self, req: &Request, mut notes: Vec<String>, status: &impl Reporter) -> Outcome {
        // 航線與時間都由使用者指定時，不必花額度查範本
        let template = if req.route.is_some() && matches!(req.when, When::Instant(_)) {
            None
        } else {
            status.report(format!("🔎 正在查詢 {} 的航線與表定時間…", req.ident)).await;
            self.template(&req.ident).await.unwrap_or_else(|e| {
                notes.push(e.to_string());
                None
            })
        };
        // AeroAPI 查不到或額度用盡時，改用公開航線表
        let template = match (template, &req.route) {
            (Some(t), _) => Some(t),
            (None, Some((o, d))) => archive::callsigns(&req.ident).first().map(|n| routes::template(n, o, d)),
            (None, None) => self.free_template(&req.ident).await,
        };
        let mut names = match &template {
            Some(t) if t.departure().is_some() => vec![t.ident.clone()],
            Some(t) => {
                let mut all = archive::callsigns(&req.ident);
                all.retain(|n| *n != t.ident);
                all.insert(0, t.ident.clone());
                all
            }
            None => archive::callsigns(&req.ident),
        };
        if let Some(atc) = template.as_ref().and_then(|t| t.atc_ident.clone()).filter(|a| !names.contains(a)) {
            names.push(atc);
        }
        let route = req.route.clone().or_else(|| {
            let t = template.as_ref()?;
            Some((t.origin_icao()?.to_owned(), t.destination_icao()?.to_owned()))
        });
        let mut located = None;
        if let (Some(sky), Some(t)) = (&self.opensky, &template) {
            status.report(format!("🔎 正在向 OpenSky 查詢 {} 的實際起飛時間…", req.ident)).await;
            match self.locate(sky, req, &names, t).await {
                Ok(d) => located = d,
                Err(e) => {
                    tracing::warn!("OpenSky: {e:#}");
                    notes.push(format!("OpenSky 查詢失敗：{e}"));
                }
            }
        }
        let seeds = self.seeds(req, &names, template.as_ref(), route.as_ref(), located.as_ref(), &mut notes).await;
        let expected = match req.when {
            When::Instant(t) => Some(t),
            _ => located.as_ref().map(Departure::takeoff).or(seeds.first().map(|s| s.time)),
        };

        let mut wider = None;
        if self.cfg.web_fallback && !seeds.is_empty() {
            // 使用者指定精確時間時不猜測
            let exact = matches!(req.when, When::Instant(_));
            let list = if exact { seeds.clone() } else { probe_order(&seeds, web::NEAR, self.cfg.web_probe_max) };
            match self.probe(&list, req.formats, status).await {
                Ok(files) => return Outcome::Files(files),
                Err((e, blocked)) => {
                    notes.push(e);
                    wider = (!blocked).then(|| seeds[0].clone());
                }
            }
        }
        if let (Some(sky), Some((origin, _)), Some(d)) = (&self.opensky, &route, &located)
            && Utc::now() - d.takeoff() < Duration::days(opensky::TRACK_DAYS)
        {
            status.report("🔎 正在向 OpenSky 下載軌跡…".into()).await;
            match self.opensky_files(sky, origin, &names[0], d, req).await {
                Ok(Some(files)) => return Outcome::Files(files),
                Ok(None) => notes.push("OpenSky 沒有這班的軌跡。".into()),
                Err(e) => {
                    tracing::warn!("OpenSky: {e:#}");
                    notes.push(format!("OpenSky 查詢失敗：{e}"));
                }
            }
        }
        if seeds.is_empty() {
            if self.opensky.is_none() {
                notes.push("設定 OpenSky 免費帳號後，機器人就能自動查到起飛時間。".into());
            }
            notes.push("無法得知航線或起飛時間。可補上資訊再試，例如：JX10 20260530 2225Z RCTP-KSFO".into());
        }
        let date = expected.map(|t| t.date_naive()).or(match req.when {
            When::LocalDate(d) => Some(d),
            _ => None,
        });
        // 封存只有 ICAO 呼號，仍是兩碼 IATA 代表對照不到，搜尋必然落空
        let searchable = split_designator(&names[0]).is_none_or(|(airline, _)| airline.len() == 3);
        let query = date.filter(|_| self.cfg.archive_search && searchable).map(|date| archive::Query { names, date, expected });
        // 額度用盡時每次呼叫都會得到同樣的訊息
        let mut seen = std::collections::HashSet::new();
        notes.retain(|n| seen.insert(n.clone()));
        let text = format!("❌ 尚未取得 {} 的軌跡。\n{}", req.ident, notes.join("\n"));
        match wider {
            Some(c) => Outcome::TryWider(text, c, query),
            None => Outcome::NotFound(text, query),
        }
    }

    /// 推測表定出發時間，越可靠的排越前面。
    async fn seeds(&self, req: &Request, names: &[String], template: Option<&Flight>, route: Option<&(String, String)>, located: Option<&Departure>, notes: &mut Vec<String>) -> Vec<Candidate> {
        let date = match req.when {
            When::Instant(time) => {
                let Some((o, d)) = route else { return vec![] };
                return names.iter().map(|n| Candidate { ident: n.clone(), time, origin: o.clone(), destination: d.clone() }).collect();
            }
            When::LocalDate(d) => d,
            When::Latest => return vec![],
        };
        let mut seeds = Vec::new();
        // 航空公司公布的時刻表保留 3 個月
        if Utc::now().date_naive() - date < Duration::days(88)
            && let Some((airline, number)) = names.first().and_then(|n| split_designator(n))
        {
            match self.aero.schedules(&airline, &number, req.when.window().unwrap()).await {
                Ok(list) => seeds.extend(list.into_iter().filter_map(|s| {
                    let origin = s.origin_icao?;
                    let tz = template.filter(|t| t.origin_icao() == Some(&origin)).map_or(chrono_tz::UTC, |t| t.origin_tz());
                    let right_day = s.scheduled_out.with_timezone(&tz).date_naive() == date;
                    let right_route = req.route.as_ref().is_none_or(|r| r.0 == origin);
                    let ident = s.actual_ident_icao.or(s.ident_icao).unwrap_or(s.ident);
                    (right_day && right_route).then_some(Candidate { ident, time: s.scheduled_out, origin, destination: s.destination_icao? })
                })),
                Err(e) => notes.push(e.to_string()),
            }
        }
        // 實際起飛時間（沒有公布時刻可查的舊航班也適用）
        if let (Some(dep), Some((o, d))) = (located, route) {
            seeds.push(Candidate { ident: names[0].clone(), time: dep.likely_schedule(), origin: o.clone(), destination: d.clone() });
        }
        // 過去命中過的時間，取日期最接近的一筆
        if let Some(hit) = self
            .learned
            .lock()
            .unwrap()
            .iter()
            .filter(|c| names.contains(&c.ident) && req.route.as_ref().is_none_or(|r| *r == (c.origin.clone(), c.destination.clone())))
            .min_by_key(|c| (c.time.date_naive() - date).num_days().abs())
        {
            // 平移整數個「當地日」，命中時的 UTC 日期可能比當地日期早一天
            let tz = template.filter(|t| t.origin_icao() == Some(&hit.origin)).map_or(chrono_tz::UTC, |t| t.origin_tz());
            let local = hit.time.with_timezone(&tz).time();
            if let Some(time) = tz.from_local_datetime(&date.and_time(local)).earliest() {
                seeds.push(Candidate { time: time.to_utc(), ..hit.clone() });
            }
        }
        if let (Some(t), Some((o, d))) = (template, route)
            && let Some(time) = same_local_time_on(t, date)
        {
            seeds.push(Candidate { ident: t.ident.clone(), time, origin: o.clone(), destination: d.clone() });
        }
        seeds
    }

    /// 擴大到 ±3 小時繼續猜測。
    pub async fn probe_wider(&self, c: &Candidate, formats: Formats, status: &impl Reporter) -> Outcome {
        match self.probe(&probe_order(std::slice::from_ref(c), web::FAR, usize::MAX), formats, status).await {
            Ok(files) => Outcome::Files(files),
            Err((e, _)) => {
                let query = archive::Query { names: vec![c.ident.clone()], date: c.time.date_naive(), expected: Some(c.time) };
                Outcome::NotFound(format!("❌ {e}"), self.cfg.archive_search.then_some(query))
            }
        }
    }

    fn learn(&self, c: &Candidate) {
        let mut list = self.learned.lock().unwrap();
        if !list.contains(c) {
            list.push(c.clone());
            let saved = serde_json::to_vec_pretty(&*list).map_err(anyhow::Error::from).and_then(|b| Ok(std::fs::write(self.cfg.data_dir.join("learned.json"), b)?));
            if let Err(e) = saved {
                tracing::warn!("saving learned times: {e:#}");
            }
        }
    }

    /// 依序嘗試網址；失敗時回傳 (訊息, 是否被網站擋下)。
    async fn probe(&self, list: &[Candidate], formats: Formats, status: &impl Reporter) -> Result<Files, (String, bool)> {
        let gap = self.cfg.web_probe_interval;
        for (i, c) in list.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(gap).await;
            }
            status
                .report(format!(
                    "🌐 FlightAware 網站：嘗試 {}（{}/{}）\n每次間隔 {} 秒，最多約 {} 秒。/cancel 可取消。",
                    c.time.format("%Y-%m-%d %H%MZ"),
                    i + 1,
                    list.len(),
                    gap.as_secs(),
                    gap.as_secs() * (list.len() as u64 - 1)
                ))
                .await;
            match self.web.fetch(c).await {
                Ok(Fetch::Kml(kml)) => {
                    self.learn(c);
                    return Ok(self.web_files(c, kml, formats));
                }
                Ok(Fetch::Miss) => {}
                Ok(Fetch::Blocked(code)) => {
                    return Err((format!("FlightAware 網站拒絕存取（{code}），已停止嘗試。\n可能是請求太頻繁，或機器人所在網路（雲端主機很常見）被要求人機驗證。\n可在瀏覽器手動下載：\n{}", self.web.url(c)), true));
                }
                Err(e) => tracing::warn!("FlightAware website: {e}"),
            }
        }
        Err((format!("FlightAware 網站試了 {} 個時間都沒有檔案。\n可在瀏覽器修改時間手動嘗試：\n{}", list.len(), self.web.url(&list[0])), false))
    }

    fn web_files(&self, c: &Candidate, kml: String, formats: Formats) -> Files {
        let stem = format!("{}_{}_{}_{}", c.ident, c.origin, c.destination, c.time.format("%Y%m%d"));
        let title = format!("{} {} {} → {}", c.ident, c.time.format("%Y-%m-%d %H%MZ"), c.origin, c.destination);
        let mut caption = format!("✅ {title}\n來源：FlightAware 網站原始 KML");
        let mut files = Vec::new();
        if formats.gpx() {
            let points = export::parse_kml(&kml);
            if points.len() > 1 {
                files = render(&stem, &title, &points, Formats::Gpx);
            } else {
                caption += "\n（無法轉成 GPX，改附 KML）";
            }
        }
        if formats.kml() || files.is_empty() {
            files.insert(0, (format!("{stem}.kml"), kml.into_bytes()));
        }
        Files { files, caption }
    }

    async fn opensky_files(&self, sky: &OpenSky, origin: &str, name: &str, d: &Departure, req: &Request) -> Result<Option<Files>> {
        let positions = sky.track(d).await?;
        let day = d.takeoff();
        let stem = format!("{name}_{origin}_{}", day.format("%Y%m%d"));
        let title = format!("{name} {} {origin} 起飛", day.format("%Y-%m-%d %H%MZ"));
        Ok(self.build(&stem, &title, [None, None], &positions, req.formats, "OpenSky Network").ok())
    }

    pub async fn search_archive(&self, q: archive::Query, formats: Formats, status: &impl Reporter) -> Outcome {
        let progress = Arc::new(archive::Progress::default());
        let search = archive::search_async(q.clone(), progress.clone());
        tokio::pin!(search);
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
        let result = loop {
            tokio::select! {
                r = &mut search => break r,
                _ = tick.tick() => {
                    let gb = progress.bytes.load(Relaxed) as f64 / 1e9;
                    status.report(format!("📦 正在掃描 adsb.lol {} 封存…已處理 {gb:.1} GB（單日約 3 GB）\n跨日航班會再掃描相鄰日期。/cancel 可取消。", q.date)).await;
                }
            }
        };
        match result {
            Ok(Ok(found)) => {
                let start = found.positions[0].timestamp.unwrap_or_default();
                let name = &q.names[0];
                let stem = format!("{name}_{}_{}", found.hex, start.format("%Y%m%d"));
                let title = format!("{name} {}", start.format("%Y-%m-%d %H%MZ"));
                let aircraft = [found.aircraft_type.as_deref(), found.registration.as_deref()];
                match self.build(&stem, &title, aircraft, &found.positions, formats, "adsb.lol（ODbL）") {
                    Ok(f) => Outcome::Files(f),
                    Err(e) => Outcome::NotFound(e, None),
                }
            }
            Ok(Err(reason)) => Outcome::NotFound(format!("❌ {reason}"), None),
            Err(e) => {
                tracing::error!("archive: {e:#}");
                Outcome::NotFound(format!("❌ 搜尋封存時發生錯誤：{e}"), Some(q))
            }
        }
    }
}

fn render(stem: &str, title: &str, points: &[Point], formats: Formats) -> Vec<(String, Vec<u8>)> {
    let segments = export::split_antimeridian(points);
    let mut files = Vec::new();
    if formats.kml() {
        files.push((format!("{stem}.kml"), export::kml(title, &segments).into_bytes()));
    }
    if formats.gpx() {
        files.push((format!("{stem}.gpx"), export::gpx(title, &segments).into_bytes()));
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aero::Airport;

    fn flight(id: &str, tz: &str, out: &str) -> Flight {
        Flight {
            fa_flight_id: id.into(),
            origin: Some(Airport { timezone: Some(tz.into()), ..Default::default() }),
            scheduled_out: Some(out.parse().unwrap()),
            ..Default::default()
        }
    }

    #[test]
    fn date_means_local_departure_date() {
        // 台北 5/31 07:30 起飛 = 5/30 23:30Z
        let f = || vec![flight("a", "Asia/Taipei", "2026-05-30T23:30:00Z"), flight("b", "Asia/Taipei", "2026-05-29T23:30:00Z")];
        let on = |d| matching(f(), When::LocalDate(NaiveDate::from_ymd_opt(2026, 5, d).unwrap()));
        assert_eq!(on(31)[0].fa_flight_id, "a");
        assert_eq!(on(30)[0].fa_flight_id, "b");
        let at = |s: &str| matching(f(), When::Instant(s.parse().unwrap()));
        assert_eq!(at("2026-05-30T23:00:00Z")[0].fa_flight_id, "a");
        assert!(at("2026-05-30T12:00:00Z").is_empty());
    }

    #[test]
    fn template_time_follows_dst() {
        // 舊金山冬天 10:00 = 18:00Z，夏天 10:00 = 17:00Z
        let t = flight("a", "America/Los_Angeles", "2026-01-10T18:00:00Z");
        let s = same_local_time_on(&t, NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()).unwrap();
        assert_eq!(s.format("%H%M").to_string(), "1700");
    }
}
