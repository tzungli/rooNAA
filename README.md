# rooNAA

rooPlayer Network Audio Adapter：把樹莓派變成網路音訊接收端，從區域網路收下音樂，交給 USB DAC 播放。

- **DLNA / UPnP**：手機 App 或其他播放器可以直接播放到這台裝置，支援 FLAC、WAV、AIFF、ALAC、MP3、AAC、Vorbis、DSF、DFF。
- **Roo Bridge**：接收 [rooPlayer](https://github.com/tzungli/roop2) 送來的 PCM 與 DSD。目前公開的 rooPlayer v0.3.8 還沒有這項功能，要等之後的版本。
- **Spotify Connect**（預設關閉）：需要 Spotify Premium，並自行準備 Spotify 的 Soloist 程式與 API 金鑰。
- **升頻**（預設關閉）：由樹莓派把 44.1 到 96 kHz 的 PCM 升頻成 PCM 或 DSD。
- 網頁上有「上一首」、「開始／暫停」、「下一首」控制鍵。控制 rooPlayer 需要之後的新版 rooPlayer。
- 在網頁上設定，有新版本時會通知，也可以設為自動更新。
- 接上 HDMI 螢幕可以顯示封面與歌曲資訊。

## 需要的設備

- Raspberry Pi 4。Raspberry Pi 5 尚未在實機上測試，其他型號不支援。
- microSD 記憶卡與讀卡機。
- USB DAC。
- 網路線。第一次開機要用有線網路，之後可以在網頁上開啟 Wi-Fi。

## 下載

到 [最新版本](https://github.com/tzungli/rooNAA/releases/latest) 下載：

| 檔案 | 用途 |
| --- | --- |
| `rooNAA-版本.img.xz` | 第一次安裝，燒錄到記憶卡 |
| `rooNAA-版本.roona` | 已經安裝過，從網頁手動更新 |

同一頁的其他檔案一般使用不用下載：`rooNAA-update.txt` 是自動更新用的，`rooNAA-版本-sources.tar` 是映像檔內開放原始碼元件的原始碼。

## 第一次安裝

1. 下載 `.img.xz`，不用解壓縮。
2. 在電腦安裝並打開 [Raspberry Pi Imager](https://www.raspberrypi.com/software/)，把記憶卡插進讀卡機。
3. 選擇樹莓派的型號，作業系統選擇「使用自訂映像檔」（Use custom），再選取剛才下載的檔案。
4. 選擇記憶卡，請確認沒有選錯。**這張卡原有的資料會全部清除。**
5. 如果詢問是否套用自訂設定，選擇不要，然後開始寫入。Windows 若詢問是否要格式化，請按取消。
6. 寫入與驗證完成後，把記憶卡插進樹莓派，接上網路線與 USB DAC，打開 DAC，最後接上樹莓派的電源。
7. 用同一個網路內的電腦或手機打開 <http://rooNAA.local>。打不開時，到路由器的裝置清單查 rooNAA 的 IP 位址，直接輸入該位址。
8. 在網頁上確認已找到 DAC，就可以從 DLNA App 選擇這台裝置播放。第一次播放前，請先把 DAC 或擴大機的音量轉小。

需要 Wi-Fi 時，在網頁的「網路」分頁開啟。

## 更新

rooNAA 每天向 GitHub 查詢一次新版本。預設只通知：打開 <http://rooNAA.local>，在「裝置」分頁的「軟體更新」按「下載並安裝」。也可以在那裡改成自動安裝，會等到一段時間沒有播放才開始。

只有作者簽署過的版本才會自動下載安裝。新版本無法正常執行時，會換回原來的版本。

不能連上網際網路，或目前是 0.5.2 以前的版本時，用檔案更新：

1. 下載 `.roona`。
2. 在「裝置」分頁按「從檔案更新」，選取這個檔案。0.5.2 以前的版本是在「設定」分頁按「更新軟體」。

更新會中斷播放並重新啟動。原有的設定會保留，不用重新燒錄記憶卡。

## 開啟 Spotify Connect

Spotify 不允許散布 Soloist，所以 rooNAA 沒有附上，要自己準備：

1. 到 [Spotify 的下載頁](https://developer.spotify.com/personal/documentation/soloist/reference/downloads-and-updates) 下載 Linux arm64 版 `soloist_release_arm64.tar.gz`，不用解壓縮。
2. 在 Spotify 開發者網站用自己的帳號申請 API 金鑰。
3. 在 rooNAA 網頁的「音源」分頁開啟「接收 Spotify Connect」，上傳檔案並儲存金鑰。
4. 在 Spotify App 的裝置清單選擇這台裝置。

Soloist 每一版都有使用期限，到期後要下載新版再上傳，網頁上會顯示剩餘天數。

## 原始碼

- `src/`：接收端程式與網頁伺服器。`web/index.html`：設定網頁。
- `src/dlna/`：DLNA 播放。`upnp.rs` 是搜尋、描述、指令與事件；`mod.rs` 是播放與換曲；`http.rs`、`decode.rs`、`dsd.rs` 是讀檔與解碼（Symphonia，MPL-2.0）。
- `src/dsp/`：把 44.1 到 96 kHz 的 PCM 升頻成 PCM（到 384 kHz）或 DSD（到 DSD512），預設關閉。`filter.rs` 是升頻濾波器，`modulator.rs` 是 DSD 調變器，`speed.rs` 是網頁上的速度測試，都移植自 rooPlayer 的 `roo-dsp`；`mod.rs` 決定輸出格式並接進播放流程。
- `src/dsp/cut.rs`：升頻成 DSD 時，暫停與停止的淡入淡出。DSD 不能調音量，所以把那一小段重新調變，再找兩邊累計值相同的位置接回去。PCM 的淡入淡出在 `src/stream.rs`；原生 DSD 與 DoP 不處理。
- `src/network.rs`：Jumbo Frame 的網路驅動與 Wi-Fi，都預設關閉，關閉時不載入任何東西。
- `extras/`：這兩項功能用到的檔案，包在主程式裡，所以網頁更新就能送達。`build-driver.sh` 與 `build-wifi.sh` 在 Ubuntu 26.04 的容器內重新製作 `extras/built/`。核心換版時兩個都要重做。授權在 `extras/LICENSES.txt`。
- `src/spotify/`：Spotify Connect。`mod.rs` 管理 Spotify 的程式 Soloist、音量與播放資訊；`program.rs` 檢查上傳的檔案，並在 `/run/spotify`（記憶體）裡隔離執行；`pulse.rs` 是 PulseAudio 通訊協定的伺服器端，DAC 播掉多少才向 Soloist 要多少，所以不必重新取樣；`ws.rs` 是控制連線。功能關閉時什麼都不載入。
- `src/https.rs`：下載 Spotify 封面與新版本。
- `src/update.rs`：從 GitHub 檢查、驗證並安裝新版本，失敗時換回原來的版本。發布方式與簽章金鑰見 `RELEASE.md`，簽章工具在 `tools/sign/`。
- `src/now.rs`：目前播放的歌名、演出者、專輯與封面，來自 Roo Bridge 的 `now_playing`、DLNA 的資料或檔案內嵌的標籤。封面只放在記憶體。
- `src/screen/`：HDMI 螢幕的畫面，直接畫在 `/dev/fb0`。開機時沒有接螢幕就不會執行。字型在 `assets/`。
- `LICENSES-program.txt`：使用的開放原始碼元件，相依套件改變後用 `python3 image/licenses.py` 重新產生。
- `image/build.sh`：製作 SD 卡映像檔。套件清單與校驗碼在 `image/packages.txt`。
- `extras/sources.sh`：收集映像檔與主程式內所有 Ubuntu 元件的原始碼，做成發布時要附上的 `rooNAA-<版本>-sources.tar`。
- `PROTOCOL.md`：傳輸協定。
- 版本號只有一處：`Cargo.toml`，與 rooPlayer 無關。

## 自行製作映像檔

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
