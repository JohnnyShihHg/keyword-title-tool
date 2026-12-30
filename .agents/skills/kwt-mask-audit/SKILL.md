---
name: kwt-mask-audit
description: >-
  關鍵時刻剪輯工具遮罩稽查、自動修正、全集章節時間標回寫文稿與 promo 裁切／加掛流程。
  當使用者提到「關鍵時刻」、要求檢查輸出影片是否遮蓋成功、確認誤遮／漏遮、
  修正遮罩並重出可用影片、輸出全集時間標並寫回文稿、或砍／加片尾 promo 時使用。
---

# 關鍵時刻：遮罩稽查、修正與後製 CLI

原則：**寧可少遮，不能多遮**。永遠走內建通道，**不要**手動改 `第N段.mp4`、`第N段.filter.txt` 或刪 `.done`。

## 步驟 1：定位當日專案與執行檔

- 若使用者沒有指定輸出資料夾，優先讀取 `%LOCALAPPDATA%\tw.ebc.keyword-title-tool\last_autocut.json`，取得：
  - `output_dir`、`audit_path`、`overrides_path`、`rerender_cfg_path`、`lock_path`、`render_status_path`、`watching`
- 執行檔挑選（同時檢查安裝版與本機編譯版，**兩者皆存在時取 `LastWriteTimeUtc` 較新者**，避免本機剛改完未發版卻跑舊安裝檔，或自動更新後跑舊編譯檔）：
  ```powershell
  $exe = @(
    "$env:LOCALAPPDATA\KeywordTitleTool\keyword-title-tool.exe",
    'D:\kwt\keyword-title-tool\target\release\keyword-title-tool.exe'
  ) | Where-Object { Test-Path -LiteralPath $_ } |
    Sort-Object { (Get-Item -LiteralPath $_).LastWriteTimeUtc } -Descending |
    Select-Object -First 1
  ```

> Windows 下此程式為 GUI 子系統，所有 CLI 指令都必須使用 `Start-Process -Wait -PassThru`，並讀取產出的 JSON／error.txt。PowerShell 5.1 傳入含空白的路徑時請手動加雙引號（例如 `"\"$path\""`），避免被切開；`--promo` 參數也可省略讓程式自動讀 `settings.json`。

## 步驟 2：一鍵產出比對拼圖（可與監看中工具並行）

```powershell
# 全段自動遮罩＋本機 AI 不確定候選拼圖
Start-Process -FilePath $exe -ArgumentList '--audit-sheets', $outputDir -Wait -PassThru

# 抓漏遮（FN）：整段定時總覽（預設每 4 秒 1 格，已遮格標示 [MASK]；可傳 '4'、'1,4' 或 'all'，選填 '--step', '3'、'--rendered'）
Start-Process -FilePath $exe -ArgumentList '--audit-sheets', $outputDir, '--overview', '4' -Wait -PassThru

# 找精準切點或漏遮起訖：指定秒數區間高密度放大（時間支援純秒數如 '65.5' 或時間碼 '01:05.5'／'00;01;05;15'，選填 '--step', '0.25'、'--rendered'）
Start-Process -FilePath $exe -ArgumentList '--audit-sheets', $outputDir, '--zoom', '4', '60', '90' -Wait -PassThru
```

- 讀 `<output_dir>\.autocut\audit_sheets\index.json`（總覽讀 `overview_index.json`、放大讀 `zoom_index.json`；錯誤皆在同目錄 `error.txt`，純 Rust 繪字無 Fontconfig 警告）。
- 同步檢查 `<output_dir>\.autocut\audit.json` 的 `stills[]`：若根目錄「每段都比」（`segment: null`）的靜圖帶有 `prefix_hint`（檔名前綴 `22`／`23-1`／`23-2` 等），留意是否應歸入對應段落子資料夾（小框衍生圖放「每段都比」已提高門檻至 `NCC >= 0.90` 防跨段誤遮，但專屬某段的圖放回該段資料夾最準）。
- 用 `read_file`（高解析度）**逐張目視檢查**所有 `masks_part*.jpg`、`unsure_part*.jpg`（以及需要抓漏遮／找拆段點時的 `overview_s*.jpg`／`zoom_s*.jpg`）。
- 依畫面分類每條遮罩：**正確（TP）**／**誤遮（FP）**／**邊界過長含棚內或別支素材（Over-extend）**／**漏遮（FN）**。

## 步驟 3：寫入覆寫檔 `mask_overrides.json`

只修改 `<output_dir>\.autocut\mask_overrides.json`（**UTF-8 無 BOM**，秒數一律填**成品 `第N段.mp4` 內的相對秒數**）：

```json
{
  "version": 1,
  "splits": [
    { "segment": 5, "at": 605.23 }
  ],
  "segments": {
    "4": {
      "mode": "patch",
      "exclude": [[202.402, 203.603]],
      "add": [
        { "start": 67.57, "end": 70.95, "still": "example.jpg", "layout": "full" },
        { "start": 120.0, "end": 128.5, "still": "關鍵遮版(小).png", "layout": "overlay" }
      ]
    }
  }
}
```

