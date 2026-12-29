# Roo Bridge 協定，第 1 版

狀態：草稿。內容與 rooNAA 0.6.4 一致。正式規格書會在實機測試後定稿，在那之前仍可能修改。

傳送端（例如 rooPlayer）解碼、做完所有處理，再把取樣送給接收端（例如 rooNAA）。接收端把取樣原封不動交給 DAC。DAC 的時脈決定播放速度，傳送端跟著接收端回報的位置調整送出速度，雙方都不重新取樣。

## 1. 通道

| 通道 | 埠 | 內容 |
|---|---|---|
| UDP | 39850 | 搜尋、音訊、狀態 |
| TCP | 39850 | 控制，每行一個 JSON 物件（UTF-8，以 `\n` 結束，最長 64 KiB） |

封包格式不依賴 UDP，之後可以原封不動放進其他載體，例如獨立的乙太網路類型。接收端只接受私有、連結本地與本機位址。

## 2. 封包

所有數字都是大端序。

| 位移 | 長度 | 欄位 |
|---|---|---|
| 0 | 2 | `52 42`（"RB"） |
| 2 | 1 | 版本，1 |
| 3 | 1 | 種類 |
| 4 | 4 | 串流編號，不屬於任何串流時為 0 |
| 8 | 8 | 音訊：酬載第一個音框的位置。其他：0 |
| 16 | 4 | 序號，每送一個封包加 1，會繞回 |
| 20 | 2 | 旗標。位元 0：這段資料以前送過 |
| 22 | 2 | 酬載長度 n |
| 24 | n | 酬載 |
| 24+n | 4 | 前面所有位元組的 CRC-32（與乙太網路、zip 相同） |

CRC 之後若還有位元組，一律忽略。CRC、版本或開頭不符的封包直接丟棄。

| 種類 | 名稱 | 方向 | 酬載 |
|---|---|---|---|
| 01 | DISCOVER | 傳送端 → 廣播或單播 | 空 |
| 02 | ANNOUNCE | 接收端 → 詢問者 | 接收端描述（JSON，見 4） |
| 03 | PROBE | 傳送端 → 接收端 | 任意內容，用來測試這個大小能否完整到達 |
| 04 | PROBE_ANSWER | 接收端 → 傳送端 | u16，收到的酬載長度 |
| 10 | AUDIO | 傳送端 → 接收端 | 完整的音框。空的表示「到這個位置為止都已送出」 |
| 11 | STATUS | 接收端 → 傳送端 | 見 3 |

封包不得在 IP 層分割。IP 與 UDP 標頭加上本協定的 28 個位元組後，整個 IP 封包不得超過 `mtu`。

檢查用範例，AUDIO、串流 1、位置 180、序號 2、酬載為 8 個 `69`：

```
52420110 00000001 00000000000000b4 00000002 0000 0008
6969696969696969 84df7259
```

## 3. STATUS 酬載

| 位移 | 長度 | 欄位 |
|---|---|---|
| 0 | 1 | 狀態：0 閒置、1 等待資料、2 播放、3 暫停、4 已播到結尾 |
| 1 | 1 | 缺口數 m，最多 64 |
| 2 | 2 | 保留 |
| 4 | 4 | 播放中斷次數 |
| 8 | 8 | 已播放的音框數（扣除 DAC 緩衝） |
| 16 | 8 | 讀取上一欄時接收端的時鐘，微秒 |
| 24 | 8 | 送出這個封包時接收端的時鐘，微秒 |
| 32 | 8 | 這個位置之前的資料都已收到 |
| 40 | 12·m | 每個缺口：u64 起點、u32 音框數 |

接收端每 `info_us` 送一次，發現缺口時立刻送。傳送端收到缺口後補送，並設定旗標位元 0。音框位置就是身分，所以重複或順序不對的封包都不影響結果。狀態 4 表示最後一個音框已交給 DAC；已播放數等於總長度時才真正播完。

## 4. 接收端描述

