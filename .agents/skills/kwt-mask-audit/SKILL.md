---
name: kwt-mask-audit
description: >-
  關鍵時刻剪輯工具遮罩稽查與自動修正流程。當使用者提到「關鍵時刻」、
  要求檢查輸出影片是否遮蓋成功、確認誤遮／漏遮、修正遮罩或重新輸出可用影片時使用。
  會自動定位當日專案資料夾、產生原片與靜圖比對拼圖、安全寫入 mask_overrides.json、
  避開監看中衝突並完成局部 GOP 重出與驗收。
---

# 關鍵時刻：遮罩稽查與自動修正

原則：**寧可少遮，不能多遮**。永遠走內建通道，**不要**手動改 `第N段.mp4`、`第N段.filter.txt` 或刪 `.done`。

## 步驟 1：定位當日專案與執行檔

- 若使用者沒有指定輸出資料夾，優先讀取 `%LOCALAPPDATA%\tw.ebc.keyword-title-tool\last_autocut.json`，取得：
  - `output_dir`、`audit_path`、`overrides_path`、`rerender_cfg_path`、`lock_path`、`render_status_path`、`watching`
- 執行檔優先順序：
  1. `%LOCALAPPDATA%\KeywordTitleTool\keyword-title-tool.exe`（安裝版）
  2. 本機 repo 編譯的 `target\release\keyword-title-tool.exe`

## 步驟 2：一鍵產出比對拼圖（可與監看中工具並行）

Windows 下此程式為 GUI 子系統，必須使用 `Start-Process -Wait` 等待結束：

```powershell
Start-Process -FilePath $exe -ArgumentList '--audit-sheets', $outputDir -Wait -PassThru
```

- 讀 `<output_dir>\.autocut\audit_sheets\index.json`（錯誤在同目錄 `error.txt`）。
- 用 `read_file`（高解析度）**逐張目視檢查**所有 `masks_part*.jpg` 與 `unsure_part*.jpg`。
- 依畫面分類每條遮罩：**正確（TP）**／**誤遮（FP）**／**邊界過長含棚內或別支素材（Over-extend）**／**漏遮（FN）**。

## 步驟 3：寫入覆寫檔 `mask_overrides.json`

只修改 `<output_dir>\.autocut\mask_overrides.json`（**UTF-8 無 BOM**，秒數一律填**成品 `第N段.mp4` 內的相對秒數**）：

```json
{
  "version": 1,
  "segments": {
    "4": {
      "mode": "patch",
      "exclude": [[202.402, 203.603]],
      "add": [{ "start": 67.57, "end": 70.95, "still": "example.jpg", "layout": "full" }]
    }
  }
}
```

- PowerShell 5.1 特別注意：`ConvertTo-Json` 會把單元素二維陣列壓扁成 `[a, b]`，**請直接用字串寫入或確認 `exclude` 為 `[[a, b]]`**。
- `mode`：`"patch"`（預設增刪）或 `"replace"`（清空自動遮罩只留 `add`）。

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

- 用 `read_file` 檢查 `<output_dir>\.autocut\audit_sheets\verify_overrides.jpg`，確認所有 `exclude` 已還原為正常原始畫面、`add` 已確實遮住。
- 回報：每段修正明細（原誤遮時間與原因）、重出耗時、以及最終可用成品 `第N段.mp4` 完整路徑。