- PowerShell 5.1 特別注意：`ConvertTo-Json` 會把單元素二維陣列壓扁成 `[a, b]`，**請直接用字串寫入或確認 `exclude` 為 `[[a, b]]`**。
- 段號支援動態 `"1"`～`"10"` 段（前端自動切段／串接／壓 BAR／手動遮罩／靜圖與後端同步支援最多 10 段）。
- `mode`：`"patch"`（預設增刪）或 `"replace"`（清空自動遮罩只留 `add`）。
- `layout`：`"full"`、`"dual"` 或 `"overlay"`（1920×1080 透明挖空公版小框圖卡如 `關鍵遮版(小).png` 填 `"overlay"`；即使填 `"dual"` 或省略也會自動偵測透明挖空 PNG 並原位 1:1 透明疊加，不會從正中央裁切縮進左框）。
- `splits`（選填）：需將某段拆成兩段（如 23-2 拆為第 5、6 段）時填 `{ "segment": 5, "at": 段內秒數 }`（若第 6 段已存在會自動將後續段落順移 +1；亦可在單段填 `"rec_ranges": [[側錄起秒, 側錄訖秒]]` 直接覆寫切點）。

## 步驟 4：防衝突重出

先檢查 `index.json` 的 `watcher_active`（或讀 `<output_dir>\.autocut\watcher.lock`）：

- **監看中（`watcher_active == true`）**：**不要**跑 `--autocut-batch`！存檔 `mask_overrides.json` 後工具會在 0.2 秒內自動喚醒重規劃並局部重出；輪詢 `<output_dir>\.autocut\render_status.json`，直到 `overrides_mtime_ms >= 存檔時間` 且 `busy == false`。
- **未在監看**：執行：
  ```powershell
  Start-Process -FilePath $exe -ArgumentList '--autocut-batch', $rerenderCfgPath -Wait -PassThru
  ```
  - 若 `ExitCode` 為 `3`，代表 GUI 工具剛好正在監看並接手，改為等待 `render_status.json` 的 `busy == false`。

## 步驟 5：抽格驗收並回報成品路徑

```powershell
Start-Process -FilePath $exe -ArgumentList '--audit-sheets', $outputDir, '--verify' -Wait -PassThru
```

- 用 `read_file` 檢查 `<output_dir>\.autocut\audit_sheets\verify_overrides.jpg`（與 `verify_index.json`），確認所有 `exclude`（`EXCL*`）及 `mode: "replace"` 清掉的原自動遮罩區間（`CLR*`／`CLEAN`，即使 `exclude` 為空也會自動從 `cleared_masks` 抽格）已還原為正常原始畫面、`add`（`ADD*`）已確實遮住。
- 回報：每段修正明細（原誤遮時間與原因）、重出耗時、以及最終可用成品 `第N段.mp4` 完整路徑。

## 附加功能 A：計算全集時間標並回寫文稿

依 `<output_dir>\第1段.mp4..第N段.mp4`（支援 1～10 段動態段數）與 promo 設定（優先讀 `rerender_cfg.json`，再讀設定頁 `settings.json`）算出全集章節時間標，**直接回寫進文稿 `.txt` 內部**（保留所有內文、連結、製作人與全集連結，並經 `sync::write` 兩段驗證＋衝突檢查）：

```powershell
# output_dir 可省略（自動讀 last_autocut.json）；可加 --dry-run 只預覽不寫檔
Start-Process -FilePath $exe -ArgumentList '--write-chapters', $outputDir -Wait -PassThru
# 常用參數：--titles <文稿.txt> --promo-20 <檔> --promo-45 <檔> --no-promo --transition <秒> --dry-run --force
```

- 結果檔：`<output_dir>\.autocut\chapters_result.json`（錯誤在 `chapters_error.txt`）。
- 檢查 `written`、`changed`、`segments[].timecode`、`warnings`，若發生衝突請先確認共用資料夾文稿是否被其他人更新，不要隨意加 `--force`。

## 附加功能 B：單檔砍片尾 promo／加片尾 promo

沿用工具既有的聲音能量包絡對齊與 `1080p 29.97fps Main bf=0 bt709` 聰明直拷管線（自動選擇直拷／聰明重編接點／退回重編）：

```powershell
# 砍片尾 45 秒 promo（以聲音包絡自動找切點；沒偵測到會拒絕誤砍）
Start-Process -FilePath $exe -ArgumentList '--promo', 'trim', $inputMp4, '--out', $outMp4 -Wait -PassThru
# 選填：--promo <promo45.mp4> --adjust <秒> --cut-at <秒> --fallback-duration --in-place --encoder <x264|nvenc|qsv|amf|mf>

# 加片尾 20 秒或 45 秒 promo（自動依正片規格挑選同系列 promo 檔）
Start-Process -FilePath $exe -ArgumentList '--promo', 'add', $inputMp4, '--secs', '45', '--out', $outMp4 -Wait -PassThru
# 選填：--promo <promo.mp4> --flash --transition <秒> --in-place --encoder <x264|nvenc|qsv|amf|mf>
```

- 結果檔：輸出檔旁 `<檔名>.promo_result.json`（若同層有 `.autocut`，也會更新 `.autocut\promo_result.json`）；錯誤在 `<檔名>.promo_error.txt` 或 `.autocut\promo_error.txt`。
- 若指定 `--in-place` 且該資料夾正在監看中（有有效 `watcher.lock`），會以 `ExitCode == 3` 拒絕覆寫以防衝突。
