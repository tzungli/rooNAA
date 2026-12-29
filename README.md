<div align="center">

<img src="web/icon.svg" width="200" alt="rooNAA 圖示">

# rooNAA

**把樹莓派 4 變成網路音訊接收端：從區域網路收下音樂，交給 USB DAC 播放。**

[![Release](https://img.shields.io/github/v/release/tzungli/rooNAA?color=6b4fd8&label=Release)](https://github.com/tzungli/rooNAA/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Raspberry%20Pi%204-c51a4a)](#需要的設備)
[![License](https://img.shields.io/badge/License-MIT-green)](#授權)

[需要的設備](#需要的設備) · [下載](#下載) · [第一次安裝](#第一次安裝) · [功能介紹](#功能介紹) · [資料夾音樂播放](#資料夾音樂播放) · [更新](#更新) · [Spotify Connect](#開啟-spotify-connect) · [開發](#開發)

<img src="docs/images/web-playing.webp" width="900" alt="rooNAA 的設定網頁：左側是封面、歌曲、播放控制鍵與訊號路徑，右側是音源設定">

</div>

- **四種音源**：[rooPlayer](https://github.com/tzungli/roop2) 的 Roo Bridge、**資料夾音樂播放**（USB 隨身碟／外接硬碟、NAS SMB 網路共用、電腦／手機本機資料夾串流）、手機 App 或其他播放器的 DLNA，以及 Spotify Connect。
- **PCM 與 DSD**：依 DAC 的能力，以原生 DSD 或 DoP 輸出。
- **樹莓派升頻**（預設關閉）：把 44.1 到 96 kHz 的 PCM 升頻成 PCM 或 DSD（預設餘量 `−3 dB`，高電平峰值不壓縮）。
- **用網頁設定**：手機或電腦都能操作，不必接鍵盤與螢幕。
- **可以直接拔電**：系統在記憶體中執行，記憶卡平常是唯讀。

> [!NOTE]
> 圖中的歌曲、演出者、封面與 DAC 都是自製的示範內容。

## 需要的設備

| 設備 | 說明 |
| --- | --- |
| Raspberry Pi 4 | Raspberry Pi 5 尚未在實機上測試，其他型號不支援 |
| microSD 記憶卡與讀卡機 | 建議 8 GB 以上 |
| USB DAC | 接在樹莓派的 USB 插座 |
| 網路線 | 第一次開機要用有線網路，之後可以改用 Wi-Fi |
| HDMI 螢幕（選用） | 顯示封面與歌曲資訊 |
| USB 隨身碟／外接 SSD（選用） | 直接插在樹莓派上播放資料夾內的音樂（支援 exFAT、FAT32、NTFS、ext4） |

## 下載

到 [最新版本](https://github.com/tzungli/rooNAA/releases/latest) 下載：

| 檔案 | 用途 |
| --- | --- |
| `rooNAA-版本.img.xz` | 第一次安裝，燒錄到記憶卡 |
| `rooNAA-版本.roona` | 已經安裝過，從網頁手動更新 |

同一頁的其他檔案一般使用不用下載：`rooNAA-update.txt` 是自動更新用的，`rooNAA-版本-sources.tar` 是映像檔內開放原始碼元件的原始碼。下載後可以用 `SHA256SUMS.txt` 核對檔案。

## 第一次安裝

### 燒錄記憶卡

1. 下載 `.img.xz`，不用解壓縮。
2. 在電腦安裝並打開 [Raspberry Pi Imager](https://www.raspberrypi.com/software/)，把記憶卡插進讀卡機。
3. 選擇樹莓派的型號，作業系統選擇「使用自訂映像檔」（Use custom），再選取剛才下載的檔案。
4. 選擇記憶卡，請確認沒有選錯。**這張卡原有的資料會全部清除。**
5. 如果詢問是否套用自訂設定，選擇不要，然後開始寫入。Windows 若詢問是否要格式化，請按取消。

### 接線與開機

```mermaid
flowchart LR
  R["路由器"] -- "網路線" --> P["樹莓派 4<br>插入記憶卡"]
  P -- "USB" --> D["USB DAC"] --> A["擴大機或耳機"]
  P -. "HDMI（選用）" .-> S["螢幕"]
```

6. 寫入與驗證完成後，把記憶卡插進樹莓派，接上網路線與 USB DAC，打開 DAC，最後接上樹莓派的電源。
7. 用同一個網路內的電腦或手機打開 <http://rooNAA.local>。打不開時，到路由器的裝置清單查 rooNAA 的 IP 位址，直接輸入該位址。
8. 在網頁上確認已找到 DAC，就可以從 DLNA App 選擇這台裝置播放。**第一次播放前，請先把 DAC 或擴大機的音量轉小。**

需要 Wi-Fi 時，在網頁的「網路」分頁開啟。沒有插網路線時才會使用 Wi-Fi。

## 功能介紹

### 音源與處理方式

```mermaid
flowchart LR
  A["rooPlayer<br>Roo Bridge"] --> O["原樣輸出"]
  M["資料夾音樂播放<br>USB／NAS SMB／本機資料夾"] --> U["升頻（選用）"]
  B["DLNA／UPnP<br>手機 App 或其他播放器"] --> U
  C["Spotify Connect"] --> U
  O --> D["USB DAC"]
  U --> D
```

| 音源 | 說明 |
| --- | --- |
| Roo Bridge | 接收 rooPlayer 送來的 PCM 與 DSD，原樣輸出。升頻與音效在 rooPlayer 設定。需要 [rooPlayer 0.3.9](https://github.com/tzungli/roop2/releases/latest) 以上版本 |
| 資料夾音樂播放 | 直接在網頁選取 **USB 隨身碟／外接硬碟**、**NAS（SMB）共用資料夾**或**電腦／手機本機資料夾**，依內嵌 `Disc / Track` 編號排序並無縫依序播放，支援 FLAC、WAV、AIFF、ALAC、MP3、AAC、OGG、DSF、DFF |
| DLNA／UPnP | 支援 FLAC、WAV、AIFF、ALAC、MP3、AAC、Vorbis、DSF、DFF |
| Spotify Connect（預設關閉） | 需要 Spotify Premium，並自行準備 Spotify 的 Soloist 程式與 API 金鑰，見[設定步驟](#開啟-spotify-connect) |

### 資料夾音樂播放

打開網頁後直接進入「**音樂**」分頁，無須額外安裝 App，即可把樹莓派當作獨立音樂轉盤使用。支援三種檔案來源：

| 來源 | 使用方式 | 特點 |
| --- | --- | --- |
| **USB 儲存裝置** | 將隨身碟或外接 SSD 插入樹莓派 USB 孔，自動以唯讀模式掛載 | 不需開電腦或手機；支援 exFAT、FAT32、NTFS、ext4 與「安全退出」 |
| **NAS / SMB 共用** | 在網頁新增主機 IP、共用資料夾名稱與帳密（訪客可留空），連線後瀏覽播放 | 帳密僅存於裝置本機、不會回傳前端；適合集中管理大型無損曲庫 |
| **電腦／手機資料夾** | 在網頁點選「選擇資料夾」，由瀏覽器讀取標籤並依序串流至 rooNAA | 免重燒記憶卡，隨選即播，並自動預傳下一首達成無縫切換（播放時請保持分頁開啟） |

- **智慧曲目排序**：優先依檔案內嵌的 `Disc / Track` 編號排序，沒有標籤的檔案則自動退回自然檔名排序（確保 `2.flac` 排在 `10.flac` 之前）。
- **無縫連續播放（Gapless）**：同取樣率與格式的相鄰曲目會連續送入同一個音訊串流，DAC 不會中斷重鎖。
- **完整整合**：支援樹莓派 PCM／DSD 升頻、網頁與 HDMI 螢幕封面顯示，以及「上一首／暫停／下一首」控制；當 rooPlayer 透過 Roo Bridge 開始播放時會自動讓出 DAC。

> [!TIP]
> **USB 儲存裝置**與 **NAS / SMB** 需要內建於新版記憶卡映像檔的核心模組（`usb-storage`、`exfat`、`ntfs3`、`cifs`）。若您使用的是舊版燒錄的記憶卡，請先重新燒錄新版 `.img.xz`；**電腦／手機本機資料夾串流**則可直接透過 `.roona` 線上更新使用。

<img src="docs/images/web-music-usb.webp" width="900" alt="音樂分頁 — USB 儲存裝置瀏覽、實際播放與播放佇列">

<table>
<tr>
<td width="50%"><img src="docs/images/web-music-smb.webp" alt="音樂分頁 — NAS / SMB 共用資料夾設定"></td>
<td width="50%"><img src="docs/images/web-music-browser.webp" alt="音樂分頁 — 電腦／手機本機資料夾串流"></td>
</tr>
<tr>
<td align="center">NAS / SMB 共用資料夾設定</td>
<td align="center">電腦／手機本機資料夾串流</td>
</tr>
</table>

### 播放畫面與控制鍵

<table>
<tr>
<td width="30%"><img src="docs/images/web-phone.webp" alt="手機上的 rooNAA 網頁，深色主題：封面、歌名、進度、播放控制鍵與訊號路徑"></td>
<td><img src="docs/images/hdmi.webp" alt="HDMI 螢幕畫面：左側是封面，右側是歌名、演出者、專輯、音訊格式與進度"></td>
</tr>
<tr>
<td align="center">手機網頁</td>
<td align="center">HDMI 螢幕</td>
</tr>
</table>

- 網頁顯示封面、歌曲資訊，以及來源、處理到 DAC 的訊號路徑。
- 「上一首」、「開始／暫停」、「下一首」可以控制 rooPlayer、Spotify Connect 與 DLNA。
- DLNA 的播放清單在 App 裡：「上一首」會回到這首歌的開頭；App 有先交出下一首時，「下一首」才能使用。
- 接上 HDMI 螢幕就會顯示封面與歌曲資訊。螢幕要在開機前接好。

### 升頻

<img src="docs/images/web-upsampling.webp" width="900" alt="升頻分頁：升頻方式、DSD 規格、調變器、濾波器、音量餘量與速度測試">

- PCM 最高到 384 kHz，DSD 最高到 DSD512，另可選擇濾波器與調變器（預設音量餘量 `−3 dB`）。
- 用於資料夾音樂播放、DLNA 與 Spotify Connect。Spotify Connect 要在「音源」分頁另外開啟；rooPlayer 的音訊不在樹莓派升頻。
- 樹莓派能跑到哪個規格，取決於選擇的組合。請先按「測試這台樹莓派的速度」，跑不動的組合會標示出來。

### 傳輸與緩衝

<img src="docs/images/web-transport.webp" width="900" alt="傳輸分頁：四種預設組合、送出方式、緩衝長度與自動加長緩衝">

- 這一頁只影響 Roo Bridge，有「平均」、「低延遲」、「寬鬆」等預設組合。
- 資料延遲到緩衝快用完時，會自動加長緩衝。

## 更新

<img src="docs/images/web-device.webp" width="900" alt="裝置分頁：軟體更新、名稱、指示燈與重新啟動等按鈕">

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

## 開發

<details>
<summary>原始碼、自行製作映像檔與測試</summary>

### 原始碼

- `src/`：接收端程式與網頁伺服器。`web/index.html`：設定網頁。
- `src/dlna/`：DLNA 播放。`upnp.rs` 是搜尋、描述、指令與事件；`mod.rs` 是播放與換曲；`http.rs`、`decode.rs`、`dsd.rs` 是讀檔與解碼（Symphonia，MPL-2.0）。
- `src/local/`：資料夾音樂播放。`storage.rs` 負責 USB 唯讀自動掛載／安全退出、SMB/CIFS 掛載與安全目錄瀏覽；`tags.rs` 負責快速讀取內嵌 `Disc / Track` 與自然檔名排序；`mod.rs` 負責播放佇列、無縫換曲與瀏覽器串流接收（共用 `src/dlna/decode.rs` 與 `dsd.rs` 解碼器）。
- `src/dsp/`：把 44.1 到 96 kHz 的 PCM 升頻成 PCM（到 384 kHz）或 DSD（到 DSD512），預設關閉。只用於 rooPlayer 以外的來源，rooPlayer 的音訊一律原樣輸出。`filter.rs` 是升頻濾波器，`modulator.rs` 是 DSD 調變器，`speed.rs` 是網頁上的速度測試，都移植自 rooPlayer 的 `roo-dsp`；`mod.rs` 決定輸出格式並接進播放流程。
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

### 製作

```
WORK=/tmp/roona image/build.sh
```

`WORK/out` 內會有映像檔（`.img.xz`）與網頁更新用的檔案（`.roona`）。需要的工具寫在 `build.sh` 開頭。

### 在電腦上測試

```
ROONA_PORT=39850 ROONA_WEB_PORT=8080 ROONA_DATA=/tmp/data ROONA_SIMULATED_DAC=/tmp/heard.raw cargo run
```

模擬 DAC 會把收到的取樣寫進檔案。加上 `ROONA_SCREEN=/tmp/screen.png:1920x1080`，螢幕的畫面會寫成圖片。

Spotify Connect 用 `tests/spotify/soloist.c` 模擬，裡面沒有 Spotify 的任何東西。編譯後包成 `.tar.gz`，再執行 `python3 tests/spotify/run.py <roona> <soloist.tgz>`（需要 numpy 與 libpulse0）。

### Spotify 的 Soloist

Spotify 不允許散布 Soloist，所以不可放進這個專案、映像檔或更新檔。使用者自己下載，在網頁上傳，並用自己的 API 金鑰。rooNAA 只附上 Ubuntu 的函式庫（`extras/built/spotify-runtime.tar.xz`），由 `extras/build-spotify.sh` 依 `extras/spotify-packages.txt` 製作。

### 映像檔

系統開機後完全在記憶體中執行，SD 卡平常是唯讀，只在儲存設定或更新的那一刻寫入，所以可以直接拔電。寫入時先把新檔案完整寫好，再依序換掉舊檔案（`src/system.rs` 的 `store`）；在任何一個時間點斷電，留下的不是舊內容就是新內容。

### 名稱

0.2.0 以前叫 rooNA。下列名稱保留原樣，因為已經燒錄的 SD 卡、舊版網頁與 rooPlayer 都靠它們運作：執行檔 `roona`、`roona.json`、`roona.id`、`roona.bin`、環境變數 `ROONA_*`、標頭 `X-RooNA`、更新檔的副檔名 `.roona` 與開頭 `ROONA-UPDATE-1`，以及 DLNA 裝置編號的前半段。網頁同時回應 `rooNAA.local` 與 `rooNA.local`。

</details>

## 授權

rooNAA 自己的程式碼採用 MIT 授權（`LICENSE`）。下列內容不屬於 MIT 授權的範圍，各自依原本的授權：

- `extras/genet-jumbo/` 與 `extras/built/genet-jumbo*`：修改自 Linux 核心的 bcmgenet 驅動，GPL-2.0。
- `extras/built/wifi.tar.xz`：Linux 核心模組、wpa_supplicant 與 Wi-Fi 晶片韌體，見 `extras/LICENSES.txt`。
- `extras/built/spotify-runtime.tar.xz`：未經修改的 Ubuntu 函式庫，見 `extras/built/spotify-licenses.txt.xz`。
- `assets/` 的 Noto Sans CJK 字型：SIL Open Font License，見 `assets/OFL.txt`。
- 編譯時使用的 Rust 套件：見 `LICENSES-program.txt`。
