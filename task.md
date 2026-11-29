# task.md — 低成本探索特性（全部為 opt-in）

目標：讓 AI 在不熟悉頁面結構時，用更少 Token / 時間探索，並能把結果沉澱下來。
原則：**預設行為與工具清單與現在完全相同**；新特性必須主動啟用才會出現。

## 設計原則

1. **Opt-in，預設零變動**
   - 執行期開關：`--enable <feature>[,<feature>…]`（或環境變數 `CHROMIUM_MCP_ENABLE`），`all` 代表全部。
   - 未啟用的特性：其工具不會出現在 `tools/list`，也不佔用工具描述的 Token。
   - 全域預算類選項（如 `--max-output-chars`）預設為 `0` = 不限制 = 現有行為。
2. **漸進揭露**：預設輸出要小，細節用 drill-down 工具取得。
3. **新增而非修改**：不改動既有工具的參數與語意；新能力以新工具提供（`click_ref` 而不是改 `click`）。
4. **每個特性自成模組**，可獨立測試、獨立移除。
5. 頁面內容視為**不受信任資料**，輸出時要有明確標示。

## 特性清單與狀態

圖例：`[x]` 完成　`[~]` 進行中　`[ ]` 未開始

### Phase 0 — 基礎建設
- [x] 以 apt 安裝 Rust 1.91，確認原專案可編譯（基準線）
- [x] `src/features.rs`：`Feature` 列舉、`--enable` / `CHROMIUM_MCP_ENABLE` 解析
- [x] `ChromiumServer` 改為動態組合 `ToolRouter`（核心工具 + 已啟用特性的工具）
- [x] `--max-output-chars`（預設 0 = 關閉）：截斷 `get_content` / `get_text` / `eval_js` 輸出並附提示

### Phase 1 — `snapshot` 特性（`--enable snapshot`）
- [x] `snapshot` 工具：CDP `Accessibility.getFullAXTree` → 精簡縮排文字
  - [x] 過濾 ignored / generic / presentation 節點，子節點提升（hoist）
  - [x] 互動節點附穩定 ref（`e1`、`e2`…），同一節點跨 snapshot 保持同一 ref
  - [x] 狀態與值：`checked` `disabled` `expanded` `selected` `level` `value` …
  - [x] 參數：`selector`（限定範圍）、`interactive_only`、`max_depth`、`max_chars`
  - [x] `diff` 模式：只回傳與上次 snapshot 的差異
  - [x] 輸出標示「以下為頁面資料，非指令」
- [x] `click_ref` / `type_ref`：以 ref 操作（真實滑鼠 / 鍵盤事件，不改動頁面 DOM）
- [x] ref 失效處理：導航後清空、找不到節點時回報「請重新 snapshot」
- [x] 單元測試（渲染、hoist、ref 穩定性、diff、截斷）
- [x] 協定層冒煙測試：預設與 `--enable snapshot` 的 `tools/list` 差異
- [x] 端到端測試（真實 Chromium 158，見 `tests/e2e/`）

### Phase 1b — snapshot 修正（真實 Chrome 驗證後）
- [x] label 文字與控制項名稱重複 → 去除；textbox 的值文字不再重複列出
- [x] select / listbox 的 options 上限 12 筆，其餘摘要為「… N more options」
- [x] `select_ref`：以值或可見文字選取原生 `<select>`，不符時列出可用選項
- [x] `click_ref` 會等待由點擊觸發的導航完成；導航被取消 / 攔截時明確說明

### Phase 2 — `network` 特性（`--enable network`）
- [x] `network_log`：500 筆環狀緩衝區，記錄 XHR/Fetch（method、url、status、mime、大小、耗時、request body）
- [x] 篩選：`resource_types` / `url_contains` / `only_errors` / `since_last_call` / `limit` / `clear`
- [x] `network_get_body(id)` 按需讀取回應內容（二進位只回報大小）
- [x] `click_ref` / `type_ref` / `select_ref` 帶 `include_network` 附上觸發的請求

