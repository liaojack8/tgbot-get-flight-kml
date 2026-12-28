# flight-kml-bot

抓取航班飛行軌跡（KML / GPX）的 Telegram 機器人，以 Rust 撰寫，只使用免費資料來源。

## 啟動

```bash
cp .env.example .env
```

編輯 `.env`，填入 `TELEGRAM_BOT_TOKEN`、`ALLOWED_USER_IDS`。`AEROAPI_KEY` 與 OpenSky 帳號都是選填、都免費，建議至少設定一個，最好兩個都設。然後：

```bash
docker compose up -d --build
```

```bash
docker compose logs -f
```

不知道自己的使用者 ID 時，先把 `ALLOWED_USER_IDS` 留空啟動，傳任何訊息給機器人，它會回覆你的 ID。

## 使用

| 傳送 | 結果 |
|---|---|
| `JX10` | 最近一次完成的航班 |
| `JX10 20260530` | 指定日期（**出發地當地日期**，也就是登機證上的日期） |
| `JX10 20260530 2225Z` | 精確的 **UTC** 日期與時間 |
| `JX10 20260530 2225Z RCTP-KSFO` | 連航線也自行指定（4 碼 ICAO） |
| `JX10 20260530 gpx` | 改用 GPX；`all` 則兩種都給 |
| `B-58502 20260530` | 用註冊編號查詢 |
| 多行文字 | 批次下載，每行一班 |

指令：`/recent JX10`、`/watches`、`/usage`、`/cancel`、`/help`

## 資料來源與順序

1. **AeroAPI**（10 天內）：Personal 方案每月有免費額度。機器人會先查詢官方用量，接近 `AEROAPI_MONTHLY_BUDGET_USD`（預設 $4.5）或無法確認用量時就停止呼叫。只有付費方案能用的歷史端點完全不會呼叫。
2. **FlightAware 網站 KML**（更早的航班）：猜測網址中的 Zulu 時間。起點依序為航空公司時刻表（3 個月內，AeroAPI）、OpenSky 的實際起飛時間、過去命中過的時間、最近班次的當地起飛時刻，再以 5 分鐘為單位往前後各 60 分鐘展開；沒中時可按鈕擴大到 ±3 小時。命中的時間會存進 `/data/learned.json`。
3. **OpenSky**（選用）：直接提供 30 天內的軌跡，也用來查更早航班的實際起飛時間。需在 opensky-network.org 免費註冊並建立 API client。
4. **adsb.lol 封存**（約 2023 年 2 月起，需按鈕確認）：串流掃描當日全球 ADS-B 資料，每日約 3 GB，不寫入磁碟。只有地面站收得到的範圍，跨洋段會有空窗；廣播呼號與航班號不同的航班會找不到。

軌跡空窗超過 100 km 時會沿大圓航線補點（`FILL_GAPS=false` 可關閉），並在 180° 經線切段，避免地圖上出現橫貫全球的直線。FlightAware 網站的 KML 則原封不動。

### AeroAPI 額度用完（或沒有設定 key）時

航線改查公開航線表，起飛時間改查 OpenSky，再用來猜 FlightAware 網址，接著是 OpenSky 軌跡與 adsb.lol 封存。整條路徑都不需要 AeroAPI。航線表由社群維護，可能過時，查錯時可自行指定航線，例如 `JX10 20260530 RCTP-KONT`。

## 注意

- 額度保險絲只計算得到官方回報的用量；同一帳號若有其他程式同時大量呼叫，仍可能超額。
- **建議在家用網路的主機上執行。** FlightAware 網站使用 Cloudflare，從雲端主機連線可能被要求人機驗證（403）。機器人不會繞過驗證，而是停止猜測並改用其他來源。
- 自動存取 FlightAware 網站可能不符合其服務條款，請維持低頻率、個人使用。
- OpenSky 限非商業用途；adsb.lol 資料採 ODbL 授權，公開轉載時需註明來源。
- `/recent` 與降落通知只能靠 AeroAPI，額度用完時無法使用。
- `data/airports.csv` 取自 [mwgg/Airports](https://github.com/mwgg/Airports)（MIT）；`data/airlines.csv` 與執行時查詢的航線表取自 [vradarserver/standing-data](https://github.com/vradarserver/standing-data)（CC0）。

## 開發

```bash
cargo test
```
