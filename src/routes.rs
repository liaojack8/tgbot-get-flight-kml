//! 不需要 AeroAPI 的航線與時區查詢。
//! 航線：vradarserver/standing-data（CC0，社群維護，可能過時）；時區：mwgg/Airports（MIT）。

use anyhow::Result;

use crate::{
    aero::{Airport, Flight},
    request::split_designator,
};

const BASE: &str = "https://raw.githubusercontent.com/vradarserver/standing-data/main/routes/schema-01";

pub fn timezone(icao: &str) -> Option<&'static str> {
    static AIRPORTS: &str = include_str!("../data/airports.csv");
    AIRPORTS.lines().find_map(|l| l.strip_prefix(icao)?.strip_prefix(',')?.split_once(',')).map(|(_, tz)| tz)
}

/// 只有航線、沒有時刻的航班範本。
pub fn template(callsign: &str, origin: &str, destination: &str) -> Flight {
    let airport = |code: &str| Some(Airport { code: Some(code.into()), code_icao: Some(code.into()), timezone: timezone(code).map(Into::into) });
    Flight { ident: callsign.into(), origin: airport(origin), destination: airport(destination), ..Default::default() }
}

fn parse(csv: &str, callsign: &str) -> Option<(String, String)> {
    let line = csv.lines().find(|l| l.split(',').next() == Some(callsign))?;
    // 經停航班取第一段
    let mut stops = line.trim().rsplit(',').next()?.split('-');
    Some((stops.next()?.to_owned(), stops.next()?.to_owned()))
}

/// 依序查詢各個可能的呼號，回傳第一個有航線的。
pub async fn lookup(http: &reqwest::Client, callsigns: &[String]) -> Result<Option<Flight>> {
    for name in callsigns {
        let Some((airline, number)) = split_designator(name) else { continue };
        // 大型航空公司會依航班號首碼拆檔
        for part in ["all", &number[..1]] {
            let res = http.get(format!("{BASE}/{}/{airline}-{part}.csv", &airline[..1])).send().await?;
            if res.status().as_u16() == 404 {
                continue;
            }
            if let Some((o, d)) = parse(&res.error_for_status()?.text().await?, name) {
                return Ok(Some(template(name, &o, &d)));
            }
            break;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_routes_and_timezones() {
        let csv = "Callsign,Code,Number,AirlineCode,AirportCodes\r\nSJX10,SJX,10,SJX,RCTP-KONT\r\nSAA207,SAA,207,SAA,FAOR-GOBD-KIAD\r\n";
        assert_eq!(parse(csv, "SJX10"), Some(("RCTP".into(), "KONT".into())));
        assert_eq!(parse(csv, "SAA207"), Some(("FAOR".into(), "GOBD".into())));
        assert_eq!(parse(csv, "SJX1"), None);
        assert_eq!(timezone("RCTP"), Some("Asia/Taipei"));
        assert_eq!(timezone("ZZZZ"), None);
    }
}