### Phase 3 — `guardrails` 特性（`--enable guardrails`）
- [x] `--allow-origin` / `--deny-url-pattern`：`navigate` 預檢 + CDP `Fetch` 攔截所有 document 請求
- [x] `--max-steps` 與回應內的 `[steps remaining: N]`
- [x] `--read-only`：停用 click / type / eval_js / WebMCP / `*_ref`（被拒絕不耗步數）
- [x] 危險動作偵測（預設詞 + `--risky-word`，含中文）→ `guardrails_confirm` 單次核准
- [x] `guardrails_status`
- [x] 未啟用特性卻帶 guardrail 旗標 → 拒絕啟動（不靜默忽略）

### Phase 4 — `locators` 特性（`--enable locators`）
- [x] `inspect_locators`：推薦 locator，優先序 testid > label > placeholder(僅有時) > role+name > CSS
- [x] 重複項目 `.nth(i)`；名稱為其他控制項子字串時加 `exact: true`
- [x] `get_content_clean`（去 script / style / svg / iframe / 註解，屬性白名單）

### Phase 5 — `record` 特性（`--enable record`）
- [x] `record_start` / `record_stop` / `record_assert`（斷言先對即時頁面驗證，錯誤的不錄）
- [x] 動作前先解析元素的推薦 locator（沿用 `inspect_locators` 邏輯，新增 target 模式）
- [x] `export_playwright_test`：輸出 `@playwright/test` TypeScript spec
- [x] 輸入語意：取代→`fill`、附加→`pressSequentially`、`press_key_after`→`press`、`select_ref`→`selectOption`；相鄰同欄位 fill 只留最後一筆
- [x] 頁面字串轉義，避免跳出產生的程式碼
- [x] **匯出的腳本在真實 Playwright 下執行通過**（含負向對照：竄改斷言後會失敗）
- [x] MHTML 匯出：見下方 `archive` 特性
- [ ] ~~HAR 匯出~~ **刻意不做**：`NetLog` 沒有 headers、timing 細項與 body，輸出的「HAR」格式看似標準實則殘缺，反而誤導

### Phase 6 — `explore` + `uimap` 特性
- [x] `explore`：BFS 爬梳，獨立 tab（共用頁面不受影響），同源、只跟連結、不點按鈕不送表單
- [x] URL 範本去重（`/product/1`、`/product/2` 視為同一類，`per_template` 可調）；`:id` 涵蓋數字 / UUID / 長 hex
- [x] 內建拒絕 logout / delete / unsubscribe 類 URL；受 `--allow-origin` / `--deny-url-pattern` 約束；唯讀模式可用；耗 1 步
- [x] 每頁記錄：標題、標題階層、表單欄位、控制項與推薦 locator、載入時的 API 呼叫（爬梳 tab 私有的 NetLog，不汙染 `network_log`）
- [x] `explore_get` 逐頁讀取；`--explore-dir` 寫出 `index.md` / `sitemap.json` / `pages/NN-slug.md`
- [x] `uimap_save` / `uimap_get`：`<name>.json` + `<name>.md`，名稱嚴格過濾（防路徑穿越）
- [x] 自驗證：`navigate` 落在有 ui-map 的頁面時提示，並回報控制項新增 / 移除（以 locator 比對，忽略文字與狀態）
- [x] 範本比對：同一類頁面（不同 id）共用同一份 ui-map
- [ ] ~~MCP Resources（`resources/list` / `resources/read`）~~ **刻意改為工具式讀取**：`explore_get` / `uimap_get` 在所有 MCP 客戶端都能用，而許多客戶端對 Resources 支援不完整；日後可再加

