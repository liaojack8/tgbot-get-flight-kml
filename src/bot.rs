//! Telegram 介面：指令、按鈕、每個聊天室的工作佇列。

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use teloxide::{
    prelude::*,
    types::{BotCommand, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, MessageId},
};
use tokio_util::sync::CancellationToken;

use crate::{
    aero::Flight,
    archive,
    config::Config,
    request::{self, Formats},
    service::{Files, Outcome, Reporter, Service},
    watch::{Watch, Watches, next_check},
    web::Candidate,
};

const HELP: &str = "\
✈️ 航班軌跡下載機器人

直接傳送：
航班 [日期] [UTC時間Z] [起飛-抵達] [kml|gpx|all]

範例：
JX10　　　　　　　　　最近一次完成的航班
JX10 20260530　　　　　指定日期（出發地當地日期）
JX10 20260530 2225Z　　精確 UTC 日期與時間
JX10 20260530 gpx　　　改用 GPX 格式
JX10 20260530 2225Z RCTP-KSFO　自行指定航線
B-58502 20260530　　　用註冊編號查詢

一次傳多行可批次下載（每行一班，最多 20 行）。

指令：
/recent JX10　列出最近班次，點選下載
/watches　查看降落通知清單
/usage　查看 AeroAPI 本月免費額度用量
/cancel　取消進行中的工作";

const MAX_BATCH: usize = 20;

struct App {
    bot: Bot,
    service: Service,
    watches: Watches,
    chats: Mutex<HashMap<ChatId, Chat>>,
}

#[derive(Clone, Default)]
struct Chat {
    /// 同一聊天室的工作依序執行
    queue: Arc<tokio::sync::Mutex<()>>,
    cancel: CancellationToken,
}

/// 用同一則訊息持續更新進度，避免洗版。
struct Status {
    bot: Bot,
    chat: ChatId,
    id: MessageId,
}

impl Status {
    async fn new(bot: &Bot, chat: ChatId, text: &str) -> ResponseResult<Self> {
        let m = bot.send_message(chat, text).await?;
        Ok(Self { bot: bot.clone(), chat, id: m.id })
    }

    async fn finish(&self, text: &str, buttons: Vec<Vec<InlineKeyboardButton>>) {
        let edit = self.bot.edit_message_text(self.chat, self.id, truncate(text, 4000)).reply_markup(InlineKeyboardMarkup::new(buttons));
        if let Err(e) = edit.await {
            tracing::warn!("editMessageText: {e}");
        }
    }
}