```json
{"id":"MAC 位址","name":"rooNAA","model":"rooNAA","software":"0.3.0","hardware":"Raspberry Pi 4 Model B Rev 1.5",
 "versions":[1],"encodings":["s16le","s24le3","s32le","dsd_u32be"],"channels":[2],
 "dac":"DAC 名稱或 null","caps":{"pcm_rates":[44100],"pcm_bits":32,"dsd_native":[22579200],"dsd_dop":[2822400]},
 "max_mtu":1500,"busy":null,"features":["resend","resume","live_transport","gain","now_playing","controls","buffer","link"]}
```

不認識的欄位必須忽略。

## 5. 取樣格式

一個音框是所有聲道在同一時刻的資料，左聲道在前。

| 名稱 | 每聲道 | 說明 |
|---|---|---|
| `s16le` | 2 位元組 | |
| `s24le3` | 3 位元組 | |
| `s32le` | 4 位元組 | 位元數較少時靠高位元，低位元補 0 |
| `dsd_u32be` | 4 位元組 | 32 個 DSD 位元，最早的位元在第一個位元組的最高位元。`rate` 是位元率，音框率為 `rate`/32 |

DAC 需要的位元順序或 DoP 由接收端轉換。

## 6. 控制

傳送端先送 `hello`。之後至少每 8 秒要有一行訊息，沒事時送 `ping`。

| 傳送端 | 回答 |
|---|---|
| `{"op":"hello","versions":[1],"name":"電腦名稱","resume":null}` | `{"op":"welcome","version":1,"session":"…","resumed":false,"receiver":{…},"transport":{…}}` |
| `{"op":"open","stream":1,"encoding":"s32le","rate":96000,"channels":2,"bits":24,"start_ms":300,"buffer_ms":500}` | `{"op":"opened","stream":1,"device_format":"S32_LE","device_rate":96000,"dop":false,"exact":true,"capacity":144000}` |
| `{"op":"pause","stream":1}`、`{"op":"resume","stream":1}` | 無 |
| `{"op":"end","stream":1,"frames":960000}` | `{"op":"end_set","stream":1,"frames":960000,"ended":false}` |
| `{"op":"gain","gain":65536}` | 無 |
| `{"op":"close","stream":1}` | 無 |
| `{"op":"now_playing","stream":1,…}`（見 6.1） | 無 |
| `{"op":"controls","actions":[…]}`（見 6.2） | 無 |
| `{"op":"set_buffer","ms":500,"auto":true,"max_ms":2000}`（見 6.3） | `transport` 訊息 |
| `{"op":"ping"}` | `{"op":"pong","link":{…},"lost":0,"resent":0}`（見 6.4） |

- 接收端對這個協定送來的音訊只負責輸出，不升頻，也不改變取樣率。它自己的升頻設定只用於其他來源。0.6.3 以前的 rooNAA 可能把 44.1 到 96 kHz 的 PCM 升頻，這時 `device_format`、`device_rate` 是升頻後的格式，`exact` 為 `false`；位置與音框數一律以傳送端的取樣率計算。傳送端應依 `opened` 顯示 DAC 實際收到的格式。
- `exact` 為 `true` 表示來源的每個位元都送到 DAC（音量為 65536 時）。
- `frames` 是串流的總音框數。`null` 取消結尾，讓下一首無縫接在同一個串流後面；回答的 `ended` 為 `true` 時（結尾已播出，或升頻已經算到結尾）已經太遲，要開新的串流。
- `gain` 是 16.16 定點數，只作用於 PCM，65536 時取樣完全不變。音量應由傳送端在送出前調整，接收端才能原樣輸出；`gain` 是為 2026-12-28 以前的 rooPlayer 保留的，不送時就是 65536。DSD 只能靜音。
- `capacity` 是接收端最多能放的音框數。
- 新的 `open` 取代前一個串流。串流編號不得重複使用。
- 音樂中途的 `pause`、`resume`、`close` 與被取代，接收端會對 PCM 淡出或淡入約 10 ms，避免喀聲，不會少播任何音框。其他時候取樣原樣送出；DSD 與 DoP 不調整。
- 連線中斷後，接收端繼續播放緩衝，並保留串流 15 秒。傳送端以 `resume` 帶上原本的 `session` 重新連線，`resumed` 為 `true` 時繼續；中斷期間的指令可能遺失，所以要重送目前的 `gain`、`pause` 或 `resume`，以及 `end`。

