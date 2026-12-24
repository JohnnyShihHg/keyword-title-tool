const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");

// 2.12.0 起的安裝檔只查一次舊版是否還在，自動更新會誤報「權限不足，無法關閉」（tauri-apps/tauri#16277）。
test("自動更新：打包工具鎖在 2.11.5", () => {
  const yml = fs.readFileSync(path.join(__dirname, "../../.github/workflows/release.yml"), "utf8");
  assert.match(yml, /^\s+tauriScript: npx --yes @tauri-apps\/cli@2\.11\.5\s*$/m);
});