impl Reporter for Status {
    async fn report(&self, text: String) {
        if let Err(e) = self.bot.edit_message_text(self.chat, self.id, text).await {
            tracing::debug!("progress update: {e}");
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// callback data 上限 64 bytes，超過就不顯示該按鈕。
fn button(text: impl Into<String>, data: String) -> Vec<InlineKeyboardButton> {
    if data.len() > 64 {
        tracing::warn!(data, "callback data too long, button dropped");
        return vec![];
    }
    vec![InlineKeyboardButton::callback(text.into(), data)]
}

fn archive_data(q: &archive::Query, f: Formats) -> String {
    let expected = q.expected.map_or(0, |t| t.timestamp());
    format!("s|{}|{}|{expected}|{}", q.names.join(","), q.date.format("%Y%m%d"), f.code())
}

fn parse_archive(names: &str, date: &str, expected: &str) -> Option<archive::Query> {
    let ts: i64 = expected.parse().ok()?;
    Some(archive::Query {
        names: names.split(',').map(str::to_owned).collect(),
        date: NaiveDate::parse_from_str(date, "%Y%m%d").ok()?,
        expected: if ts == 0 { None } else { DateTime::from_timestamp(ts, 0) },
    })
}

fn state_icon(f: &Flight) -> &'static str {
    match f {
        f if f.completed() => "✅",
        f if f.departed() => "🛫",
        f if f.cancelled => "❌",
        _ => "🕒",
    }
}

impl App {
    fn allowed(&self, user: Option<UserId>) -> bool {
        user.is_some_and(|u| self.service.cfg.allowed_users.contains(&u.0))
    }

    /// 排入該聊天室的佇列；/cancel 會中止執行中與排隊中的工作。
    fn spawn<F: Future<Output = Result<()>> + Send + 'static>(self: &Arc<Self>, chat: ChatId, job: F) {
        let state = self.chats.lock().unwrap().entry(chat).or_default().clone();
        tokio::spawn(async move {
            let work = async {
                let _turn = state.queue.lock().await;
                job.await
            };
            tokio::select! {
                r = work => if let Err(e) = r { tracing::error!("job failed: {e:#}") },
                _ = state.cancel.cancelled() => {}
            }
        });
    }

    async fn send_files(&self, chat: ChatId, files: Files) -> Result<()> {
        let mut caption = Some(truncate(&files.caption, 1000));
        for (name, data) in files.files {
            let mut req = self.bot.send_document(chat, InputFile::memory(data).file_name(name));
            req.caption = caption.take();
            req.await?;
        }
        Ok(())
    }

    async fn deliver(&self, status: &Status, outcome: Outcome, formats: Formats) -> Result<()> {
        match outcome {
            Outcome::Files(files) => {
                if let Err(e) = self.send_files(status.chat, files).await {
                    status.finish("❌ 檔案已產生，但傳送到 Telegram 失敗，請再試一次。", vec![]).await;
                    return Err(e);
                }
                let _ = self.bot.delete_message(status.chat, status.id).await;
            }
            Outcome::Choose(flights) => {
                let rows = flights.iter().take(20).map(|f| flight_button(f, formats)).collect();
                status.finish("這一天有多班符合，請選擇：", rows).await;
            }
            Outcome::Pending(f) => {
                let state = if f.departed() { "仍在飛行中" } else { "尚未起飛" };
                let text = format!("{} {}\n{state}，軌跡還不完整。要在降落後自動傳給你嗎？", state_icon(&f), f.label());
                status.finish(&text, vec![watch_button(&f, formats)]).await;
            }
            Outcome::NotFound(text, query) => self.offer(status, text, None, query, formats).await,
            Outcome::TryWider(text, c, query) => self.offer(status, text, Some(c), query, formats).await,
        }
        Ok(())
    }

    async fn offer(&self, status: &Status, mut text: String, wider: Option<Candidate>, query: Option<archive::Query>, formats: Formats) {
        let mut rows = Vec::new();
        if let Some(c) = wider {
            text += "\n\n🔁 可擴大猜測範圍到表定時間前後 3 小時（約 8 分鐘）。";
            rows.push(button("🔁 擴大猜測 ±3 小時", format!("p|{}|{}|{}|{}|{}", c.ident, c.time.timestamp(), c.origin, c.destination, formats.code())));
        }
        if let Some(q) = query {
            text += "\n\n📦 可搜尋 adsb.lol 全球封存（免費，需下載約 3–6 GB，不佔磁碟，約數分鐘；跨洋段可能有空窗）。";
            rows.push(button("📦 搜尋 adsb.lol 封存", archive_data(&q, formats)));
        }
        status.finish(&text, rows).await;
    }

    fn watch(&self, chat: ChatId, f: &Flight, format: &str) -> Result<()> {
        self.watches.add(Watch {
            chat: chat.0,
            flight_id: f.fa_flight_id.clone(),
            label: f.label(),
            format: format.to_owned(),
            next_check: next_check(f),
            expires: f.estimated_on.unwrap_or_else(Utc::now).max(Utc::now()) + Duration::days(2),
        })
    }

    async fn check_watch(&self, w: &Watch) -> Result<()> {
        let (chat, id) = (ChatId(w.chat), &w.flight_id);
        let formats = Formats::parse(&w.format).unwrap_or(Formats::Kml);
        let retry = Utc::now() + Duration::minutes(20);
        let flight = match self.service.flight(id, true).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("watch {id}: {e}");
                None
            }
        };
        if let Some(f) = &flight {
            if f.completed() {
                match self.service.export_flight(f, formats).await {
                    Ok(files) => {
                        self.send_files(chat, files).await?;
                        self.watches.remove(w.chat, id)?;
                        return Ok(());
                    }
                    Err(e) => tracing::warn!("watch {id}: {e}"),
                }
            } else if f.cancelled && !f.departed() {
                self.watches.remove(w.chat, id)?;
                self.bot.send_message(chat, format!("❌ {} 已取消，停止追蹤。", w.label)).await?;
                return Ok(());
            }
        }
        if Utc::now() > w.expires {
            self.watches.remove(w.chat, id)?;
            self.bot.send_message(chat, format!("⚠️ 等不到 {} 的完整軌跡，已停止追蹤。", w.label)).await?;
            return Ok(());
        }
        let at = flight.filter(|f| !f.completed()).map_or(retry, |f| next_check(&f));
        self.watches.reschedule(w.chat, id, at)
    }

    async fn watch_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tick.tick().await;
            for w in self.watches.due() {
                if let Err(e) = self.check_watch(&w).await {
                    tracing::error!("watch {}: {e:#}", w.flight_id);
                    let _ = self.watches.reschedule(w.chat, &w.flight_id, Utc::now() + Duration::minutes(20));
                }
            }
        }
    }
}