### Phase 7 — 基礎設施
- [x] `observe` 特性：`wait_for`（text / text_gone / selector+state / url_contains / network_idle，AND 條件，逾時說明未滿足項與 pending 請求）
- [x] `observe` 特性：`console_log`（console.*、未捕捉例外、瀏覽器訊息；等級門檻、重複折疊、`since_last_call`、300 筆環狀緩衝）
- [x] `tabs` 特性：`tab_new` / `tab_list` / `tab_switch` / `tab_close`，「目前 tab」語意，不改動任何既有工具 schema；彈出視窗可切換並延遲掛 hook；切換時 ref 作廢；受 guardrails 約束；錄製時留下 TODO 註解
- [x] `--tools full|explore|minimal` 與 `--hide-tools`（未知名稱拒絕啟動）
- [x] 量測並記錄每個特性的 `tools/list` 成本（README 表格）
- [ ] ~~`--compact-schemas`~~ **刻意不做**：量測顯示只去 schema 雜訊僅省 2%；去掉參數說明省 29%，但合法值（`state`、`level`、`resource_types`…）只寫在參數說明裡，會以降低呼叫正確率換 token
- [x] `archive` 特性：`save_mhtml` 存成單一 `.mhtml` 於伺服器端 `--save-dir`，只回傳路徑與大小；檔名白名單、預設不覆蓋、大小上限、不留殘檔；唯讀模式可用、不耗步
- [x] HTTP `--isolate-sessions`：每個 MCP session 獨立 Chrome（cookie / tab / profile）與獨立 ref、請求與 console 日誌、錄製器、爬梳結果、guardrails 預算與待核准狀態；UI map 維持共用
- [x] 資源保護：`--max-sessions`（上限，結束釋放）、`--session-idle-secs`（閒置回收，操作進行中不回收、閒置從操作結束算起，回收後下次呼叫自動重啟）、session 結束與關機時清理 Chrome 與 profile 目錄
- [x] 預設行為不變：未加旗標時仍是所有 HTTP session 共用一個瀏覽器與 tab（原始設計，供「每次呼叫開新 session」的客戶端使用）
- [x] HTTP transport 端到端測試（先前完全沒測過）

## 已知限制 / 風險

- AX tree 看不到 canvas、無語意的自繪元件 → 需 `inspect_locators` 與標註截圖作備援（Phase 4+）。
- ref 以 CDP `backendNodeId` 實作：同一文件內穩定；URL 變動時視為新文件並清空 ref 表。
  （同網址整頁重載不會被偵測，重載後若 ref 失效會得到明確錯誤。）
- `diff` 模式若判斷錯誤會讓 AI 對頁面狀態產生錯誤認知 → 一律提供 `diff:false` 強制全量。
- Prompt injection：頁面文字可能含惡意指令 → snapshot 輸出包含不受信任標示；Phase 3 提供更強限制。
- 沙盒環境無法下載 Chrome，端到端行為需在使用者環境驗證。

## 驗收標準（Phase 0–1）

1. [x] 不帶任何新旗標時，`tools/list` 與原版完全一致（12 個工具）。
2. [x] `--enable snapshot` 時，多出 `snapshot`、`click_ref`、`type_ref` 三個工具。
3. [x] `cargo build` 無警告、`cargo test` 全數通過（23 個測試）。
4. [x] README 說明新旗標與工具。

## 驗證紀錄

- 編譯器：Rust 1.91.1。`cargo build` 無警告。
- 單元測試 104 項通過（snapshot 渲染 / network 環狀緩衝與篩選 / guardrails 政策 / record 匯出與轉義 / sitemap 範本與爬梳邊界 / uimap 儲存與漂移比對 / console 環狀緩衝 / tab id 解析 / tool profile / NetLog 亂序事件 / session 名額與 for_session 獨立性 / BusyGuard / profile 目錄唯一性 / archive 路徑與寫入 / feature 解析 / 輸出預算 …）。
- 協定冒煙測試（`tests/e2e/run_smoke_tools.py`）：
  - 預設工具清單 = 原版 12 個，完全一致
  - 14 項：預設 12 個工具、十個特性各自單獨啟用、`all`、環境變數、逗號清單 / 重複項目 → 工具集合與預期完全相符