接收端主動送出：

| 訊息 | 意義 |
|---|---|
| `{"op":"ended","stream":1}` | 最後一個音框已經播出 |
| `{"op":"failed","stream":1,"code":"device_lost"}` | 串流已停止。代碼：`device_lost`、`device_error`、`taken_over`（暫停或播完後，由另一個來源接手，例如 DLNA） |
| `{"op":"device","receiver":{…}}` | DAC 或名稱改變 |
| `{"op":"transport","transport":{…}}` | 傳輸設定改變，立即生效 |
| `{"op":"control","action":"next"}` | 使用者在接收端按了控制鍵（見 6.2） |
| `{"op":"error","code":"…"}` | `busy`、`version`、`hello_expected`、`no_device`、`format`、`encoding`、`no_stream`、`request` |

### 6.1 封面與歌曲資訊

接收端的 `features` 有 `now_playing` 時，傳送端可以告訴它正在播放什麼，讓它顯示在自己的畫面上。這些資訊不影響聲音，沒有收到時照常播放。

```json
{"op":"now_playing","stream":1,"from":960000,"position_ms":0,"duration_ms":214000,"speed":1,
 "title":"歌名","artist":"演出者","album":"專輯","format":"FLAC 44.1 kHz / 16 bit","cover":"http://192.168.1.10:39840/…"}
```

| 欄位 | 意義 |
|---|---|
| `stream` | 已經回答 `opened` 的串流，必填。其他欄位都可以省略 |
| `from` | 從串流的哪個音框開始屬於這首歌。播放到這個音框時才換畫面，所以無縫接續時可以提早送下一首。省略時立刻生效，用於電台等中途換曲的即時來源 |
| `position_ms` | `from` 那個音框在歌曲中的位置，預設 0。歌曲前面有補靜音時是負數，從中間開始播時是正數。`from` 為 0 而這裡是正數時，接收端會把開頭約 10 ms 淡入 |
| `duration_ms` | 歌曲長度。省略表示沒有固定長度 |
| `speed` | 播放速度，預設 1。目前位置 = `position_ms` +（已播放 − `from`）÷ 音框率 × `speed` |
| `title`、`artist`、`album` | 顯示的文字，沒有時省略或留空 |
| `format` | 來源檔案的格式，直接顯示 |
| `cover` | 封面的網址。只能是 `http`，主機必須是區網的 IP 位址 |

- 新的訊息會取代 `from` 相同或更後面的所有訊息。改變下一首、跳到別的位置時，重新送一次即可。
- 接收端最多保留 8 首，通常送目前這首和下一首就夠了。
- 封面由接收端自己下載：JPEG、PNG、WebP、GIF 或 BMP，16 MB、每邊 8000 像素以內，建議 1000 像素左右的 JPEG。圖片不變時網址也要相同，圖片改變時網址必須改變。接收端必須保持圖片的比例。
- 恢復中斷的連線（`resumed` 為 `true`）後要重送。
- 接收端以最低優先順序下載與繪圖，不能影響播放。

### 6.2 控制鍵

接收端的 `features` 有 `controls` 時，使用者可以在接收端按上一首、播放、暫停、下一首。播放清單在傳送端，所以由傳送端說明目前能做什麼，並執行按下的動作。

- 傳送端在每次 `welcome` 之後（包含恢復連線），以及內容改變時，送出 `{"op":"controls","actions":["previous","pause","next"]}`。可用的值是 `previous`、`play`、`pause`、`next`，只列出現在有作用的。空的清單表示不能控制。沒有送過時，接收端會說明這個傳送端還不支援。
- 接收端送出 `{"op":"control","action":"next"}`，傳送端照自己的按鍵處理，結果以平常的 `open`、`pause`、`resume` 等訊息表達。接收端不會自己改變串流。
- `play` 與 `pause` 不是切換：已經暫停時收到 `pause` 就不做任何事。
- 雙方都要忽略不認識的動作。

### 6.3 緩衝長度

接收端的 `features` 有 `buffer` 時，會在資料太晚到時自動加長緩衝，傳送端也可以更改這些設定。