fn flight_button(f: &Flight, formats: Formats) -> Vec<InlineKeyboardButton> {
    button(format!("{} {}", state_icon(f), f.label()), format!("f|{}|{}", f.fa_flight_id, formats.code()))
}

fn watch_button(f: &Flight, formats: Formats) -> Vec<InlineKeyboardButton> {
    button("🔔 降落後傳給我", format!("w|{}|{}", f.fa_flight_id, formats.code()))
}

async fn on_message(app: Arc<App>, msg: Message) -> ResponseResult<()> {
    let (chat, bot) = (msg.chat.id, app.bot.clone());
    let Some(text) = msg.text().map(str::trim).filter(|t| !t.is_empty()) else { return Ok(()) };
    let user = msg.from.as_ref().map(|u| u.id);
    if !app.allowed(user) {
        let id = user.map(|u| u.0.to_string()).unwrap_or_default();
        bot.send_message(chat, format!("抱歉，您未獲授權使用此機器人。\n您的使用者 ID：{id}")).await?;
        return Ok(());
    }
    if let Some(command) = text.strip_prefix('/') {
        let (name, args) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
        // 群組中指令會帶上 @bot 名稱
        let name = name.split('@').next().unwrap_or_default().to_lowercase();
        return on_command(app, chat, &name, args.trim().to_owned()).await;
    }

    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.len() > MAX_BATCH {
        bot.send_message(chat, format!("一次最多 {MAX_BATCH} 行。")).await?;
        return Ok(());
    }
    for line in lines {
        match request::parse(line, app.service.cfg.default_formats) {
            Err(e) => {
                bot.send_message(chat, e).await?;
            }
            Ok(req) => {
                let app2 = app.clone();
                app.spawn(chat, async move {
                    let status = Status::new(&app2.bot, chat, &format!("⏳ 處理 {}…", req.ident)).await?;
                    let outcome = app2.service.fetch(&req, &status).await;
                    app2.deliver(&status, outcome, req.formats).await
                });
            }
        }
    }
    Ok(())
}

