<div align="center">

<img src="web/icon.svg" width="200" alt="rooNAA 圖示">

# rooNAA

**把樹莓派 4 變成網路音訊接收端：從區域網路收下音樂，交給 USB DAC 播放。**

[![Release](https://img.shields.io/github/v/release/tzungli/rooNAA?color=6b4fd8&label=Release)](https://github.com/tzungli/rooNAA/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Raspberry%20Pi%204-c51a4a)](#需要的設備)
[![License](https://img.shields.io/badge/License-MIT-green)](#授權)

[需要的設備](#需要的設備) · [下載](#下載) · [第一次安裝](#第一次安裝) · [功能介紹](#功能介紹) · [音樂播放與專輯庫](#音樂播放與專輯庫) · [升頻](#升頻) · [傳輸與極淨微封包](#傳輸與極淨微封包) · [更新](#更新) · [Spotify Connect](#開啟-spotify-connect) · [開發](#開發)

<img src="docs/images/web-playing.webp" width="900" alt="rooNAA 的設定網頁：左側是封面、歌曲、播放控制鍵與訊號路徑，右側是音源設定">

</div>

- **三合一無損輸出後端＋`rooLoopback` 虛擬迴路轉傳（v0.7.3 強化）**：除了本機 **USB DAC**，現在可免插 USB DAC 直接將所有音源（本機專輯庫、Spotify Connect、DLNA、UAC2 與樹莓派升頻後的 PCM/DSD）無損轉傳至區網 **DLNA 串流機**（如 Eversolo T8、Aurender ACS10，支援 24-bit WAV 768k / 64-bit 256 GiB DFF & DSF Native DSD512）或另一台 **Roo Bridge（rooNAA）**，並於轉傳時自動附帶簡約白底 `rooNAA` 512×512 PNG 專輯封面供機器螢幕顯示；內建 Linux 7.0 原生 768 kHz / Native DSD512 `snd-aloop`（`rooLoopback`）與 PI 鎖鐘伺服，連 **HQPlayer NAA** 與 **Roon Bridge** 也能 100% 固定最大音量無損轉傳。同時修復多台 Spotify Connect 裝置同帳號並存時，非作用中的 `rooNAA` 誤送 `pause`/`seek 0` 導致其他裝置（如 `rooPlayer`）重播的問題。
- **六大音源常駐並存（後來先播）＋獨立專輯庫**：[rooPlayer](https://github.com/tzungli/roop2) 的 Roo Bridge、**HQPlayer NAA**（原樣直通 DAC）、**Roon Bridge**、**獨立專輯庫與音樂資料夾管理**（封面牆＋每頁 100 張分頁＋搜尋、USB 外接碟、NAS SMB 自動探索掛載）、DLNA／UPnP，以及 Spotify Connect；無須手動切換模式，後來播放者自動接手輸出。
- **Diretta 風格極淨微封包傳輸＋Roo Bridge v1 抗掉包優化**：支援 `50–500 µs`（`2–20 kHz`）單微封包 Cycle Time 調諧、有線網卡硬體**一包一喚醒（1-packet-per-IRQ）**、**一鍵自動尋找最佳週期（Auto Calibration）**、**`nohz_full` 核心完全隔離**，並升級 ARMv8 硬體 CRC-32、單次取鎖收包、DSCP EF QoS 與可選 1-of-8 XOR FEC 0-RTT 抗掉包。
- **樹莓派 8 款黃金陣容升頻濾波器＋6 款 ARM64 NEON 極速 DSD 調變器**（預設關閉）：完整移植 rooPlayer v0.4.1 全線旗艦濾波器與 6 款調變器（`Sdm5` / `Sdm7` / `Ec5` / `Ec7` / `MASH-7` / `CASCADE-7`），針對樹莓派 4 Cortex-A72 打造 16-bit 矩陣超前預展開、純 NEON `F4`/`Order`/`Pick` Trellis、8-bit L1 查表 63-tap 高斯 FIR 與雙相位 NEON FFT 複數乘加，最高支援 PCM 384 kHz / DSD512（預設餘量 `−3 dB` 高電平零壓縮）。
- **用網頁設定**：手機或電腦都能操作，不必接鍵盤與螢幕（v0.7.1 優化桌面版面比例：左側播放資訊精簡至 80% 寬度，右側設定區字級與間距更俐落易讀）。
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
  M["音樂播放<br>專輯庫／USB／NAS SMB"] --> U["升頻（選用）"]
  B["DLNA／UPnP<br>手機 App 或其他播放器"] --> U
  C["Spotify Connect"] --> U
  O --> D["USB DAC"]
  U --> D
```

| 音源 | 說明 |
| --- | --- |
| Roo Bridge | 接收 rooPlayer 送來的 PCM 與 DSD，原樣輸出。升頻與音效在 rooPlayer 設定。需要 [rooPlayer 0.3.9](https://github.com/tzungli/roop2/releases/latest) 以上版本（搭配 0.4.1+ 支援硬體 CRC-32、DSCP EF、s24le3 與可選 XOR FEC） |
| HQPlayer NAA（常駐並存） | 作為 HQPlayer Network Audio Adapter 接收端，跳過所有本機音訊處理原樣直出 USB DAC；與其他音源常駐並存並採「後來先播」自動交接 |
| Roon Bridge（常駐並存） | 作為 Roon Ready / Roon Bridge 端點接收 Roon 串流；與其他音源常駐並存並採「後來先播」自動交接 |
| 音樂播放與專輯庫 | 建立專屬**專輯庫封面牆**（含分頁、小／中／大封面與搜尋），或於「音樂資料夾管理」直接瀏覽 **USB 隨身碟／外接硬碟**與 **NAS（SMB）共用資料夾**，依內嵌 `Disc / Track` 編號排序並無縫播放，支援 FLAC、WAV、AIFF、ALAC、MP3、AAC、OGG、DSF、DFF |
| DLNA／UPnP | 支援 FLAC、WAV、AIFF、ALAC、MP3、AAC、Vorbis、DSF、DFF |
| Spotify Connect（預設關閉） | 需要 Spotify Premium，並自行準備 Spotify 的 Soloist 程式與 API 金鑰，見[設定步驟](#開啟-spotify-connect) |

### 音樂播放與專輯庫

打開網頁後直接進入「**音樂**」分頁，無須額外安裝 App，即可把樹莓派當作獨立音樂轉盤使用。上方提供 **「專輯庫」** 與 **「音樂資料夾管理」** 兩個簡潔分頁，並採全寬流體版面充分利用螢幕空間：

<img src="docs/images/web-music-albums.webp" width="900" alt="音樂分頁 — 獨立專輯庫封面牆、即時搜尋與小／中／大封面尺寸切換">

- **獨立專輯庫（封面牆＋分頁＋搜尋）**：
  - 在「音樂資料夾管理」瀏覽 USB 或 NAS 資料夾並按下「**＋ 匯入專輯庫**」，即邊掃描邊即時呈現專輯牆（每掃滿 50 張專輯自動存檔一次至記憶卡，避免大型曲庫中途重開遺失進度）。
  - 支援 **每頁 100 張分頁瀏覽**、**小／中／大**三種封面尺寸與即時關鍵字搜尋（專輯名稱、演出者、曲名）。
  - 封面縮圖自動壓縮並僅快取於記憶體，有效避免記憶卡空間膨脹。

| 來源（音樂資料夾管理） | 使用方式 | 特點 |
| --- | --- | --- |
| **USB 儲存裝置** | 將隨身碟或外接 SSD 插入樹莓派 USB 孔，自動以唯讀模式掛載 | 不需開電腦或手機；支援 exFAT、FAT32、NTFS、ext4 與「安全退出」 |
| **NAS / SMB 共用** | 內建**掃描區網 SMB 主機**與**自動列出共用資料夾**（自動過濾系統隱藏共享），直接呼叫 Linux 核心 CIFS 唯讀掛載 | 帳密僅存於裝置本機、不會回傳前端；適合集中管理大型無損曲庫並匯入專輯庫 |

- **智慧曲目排序**：優先依檔案內嵌的 `Disc / Track` 編號排序，沒有標籤的檔案則自動退回自然檔名排序（確保 `2.flac` 排在 `10.flac` 之前）。
- **無縫連續播放（Gapless）**：同取樣率與格式的相鄰曲目會連續送入同一個音訊串流，DAC 不會中斷重鎖。
- **完整整合**：支援樹莓派 PCM／DSD 升頻、網頁與 HDMI 螢幕封面顯示，以及「上一首／暫停／下一首」控制；當 rooPlayer 透過 Roo Bridge 開始播放時會自動讓出 DAC。

> [!IMPORTANT]
> **USB 儲存裝置**、**NAS / SMB 掛載**與新版 **`nohz_full` 核心完全隔離** 需要內建於新版記憶卡映像檔的核心模組與開機參數。若您使用的是舊版燒錄的記憶卡，請先重新燒錄新版 `.img.xz`。

<table>
<tr>
<td width="50%"><img src="docs/images/web-music-usb.webp" alt="音樂資料夾管理 — USB 儲存裝置瀏覽與播放佇列"></td>
<td width="50%"><img src="docs/images/web-music-smb.webp" alt="音樂資料夾管理 — NAS / SMB 自動探索與共用資料夾清單"></td>
</tr>
<tr>
<td align="center">USB 儲存裝置瀏覽與播放佇列</td>
<td align="center">NAS / SMB 自動探索與共用資料夾清單</td>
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

<img src="docs/images/web-upsampling.webp" width="900" alt="升頻分頁：新增高斯・最小相位濾波器、DSD 規格、調變器、−3 dB 音量餘量與速度測試">

- PCM 最高到 384 kHz，DSD 最高到 DSD512，預設音量餘量 `−3 dB`（高電平 100% 無壓縮線性運作），跨家族（48 kHz → 44.1 kHz 家族 DSD）第二級濾波器已升級至 48-tap / β=16.5。
- 用於音樂播放（專輯庫／USB／NAS／本機資料夾）、DLNA 與 Spotify Connect。Spotify Connect 要在「音源」分頁另外開啟；rooPlayer 的音訊不在樹莓派升頻。
- 內建 **8 款黃金陣容數位升頻濾波器**（完整移植自 rooPlayer v0.4.1），針對樹莓派 4 採 2× FFT 分段捲積（ARM64 NEON 雙相位單次掃描複數乘加 `vld2q_f64`/`vfmaq_f64`）＋多級半帶倍頻＋48-tap 跨家族 NEON `D2` 內積最佳化，且對稱長階濾波器（`SincM`／`PolyExt3`）以偶對稱鏡像大幅縮短切換初始化時間：

| 濾波器 | 20 kHz | 22.05 kHz (Nyquist) | 24 kHz | 相位與特性 |
| :--- | :---: | :---: | :---: | :--- |
| **高斯精粹・線性** | `0.000 dB` | **`-303.0 dB`** | `-310+ dB` | 線性相位，超深抑鏡全能旗艦（預設） |
| **高斯精粹・中間** | `0.000 dB` | **`-317.5 dB`** | `-310+ dB` | 50/50 頻譜分解中間相位，極短前振鈴（`0.215 ms`） |
| **高斯精粹・最小** | `-0.08 dB` | **`-280.0 dB`** | `-300+ dB` | 最小相位切趾，零前振鈴、高頻清澈自然 |
| **高斯短階・中間** | `-0.211 dB` | `-170.4 dB` | `-220+ dB` | 321 階 35/65 微中間相位，黑膠溫潤立體與極低 CPU |
| **柔順緩降・線性** | `-4.502 dB` | `-100.4 dB` | `-152.7 dB` | 145 階線性相位，短振鈴、高頻柔和圓潤 |
| **柔順緩降・最小** | `-4.503 dB` | `-100.4 dB` | `-151.5 dB` | 145 階最小相位，超短前振鈴類比韻味 |
| **深度切趾・長階** | `0.000 dB` | **`-289.3 dB`** | `-290+ dB` | 線性相位，深度切趾長階磚牆 |
| **百萬階・磚牆** | `0.000 dB` | **`-280.5 dB`** | `-304.9 dB` | 線性相位，極致陡降 22 kHz 完整頻寬 |

- 內建 **6 款 ARM64 NEON 極速 DSD 調變器**（`turbo.rs` 專為樹莓派 4 Cortex-A72 打造，零音質劣化）：
  - **5 階／7 階標準（`Sdm5` / `Sdm7`）**與 **CASCADE-7**：採 16-bit 矩陣超前預展開＋`f64`（`D2`）雙精度狀態＋4-bit 整數 `I4` 查表＋16 筆批次 NEON dither，徹底打破串列相依瓶頸。
  - **5 階／7 階超淨補償（`Ec5` / `Ec7`）**：全暫存器常駐 `F4`（`float32x4_t`）＋純 NEON `Order` Top-4 排序網路＋單指令 `vqtbl1q_u8` 洗牌＋雙鏈穿插排程。
  - **MASH-7（雙級 7+7）**：Stage 1 採 `Direct<7, 4>` 矩陣預展開、63-tap 高斯 FIR 改 16 KB L1 常駐 8-bit 查表（每樣本 8 次查表加法，與 `f64` 卷積位元級等價）、Stage 2 採 inline 純 NEON `Paths<7>`，徹底消除多執行緒搶核。
- 樹莓派能跑到哪個規格，取決於選擇的組合。請先按「測試這台樹莓派的速度」，跑不動的組合會標示出來。

### 傳輸與極淨微封包

<img src="docs/images/web-transport.webp" width="900" alt="傳輸分頁：即時連線品質健康燈號、自動尋找最佳週期（Auto Calibration）、6 組預設組合與 Cycle Time 頻點列">

這一頁控制 **Roo Bridge**（`rooPlayer` ↔ `rooNAA`）的即時網路傳輸節奏，設定變更會立即推送給 `rooPlayer` 生效，無須重新啟動：

- **Diretta 風格單微封包週期模式（Cycle Time）**：
  - 支援 `50–500 µs`（對應切換基頻 `2–20 kHz`）固定週期單微封包發送（MTU 下限開放至 `128 B`），大幅壓低接收端低頻電源電流脈衝。
  - 提供一鍵預設卡片：**極淨微封包（100 µs / 10 kHz）**、**超靜音高頻（50 µs / 20 kHz）**、平均（標準）、低延遲、寬鬆（Wi-Fi）與成批對照。
  - 偵測為 Wi-Fi 連線時自動停用微封包防呆，避免無線環境斷音。
- **有線網卡硬體「一包一喚醒」與核心完全隔離**：
  - 啟用單微封包模式時，自動透過 Linux `SIOCETHTOOL` 關閉樹莓派 4 `eth0` 中斷合併（`rx_max_coalesced_frames = 1`、`rx_coalesce_usecs = 0`）並啟用 UDP `SO_BUSY_POLL`，讓網卡嚴格跟隨 `Cycle Time` 同步喚醒；切回一般模式時自動恢復預設值。
  - 新版映像檔於開機參數啟用 `isolcpus=domain,2,3 nohz_full=2,3 rcu_nocbs=2,3`，讓網路收包（Core 2）與 USB DAC 輸出（Core 3）徹底遠離 Linux 週期性 tick 中斷。
- **一鍵自動尋找最佳週期（Auto Calibration）與即時健康燈號**：
  - 透過 `rooPlayer` 播放音樂時按下「**開始自動校準**」，自動依序實測 `500 → 50 µs` 的平均間隔、1–99% 抖動與遺失／中斷數，並自動鎖定最低抖動的甜蜜點。
  - 播放期間於分頁頂部顯示 **綠／黃／紅即時健康燈號**，客觀驗證目前設定是否穩定。

> [!IMPORTANT]
> `nohz_full=2,3 rcu_nocbs=2,3` 核心完全隔離位於開機參數 `cmdline.txt`，需**重新燒錄新版 `.img.xz` 記憶卡映像檔**才會生效（僅透過 `.roona` 線上更新仍可使用單微封包、一包一喚醒、自動校準與全新濾波器）。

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
- `src/local/`：音樂播放與獨立專輯庫。`storage.rs` 負責 USB 唯讀自動掛載／安全退出、SMB/CIFS 掛載、區網掃描與純 Rust SMB2/3 共享清單查詢；`library.rs` 負責專輯庫索引、封面壓縮快取與搜尋；`tags.rs` 負責快速讀取內嵌 `Disc / Track` 與自然檔名排序；`mod.rs` 負責播放佇列、無縫換曲與瀏覽器邊傳邊播串流。
- `src/dsp/`：把 44.1 到 96 kHz 的 PCM 升頻成 PCM（到 384 kHz）或 DSD（到 DSD512），預設關閉。只用於 rooPlayer 以外的來源，rooPlayer 與 HQPlayer NAA 的音訊一律原樣輸出。`filter.rs` 是 8 款黃金陣容升頻濾波器（含 ARM64 NEON 雙相位 FFT 複數乘加與 `D2` 跨家族內積），`modulator.rs` / `mash7.rs` / `cascade7.rs` / `turbo.rs` 是 6 款 DSD 調變器與 Cortex-A72 NEON 極速核心，`speed.rs` 是網頁上的速度測試；`mod.rs` 決定輸出格式並接進播放流程。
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
