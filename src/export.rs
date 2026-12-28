//! 軌跡處理與 KML / GPX 產生。

use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use std::{fmt::Write, sync::LazyLock};

use crate::aero::Position;

const EARTH_KM: f64 = 6371.0088;
const FT: f64 = 0.3048;
/// 相鄰兩點超過此距離視為資料空窗（跨洋常見），沿大圓補點。
const GAP_KM: f64 = 100.0;
const STEP_KM: f64 = 50.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub lat: f64,
    pub lon: f64,
    /// 公尺
    pub alt: f64,
    pub time: Option<DateTime<Utc>>,
}

pub struct Stats {
    pub points: usize,
    pub distance_km: f64,
    pub max_alt_ft: f64,
    pub max_speed_kt: f64,
}

pub fn points(positions: &[Position]) -> Vec<Point> {
    let mut alt = 0.0;
    positions
        .iter()
        .filter(|p| p.latitude.abs() <= 90.0 && p.longitude.abs() <= 180.0)
        .map(|p| {
            // 缺少高度時沿用前一點，避免軌跡突然掉到地面
            alt = p.altitude.map_or(alt, |a| a * 100.0 * FT);
            Point { lat: p.latitude, lon: p.longitude, alt, time: p.timestamp }
        })
        .collect()
}

pub fn stats(positions: &[Position], pts: &[Point]) -> Stats {
    Stats {
        points: pts.len(),
        distance_km: pts.windows(2).map(|w| distance_km(w[0], w[1])).sum(),
        max_alt_ft: pts.iter().map(|p| p.alt / FT).fold(0.0, f64::max),
        max_speed_kt: positions.iter().filter_map(|p| p.groundspeed).fold(0.0, f64::max),
    }
}

fn distance_km(a: Point, b: Point) -> f64 {
    let (p1, p2) = (a.lat.to_radians(), b.lat.to_radians());
    let (dp, dl) = (p2 - p1, (b.lon - a.lon).to_radians());
    let h = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * EARTH_KM * h.sqrt().min(1.0).asin()
}

fn lerp_time(a: Point, b: Point, f: f64) -> Option<DateTime<Utc>> {
    let (s, e) = (a.time?, b.time?);
    Some(s + chrono::Duration::milliseconds(((e - s).num_milliseconds() as f64 * f) as i64))
}

/// 沿大圓航線填補空窗，回傳 (新軌跡, 補了幾段)。
pub fn fill_gaps(pts: &[Point]) -> (Vec<Point>, usize) {
    let mut out = Vec::with_capacity(pts.len());
    let mut gaps = 0;
    for (i, &b) in pts.iter().enumerate() {
        if let Some(&a) = i.checked_sub(1).and_then(|j| pts.get(j)) {
            let km = distance_km(a, b);
            let d = km / EARTH_KM;
            // 接近對蹠點時大圓不唯一，不補
            if km > GAP_KM && d < 3.0 {
                gaps += 1;
                let n = (km / STEP_KM).ceil() as usize;
                let (la, lb) = (a.lat.to_radians(), b.lat.to_radians());
                let (oa, ob) = (a.lon.to_radians(), b.lon.to_radians());
                for k in 1..n {
                    let f = k as f64 / n as f64;
                    let (wa, wb) = (((1.0 - f) * d).sin() / d.sin(), (f * d).sin() / d.sin());
                    let x = wa * la.cos() * oa.cos() + wb * lb.cos() * ob.cos();
                    let y = wa * la.cos() * oa.sin() + wb * lb.cos() * ob.sin();
                    let z = wa * la.sin() + wb * lb.sin();
                    out.push(Point {
                        lat: z.atan2(x.hypot(y)).to_degrees(),
                        lon: y.atan2(x).to_degrees(),
                        alt: a.alt + (b.alt - a.alt) * f,
                        time: lerp_time(a, b, f),
                    });
                }
            }
        }
        out.push(b);
    }
    (out, gaps)
}

/// 在 180° 經線切開，否則平面地圖會畫出一條橫貫全球的線。
pub fn split_antimeridian(pts: &[Point]) -> Vec<Vec<Point>> {
    let mut segments = vec![Vec::new()];
    let mut prev: Option<Point> = None;
    for &b in pts {
        if let Some(a) = prev
            && (b.lon - a.lon).abs() > 180.0
        {
            let edge = if a.lon > 0.0 { 180.0 } else { -180.0 };
            let unwrapped = b.lon + 2.0 * edge;
            let f = if unwrapped == a.lon { 0.0 } else { (edge - a.lon) / (unwrapped - a.lon) };
            let cross = Point { lat: a.lat + (b.lat - a.lat) * f, lon: edge, alt: a.alt + (b.alt - a.alt) * f, time: lerp_time(a, b, f) };
            segments.last_mut().unwrap().push(cross);
            segments.push(vec![Point { lon: -edge, ..cross }]);
        }
        segments.last_mut().unwrap().push(b);
        prev = Some(b);
    }
    segments.retain(|s| s.len() > 1);
    segments
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn kml(name: &str, segments: &[Vec<Point>]) -> String {
    let name = escape(name);
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<kml xmlns=\"http://www.opengis.net/kml/2.2\">\n<Document>\n<name>{name}</name>\n\
         <Style id=\"track\"><LineStyle><color>ff00a5ff</color><width>3</width></LineStyle><PolyStyle><color>4000a5ff</color></PolyStyle></Style>\n"
    );
    for seg in segments {
        write!(s, "<Placemark><name>{name}</name><styleUrl>#track</styleUrl><LineString><extrude>1</extrude><altitudeMode>absolute</altitudeMode><coordinates>").unwrap();
        for p in seg {
            write!(s, "\n{:.6},{:.6},{:.1}", p.lon, p.lat, p.alt).unwrap();
        }
        s.push_str("\n</coordinates></LineString></Placemark>\n");
    }
    s + "</Document>\n</kml>\n"
}