async fn on_command(app: Arc<App>, chat: ChatId, name: &str, args: String) -> ResponseResult<()> {
    let bot = app.bot.clone();
    match name {
        "start" | "help" => {
            bot.send_message(chat, HELP).await?;
        }
        "cancel" => {
            let old = app.chats.lock().unwrap().remove(&chat);
            // Arc 只剩這一份代表沒有工作在使用
            let text = match old {
                Some(c) if Arc::strong_count(&c.queue) > 1 => {
                    c.cancel.cancel();
                    "🛑 已取消所有進行中的工作。"
                }
                _ => "目前沒有進行中的工作。",
            };
            bot.send_message(chat, text).await?;
        }
        "usage" => {
            let text = match app.service.aero.usage().await {
                Ok(u) => format!(
                    "📊 AeroAPI 本月用量（UTC，約延遲 10 分鐘）\n已用 ${:.3} / 自動停用上限 ${:.2}\n呼叫 {} 次，{} 頁",
                    u.total_cost, app.service.cfg.aero_budget, u.total_calls, u.total_pages
                ),
                Err(e) => e.to_string(),
            };
            bot.send_message(chat, text).await?;
        }
        "watches" => {
            let list = app.watches.of(chat.0);
            if list.is_empty() {
                bot.send_message(chat, "目前沒有追蹤中的航班。").await?;
            } else {
                let rows = list.iter().map(|w| button(format!("🗑 {}", w.label), format!("u|{}|", w.flight_id)));
                bot.send_message(chat, "🔔 降落後會自動傳送（點選可取消）：").reply_markup(InlineKeyboardMarkup::new(rows)).await?;
            }
        }
        "recent" => match request::parse(&args, app.service.cfg.default_formats) {
            Err(e) => {
                bot.send_message(chat, format!("{e}\n用法：/recent JX10")).await?;
            }
            Ok(req) => {
                let app2 = app.clone();
                app.spawn(chat, async move {
                    let status = Status::new(&app2.bot, chat, &format!("🔎 查詢 {} 最近班次…", req.ident)).await?;
                    match app2.service.recent(&req.ident).await {
                        Ok(f) if f.is_empty() => status.finish("最近沒有班次。", vec![]).await,
                        Ok(f) => {
                            let rows = f.iter().take(15).map(|f| flight_button(f, req.formats)).collect();
                            status.finish(&format!("{} 最近班次（出發地當地時間）：", req.ident), rows).await;
                        }
                        Err(e) => status.finish(&e.to_string(), vec![]).await,
                    }
                    Ok(())
                });
            }
        },
        _ => {
            bot.send_message(chat, "不認識的指令，請輸入 /help。").await?;
        }
    }
    Ok(())
}