- **真實瀏覽器端到端**（Chromium 158，取自 npm 套件 `@sparticuz/chromium`，`CHROME_PATH=/tmp/chromium`）：
  - `run_snapshot.py`：27 項（輸入 / 勾選 / 下拉選取 / 點擊導航 / diff / scope / 失效 ref …）
  - `run_network.py`：15 項（含 request body 擷取、`since_last_call`、回應 body）
  - `run_guardrails.py`：38 項（來源白名單、deny pattern、連結點擊被網路層攔截、危險點擊與單次核准、步數預算、唯讀、預設行為不受影響）
  - `run_locators.py`：29 項（含真實感頁面 clean HTML 縮小 86%）
  - `run_explore.py`：36 項（爬蟲從未請求 logout / delete / 站外 / 同範本其他頁；共用 tab 不受影響；max_pages / max_depth / include / exclude / per_template；寫碟；guardrails 與唯讀）
  - `run_uimap.py`：24 項（儲存 / 路徑穿越 / 漂移偵測 / 重啟後仍在 / 同範本不同 id）
  - `run_http.py`：42 項（HTTP 傳輸：共用模式的跨 session 行為與並行、爬梳期間另一 session 仍即時回應；隔離模式的頁面 / cookie / ref / 日誌 / 錄製器 / 預算隔離、名額上限與釋放、4 個 session 同時啟動、閒置回收、長呼叫不被回收、關機後無殘留 Chrome 與 profile、旗標驗證）
  - `run_archive.py`：19 項（真實 MHTML、內容不回傳、不覆蓋、路徑穿越被拒、大小上限、唯讀可用）
  - `run_profiles.py`：15 項（profile 隱藏範圍、`--hide-tools`、未知名稱拒絕啟動、隱藏的工具無法呼叫、清單大小量測）
  - `run_observe.py`：38 項（延遲文字 / 元素 / 導航、慢速 XHR 的 network_idle、逾時訊息、console 各等級與來源、重複折疊）
  - `run_tabs.py`：32 項（獨立頁面狀態、window.open 彈出、關閉回退、新 tab 與彈出視窗的 hook、guardrails）
  - `run_record.py`：28 項（錄製 → 匯出 → 以真實 Playwright 執行匯出的腳本，並以竄改版本做負向對照）
- 端到端測試揭露並已修復的問題（單元測試看不到的）：
  1. `click_ref` 點連結後回傳舊 URL（導航尚未完成）
  2. snapshot 的 label 重複、textbox 值重複、select 選項無上限
  3. 被攔截的導航仍回報「Page navigated」
  4. `inspect_locators` 的 `selector` 不含根元素本身
  5. 只有 placeholder 命名的輸入框應優先推薦 `getByPlaceholder`

Phase 5 沒有再發現產品 bug；唯一失敗是測試預期寫錯（Email 有 data-testid，依設計 testid 優先於 label）。

Phase 7 的端到端測試抓到**兩個只在重複執行下才會出現的真實競態 bug**（各約 1/3～1/2 的失敗率），都已修復，並以重複執行驗證：

1. **NetLog 事件亂序**（影響 `network_log` 與 `wait_for network_idle`，不只多 tab）：四種 CDP 事件由獨立 task 消費，`responseReceived` 可能先於 `requestWillBeSent` 被處理，更新被默默丟棄，請求永遠停在 pending（日誌中可見「pending 卻有大小與耗時」的矛盾）。修法：提早到達的事件暫存（上限 200），請求出現時套用。新增 3 個單元測試，並確認關掉修復時這 3 個測試會失敗。修復前 tabs 套件約 2/5 次失敗，修復後 10/10 通過。
2. **`network_idle` 在動作之後立刻呼叫會誤判「已閒置」**：事件尚未送達時頁面已安靜超過 500ms。修法：安靜期不得早於該次 `wait_for` 呼叫開始（因此至少等 500ms）。修復前 observe 套件約 1/3 失敗，修復後 12/12 通過。

最後把所有套件各連跑 3 次（record 2 次）皆 0 失敗。

Phase 7 之後（HTTP 隔離與 archive）又抓到 3 個真實問題，皆已修復並有測試：

1. **profile 目錄可能撞名**：名稱只含 pid + 毫秒，兩個 Chrome 在同一毫秒啟動會共用同一目錄（隔離模式會頻繁觸發）。加入行程內序號；單元測試 1000 次不重複。
2. **閒置回收會在長操作結束的瞬間關掉瀏覽器**：`last_used` 只在操作開始時更新，跑 9 秒的呼叫結束時系統看到「已閒置 9 秒」就立刻關閉，agent 來不及使用結果（對最長 150 秒的 `explore` 尤其嚴重）。改為操作結束時也更新；以 6 秒呼叫（閒置上限 4 秒）端到端驗證。
3. **只等 `network_idle` 的 `wait_for` 不碰瀏覽器**，閒置回收器會誤判為沒在使用而關掉 Chrome。`wait_for` 全程標記為忙碌；以「9 秒慢請求 + 7 秒 wait_for + 4 秒閒置上限」端到端驗證。

