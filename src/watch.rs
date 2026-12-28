//! 「降落後自動傳給我」清單，存成 JSON 以便重啟後繼續。

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Mutex};

use crate::aero::Flight;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Watch {
    pub chat: i64,
    pub flight_id: String,
    pub label: String,
    pub format: String,
    pub next_check: DateTime<Utc>,
    pub expires: DateTime<Utc>,
}

pub struct Watches {
    path: PathBuf,
    list: Mutex<Vec<Watch>>,
}

/// 預計降落後 10 分鐘再查，盡量少用 API 額度。
pub fn next_check(f: &Flight) -> DateTime<Utc> {
    let now = Utc::now();
    match f.estimated_on {
        Some(t) if t > now => t + Duration::minutes(10),
        _ => now + Duration::minutes(20),
    }
}

impl Watches {
    pub fn load(dir: &std::path::Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("watches.json");
        let list = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, list: Mutex::new(list) })
    }

    fn update<T>(&self, f: impl FnOnce(&mut Vec<Watch>) -> T) -> Result<T> {
        let mut list = self.list.lock().unwrap();
        let out = f(&mut list);
        // 先寫暫存檔再改名，避免寫到一半時中斷造成檔案毀損
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&*list)?)?;
        std::fs::rename(tmp, &self.path)?;
        Ok(out)
    }

    pub fn add(&self, w: Watch) -> Result<()> {
        self.update(|l| {
            l.retain(|x| (x.chat, &x.flight_id) != (w.chat, &w.flight_id));
            l.push(w);
        })
    }

    pub fn remove(&self, chat: i64, id: &str) -> Result<bool> {
        self.update(|l| {
            let n = l.len();
            l.retain(|x| (x.chat, x.flight_id.as_str()) != (chat, id));
            l.len() != n
        })
    }

    pub fn reschedule(&self, chat: i64, id: &str, at: DateTime<Utc>) -> Result<()> {
        self.update(|l| {
            if let Some(w) = l.iter_mut().find(|x| (x.chat, x.flight_id.as_str()) == (chat, id)) {
                w.next_check = at;
            }
        })
    }

    pub fn of(&self, chat: i64) -> Vec<Watch> {
        self.list.lock().unwrap().iter().filter(|w| w.chat == chat).cloned().collect()
    }

    pub fn due(&self) -> Vec<Watch> {
        let now = Utc::now();
        self.list.lock().unwrap().iter().filter(|w| w.next_check <= now).cloned().collect()
    }
}