async fn on_callback(app: Arc<App>, q: CallbackQuery) -> ResponseResult<()> {
    app.bot.answer_callback_query(q.id.clone()).await?;
    let (Some(data), Some(msg)) = (q.data.as_deref(), q.message.as_ref()) else { return Ok(()) };
    if !app.allowed(Some(q.from.id)) {
        return Ok(());
    }
    let chat = msg.chat().id;
    let parts: Vec<String> = data.split('|').map(str::to_owned).collect();
    let formats = parts.last().and_then(|f| Formats::parse(f)).unwrap_or(app.service.cfg.default_formats);
    let app2 = app.clone();
    match parts.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["f", id, _] => {
            let id = id.to_owned();
            app.spawn(chat, async move {
                let status = Status::new(&app2.bot, chat, "⏳ 下載軌跡中…").await?;
                let outcome = match app2.service.flight(&id, false).await {
                    Ok(Some(f)) if f.completed() => match app2.service.export_flight(&f, formats).await {
                        Ok(files) => Outcome::Files(files),
                        Err(e) => Outcome::NotFound(format!("❌ {e}"), None),
                    },
                    Ok(Some(f)) if f.cancelled && !f.departed() => Outcome::NotFound(format!("❌ {} 已取消。", f.label()), None),
                    Ok(Some(f)) => Outcome::Pending(Box::new(f)),
                    Ok(None) => Outcome::NotFound("找不到這班航班，資料可能已超過 10 天。".into(), None),
                    Err(e) => Outcome::NotFound(e.to_string(), None),
                };
                app2.deliver(&status, outcome, formats).await
            });
        }
        ["w", id, f] => {
            let (id, f) = (id.to_owned(), f.to_owned());
            app.spawn(chat, async move {
                let text = match app2.service.flight(&id, false).await {
                    Ok(Some(flight)) => match app2.watch(chat, &flight, &f) {
                        Ok(()) => format!("🔔 已加入，{} 降落後會自動傳送。", flight.label()),
                        Err(e) => {
                            tracing::error!("saving watch: {e:#}");
                            "❌ 無法儲存追蹤清單，請檢查資料目錄的寫入權限。".into()
                        }
                    },
                    Ok(None) => "找不到這班航班。".into(),
                    Err(e) => e.to_string(),
                };
                app2.bot.send_message(chat, text).await?;
                Ok(())
            });
        }
        ["u", id, _] => {
            let text = match app.watches.remove(chat.0, id) {
                Ok(true) => "已取消追蹤。",
                Ok(false) => "這班已不在追蹤清單中。",
                Err(e) => {
                    tracing::error!("saving watches: {e:#}");
                    "❌ 無法更新追蹤清單。"
                }
            };
            app.bot.send_message(chat, text).await?;
        }
        ["p", ident, time, origin, destination, _] => {
            if let Some(time) = time.parse().ok().and_then(|t| DateTime::from_timestamp(t, 0)) {
                let c = Candidate { ident: ident.into(), time, origin: origin.into(), destination: destination.into() };
                app.spawn(chat, async move {
                    let status = Status::new(&app2.bot, chat, "🔁 擴大猜測範圍…").await?;
                    let outcome = app2.service.probe_wider(&c, formats, &status).await;
                    app2.deliver(&status, outcome, formats).await
                });
            }
        }
        ["s", names, date, expected, _] => {
            if let Some(query) = parse_archive(names, date, expected) {
                app.spawn(chat, async move {
                    let status = Status::new(&app2.bot, chat, "📦 準備搜尋 adsb.lol 封存…").await?;
                    let outcome = app2.service.search_archive(query, formats, &status).await;
                    app2.deliver(&status, outcome, formats).await
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// docker stop 送出 SIGTERM；Ctrl+C 是 SIGINT。
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

pub async fn run(cfg: Config) -> Result<()> {
    if cfg.allowed_users.is_empty() {
        tracing::warn!("ALLOWED_USER_IDS 未設定，所有人都會被拒絕；對機器人傳訊息即可得知自己的 ID");
    }
    let mut bot = Bot::new(&cfg.telegram_token);
    if let Some(url) = &cfg.telegram_api_url {
        bot = bot.set_api_url(url.parse()?);
    }
    let watches = Watches::load(&cfg.data_dir).map_err(|e| e.context(format!("無法讀寫資料目錄 {}", cfg.data_dir.display())))?;
    let app = Arc::new(App { bot: bot.clone(), service: Service::new(cfg)?, watches, chats: Mutex::default() });

    let commands = [("recent", "列出最近班次"), ("watches", "降落通知清單"), ("usage", "AeroAPI 免費額度用量"), ("cancel", "取消進行中的工作"), ("help", "使用說明")];
    if let Err(e) = bot.set_my_commands(commands.map(|(c, d)| BotCommand::new(c, d))).await {
        tracing::warn!("setMyCommands: {e}");
    }
    tokio::spawn(app.clone().watch_loop());

    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(on_message))
        .branch(Update::filter_callback_query().endpoint(on_callback));
    let mut dispatcher = Dispatcher::builder(bot, handler).dependencies(dptree::deps![app]).default_handler(|_| async {}).build();
    let token = dispatcher.shutdown_token();
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        if let Ok(done) = token.shutdown() {
            done.await;
        }
    });
    tracing::info!("bot started");
    dispatcher.dispatch().await;
    Ok(())
}