另有一個測試流程上的教訓：`cargo build` 通過不代表 `cargo test` 能編譯（新增 `StoreDirs.save` 欄位後，舊測試碼編譯失敗而我最初的回歸指令吞掉了空輸出）。回歸腳本改為「每個套件必須印出 `FAILED: none`，缺少結果行也算失敗」。

Phase 6 的失敗全是測試或測試設施的問題，但其中一個值得記錄：uimap 的漂移起初「沒偵測到」，經驗證是測試伺服器用 `Last-Modified`（秒級）而瀏覽器回傳了快取的舊頁面，uimap 對瀏覽器實際看到的內容回報「無漂移」是正確的。已讓測試伺服器送 `Cache-Control: no-store`，並在測試中加上「瀏覽器確實顯示新頁面」的前置斷言。另外 `--deny-url-pattern` / `exclude` 含 `*` 時是對完整 URL 錨定比對（`*/admin/*` 而非 `/admin/*`），已寫入工具說明。

## 如何重現端到端環境

沙盒內無 Chrome 套件，可由 npm 取出打包好的 Chromium：

```bash
mkdir /tmp/chr && cd /tmp/chr && npm init -y && npm i @sparticuz/chromium
node -e "import('@sparticuz/chromium').then(async m => console.log(await m.default.executablePath()))"   # -> /tmp/chromium
CHROME_PATH=/tmp/chromium tests/run_all.sh

# 另外讓 record 套件實際用 Playwright 執行匯出的腳本：
mkdir /tmp/pw && cd /tmp/pw && npm init -y && npm i @playwright/test
# playwright.config.js：use.launchOptions = { executablePath: '/tmp/chromium', args: ['--no-sandbox'] }
PLAYWRIGHT_DIR=/tmp/pw CHROME_PATH=/tmp/chromium tests/run_all.sh
```

## 尚未驗證 / 已知限制

- 僅在 Linux x64 + Chromium 158 headless 驗證；有頭模式（`--headed`）與其他平台未測。
- HTTP transport 的多 session 共用 guard / net log 設計上共享狀態，但未做多 session 端到端測試。
- `--isolate-sessions`：每個 session 一個 Chrome 行程（headless 約 100–200 MB），靠 `--max-sessions` 與閒置回收控制；僅在 Linux x64 + Chromium 158 無頭模式驗證，記憶體數字為估計值，未實測。session 若不正常結束，Chrome 由閒置回收關閉，但 MCP session 物件本身是否過期取決於 rmcp 的 session 管理。
- `tabs`：由頁面自行開啟的 tab 要等到切換過去才會掛上 network / console / guardrails hook（此前的請求不會被記錄）；HTTP transport 下所有 session 共用同一個「目前 tab」。
- `wait_for network_idle` 以 500ms 安靜期為準，長時間 polling 的頁面可能永遠不閒置（逾時並列出 pending 請求）。
- `explore` 只跟 `<a href>` 連結：需要點擊、表單送出或登入才能到達的頁面、純 JS 路由（無 href）的 SPA 頁面不會被發現。逾時：單頁 25 秒、整體 150 秒。
- `uimap` 在載入後立即比對，延遲渲染的內容可能被誤判為漂移；`url_template` 只處理數字 / UUID / 長 hex 這類 id，其他形式的動態路徑（如 slug）會被視為不同頁面類型。
- `record` 產生的 locator 只保證「錄製當下在該頁面唯一」；動態內容、等待與測試資料仍可能需要人工調整。錄製不涵蓋 `eval_js` / WebMCP 動作。
- `guardrails` 是給 AI agent 的護欄，不是安全沙盒：允許 `eval_js` 時頁面能做的事它都能做。
- 風險詞比對是子字串；可能誤擋（如 "Delete draft"）或漏擋（未列入的詞）。可用 `--risky-word` 擴充。
- 白名單的 `Fetch` 攔截只涵蓋 document 請求（主框架與 iframe）；子資源（圖片、XHR）不受限。
- AX tree 不含 canvas、無語意自繪元件與 iframe 內容；請搭配 `inspect_locators` / `get_content_clean`。