pub fn gpx(name: &str, segments: &[Vec<Point>]) -> String {
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<gpx version=\"1.1\" creator=\"flight-kml-bot\" xmlns=\"http://www.topografix.com/GPX/1/1\">\n<trk><name>{}</name>\n",
        escape(name)
    );
    for seg in segments {
        s.push_str("<trkseg>\n");
        for p in seg {
            write!(s, "<trkpt lat=\"{:.6}\" lon=\"{:.6}\"><ele>{:.1}</ele>", p.lat, p.lon, p.alt).unwrap();
            if let Some(t) = p.time {
                write!(s, "<time>{}</time>", t.to_rfc3339_opts(SecondsFormat::Secs, true)).unwrap();
            }
            s.push_str("</trkpt>\n");
        }
        s.push_str("</trkseg>\n");
    }
    s + "</trk>\n</gpx>\n"
}

/// 從 FlightAware 網站的 KML（gx:Track 或 LineString）取回座標，用來轉成 GPX。
pub fn parse_kml(text: &str) -> Vec<Point> {
    static WHEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<when>\s*([^<\s]+)\s*</when>").unwrap());
    static COORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<gx:coord>([^<]+)</gx:coord>").unwrap());
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<LineString>.*?<coordinates>([^<]+)</coordinates>").unwrap());
    fn point(v: Vec<&str>, time: Option<DateTime<Utc>>) -> Option<Point> {
        let n = |i: usize| v.get(i)?.trim().parse::<f64>().ok();
        Some(Point { lon: n(0)?, lat: n(1)?, alt: n(2).unwrap_or(0.0), time })
    }
    let coords: Vec<_> = COORD.captures_iter(text).collect();
    if coords.is_empty() {
        return LINE
            .captures_iter(text)
            .flat_map(|c| c.get(1).unwrap().as_str().split_whitespace())
            .filter_map(|t| point(t.split(',').collect(), None))
            .collect();
    }
    let times: Vec<_> = WHEN.captures_iter(text).map(|c| c[1].parse::<DateTime<Utc>>().ok()).collect();
    // 數量對不上就無法配對，寧可不寫時間
    let paired = times.len() == coords.len();
    coords
        .iter()
        .enumerate()
        .filter_map(|(i, c)| point(c.get(1).unwrap().as_str().split_whitespace().collect(), if paired { times[i] } else { None }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(lat: f64, lon: f64) -> Point {
        Point { lat, lon, alt: 10000.0, time: None }
    }

    #[test]
    fn splits_both_directions_at_the_date_line() {
        for (a, b, edge) in [(179.0, -179.0, 180.0), (-179.0, 179.0, -180.0)] {
            let s = split_antimeridian(&[p(0.0, a), p(2.0, b)]);
            assert_eq!(s.len(), 2);
            assert_eq!((s[0][1].lon, s[0][1].lat), (edge, 1.0));
            assert_eq!((s[1][0].lon, s[1][0].lat), (-edge, 1.0));
        }
        assert_eq!(split_antimeridian(&[p(0.0, -1.0), p(0.0, 1.0)]).len(), 1);
        assert!(split_antimeridian(&[]).is_empty());
    }

    #[test]
    fn exactly_on_the_date_line_is_finite() {
        let s = split_antimeridian(&[p(10.0, 179.0), p(10.0, 180.0), p(10.0, -179.0), p(10.0, -178.0)]);
        assert!(s.iter().flatten().all(|p| p.lat == 10.0 && p.lon.abs() <= 180.0));
    }

    #[test]
    fn gaps_follow_the_great_circle() {
        let (out, gaps) = fill_gaps(&[p(25.0, 121.0), p(37.0, -122.0)]);
        assert_eq!(gaps, 1);
        // 台北—舊金山大圓會繞到比兩端都高的緯度
        assert!(out.iter().any(|p| p.lat > 45.0));
        assert!(out.windows(2).all(|w| distance_km(w[0], w[1]) < 51.0));
        assert_eq!(split_antimeridian(&out).len(), 2);
        assert_eq!(fill_gaps(&[p(0.0, 0.0), p(0.0, 0.1)]).1, 0);
    }

    #[test]
    fn keeps_equator_and_missing_altitude() {
        let pos = |lat, altitude| Position { latitude: lat, longitude: 0.0, timestamp: None, altitude, groundspeed: None };
        let pts = points(&[pos(0.0, Some(100.0)), pos(1.0, None)]);
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[1].alt, 3048.0);
    }

    #[test]
    fn reads_website_kml() {
        let t = "<gx:Track><when>2026-05-30T22:25:00Z</when><when>2026-05-30T22:26:00Z</when><gx:coord>121.2 25.1 300</gx:coord><gx:coord>121.3 25.2 600</gx:coord></gx:Track>";
        let pts = parse_kml(t);
        assert_eq!(pts.len(), 2);
        assert_eq!((pts[0].lon, pts[0].lat, pts[1].alt), (121.2, 25.1, 600.0));
        assert!(pts[0].time.is_some());
        let own = kml("a", &[vec![p(1.0, 2.0), p(3.0, 4.0)]]);
        assert_eq!(parse_kml(&own).len(), 2);
    }
}
