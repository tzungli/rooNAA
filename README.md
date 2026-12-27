# rooNAA

rooPlayer Network Audio Adapter，樹莓派的網路音訊接收端：從區網收下 rooPlayer 以 Roo Bridge 送來的音訊，交給 USB DAC。也是 DLNA / UPnP 播放裝置（MediaRenderer），可由手機 App 等控制端播放。

- `src/`：接收端程式與網頁伺服器。`web/index.html`：設定網頁。
- `src/dlna/`：DLNA 播放。`upnp.rs` 是搜尋、描述、指令與事件；`mod.rs` 是播放與換曲；`http.rs`、`decode.rs`、`dsd.rs` 是讀檔與解碼（Symphonia，MPL-2.0）。
- `src/dsp/`：把 44.1 / 48 kHz 的 PCM 升頻成 PCM（到 384 kHz）或 DSD（到 DSD512），預設關閉。`filter.rs` 是升頻濾波器，`modulator.rs` 是 DSD 調變器，`speed.rs` 是網頁上的速度測試，都移植自 rooPlayer 的 `roo-dsp`；`mod.rs` 決定輸出格式並接進播放流程。
- `src/dsp/cut.rs`：升頻成 DSD 時，暫停與停止的淡入淡出。DSD 不能調音量，所以把那一小段重新調變，再找兩邊累計值相同的位置接回去。PCM 的淡入淡出在 `src/stream.rs`；原生 DSD 與 DoP 不處理。
- `src/network.rs`：Jumbo Frame 的網路驅動與 Wi-Fi，都預設關閉，關閉時不載入任何東西。
- `extras/`：這兩項功能用到的檔案，包在主程式裡，所以網頁更新就能送達。`build-driver.sh` 與 `build-wifi.sh` 在 Ubuntu 26.04 的容器內重新製作 `extras/built/`。核心換版時兩個都要重做。授權在 `extras/LICENSES.txt`。
- `src/spotify/`：Spotify Connect。`mod.rs` 管理 Spotify 的程式 Soloist、音量與播放資訊；`program.rs` 檢查上傳的檔案，並在 `/run/spotify`（記憶體）裡隔離執行；`pulse.rs` 是 PulseAudio 通訊協定的伺服器端，DAC 播掉多少才向 Soloist 要多少，所以不必重新取樣；`ws.rs` 是控制連線。功能關閉時什麼都不載入。
- `src/https.rs`：下載 Spotify 封面。
- `src/now.rs`：目前播放的歌名、演出者、專輯與封面，來自 Roo Bridge 的 `now_playing`、DLNA 的資料或檔案內嵌的標籤。封面只放在記憶體。
- `src/screen/`：HDMI 螢幕的畫面，直接畫在 `/dev/fb0`。開機時沒有接螢幕就不會執行。字型在 `assets/`。
- `LICENSES-program.txt`：使用的開放原始碼元件，相依套件改變後用 `python3 image/licenses.py` 重新產生。
- `image/build.sh`：製作 SD 卡映像檔。套件清單與校驗碼在 `image/packages.txt`。
- `PROTOCOL.md`：傳輸協定。
- 版本號只有一處：`Cargo.toml`，與 rooPlayer 無關。

## 製作

```
WORK=/tmp/roona image/build.sh
```

`WORK/out` 內會有映像檔（`.img.xz`）與網頁更新用的檔案（`.roona`）。需要的工具寫在 `build.sh` 開頭。

## 在電腦上測試

```
ROONA_PORT=39850 ROONA_WEB_PORT=8080 ROONA_DATA=/tmp/data ROONA_SIMULATED_DAC=/tmp/heard.raw cargo run
```

模擬 DAC 會把收到的取樣寫進檔案。加上 `ROONA_SCREEN=/tmp/screen.png:1920x1080`，螢幕的畫面會寫成圖片。

Spotify Connect 用 `tests/spotify/soloist.c` 模擬，裡面沒有 Spotify 的任何東西。編譯後包成 `.tar.gz`，再執行 `python3 tests/spotify/run.py <roona> <soloist.tgz>`（需要 numpy 與 libpulse0）。

## Spotify 的 Soloist

Spotify 不允許散布 Soloist，所以不可放進這個專案、映像檔或更新檔。使用者自己下載，在網頁上傳，並用自己的 API 金鑰。rooNAA 只附上 Ubuntu 的函式庫（`extras/built/spotify-runtime.tar.xz`），由 `extras/build-spotify.sh` 依 `extras/spotify-packages.txt` 製作。

## 映像檔

系統開機後完全在記憶體中執行，SD 卡平常是唯讀，只在儲存設定或更新的那一刻寫入，所以可以直接拔電。寫入時先把新檔案完整寫好，再依序換掉舊檔案（`src/system.rs` 的 `store`）；在任何一個時間點斷電，留下的不是舊內容就是新內容。

## 名稱

0.2.0 以前叫 rooNA。下列名稱保留原樣，因為已經燒錄的 SD 卡、舊版網頁與 rooPlayer 都靠它們運作：執行檔 `roona`、`roona.json`、`roona.id`、`roona.bin`、環境變數 `ROONA_*`、標頭 `X-RooNA`、更新檔的副檔名 `.roona` 與開頭 `ROONA-UPDATE-1`，以及 DLNA 裝置編號的前半段。網頁同時回應 `rooNAA.local` 與 `rooNA.local`。

## 授權

rooNAA 自己的程式碼採用 MIT 授權（`LICENSE`）。下列內容不屬於 MIT 授權的範圍，各自依原本的授權：

- `extras/genet-jumbo/` 與 `extras/built/genet-jumbo*`：修改自 Linux 核心的 bcmgenet 驅動，GPL-2.0。
- `extras/built/wifi.tar.xz`：Linux 核心模組、wpa_supplicant 與 Wi-Fi 晶片韌體，見 `extras/LICENSES.txt`。
- `extras/built/spotify-runtime.tar.xz`：未經修改的 Ubuntu 函式庫，見 `extras/built/spotify-licenses.txt.xz`。
- `assets/` 的 Noto Sans CJK 字型：SIL Open Font License，見 `assets/OFL.txt`。
- 編譯時使用的 Rust 套件：見 `LICENSES-program.txt`。