- `welcome` 與 `transport` 訊息的 `transport` 另外帶有 `buffer_set_ms`（使用者設定的長度）、`buffer_now_ms`（目前要求的長度，不含 DAC 緩衝）、`buffer_auto`、`buffer_max_ms` 與 `buffer_grown_ms`（自動加長後的長度，0 表示沒有加長）。傳送端照舊只依 `buffer_ms` 控制資料量。
- `set_buffer` 的三個欄位都可以省略。設定 `ms` 會同時取消先前的自動加長。設定存在接收端，回答是新的 `transport` 訊息。
- rooNAA 的判斷：緩衝曾經填滿、之後在封包中斷或遺失後剩下不到三成時，長度加倍（至少是中斷時間的 1.5 倍），上限為 `buffer_max_ms`。傳送端沒有資料可送、但仍依 `info_us` 送出空封包時不算；中斷超過 5 秒也不算。`open` 的 `buffer_ms` 比接收端要求的短時（即時來源）不加長。
- 傳送端要能在播放中跟隨變長的 `buffer_ms`，`capacity` 已預留空間。

### 6.4 連線品質

接收端的 `features` 有 `link` 時，`pong` 帶有接收端這一側的狀態：

| 欄位 | 意義 |
|---|---|
| `link.wifi` | 接收端是否使用 Wi-Fi |
| `link.speed` | 連線速率，Mbit/s，未知時為 `null` |
| `link.signal`、`link.frequency` | Wi-Fi 訊號（dBm）與頻率（MHz），有線時為 `null` |
| `lost`、`resent` | 目前的串流中第一次沒有送到、以及補送到達的封包數 |

播放中斷次數與目前的資料量在 STATUS 裡。

## 7. 傳輸設定

設定存放在接收端，傳送端必須照做。

| 欄位 | 範圍 | 預設 | 意義 |
|---|---|---|---|
| `pacing` | `auto`、`fixed`、`random` | `auto` | `auto`：每次一個滿封包，平均分布。`fixed`：每 `interval_us` 送出該送的資料。`random`：間隔在 `interval_min_us` 與 `interval_us` 之間變動 |
| `single_packet` | `bool` | `false` | 選填（v1 向下相容擴充）。搭配 `fixed` 時，每個 `interval_us` 週期最多送 1 個貼合該週期音訊量的微封包（Diretta 風格 Cycle Time 模式），接收端有線網卡可同步啟用「一包一喚醒」；Wi-Fi 連線時自動停用。舊版傳送端可安全忽略 |
| `interval_us` | 50–100000 | 1000 | 送出間隔（Wi-Fi 連線時接收端自動限制 ≥ 500 µs） |
| `interval_min_us` | 50–`interval_us` | 300 | `random` 的下限 |
| `limit_us` | 50–10000 | 200 | `auto` 的間隔不短於此，不夠時一次送多個封包 |
| `mtu` | 128–`max_mtu` | 1500 | 最大 IP 封包（支援 128 B 起跳之超微封包）。大於 1500 時先用 PROBE 確認能到達，收不到就改用較小的值。接收端的 `max_mtu` 在開啟 Jumbo Frame 時最大 9000，使用 Wi-Fi 時為 1500 |
| `buffer_ms` | 50–4000 | 500 | 還沒播出的資料量，包含接收端 DAC 的緩衝。自動加長的部分也包含在內（見 6.3）。接收端送出的值必須已經加上 DAC 緩衝 |
| `info_us` | 2000–500000 | 20000 | STATUS 週期 |
| `start_delay_ms` | 0–5000 | 0 | 每個串流送出第一個封包前的等待 |
| `timing` | `precise`、`light` | `precise` | 傳送端忙碌等待到準確時刻，或睡眠以省電 |
| `sender_cpu` | -1–255 | -1 | 傳送執行緒使用的處理器，-1 不指定 |

傳送端以「已送出 − 已播放」對 `buffer_ms` 的差距微調速度，調整要小而慢，封包間隔才會平均。

## 8. 相容性

- `hello` 與描述列出支援的版本，雙方使用共同的最高版本。封包格式改變時版本加 1。
- 可以新增 JSON 欄位、`features` 項目與封包種類而不加版本。不認識的欄位與種類要忽略。
