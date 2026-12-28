//! 解析使用者輸入：`航班 [日期] [Zulu 時間] [起飛-抵達] [kml|gpx|all]`，航班之後的欄位順序不拘。

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Formats {
    Kml,
    Gpx,
    All,
}

impl Formats {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "kml" | "k" => Some(Self::Kml),
            "gpx" | "g" => Some(Self::Gpx),
            "all" | "a" => Some(Self::All),
            _ => None,
        }
    }
    /// 供 callback data 與存檔使用的單字元代碼。
    pub fn code(self) -> &'static str {
        match self {
            Self::Kml => "k",
            Self::Gpx => "g",
            Self::All => "a",
        }
    }
    pub fn kml(self) -> bool {
        self != Self::Gpx
    }
    pub fn gpx(self) -> bool {
        self != Self::Kml
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// 最近一次完成的航班
    Latest,
    /// 出發地當地日期（登機證上的日期）
    LocalDate(NaiveDate),
    /// 精確的 UTC 時刻
    Instant(DateTime<Utc>),
}

impl When {
    /// 查詢 API 時要涵蓋的 UTC 區間。
    pub fn window(self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        match self {
            Self::Latest => None,
            // 全球時區為 UTC-12 ~ UTC+14，涵蓋任何地點的這一天
            Self::LocalDate(d) => {
                let midnight = d.and_time(NaiveTime::MIN).and_utc();
                Some((midnight - Duration::hours(14), midnight + Duration::hours(36)))
            }
            Self::Instant(t) => Some((t - Duration::hours(3), t + Duration::hours(3))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub ident: String,
    pub when: When,
    /// 使用者手動指定的 (起飛, 抵達) ICAO 代碼
    pub route: Option<(String, String)>,
    pub formats: Formats,
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}
re!(IDENT, r"^[A-Z0-9][A-Z0-9-]{1,9}$");
re!(DESIGNATOR, r"^([A-Z]{2,3}|[A-Z][0-9]|[0-9][A-Z])0*([1-9][0-9]{0,3}[A-Z]?)$");
re!(US_REG, r"^N[0-9]");
re!(DATE, r"^([0-9]{4})([-/]?)([0-9]{1,2})([-/]?)([0-9]{1,2})$");
re!(ZULU, r"^([0-9]{2}):?([0-9]{2})Z?$");
re!(ROUTE, r"^([A-Z]{4})[-/>]([A-Z]{4})$");

/// 拆成 (航空公司代碼, 航班號)；註冊編號等非航班號回傳 None。
pub fn split_designator(ident: &str) -> Option<(String, String)> {
    if US_REG.is_match(ident) {
        return None;
    }
    DESIGNATOR.captures(ident).map(|c| (c[1].to_owned(), c[2].to_owned()))
}

pub fn parse_ident(s: &str) -> Result<String, String> {
    let s = s.to_uppercase();
    if !IDENT.is_match(&s) || !s.bytes().any(|b| b.is_ascii_digit() || b == b'-') {
        return Err(format!("「{s}」不是有效的航班代號或註冊編號。"));
    }
    Ok(match split_designator(&s) {
        Some((airline, number)) => airline + &number, // JX0010 → JX10
        None => s,
    })
}

fn parse_date(s: &str) -> Option<Result<NaiveDate, String>> {
    let c = DATE.captures(s)?;
    // 無分隔符號時必須剛好 8 碼
    if c[2] != c[4] || (c[2].is_empty() && s.len() != 8) {
        return Some(Err(format!("日期「{s}」格式錯誤，請用 YYYYMMDD 或 YYYY-MM-DD。")));
    }
    let n = |i: usize| c[i].parse::<u32>().unwrap();
    Some(NaiveDate::from_ymd_opt(n(1) as i32, n(3), n(5)).ok_or(format!("日期「{s}」不存在。")))
}

pub fn parse(line: &str, default: Formats) -> Result<Request, String> {
    let line = line.to_uppercase();
    let mut tokens: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    // 容許「JX 10」這種寫法
    if tokens.len() > 1
        && (tokens[0].len() == 2 || (tokens[0].len() == 3 && tokens[0].bytes().all(|b| b.is_ascii_alphabetic())))
        && tokens[1].len() <= 4
        && tokens[1].bytes().all(|b| b.is_ascii_digit())
    {
        let number = tokens.remove(1);
        tokens[0].push_str(&number);
    }
    let Some((first, rest)) = tokens.split_first() else {
        return Err("請輸入航班代號。".into());
    };
    let ident = parse_ident(first)?;
    let (mut date, mut time, mut route, mut formats) = (None, None, None, default);
    for t in rest {
        if let Some(d) = parse_date(t) {
            date = Some(d?);
        } else if let Some(c) = ZULU.captures(t) {
            let hm = NaiveTime::from_hms_opt(c[1].parse().unwrap(), c[2].parse().unwrap(), 0);
            time = Some(hm.ok_or(format!("時間「{t}」不存在。"))?);
        } else if let Some(f) = Formats::parse(t) {
            formats = f;
        } else if let Some(c) = ROUTE.captures(t) {
            route = Some((c[1].to_owned(), c[2].to_owned()));
        } else {
            return Err(format!("看不懂「{t}」。機場請用 4 碼 ICAO，例如 RCTP-RJAA；輸入 /help 查看格式。"));
        }
    }
    let when = match (date, time) {
        (Some(d), Some(t)) => When::Instant(d.and_time(t).and_utc()),
        (Some(d), None) => When::LocalDate(d),
        (None, None) => When::Latest,
        (None, Some(_)) => return Err("指定 Zulu 時間時也必須指定 UTC 日期。".into()),
    };
    Ok(Request { ident, when, route, formats })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Request {
        parse(s, Formats::Kml).unwrap()
    }
    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn original_formats_still_work() {
        assert_eq!(ok("jx10").when, When::Latest);
        assert_eq!(ok("JX10 20260530").when, When::LocalDate(d(2026, 5, 30)));
        assert_eq!(ok("JX10 2026-05-30").when, When::LocalDate(d(2026, 5, 30)));
        let t = d(2026, 5, 30).and_hms_opt(22, 25, 0).unwrap().and_utc();
        assert_eq!(ok("JX10 20260530 2225Z").when, When::Instant(t));
    }

    #[test]
    fn extras_in_any_order() {
        let r = ok("jx 010 gpx rctp-ksfo 2026/5/3");
        assert_eq!(r.ident, "JX10");
        assert_eq!(r.formats, Formats::Gpx);
        assert_eq!(r.route, Some(("RCTP".into(), "KSFO".into())));
        assert_eq!(r.when, When::LocalDate(d(2026, 5, 3)));
    }

    #[test]
    fn ident_normalisation() {
        for (i, o) in [("CI0100", "CI100"), ("SJX010", "SJX10"), ("N1001", "N1001"), ("B-18901", "B-18901"), ("7C1101", "7C1101"), ("N8001", "N8001")] {
            assert_eq!(parse_ident(i).unwrap(), o);
        }
        assert_eq!(split_designator("SJX10"), Some(("SJX".into(), "10".into())));
        assert_eq!(split_designator("B-18901"), None);
    }

    #[test]
    fn rejects_bad_input() {
        for s in ["", "../../x", "HELLO", "JX10 20260231", "JX10 2225Z", "JX10 20260530 2599Z", "JX10 TPE-SFO", "JX10 2026-0530"] {
            assert!(parse(s, Formats::Kml).is_err(), "{s}");
        }
    }
}
