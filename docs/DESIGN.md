# ADL 设计文档 v2

> **ADL** = A Downloader, Lightweight.
> 定位：**小、快、插件为大**。个人 + 小圈子自用，开源但不追求生态。
> 本文是前期方案。第 9 节的技术假设已全部实测通过，第 10 节是真实风险清单。
>
> **v2 相对 v1 的改动**（2026-11-20）：前端从"Vue 运行时 + 零构建"改为 **Vue SFC + vite**（用户已批准，§2）；
> 引擎从 Rhai/WASM 改为 **只有 QuickJS**（§4.1）；TLS 从 `rustls-tls` 改为 **`rustls-platform-verifier`**（§7.1，实测 webpki-roots 在本机不可用）；
> 单进程（砍掉提权服务，§1.1）；预分配只用 `trunc`（§3.6）；分片表用 `(offset, len, owner)` 而非 aria2 的 piece 位图（§3.3）。

---

## 0. 定位与范围

### 0.1 从"向大了做"转向"够用就行"

上一版（Aria2-Harness）是**向大了做**的产物：三进程、双引擎、aria2 全量源码、266 MB 安装包、11k 行前端。
实测用下来结论是：**现在除了重装系统，基本没有多任务下载场景**。所以 ADL 反过来做。

| 项 | Aria2-Harness | ADL |
|---|---|---|
| 进程 | 3（UI / 宿主 / 提权服务） | **1** |
| 引擎 | aria2c.exe + 自研 engine-net | **只有自研** |
| 安装包 | 266 MB（Full）/ 13.7 MB（Lite） | **目标单 exe ≤ 3 MB** |
| 前端 | Vue 3 SFC + vite + TS + naive-ui（11k 行） | **Vue 3 SFC + vite**（无组件库，产物 63 KB） |
| 插件 | QuickJS + Wasmtime 双后端 | **只有 QuickJS** |
| 依赖 | VCRUNTIME140.dll 等 | **crt-static，零运行时依赖** |

### 0.2 四条不可让的约束

1. **单 exe，零运行时依赖**。残缺版 Windows 上双击就能跑。
2. **插件是一等公民**，不是事后加的扩展点。内置功能全部写成插件（dogfood）。
3. **`cargo build` 之后能跑**。前端构建产物 `dist/` 提交进 git，全新克隆不装 Node 也能编译出能用的 exe。
4. **前端体积预算 100 KB 以内**（实测 vite 构建 63 KB）。

### 0.3 明确不做

- HTTP/3、BT/磁力、Metalink、RPC 兼容 aria2 JSON-RPC（错误码数值兼容，协议不兼容）
- 插件市场、账号体系、云同步
- 跨平台（先只做 Windows，但核心不写 Windows-only 代码）

---

## 1. 架构总览

### 1.1 单进程分层

```
┌─────────────────────────────────────────────────────┐
│  adl.exe                                            │
│                                                     │
│  ┌───────────────────────────────────────────────┐  │
│  │ UI 线程（主线程，tao 事件循环）                │  │
│  │   窗口 / 托盘 / WebView2 / IPC handler        │  │
│  └────────────────┬──────────────────────────────┘  │
│                   │ EventLoopProxy<UserEvent>       │
│  ┌────────────────▼──────────────────────────────┐  │
│  │ adl-core（tokio runtime，多线程）              │  │
│  │   引擎 / 分片调度 / 事件总线 / hook 管线       │  │
│  └────────────────┬──────────────────────────────┘  │
│                   │ 每条插件一条专属 OS 线程       │
│  ┌────────────────▼──────────────────────────────┐  │
│  │ 插件宿主（QuickJS Runtime × N，!Send）         │  │
│  └───────────────────────────────────────────────┘  │
│                                                     │
│  本地 HTTP server（127.0.0.1:0）—— 静态前端 + 浏览器接管 API │
└─────────────────────────────────────────────────────┘
```

**为什么单进程**：上一版拆三进程的唯一正当理由是 **falloc 预分配需要管理员权限**（`SE_MANAGE_VOLUME_NAME`）。
ADL 用 `trunc`（`SetFileEnd` 只改元数据，瞬时完成，不需要管理员），这个理由消失了。
单进程省掉：命名管道 IPC、SDDL 安全描述符、`SeSecurityPrivilege`、Job Object 守护、提权自检、三套错误传播。

**线程模型三条铁律**：
1. `tao::Window` / `wry::WebView` **都不是 `Send`**，只能活在主线程闭包里，不能塞 `Arc<Mutex<>>`。
2. QuickJS `Runtime` / `Context` 是 `!Send`，**每个插件一条专属 std 线程**，卸载 = `drop` + `join`。
3. 插件线程**绝不碰 tao/wry 类型**。上报事件靠 `impl Fn(UserEvent) + Send + 'static` 闭包。

### 1.2 crate 结构

```
adl/
├── Cargo.toml              # workspace
├── crates/
│   ├── adl-core/           # 引擎、分片调度、事件总线、hook 管线（零 UI 依赖）
│   ├── adl-plugin/         # manifest、权限、QuickJS 宿主、slot
│   └── adl-app/            # 唯一二进制：CLI + GUI + 托盘 + 本地 HTTP
├── web/                    # Vue SFC + vite（构建产物 dist/ 提交进 git）
│   ├── package.json        # 4 个 devDependency，无组件库
│   ├── vite.config.ts
│   ├── index.html
│   ├── src/
│   │   ├── main.ts
│   │   ├── App.vue
│   │   ├── ipc.ts          # 协议原样搬上一版
│   │   ├── views/{Downloads,Settings,Plugins}.vue
│   │   └── components/*.vue
│   └── dist/               # 65 KB，include_dir! 内嵌，随 git 走
├── plugins/                # 内置插件（dogfood）
└── docs/
```

**只有一个二进制**。CLI 模式和 GUI 模式靠参数区分，不靠 feature 拆 crate —— 因为要复用同一个本地 HTTP server 和同一套 IPC 路由，拆开反而重复代码。

### 1.3 体积预算（实测）

| 组成 | 实测体积 |
|---|---|
| tao + wry + tray-icon | 1.20 MB |
| + rquickjs | +0.33 MB |
| + serde / serde_json | +0.33 MB |
| + tokio + reqwest(rustls, http2) | +1.55 MB |
| **GUI 全功能合计（不含前端）** | **3.08 MB** |
| 纯 CLI（clap + tokio + reqwest + serde） | **2.06 MB** |

前端（Vue SFC + vite 构建后，`include_dir!` 内嵌）：

| 方案 | 产物 |
|---|---|
| vite 构建，只引 vue（**采用**） | **64,520 B（63.0 KB，gzip 25.5 KB）** + CSS 278 B + HTML 290 B |
| vite + naive-ui（只用 NProgress + NButton） | 155,367 B（151.7 KB）→ **不用** |
| 零构建全量 `vue.global.prod.js` | 170,605 B（166.6 KB）→ **不用** |

全部 `-C target-feature=+crt-static`，导入表只剩 8–20 个系统 DLL，**无 vcruntime140 / msvcrt / api-ms-win-crt-\***。

> ⚠️ GUI 版 3.08 MB，比 3 MB 目标超 80 KB。**vite 的 tree-shaking 正好解决这件事**：零构建方案前端占 166.6 KB，vite 构建后只占 63.0 KB，省下 103.6 KB —— 补上 80 KB 缺口后还剩 23 KB 余量，前端再加两个页面也压得住。
> 所以"体积 ≤ 3 MB"这个目标在 **Vue SFC + vite** 方案下重新成立，不需要换 hyper 手搓，也不需要砍 http2（见 §10.6）。

---

## 2. UI 层

### 2.1 为什么上次觉得麻烦（重新归因）

上一版的痛苦**不在 tao/wry**，也不在 Vue 本身，在**构建链的边界没划清**：

| 痛点 | 实测真相 |
|---|---|
| "`node_modules` 几百 MB" | 其实只有 **77.2 MB**（34 包）；带 naive-ui 才 149.2 MB |
| "`target/` 几个 G" | **这一条是真的，但它是 Rust 的**：单个 release target 673–694 MB，是 node_modules 的 4~9 倍 |
| "`dist/` 要跟 exe 走" | 确实是个耦合，但产物只有 **65 KB**，提交进 git 就消失了 |
| 每个调用手写 `ipc.postMessage` | Tauri 帮你做了这层胶水 —— 上一版已经自己写了 `ipc.ts`，这层其实**不是问题** |

**所以结论要改**：真正的问题不是"有构建链"，而是**没想清楚构建链的边界**（产物多大、谁提交、缺了怎么办）。
**保留 Vue SFC + vite，把边界用三条护栏钉死**（§2.3），代价是 65 KB 的 `dist/` 和一个可逆的构建顺序。

**而且构建链是净收益**：vite 的 tree-shaking 把 Vue 运行时从 166.6 KB 砍到 63.0 KB，**省下的 103.6 KB 正好补上 GUI 版超 3 MB 的 80 KB 缺口**（§1.3）。

### 2.2 方案：Vue SFC + vite（构建链只在开发期存在）

**先说清楚上一版到底贵在哪**（实测，不是估计）：

| 项 | 实测 |
|---|---|
| `node_modules`（vue + vite + TS，无组件库） | **77.2 MB**（34 个顶层包，1,451 文件） |
| `node_modules`（+ naive-ui） | 149.2 MB（58 包，17,128 文件） |
| 单个 Rust `target/`（release） | **673–694 MB** |
| Rust `target/`（release + debug 并存） | **933 MB** |
| `cargo clean` 后全量 release 重建 | **213 秒** |

→ **一个 Rust target 目录是 node_modules 的 4~9 倍。**"构建超过 4 GB 要清一下"这件事，几乎全部由 Rust 触发，不是前端。
→ 而且 `target/` 是**可以随时删的缓存**，`node_modules` 也是（`npm install` 19.5 秒）。**真正的成本不是磁盘，是构建耦合**（见 §2.3）。

**方案**：正常 Vue 3 单文件组件 + vite 构建，产物 `include_dir!` 内嵌进二进制。

```
web/
├── package.json           # 只有 4 个 devDependency
├── vite.config.ts
├── index.html
├── src/
│   ├── main.ts
│   ├── App.vue
│   ├── ipc.ts             # 复用上一版协议（§5.3）
│   ├── views/{Downloads,Settings,Plugins}.vue
│   └── components/*.vue   # 手写，不用组件库
└── dist/                  # 构建产物，提交进 git
```

依赖清单（实测 19.5 秒装完，77 MB）：

```json
{
  "dependencies": { "vue": "^3.5.44" },
  "devDependencies": {
    "@vitejs/plugin-vue": "^6.0.7",
    "typescript": "~6.0.3",
    "vite": "^8.0.16",
    "vue-tsc": "^3.3.5"
  }
}
```

**不用 naive-ui**。实测只引 `NProgress` + `NButton` 两个组件，包从 64.5 KB 涨到 155.4 KB —— **+91 KB 买两个组件**。
下载器真正需要的十来个组件（进度条 / 按钮 / 列表行 / 输入框 / 下拉 / 模态 / 标签页 / tooltip / 开关 / 状态点）手写约 600–800 行 SFC，产出 30–40 KB，无版本升级风险。

**构建耗时（实测）**：

| 命令 | 耗时 |
|---|---|
| `npm install` | 19.5 秒（一次性） |
| `npx vite build` | **0.37 秒** |
| `npm run build`（= `vue-tsc --noEmit && vite build`） | 6.0 秒 |
| Rust debug 增量（改一行业务代码） | **2.7 秒** |
| Rust release 增量（lto=fat） | 24.6 秒 |

→ **`vue-tsc` 占完整构建一半以上时间**，拆成独立脚本：

```json
"scripts": {
  "dev":   "vite",
  "build": "vite build",
  "check": "vue-tsc --noEmit"
}
```

日常开发 `npm run dev`（HMR，改一行浏览器立刻变），只有出包才 `npm run build` + `cargo build --release`。

### 2.3 三条护栏：把"构建耦合"限制在可逆范围

引入构建链后唯一的真问题是：**`cargo build` 不再是"全部"**，`include_dir!` 要求 `dist/` 先存在。

| 护栏 | 做法 | 解决什么 |
|---|---|---|
| ① `dist/` 提交进 git | 65 KB，随代码一起走 | 全新克隆 → `cargo build` 直接能跑，不需要 Node |
| ② `build.rs` 检查 `dist/index.html` | 不存在就嵌入"前端未构建，请运行 `cd web && npm run build`"提示页 | 而不是编译失败 |
| ③ IPC 契约与前端框架无关 | `window.ipc.postMessage` / `fetch` 双路径（§5.3） | 想改回零构建，**Rust 侧一行不用改** |

**这个决定是可逆的**，这是它敢做的唯一理由。

### 2.4 保留了什么、付出了什么

| 得到 | 付出 |
|---|---|
| `.vue` 单文件 + scoped CSS | 需要 Node（v24 已装） |
| TS 类型检查（`npm run check`） | 两套工具链要都能跑（半年后 vite 可能要求 Node 26） |
| HMR（改一行立刻见） | 构建顺序：`npm run build` → `cargo build` |
| tree-shaking：前端 166.6 KB → **63.0 KB** | `dist/` 要提交进 git（65 KB） |
| 旧项目 11,207 行 Vue 代码**可直接翻着抄** | —— |

**可直接复用的旧代码**（`E:\Aria2-Harness-Dev\client\src\`）：
`components\NodeProgressBar.vue`（126 行，分片进度条）、`components\ThreadMatrixCard.vue`（346 行，连接矩阵）、`components\Sidebar.vue`（155 行）、`components\PageHeader.vue`（85 行）、`components\TopBar.vue`（413 行）、`ipc.ts`（协议原样搬）。
`views\` 下四个大文件（DownloadsView 2,423 行 / SettingsView 1,973 行 / PluginsView 1,783 行 / DashboardView 450 行）是**参考**而不是拷贝目标 —— 它们绑着 aria2 的 RPC 模型，ADL 的引擎契约不一样（§3）。

### 2.5 前端一律走本地 HTTP server（不内嵌协议）

前端资源 `include_str!` / `include_dir!` 内嵌进二进制，但**加载方式统一是 `http://127.0.0.1:<port>/`**，不用 `file://`，也不用 wry 自定义协议。

**理由**：WebView2 在 `file://` 下 CORS/同源限制会挡住 ES module 与 `fetch`。上一版踩过，改本地 server 后行为与 Vite dev 完全一致。

```rust
let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;  // 0 = 内核分配端口
let port = listener.local_addr()?.port();
```

**这个决策的额外收益**：WebView 窗口和"降级到默认浏览器"用的是**同一个 server**，降级只是"谁来打开这个 URL"的区别，不是两套代码。

### 2.6 托盘与窗口生命周期

托盘用 `tray-icon 0.25.1`：

```toml
tray-icon = { version = "0.25.1", default-features = false }
```

> ⚠️ **必须 `default-features = false`**。默认 feature 含 `muda-libxdo` + `libappindicator`（Linux 专用），实测报 `error: no matching package named 'libxdo' found` —— 这两个不是 crates.io 上的包（走 git 依赖），联网也装不上。关掉在 Windows 上零损失。

**窗口生命周期采用 Motrix 式"关闭即销毁、唤醒即重建"**：

- `CloseRequested` → 记录 `is_maximized()` / `outer_position()` → `drop(webview)` → `drop(window)` → 进程继续跑
- 托盘点击 → 窗口还活着就 `set_visible(true)`，否则全新建

**为什么不用 `set_visible(false)` 隐藏**：上一版实测，`set_visible(false)` 会让系统挂起 WebView2 合成器，唤回即**白屏**；而 `Arc<Mutex<Option<Window>>>` 装不下（`!Send`）。
销毁重建实测释放 379 MB（445.9 MB → 67.0 MB，`msedgewebview2` 6 进程 → 0），三轮无累积。

**防白闪**：新建窗口时 `with_visible(false)`，等 `PageLoaded` 再 `set_visible(true)`，另起 1.2s 兜底。

**`frontend_url()` 必须 `OnceLock<String>` 缓存**，否则每次重建窗口都新绑端口、新起 server 线程 → 泄漏。

### 2.7 WebView2 缺失的三级降级

```
1. adl.exe 启动 → 检测 WebView2 运行时
2. 缺失 → 起本地 HTTP，用默认浏览器打开同一 URL
3. 用户禁 GUI（--no-gui）→ 纯 CLI
```

因为前端是纯静态 + 走 HTTP，**第 2 条不需要改任何前端代码**，只把 `window.ipc.postMessage` 换成 `fetch`（`ipc.js` 里一个 `if`）。

---

## 3. 核心引擎

### 3.1 下载流水线

```
URL
 └─► [onResolve]        Transform · 3s   → Vec<Candidate>（站点适配：改写 URL/headers/cookie）
      └─► Range 探测     Range: bytes=0-0 → 206/200/416 判定
           └─► [onPlan]  Transform · 3s   → DownloadPlan { segments, concurrency, ua, referer }
                └─► trunc 预分配 + 分片表
                     └─► 并发分片 ─► [onBeforeRequest] Guard|Transform · 3s ─► HTTP
                          └─► [onResponse] Guard · 3s → Allow / Deny / Retry
                               └─► 写盘 + 更新位图
                                    └─► [onProgress] Observe · 异步丢弃
                                         └─► [onComplete] Observe|Transform
```

### 3.2 Range 探测（实测通过）

| 响应 | 含义 | 处理 |
|---|---|---|
| `206` + `Content-Range: bytes 0-0/N` | 支持 Range，总长 N | 分片下载 |
| `200` | 不支持 Range | 单流顺序写 |
| `416` + `Content-Range: bytes */N` | 空文件或越界 | 取 N，允许**一次**重规划（`restarted` 标志防重试风暴） |

已有完成位图时**不探测**（控制文件里的总长就是真相），直接发续传 Range。

**探测本身带重试**（DESIGN.md 补充，m01800）：探测是"门面"，16 并发下只要探测那一下被 429 就整单失败，所以探测对**临时性**错误（连接失败 / 超时 / 429 / 503 / 504 / 连接重置）指数退避重试，最多 5 次，退避 1.6s→3.2s→5s→5s→5s（带 0~250ms 抖动，封顶 5s）。404 / 401 / 网页误判 / Content-Range 不符等**永久**错误不重试，立即返回。全 429 的死服务器约 21 秒后 fail-fast（错误码 29）。

**206 响应必须校验 `Content-Range` 的 start 与请求一致**，否则 abort。
**`200` 且期望 start ≠ 0 必须 abort** —— 服务器忽略 Range 就意味着准备写坏文件。

### 3.3 分片表：从第一天就用 `(offset, len, owner)`

上一版（aria2）的抢占粒度被 piece 索引空间锁死：piece 索引被 `.aria2` 持久化，抢占只能整片放弃。
ADL **不复制这个结构**，分片表直接记：

```rust
struct Segment {
    offset: u64,
    len: u64,
    state: SegState,   // Missing | Active{owner, token} | Done
}

struct PieceState {
    segments: Vec<Segment>,
    bitfield: Vec<u8>,   // 按 1 MiB 粒度记完成情况，用于续传
}
```

- **记账粒度**：`(offset, len, owner)`，抢占可以只砍一部分
- **持久化粒度**：1 MiB 位图（`DEFAULT_PIECE_LENGTH = 1024 * 1024`）
- 两者解耦，互不影响

> **M1 实测教训（血的）**：解耦是对的，但**恢复时必须把位图逐 piece 还原成 1 MiB 的段，绝不能把连续同类 piece 合并成大段**。
> M1 第一版 `from_bitfield` 为了"省内存"把 92 MiB Done + 3059 MiB Missing 合并成 2 个段，结果 `report_run_progress` 拿"段"当"piece"算（`piece_len = seg.len()`），3 GB 的段永远写不满 → **一个 bit 都不置**。
> 症状极具欺骗性：进度条从 59 MB 涨到 166 MB（`completed()` 累加 `written`），但控制文件里位图纹丝不动，重启又从 92 MiB 开始。
> 正确做法：`from_bitfield` 逐 piece 推入（3.3 GB / 1 MiB = 3151 个段，内存 ~100 KB，完全不是问题），请求级合并交给 `next_run()` 单独负责。两件事必须分开：
> - **记账粒度** = 1 piece = 1 segment（谁写满了谁置位，位图才动）
> - **请求粒度** = `next_run()` 把最靠前的一串连续 Missing 合成一次 Range 请求（避免 3151 个请求）

**默认参数**（沿用上一版实测值）：

| 参数 | 值 | 依据 |
|---|---|---|
| `min_split_size` | 20 MiB | aria2 `--min-split-size` 默认 |
| 并发分片数 | **期望上限默认 16（夹到 [1,64]），引擎自适应收敛到服务器能接受的量** | 真实网络 16 并发基本能跑满；服务器只放行一部分时按实际放行数跑，再慢慢试探 +1 |
| 分片下限约束 | 实际派发数还受 `total / min_split_size` 与剩余分片数约束，`total < 2×min_split_size` 时强制 1 | 避免小文件开一堆无意义连接 |
| 单片粒度 | 1 MiB | 位图精度与内存的平衡 |
| 僵死阈值 | 12s 无进展 | `--dynamic-slicing-stall` 默认 |
| 单分片最大抢占次数 | 2 | `--dynamic-slicing-max-preempts` 默认 |
| 抢占冷却 | 5s | 防毫秒级乒乓 |

#### 3.3.1 四层"粒度"别混为一谈（实测口径）

同一句"分片"在我们这里有四个不同的量，经常被混着问。以代码为准：

| 名称 | 实际值 | 代码位置 | 作用 |
|---|---|---|---|
| **续传位图粒度** | **1 MiB** | `control.rs:17` `DEFAULT_PIECE_LENGTH = 1024 * 1024` | 控制文件里 1 bit 对应 1 MiB，决定"最多重下多少" |
| **单次 Range 请求** | 默认 **1–8 MiB**，随总片数放大 | `engine.rs:539-545` | 网络层一个 HTTP 请求搬多少；`chunk_size=0` 时 `piece 数 = clamp(总片数/(并发×4), 1, 8)` |
| **进度上报 / UI 刷新** | **64 KB** | `engine.rs:37` `PROGRESS_BATCH = 64 * 1024` | 写满这么多才发一次 `Progress` 事件，避免刷屏 |
| **SHA256 校验读缓冲** | **256 KB** | `engine.rs:1341` `vec![0u8; 256 * 1024]` | `hash_file` 流式读的缓冲大小，跟下载切分无关 |

> **"256 KB" 的来历**：`hooks.rs:11` 与本文 §7 里那句"每 256 KB 都停下来等插件会慢十倍"，是**举例说明为什么要走异步队列**，不是配置值。真实进度粒度是 64 KB。
>
> 换算一下：16 MiB 文件 / 并发 8 → 1 MiB 一请求；1 GiB 文件 / 并发 8 → 8 MiB 一请求。所以"续传最少亏 1 MiB"始终成立（位图粒度），而"网络请求多大"是自适应的。
>
> 显式给 `--chunk-size N` 时，请求大小向上取整到 piece 的整数倍（`engine.rs:544`），但**位图粒度不会跟着变** —— 位图精度必须与控制文件里的 `piece_length` 绑定，改了直接拒绝续传。GUI 侧完全不暴露 `chunk_size`（`crates/adl-gui/src/main.rs` 里零引用），走的是自适应默认值。

### 3.4 调度器：单写者 + 时效 token

**唯一能改分片状态的只有调度协程**。worker 只通过事件通道上报，事件带 `(worker_id, token)`。

```rust
enum PieceState {
    Missing,
    Assigned { owner: u32, token: u64 },
    Downloading { owner: u32, token: u64, written: u64, last_progress: Instant },
    Reclaiming { owner: u32, token: u64, written: u64 },
    Done,
}
```

- **迟到事件一律丢弃**：`token` 不匹配说明这是被抢占前发出的旧事件
- **抢占两阶段**：`Downloading → Reclaiming`（已发 Stop）→ 收到 `Stopped` 才回 `Missing`
  （不能直接回 `Missing`，否则 worker 还在写同一区间，两个 worker 交叉写会写坏文件）
- **`Started` 在发请求之前上报**：僵死时钟从派发即开始计时，服务端迟迟不发响应头也能被抢占
- **`Stop` 立即 drop body**（HTTP/2 为 `RST_STREAM`），已写字节留在文件里但整片重下

**M1 已落地的单写者 API**（`E:\ADL\crates\adl-core\src\segment.rs`，无 worker 的简化版，M2 扩展）：

```rust
// 请求级：把最靠前的连续 Missing 合成一次 Range
pub fn next_run(&self) -> Option<(usize, usize)>            // (起始下标, 数量)
pub fn assign_run(&mut self, start: usize, count: usize, owner: u32, token: u64) -> bool
// 记账级：written 是从区间起点算起的累计字节，写满的 piece 立刻转 Done
pub fn report_run_progress(&mut self, start: usize, count: usize, token: u64, written: u64) -> u64
pub fn finish_run(&mut self, start: usize, count: usize, token: u64) -> bool  // true = 仍有未完成 piece
```

`report_run_progress` 返回"本段新确认完成的字节数"，引擎拿它决定是否要落控制文件 —— 这个返回值就是**续传进度的唯一真相源**，不要另算。

**为什么必须单写者**：分片状态机的 bug 全是竞态。上一版用 696 行 Rust + 多轮实测才收敛（报告里记录了 208 次抢占 / 8 个 piece 的毫秒级乒乓、828 条 `No segment available` 的命令链扇出）。单写者把并发点从 N 个降到 1 个。

### 3.5 断点续传

控制文件 `<target>.adl`（JSON，**原子写**：写 `.tmp` 再 `rename`）：

```json
{
  "version": 1,
  "url": "https://...",
  "etag": "\"abc123\"",
  "last_modified": "Wed, 21 Oct 2015 07:28:00 GMT",
  "total": 1073741824,
  "piece_length": 1048576,
  "bitfield": "base64...",
  "sha256": null
}
```

**恢复流程**：

1. 发 `Range: bytes=<first_missing>-<end>`
2. **服务器返回 200 而不是 206 → 文件已变（或服务器不支持 Range），整个重下**（这条规则避免 90% 的续传损坏）
3. 返回 206 → 校验 `Content-Range` 起点一致，继续；同时**比对响应里的 `ETag` / `Last-Modified` 与控制文件记录是否相同**，不同则整个重下

> **不要用 `If-Range` 请求头**（M1 实测纠正）。直觉上 `If-Range: <etag>` 是最优雅的"变了就重下"机制，但实测它让服务器慢 **7~9 倍**：
>
> | 镜像 | 无 `If-Range` | 有 `If-Range` |
> |---|---|---|
> | tuna | 4.31~5.29 MB/s | 0.50~0.67 MB/s |
> | ustc | 4.40 MB/s | 0.50 MB/s |
>
> （10 MB 封闭 Range，各 3 轮。开放式 Range `bytes=N-` 两种情况都跑满超时，看不出差异，必须用封闭 Range 才测得出。）
> 根因：nginx 见到 `If-Range` 会禁用 `sendfile` 快速路径，退回用户态慢速拷贝。
> **改成"先拿 206 再比 ETag"**：安全性完全等价（文件真变了照样整单重下），但服务器走快路径，性能恢复满速。

**位图精度必须与控制文件里的 `piece_length` 绑定**：换了 `piece_length`，1 bit 就对应不同的字节区间 → 文件静默损坏。所以控制文件里存 `piece_length`，不匹配则返回 `CANNOT_RESUME`（错误码 8），拒绝续传。

### 3.6 预分配：只用 `trunc`

| 方式 | 语义 | 需要管理员 | 采用 |
|---|---|---|---|
| `trunc`（`SetFileEnd`） | 只改文件长度元数据，**不写零** | ❌ | ✅ |
| `falloc`（`SetFileValidData`） | 推 VDL，真占盘 | ✅ `SE_MANAGE_VOLUME_NAME` | ❌ |
| `prealloc`（写零） | 真写零，阻塞 | ❌ | ❌ |

> **关键事实 1**：非管理员调用 `falloc` **不会退化成 `trunc`**，而是退化成"阻塞填零拖死整个引擎且零提示"（aria2 源码注释原话：`File will be allocated by filling zero, which blocks whole aria2 execution.`）。
> 这是上一版引入提权服务的唯一原因。ADL 用 `trunc`，问题消失，进程数从 3 降到 1。

> **关键事实 2（M1 实测纠正）**：`trunc` 只省掉"写零"的时间，**不省磁盘空间**。NTFS 上 `set_len(total)` 会真实预留簇：
> ```
> fsutil sparse queryflag <file>  → This file is NOT set as sparse
> compact /q <file>              → 3,303,444,480 total bytes of data are stored in 3,303,444,480 bytes
> ```
> 即预分配 3.3 GB 就是立刻吃掉 3.3 GB 可用空间，磁盘不够时**启动即 `DiskFull(34)`**（M1 首次真实续传测试就栽在这里，被误判成"续传不工作"）。
> 三个选项，ADL 当前选第 1 个：
> 1. **接受真实占盘**（现状）：下载大文件前用 `GetDiskFreeSpaceExW` 预检 `total × 1.05 + 2 GiB` 余量，不够直接报 34 并提示剩余空间 —— 行为可预期，且用户删掉文件空间立刻回来。
> 2. **改用稀疏文件**（`FILE_ATTRIBUTE_SPARSE_FILE` + `FSCTL_SET_SPARSE`）：`set_len` 变成元数据操作，磁盘按实际写入增长。代价：碎片化严重、`fsutil sparse` 之外的工具（备份/压缩/某些杀软）会展开它、NTFS 上随机写稀疏区可能触发簇分配抖动。**M2 分片并发时再评估**。
> 3. 不预分配：写入时自然增长。代价：`seek` 到远处写会先填零（等于回到 `prealloc` 的毛病），所以**不能用**。
> 预检这件事 M1 还没做（当前是 `set_len` 失败才报 34），M2 补。

### 3.7 错误码（兼容 aria2 数值）

```rust
enum AdlError {
    Unknown = 1, Timeout = 2, ResourceNotFound = 3, MaxFileNotFound = 4,
    SpeedTooSlow = 5, Network = 6, ResumeNotSupported = 8,
    PieceLengthChanged = 10, DiskFull = 34, ...
}
```

| 条件 | 码 | 处理 |
|---|---|---|
| `403` / `429` | 3 | 自适应降并发：每遇一次容量失败 `effective -= 1`（不低于实际跑通数），收敛到服务器能接受的量；稳定后每 `probe_interval` 试探 +1，失败则翻倍间隔（20s→…→300s） |
| 连接被拒/不可达（`Network`） | 6 | 同样计入容量降档；但**不惩罚具体分片**（不计 attempts），退避 300ms 起、封顶 2s |
| `401` / `407` | 33 | 弹认证，不自动重试 |
| `404` | 3 | 直接失败 |
| `502` / `503` / `504` | 29 | 指数退避重试 |
| 连接重置 | 35 | 熔断计数 ≥3 后转 36（`NETWORK_BLOCKED`） |
| 磁盘满（`ERROR_DISK_FULL` 112 / `ENOSPC` 28） | 34 | 立即失败，保留位图 |
| 位图 `piece_length` 变了 | 10 | 拒绝续传 |
| 其它续传失败 | 8 | 拒绝续传 |

**重试策略**：只重试 `Timeout | ConnectionReset | Network | 504`。`4xx` 不重试（除 429）。指数退避 + jitter。

### 3.8 限速、重定向、其它

| 项 | 方案 |
|---|---|
| 限速 | 令牌桶，全局 + 单任务两级，取更严格者 |
| **连接策略** | **每个分片一条独立连接**（独立 `reqwest::Client`），不共用连接池。实测：每段独立 h2 = 5.78 MB/s，共享 Client 的 h2 多流 = 5.44 MB/s，h1.1 连接池 = 4.47 MB/s。单条 TCP 的拥塞窗口才是瓶颈，h2 多流替代不了多连接 |
| ALPN | 必须显式 `vec![b"h2", b"http/1.1"]`，否则永远协商到 HTTP/1.1（§7.1） |
| 重定向 | 最多 20 跳；**不自己解析相对 Location**（用 URL join）；记录跳转链供 hook 观察 |
| Cookie | 初始 Cookie 带到每一跳（跨 host 也不丢）；跳转响应的 `Set-Cookie` 只按域吸收 |
| 网页误下载拦截 | 成功响应 + `Content-Type: text/html` + 目标不是 `.html/.htm` → 报错，不当文件存 |
| 长路径 | `\\?\` 前缀（仅在确定是文件路径处加，不能改通用的 UTF-8→宽字符函数） |
| 文件名清洗 | 替换 `<>:"/\|?*` 与控制字符；剥尾部 `.` 和空格（同时防 `.`/`..` 穿越）；保留名 `CON/PRN/AUX/NUL/COM1-9/LPT1-9` 加前缀 |
| 分段切分 | **最后一段必须 `end = total - 1` 吃掉余数**。`base = total/n` 直接切会丢字节（实测 64 MiB / 6 段丢 4 字节） |

### 3.9 会话与退出

- 会话文件不存在时**先创建**（aria2 的坑：`--input-file` 指向不存在的文件会启动失败）
- 退出顺序：`save_session()` → `shutdown()` → 等 500ms → `kill` 兜底，整体 `timeout(1500ms)`
- **不要依赖定时保存会话**（上一版 `--save-session-interval=60` 实测靠不住：用户十几秒就关，session 恒 0KB）

---

## 4. 插件系统

### 4.1 引擎选型：只有 QuickJS

| 引擎 | 增量体积 | 缓存可用 | 结论 |
|---|---|---|---|
| **rquickjs 0.14** | +1.1 MB | ✅（vendored C 源码，实测离线构建成功） | ✅ **采用** |
| wasmi | +0.2 MB | ❌ 不在缓存 | ❌ 延后到 M7 |
| wasmtime 49 | +5~15 MB | ✅ | ❌ 太重 |
| rhai | +0.4 MB | ❌ 不在缓存 | ❌ 表达力不足 |
| boa_engine | +5 MB+ | ❌ | ❌ |

**决定性理由**：上一版的 4 个官方插件共 66 KB 已验证 JS 代码（hls-downloader 16.6 KB / live-recorder 17.3 KB / media-converter 6 KB / web-media-extractor 26.5 KB），换引擎全部作废。而且 DSH 的插件本身就是 JS —— 用户的直觉（"插件系统类似 deepseek harness"）指向 JS。

> WASM 不是被否掉，是**延后**。`hostapi` 的 `respond(op, payload) -> String` 是纯字符串协议，与 JS 引擎完全无关，将来加 WASM 只需 `linker.func_wrap("env", "host_call", ...)` 复用全部权限校验。M6 再说。

### 4.2 核心原则

> **能拒绝的权限比能改写的权限安全一个数量级。**

所以 hook 按**强度分档**，"安全模式"就是"只放行低档"。

| 档位 | 语义 | 能否改数据 | 默认 |
|---|---|---|---|
| `Observe` | 只读通知 | ❌ | ✅ |
| `Guard` | 返回 `Allow` / `Deny(reason)`，不能改 | ❌ | ✅ |
| `Transform` | 可改写请求/数据 | ✅ | ⚠️ 需授权 |
| `Replace` | 替换核心实现 | ✅✅ | ❌ 仅原生 |

### 4.3 Hook 点与同步性

**所有 hook 都是同步调用**（跨 dylib / JS 引擎的 `async` 是灾难），但分两类：

**A. 同步阻塞**（必须等结果才能继续，天生只能同步）：

| Hook | 档位 | 超时 |
|---|---|---|
| `onResolve(url) -> Vec<Candidate>` | Transform | 3s |
| `onBeforeRequest(&mut Request)` | Guard \| Transform | 3s |
| `onResponse(&Response) -> Action` | Guard | 3s |
| `onComplete(&Path, &Meta)` | Observe \| Transform | 3s |
| `onUiSlot(slot, props) -> Widget` | Transform | 1s |

**B. 异步丢弃**（每 256 KB 都停下来等插件会慢十倍）：

| Hook | 档位 | 队列 |
|---|---|---|
| `onProgress(done, total, speed)` | Observe | 有界 `sync_channel(256)`，满则丢弃并计数 |

**超时是硬性要求**：QuickJS 用 `set_interrupt_handler` 强制中断。实测死循环在 301ms 被中断（`Exception generated by QuickJS`）。

**管线语义**：
- `Guard`：全部跑，**任一 Deny 即 Deny**（短路）
- `Transform`：按 `priority` 升序链式，前一个输出是后一个输入
- `Replace`：按 `priority` 降序，**第一个返回 `Replaced` 的赢**
- `Observe`：全部跑，错误只记日志

### 4.4 插件能不能改 ADL 自己（类 DSH）

这是用户明确要的能力。DSH 的四档机制对应到 ADL：

| DSH | ADL 对应物 | 权限档 |
|---|---|---|
| `ctx.tools.restrict()`（只能删） | `onToolList` 只能过滤 | Observe |
| `ctx.tools.guard()`（只能拒） | `onCommandGuard` | Guard |
| waterfall 监听器（能改写，依赖注册顺序） | `onResolve` / `onBeforeRequest` / `onPlan` | Transform |
| `system-prompt/assemble` 整体替换 | `Replace` 档 | Replace（仅原生） |
| `ctx.slots.inject()` + React 组件 | `onUiSlot` + 声明式组件树 | Transform |
| `Config` schema + `cordis.patch.yml` | manifest 的 `[settings]` schema | — |

**插件可以做的事**：
- 加/改**菜单项**（`onMenu` → 声明式菜单条目）
- 加/改**配置项**（manifest `[settings]` schema，宿主纯 schema 驱动渲染，**零硬编码**）
- 往 UI 的 slot 里塞**声明式组件**（下载行按钮、详情页面板、状态栏胶囊）
- 改写请求（UA / Referer / Cookie / URL）
- 拦截并拒绝（Guard）

**插件不能做的事**（`--safe` 下）：
- 执行任意 JS（拿不到 DOM，只能返回 JSON）
- 读 cookie、读文件、发网络请求（除已授权）

### 4.5 Manifest

```toml
[plugin]
id          = "com.adl.bilibili"
name        = "B站适配"
version     = "0.1.0"
api_version = 1
kind        = "js"              # js | native
entry       = "main.js"
priority    = 100

[permissions]
net        = ["api.bilibili.com:443", "*.bilivideo.com:443"]
fs_read    = ["${download_dir}/**"]
fs_write   = ["${download_dir}/**"]
notify     = true
downloads  = ["read", "write", "intercept"]

[hooks]
onResolve       = { priority = 100 }
onBeforeRequest = { priority = 50 }
onUiSlot        = { priority = 100 }

[settings]
quality = { type = "select", label = "清晰度", options = ["1080P", "720P"], default = "1080P" }
cookie  = { type = "textarea", label = "Cookie", default = "" }

[limits]
timeout_ms      = 3000
task_timeout_ms = 1800000
max_http_bytes  = 8388608
memory_mb       = 64
```

- `api_version` 不匹配 → 直接拒载（唯一的 breaking-change 防线）
- `settings` 六类型：`boolean` / `string` / `text` / `textarea` / `number` / `select`，**纯 schema 驱动渲染，UI 里零按插件 id 分支的代码**

### 4.6 权限：声明 ≠ 授权

**两个独立集合**：

```rust
pub struct PluginHost {
    declared: Arc<HashSet<String>>,        // manifest 里写的
    granted:  Arc<RwLock<HashSet<String>>>, // 用户实际授权的
}
```

- 未在 manifest 声明 → 直接拒绝 + 审计
- 声明了但用户没授权 → 拒绝 + 审计（"声明≠授权"）
- 授权**即时生效**，无需重载插件

**唯一出口**：

```js
globalThis.__adl_host(op, payloadJson) -> string
```

所有权限校验、审计、metrics 全部收敛到这一个函数里。返回 `{"ok":false,"error":"权限不足"}`。

### 4.7 生命周期 = Effect（抄 DSH）

插件注册的一切都挂在自己的 `Effect` 上，**drop 即撤销**：

```rust
pub struct PluginCtx {
    effects: Vec<Box<dyn FnOnce() + Send>>,
}
impl PluginCtx {
    pub fn register_hook(&mut self, point: HookPoint, h: Box<dyn Hook>) { ... }
    pub fn register_slot(&mut self, slot: SlotId, w: Widget) { ... }
    pub fn on_effect(&mut self, f: impl FnOnce() + Send + 'static) { ... }
}
```

没有这一条，插件系统三个月后必然变成"重启才能卸载"的垃圾堆。

### 4.8 热重载：DSH 要重启，ADL 不用

| | DSH | ADL |
|---|---|---|
| 插件形态 | Node.js 模块 | QuickJS 嵌入式 |
| 卸载 | `require()` 后永久留在 Node 模块缓存，**Node 没有卸载 API** | `drop(runtime)`，整个 JS 堆一次性消失 |
| 结论 | 只能重启进程 | 安装/卸载/启停/改代码**全部即时生效** |

**实现**：`notify` 监听 + 独立 std 线程 + `recv_timeout(300ms)` 防抖 + **new-before-swap**（新实例建好、校验通过才原子替换；失败则旧实例分毫未动）。

**改权限的语义**：即时生效，但**新增权限必须强制禁用 + 弹窗确认**，绝不默默沿用旧授权。

**必须过滤的路径**：`registry.json`、`.tmp`、`.` 开头的文件 —— 否则"监听 → 重载 → 写 registry → 再触发"死循环。

### 4.9 熔断

连续 3 次 hook 失败 → 置 `enabled = false` + 审计 + 发事件给 UI，**但绝不 join/kill 插件线程**（线程杀了就没法恢复，只能重启）。

### 4.10 原生插件（`--unsafe-native`）

| 类型 | 隔离机制 | 能否强制 |
|---|---|---|
| **JS**（QuickJS） | 只注入已授权的 host 函数，没授权就没有这个函数 | ✅ |
| **Native**（libloading） | **无法强制**。dll 被加载后能读内存、能崩溃进程 | ❌ |

**必须诚实地写进文档：原生插件拦不住。** 给用户假的安全感比不给更糟。

### 4.11 安全模式

| 模式 | 允许插件类型 | 允许 Hook 档 | 网络 | 文件 |
|---|---|---|---|---|
| `--safe`（默认） | js | Observe, Guard | ❌ | ❌ |
| `--trusted` | js | + Transform + UI slot | 按 manifest | 按 manifest |
| `--unsafe-native` | + native | + Replace | 全开 | 全开 |

默认必须是 `--safe`。用户装插件看到的第一句话应该是"这个插件想访问网络，允许吗"。

### 4.12 Dogfood

**内置功能全部写成插件**：站点适配、后处理、通知、托盘菜单项。插件 API 就是内部模块边界，设计错了自己第一个疼。

---

## 5. UI 与插件的契约

### 5.1 事件流（core → 所有前端）

```rust
pub enum CoreEvent {
    TaskAdded   { id: TaskId, snapshot: TaskSnapshot },
    Progress    { id: TaskId, done: u64, total: Option<u64>, speed: u64 },
    Completed   { id: TaskId, path: PathBuf },
    Failed      { id: TaskId, error: String },
    PluginLoaded{ id: String },
    PluginError { id: String, error: String },
}
```

`tokio::sync::broadcast` 分发。CLI 渲染成行，wry 推给 JS，HTTP 走 SSE。

> ⚠️ **"发射即丢失"必踩的坑**：后端连上就 emit `connected`，前端 `listen()` 晚一步注册就永久卡"连接中"。
> **任何"状态就绪"事件都必须配一个可主动查询的幂等命令**（`getStatus()`）。

### 5.2 Slot：声明式组件树，不是 HTML

```json
{
  "type": "row",
  "children": [
    { "type": "text", "value": "B站 · 1080P" },
    { "type": "button", "label": "重新合并", "action": "bilibili.remux" }
  ]
}
```

**组件白名单**：`row` / `col` / `text` / `button` / `progress` / `badge` / `select` / `input` / `divider` / `link`。

**为什么不能返回 HTML 字符串**：那等于让插件执行任意 JS —— 能读 DOM、能 `fetch`、能偷 cookie，前面所有沙箱工作白做。

代价是表达力受限，但对下载器够用。需要复杂 UI 时**加新组件类型**，而不是放开 HTML。

### 5.3 IPC 协议（复用上一版已验证的）

前端 → 宿主：
```js
window.ipc.postMessage(JSON.stringify({ id, cmd, args }))
```

宿主 → 前端：
```js
window.__ipcResolve(id, result)     // result 为 {"__err":{code,message}} 表示失败
window.__ipcEmit(event, payload)    // 主动推送
```

`web/src/ipc.ts` 导出（原样搬上一版的 `client/src/ipc.ts`）：
```ts
export function invoke<T>(cmd: string, args?: unknown): Promise<T>
export function listen<T>(event: string, handler: (p: T) => void): () => void
export class IpcError extends Error { readonly code: string }
```

> ⚠️ **`evaluate_script` 绝不能在 `ipc_handler` 回调里同步调用**（会死锁）。必须 `proxy.send_event` 转到事件循环再执行。

**纯浏览器降级**：`if (!window.ipc) { /* 换 fetch('/api/rpc') */ }`，`ipc.ts` 里一个分支。

### 5.4 样式隔离

插件组件只能用宿主的 CSS 变量（`--adl-*`），不能写死颜色。主题切换自动生效。

---

## 6. 浏览器接管

| 方式 | 体验 | 工作量 | 采用 |
|---|---|---|---|
| 扩展 + 本地 API | 好 | 1–2 周 | ✅ 主路径 |
| 剪贴板监听 | 粗 | 半天 | ✅ 兜底 |
| `adl://` 协议 | 中（弹确认框） | 2 天 | 可选 |

### 6.1 本地 API 的三条 CSRF 防护（缺一即漏洞）

本地 API 是**真实的攻击面**：你访问的任何网页都能 `fetch('http://127.0.0.1:PORT/download?url=...')`，让下载器往磁盘写任意文件。

1. **只绑 `127.0.0.1`**，不是 `0.0.0.0`
2. **随机 token**：启动生成，扩展首次配对时存下，之后每个请求带 `Authorization`
3. **校验 `Origin` / `Sec-Fetch-Site`**，非扩展来源一律 403

> ⚠️ 上一版踩过的坑：MV3 Service Worker 声明了 `host_permissions` 后由网络栈直发请求，**实测不带 `Origin`**，而浏览器禁止网页脚本省略/伪造 `Origin`。
> 所以正确语义是 `origin.is_empty() || is_extension_origin(origin)` —— 放行空 Origin 是安全的，收紧会让扩展每 30s 心跳被 403。

### 6.2 扩展职责

扩展只做一件事：抓到 URL → `POST /api/download`。**所有逻辑留在核心**，改核心不用重发扩展。

**幽灵下载**：接管成功后必须 `chrome.downloads.erase()`（只 cancel 会在历史里留一条，用户点了会重复下载）。

---

## 7. 依赖与构建

### 7.1 关键版本

> 网络实测（2026-11-20）：crates.io / `registry.npmjs.org` / `registry.npmmirror.com` / 清华 tuna **全部可达**。下面的版本号是本机缓存里已验证能编译的，不是唯一可选。

```toml
tao                        = "0.37.1"
wry                        = "0.57.0"
tray-icon                  = { version = "0.25.1", default-features = false }
rquickjs                   = { version = "0.14.0", default-features = false, features = ["std"] }
tokio                      = "1.53.3"
reqwest                    = { version = "0.12.28", default-features = false,
                               features = ["rustls-tls-no-provider", "http2", "stream"] }
rustls                     = { version = "0.23.46", default-features = false,
                               features = ["ring", "std", "tls12"] }
rustls-platform-verifier   = "0.6.2"
serde                      = { version = "1.0.229", features = ["derive"] }
clap                       = { version = "=4.5.26", features = ["derive"] }
notify                     = "8.2.0"
```

**为什么 `rustls-tls-no-provider` + `rustls-platform-verifier` 而不是 `rustls-tls`**（§9 #13 有完整实测）：

```rust
use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;

let mut cfg = ClientConfig::builder()
    .with_platform_verifier()?          // 用 Windows 证书库，不是内置 Mozilla 根
    .with_no_client_auth();
cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];   // ⚠️ 必须手设

let client = reqwest::Client::builder()
    .use_preconfigured_tls(cfg)
    .build()?;
```

### 7.2 踩过的坑（全部实测）

| 坑 | 症状 | 解法 |
|---|---|---|
| `rustls-tls`（= webpki-roots） | `invalid peer certificate: UnknownIssuer` —— 内置 Mozilla 根**不含** `CN=YR2, O=Let's Encrypt`（tuna 用它） | 换 `rustls-platform-verifier`（读 Windows 证书库） |
| `rustls-native-certs 0.8` | `failed to open current user certificate store: 拒绝访问 (os error 5)`，读到 **0 张**（PowerShell 能读 59 张） | 同上，别用它 |
| `use_preconfigured_tls` 不设 ALPN | 永远协商不到 h2（实测全是 `HTTP/1.1`） | `cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()]` |
| MSVC `D8050`（debug 构建 `ring`） | `cl: 命令行 error D8050 :无法执行 ...c1.dll: 未能将命令行放入调试记录中` | **`[profile.dev.package."*"] debug = false`**（只给依赖关调试信息，自己的代码保留） |
| `tray-icon` 默认 feature | `error: no matching package named 'libxdo' found` | `default-features = false` |
| `reqwest` 的 gzip/brotli/deflate | 需要 `async-compression`，本机缓存没有（联网可装，但下载器不需要自动解压） | 去掉这三个 feature |
| `clap 4.6.1` | 需要 `clap_derive =4.6.1`，缓存只有 4.5.24 | 钉 `=4.5.26` |
| `rquickjs` 用 clang 编译 | `clang: error: no such file or directory: '/DWIN32_LEAN_AND_MEAN'` | **必须用 MSVC cl**（走 `vcvars64.bat`） |
| `ctx.eval::<String, _>()` | JS 返回 number 时 panic `FromJs { from: "int", to: "string" }` | 按实际类型写 `eval::<i64, _>()` |
| 续传分段整除 | `base = total/n` 直接切会**丢字节**（实测 64 MiB / 6 段丢 4 字节） | 最后一段 `end = total - 1` 吃掉余数 |

> **D8050 的无效解法**（都试过）：`CFLAGS_x86_64_pc_windows_msvc=/Zi`（cc-rs 仍先传 `/Z7`）、`[profile.dev] debug = 0`（整个 profile 丢调试信息）、手动钉 MSVC 14.44（ring 的 build script 仍解析到 14.51）。只有 `[profile.dev.package."*"] debug = false` 有效。

### 7.3 构建配置

```toml
[profile.release]
opt-level     = "z"
lto           = "fat"
codegen-units = 1
panic         = "abort"
strip         = true

# 唯一能解 MSVC D8050 的开关：依赖不生成 debuginfo，自己的代码照常
[profile.dev.package."*"]
debug = false
```

```toml
# .cargo/config.toml
[target.x86_64-pc-windows-msvc]
rustflags = ["-C", "target-feature=+crt-static"]
```

**构建顺序**（前端先进包，Rust 才能 `include_dir!`）：

```powershell
call "D:\Microsoft Visual Studio\18\Community\VC\Auxiliary\Build\vcvars64.bat"   # QuickJS 的 cc 需要 cl
cd web; npm run build; cd ..                                                    # → web/dist/（0.37 秒）
cargo build --release
```

> 日常开发不必走全流程：Rust 侧 `cargo build`（debug 增量 2.7 秒），前端侧 `cd web; npm run dev`（HMR，直连 `127.0.0.1:1420` 的 mock 后端）。
> `panic = "abort"` 下任何 `expect` 失败都是 exit code `-1073740791`（`0xC0000409 STATUS_STACK_BUFFER_OVERRUN`），不是普通 exit 1。看日志时别被吓到。

---

## 8. 里程碑

| 阶段 | 内容 | 产出 | 预估 | 状态 |
|---|---|---|---|---|
| **M1** | 单流下载 + 断点续传 + 进度 | `adl <url>` 能用 | 3–4 天 | ✅ **已完成** |
| **M2** | 分片并发 + 限速 + 重试 + 降档 | 大文件可用 | 5–7 天 | ✅ **已完成** |
| **M3** | hook 管线 + QuickJS + `--safe` | 第一个内置插件跑通 | 5–7 天 | ✅ |
| **M4** | CLI 完整（配置文件 + 下载历史 + 子命令） | **可发布 v0.1** | 3–5 天 | ✅ |
| **M5** | wry 窗口 + Vue SFC 前端（vite 构建） | GUI 可用 | 7–10 天 | ✅ |
| **M6** | 浏览器扩展 + 本地 API | 接管下载 | 7–14 天 | ✅ |
| **M7** | WASM 后端（可选） | 插件双引擎 | 3–5 天 | ⬜ |

**M1 实际交付**（`E:\ADL`，workspace `crates/adl-core` + `crates/adl-app`）：
- `adl-core` 八个模块：`error.rs`（aria2 兼容错误码 + `is_retryable`/`is_rate_limited`）、`path.rs`（`sanitize_name`/`is_within`/`to_long_path`/`split_segments` 14 测试）、`http.rs`（platform-verifier + 显式 ALPN）、`segment.rs`（单写者分片表 + 位图 roundtrip 11 测试）、`control.rs`（`.adl` 原子写 + BOM 兼容 8 测试）、`hooks.rs`（六点 `trait Hooks` 全空实现，M3 填）、`probe.rs`（Range 探测 6 测试）、`engine.rs`（九步下载流程 4 测试）
- 48 单元测试全绿，exe **2.10 MB**，真实网络续传 6.3 MB/s
- **M1 只是单连接顺序下载**：`next_run()` 把连续 Missing 合并成一次 Range，一次只跑一个请求。M2 才是并发 worker + 抢占

**M2 实际交付**（`adl-core/src/{segment,engine,hooks}.rs` + `adl-app/src/main.rs`）：
- **调度器单写者**：一个调度协程独占 `SegmentTable`，worker 通过 `mpsc` 上报 `{Started,Progress,Done,Stopped,Failed}`，事件带 `(id,token)`，token 不匹配的迟到事件丢弃。`tokio::select!` 在"事件 / 500ms tick"之间循环。
- **worker**：领一段连续 Missing piece（`next_run_limited(chunk_pieces)`，chunk 默认 4 MiB），发一个封闭 Range 请求；每写 64 KB 发一次 `Progress`（累计 `written`），写满的 piece 立刻转 `Done`（续传记账点）。
- **抢占（两阶段）**：`Active→Reclaiming`（调度器 `watch::send(true)` 发 Stop）→ worker 在下一个 chunk 边界确认 `Stopped` → `finish_reclaim_run` 退回 Missing 改派。已 `Done` 的 piece 保留。判据：12 秒无新字节且 `written/elapsed < 100 KB/s`，单片 `preempts < 2` 防乒乓。实测单测覆盖 `reclaim_run_preserves_done_pieces` / `reclaim_accepts_done_racing_in`（worker 收 Stop 同时写完整段时改发 `Done`）。
- **限速**：全局限速器 `RateLimiter`（虚拟时钟令牌桶，多 worker 共享），`--limit 2M` 实测 8 MB 文件 4.07s、2.0 MB/s，精确。
- **重试**：可重试错误（超时/重置/网络/504）按 `400ms*2^n + 抖动` 退避；单片 `attempts > 3` 放弃（限流 429 放宽到 12）。**并发降档见下方 M2.1**。
- **探测重试**（m01800 补）：探测阶段的临时性错误（连接失败/超时/429/503/504/重置）指数退避重试，最多 5 次（1.6s→3.2s→5s→5s→5s + 0~250ms 抖动），永久错误（404/401/网页误判/Content-Range 不符）立即返回。实测：服务端前 2 个请求回 429 → 6.1s 内重试成功、SHA 一致；全 429 死服务器 21s 后 fail-fast（码 29）。
- **插件预留点**：六个 hook 调用点全部就位（`on_resolve` / `on_plan` / `on_before_request` / `on_response` / `on_progress` / `on_complete`），**新增三个 Observe hook**：`on_retry(seg, attempt, err)` / `on_preempt(seg, preempts)` / `on_degrade(concurrency, reason)`。并发数/分片大小/限速全部通过 `DownloadOptions` 与 `DownloadPlan` 暴露，插件在 `on_plan` 里可直接改 `concurrency`。
- **新增 CLI**：`-x/--connections`（默认 16，夹到 [1,64]，是"期望上限"而非固定并行度）、`--chunk-size`（默认 `4M`，支持 K/M/G）、`--limit`（默认 0=不限）。
- **验证**：**59** 单元测试全绿（含 8 个新 segment 测试 + 自适应并发控制器 4 个测试 + 限速/退避）；256 MB 本地 Range 服务，`-x 8` → **153 MB/s**、`-x 1` → 127 MB/s，SHA256 全对；**手工构造散乱位图**（前 64 MiB 已完成、其余缺失）续传 → 识别 `已存在 67108864 字节`、只补剩余、SHA256 对；exe **2.03 MB**（≤ 3 MB 预算）。

**M2.1 自适应并发策略（按用户 m01705 最终要求）**：
- **并发不再限制为 2 的幂**：`clamp_concurrency(n)` 只夹到 `[1, 64]`，任意整数都行。默认 **16**，硬上限 **64**。`-x` 设的是"**期望的上限**"，不是固定并行度。
- **模型**：真实网络下我们想开 16 条连接，但服务器常常只放行其中一部分（如只接受 9 个），其余被 403/429/连接重置拒绝。我们不应该一直顶着 16 猛冲（既浪费请求，也容易触发反爬），而应该"**按服务器给多少就跑多少，再慢慢试着往上加**"。
- **控制器 `ConcController`**（`effective`=实际允许的并发，`target`=`-x` 的上限）：
  * **降**：每遇到一次容量类失败（连接级 `Network` 或 403/429），`effective -= 1`，但**不低于当前真正跑通（已收到字节）的连接数**。于是 16 里被拒 7 个 → 一次失败降一格 → 收敛到 **9**（服务器真正能接受的量）。
  * **试探升**：稳定运行 `probe_interval`（初始 **20s**）后 `effective += 1`（9→10）看能不能过；若在 `PROBE_GRACE`=**10s** 内又出现容量失败 → 视为试探失败，退回并把间隔 **翻倍**（20→40→80…封顶 **300s**）；试探成功则间隔回调一半。→ 稳定在 9 的同时，隔一阵才试一次 10，**不会一直 16 并发**。
  * 连接级失败**不惩罚分片**（不 `bump_attempts`，直接退回重派），退避用更短的 `backoff_connect`（300ms 起、封顶 2s）。
  * 无进展连续失败（`hard_failures`，Progress/Done 时清零）超 **40** 次才致命，作死链兜底。
- **实测**（`range-server-limit.exe <root> <max_conc>` 模拟服务端限连接，16 MiB 随机数据、SHA256 校验"相等即真完整"、`-x 16 --chunk-size 1M`）：
  * 服务端只放 9 个（`max_conc=9`）→ **exit 0、2.04s、SHA256 与源一致、REJECT429=7**（16 里被拒 7 个，恰好收敛到 9 并完整下完）。
  * 服务端放 32 个（≥ 目标）→ 1.03s、SHA 一致、**0 拒绝**（不降档）。
  * 服务端全拒（`max_conc=0`）→ 0.13s 内 fail-fast 报 `HTTP 429` / aria2 码 29，不挂死。
  * 极端 `max_conc=1` → 40s 完成、SHA 一致（人工服务器对"瞬时 2 连接"也回 429，导致多次重试退避，属人为极限场景，不代表真实服务器）。
- **单测**：`clamp_concurrency_cases` / `controller_drops_to_working_level` / `controller_probes_up_toward_target` / `controller_never_exceeds_target` / `line_lost_resets_probe_interval` / `line_lost_backs_off_only_fresh_stall`。

**M2.3 线路停发要立刻重置试探间隔（按用户 m10015 的实际疑问）**：
- **问题**：向上试探有个真实漏洞 —— 试探**成功**了（新线路撑过了 `PROBE_GRACE`），但下载一段时间后服务器突然不再发数据。这种"停发"既没有连接错误、也没有 4xx，走不到 `on_capacity_failure`，于是 `probe_interval` 会一直卡在被翻倍过的值上（最多 `PROBE_MAX`=**300s**）。表现就是：线路早停了，程序却要再干等五分钟才重新试探。
- **修法**：ticker 里检测"有连接的 `last_change` 超过 `STALL_SECS`(12s)、且距上次容量事件也超过 12s"，调 `ConcController::on_line_lost(fresh_stalled, floor)`：
  * `probe_interval` 立刻回到 `PROBE_BASE`(20s)、`probing_since = None`、`last_capacity = now`；
  * 只有"**新试探的那条线路一个字节都没收到**"（`fresh_stalled`）才 `effective -= 1`，下限是当前真正跑通的连接数（`ok_now.max(1)`）；老线路停发只重置间隔、不降并发。
- **`last_capacity = now` 兼作节流**：12 秒内最多重置一次，否则每个 tick 都往后推，`now - last_capacity` 永远到不了 `probe_interval`，反而永远试探不上去。
- **单测**：`line_lost_resets_probe_interval`（300s → 20s，且随后能 +1）、`line_lost_backs_off_only_fresh_stall`（只在新线路零字节时降档，`floor` 保护）。

**M2.2 真实下载场景适配（按用户 m01907 / m02040 的实际经验）**：
- **默认 UA 冒充浏览器**：`http::DEFAULT_UA` 固定为一个 Windows Chrome UA（`Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36`）。用户明确要求：aria2/ADL 这类基础 UA 会被服务器直接判为爬虫拒绝（百度网盘等反盗链站尤甚）。个别站要特定 UA 时用 `--user-agent` 覆盖。
- **探测重试**：见 §3.2（探测阶段对连接失败/超时/429/503/504/重置退避重试，永久错误不重试）。
- **重名自动改名**：目标文件已存在且没有对应控制文件时，自动落成 `name (1).ext`、`name (2).ext`…（`path::unique_path`）；`--restart` 才显式覆盖同名文件。**不再静默覆盖**。
- **分块按文件大小自动分配**：`--chunk-size` 不填时（`chunk_size=0`），每段 piece 数 = `clamp(总片数 / (并发×4), 1, 8)`。小文件（几 MB）自动用最小 1 MiB 分块以吃满并发，大文件自动放大到 8 MiB 减少请求数。实测 8 MB / 16 MB 文件 `-x16` 均 ~100–112 MB/s。
- **按 URL 找回控制文件**：`find_control_by_url` 扫下载目录里的 `*.adl`，按 `cf.url` 匹配。落盘名来自 `Content-Disposition` 或 302 后的地址时，也能跨进程续传（以前只按 URL 猜名会找不到控制文件、白下一遍）。
- **文件占用重试**：打开目标文件遇到 Windows `ERROR_SHARING_VIOLATION`(32)/`ERROR_LOCK_VIOLATION`(33)（杀软/索引器占用）时重试 4 次、间隔 200ms。
- **小文件"疑似无用"提示**：`total < 4096` 字节的下载**仍然下完保存**，但成功后打印"⚠ 疑似无用文件：仅 N 字节，可能是错误页/占位文件"。对应"不知名小网站几 KB / 0 KB"的场景。
- **服务器校验头比对**：解析 `Digest` / `Content-Digest` 里的 `sha-256=<base64>`（RFC 3230 与 RFC 9530 两种写法）以及 `Content-MD5` / `Digest: md5=`，下载完比对我们算的 SHA256 / MD5，不一致报 `ChecksumMismatch`（码 8）并**删除损坏文件与进度**。**没有这些头就不校验**（用户："带就校验，不带不验"）。MD5 由本仓自带的 100 行纯 Rust 实现（`crates/adl-core/src/md5.rs`，RFC 1321，含标准测试向量），因为离线缓存里没有 md5 crate，且不影响体积。
- **反爬主动暂停**：连续 **60s** 完全没有新字节（以"任一 worker 收到新字节"为准，慢速但正常的下载不会误判）→ `AdlError::Stalled`（aria2 码 5），**保存进度后退出**，不做无意义的狂重试。对应真实案例：Intel 驱动站 130MB 处触发反爬停发、需等约 40 分钟；此时应立即停手、让用户换网络或稍后手动续传。
- **`--http1`**：强制 HTTP/1.1（ALPN 也只上报 http/1.1）。少数站点 h2 不稳、容易断流。
- **`--proxy`**：HTTP 代理（`reqwest::Proxy::all`），如 `--proxy http://127.0.0.1:7890`。
- **失败时打印来源**：报错附带 `来源: <url>` 与"进度已保存、重跑同一命令自动续传"的提示（校验失败除外，会提示已删除损坏文件）。
- **预分配**：确认使用**真预分配**（NTFS 上 `set_len(total)` 真实占盘，等价 Steam 式预分配）——好处是开下前就知道要占多少、空间不够立即报 `34`；代价是未下完也占满整块空间。
- 单测：`unique_path_renames_on_conflict` / `client_builds_http1_and_proxy` / `default_ua_disguises_as_browser` / `digest_sha256_parses` / `content_md5_parses` / `known_vectors` / `streaming_matches_oneshot`。当前 **66** 单元测试全绿。

**M3 实际交付**（新 crate `adl-plugin` + `adl-core`/`adl-app` 小改）：
- **引擎选型 QuickJS**（`rquickjs 0.14`，`default-features=false, features=["std"]`）：离线可编译（`rquickjs-sys` 自带 `quickjs.c`）。⚠️ 不要设 `CC=clang.exe`（cc-rs 传 MSVC 风格 `/D`、`/std:c11`，clang 不认）；不设 CC 时 cc-rs 用 vswhere 自动找到 VS `cl.exe` 即可。
- **manifest = TOML**（`plugins/<id>/plugin.toml` + `main.js`）：`id/name/description/version/api_version(=1)/entry/kind(=quickjs)` + `[[hooks]] point=... priority=...` + `[permissions] net/fs_read/fs_write/exec/notify` + `[limits] timeout_ms=3000 / memory_mb=32`。`api_version` 不匹配、`kind` 不是 quickjs、`entry` 为空 → 拒载。`HookPoint::parse` 宽容（`onResolve`/`on_resolve`/`Resolve` 都认）。
- **线程模型**：每个插件独占一条 OS 线程（QuickJS `Runtime`/`Context` 是 `!Send`）。宿主侧 `sync_channel(1)` + `recv_timeout(timeout_ms)`：同步 hook 等结果、超时按 pass；Observe hook 用 `try_send`，队列满直接丢。死循环由 `set_interrupt_handler`（每次 hook 前写 deadline）硬中断。`Runtime` 上 `set_memory_limit(memory_mb*1MB)`、`set_max_stack_size(512*1024)`。
- **唯一宿主出口**：JS 侧 `globalThis.__adl_host(op, payloadJson) -> String`（Rust `Function::new` 注册）；`__adl_invoke(hook, payloadJson)` 里 try/catch，插件抛异常转 `{"action":"error"}`，绝不把异常悬在 Rust 侧。
- **权限：声明 ≠ 授权**：`HostCtx.respond` 是唯一入口，op 白名单 `log/notify/getTask/settings.get/httpGet/fs.read/fs.write`；未声明一律 `{"ok":false,"error":"权限不足: …"}` + 审计。`fs.*` 还要求路径在 `fs_read`/`fs_write` 前缀白名单内（`Path::starts_with`）。
- **安全模式**：`--safe`（默认）/`--trusted`。`--safe` 下 `Manifest::active_hooks(trusted=false)` 过滤掉所有 `needs_transform` 的 hook（`onResolve`/`onPlan`/`onBeforeRequest`），插件仍加载但那些 hook **不订阅、不生效**；`--trusted` 才开放 Transform。`--safe` 与 `--trusted` 同用直接 exit 2。
- **9 个 hook 全部接通**（`PluginHooks` 实现 `adl_core::hooks::Hooks`）：`on_resolve`（链式改写 url/userAgent/referer/headers，**在 probe 之前**合入 `opts`，故需特定 UA 的站连探测都过得了）/ `on_plan`（改 concurrency→`clamp_concurrency`、userAgent、referer、headers）/ `on_before_request`（Deny 短路 / Rewrite 追加头，请求级 header 覆盖 client 默认 UA）/ `on_response`（Deny 短路 / Retry{after}）/ `on_complete`（同步，保证进程退出前完成）/ `on_progress`/`on_retry`/`on_preempt`/`on_degrade`（异步 Observe）。同步 hook 在 tokio worker 里用 `tokio::task::block_in_place` 包住阻塞等待。
- **CLI**：`--plugin-dir <dir>`（默认 `exe同级/plugins`）、`--safe`（默认）、`--trusted`。启动时打印每个插件的 id 与生效 hooks 及模式。
- **内置 4 个实用插件**（`E:\ADL\plugins\`，见 `plugins/README.md`）：`ua-fixer`（onResolve 换 Edge UA，可配 `ONLY_HOSTS`）、`auto-concurrency`（onResolve 记域名 + onPlan 按站点调并发，如 github 4 / tencent 1）、`notify-on-complete`（onComplete 发通知，Observe）、`block-html`（onResponse 拦下 text/html 错误页，Guard）。
- **实测（端到端，本地 Range 服务 + 服务器回显 UA/自定义头）**：`--trusted` 加载 4 插件、`ua-fixer` 让探测与下载全走 Edge UA（服务器 `REQ_UA=…edg/131…`）；`--safe` 下 transform 插件 `hooks=[]`、UA 回落到默认 Chrome；`onPlan` 改写实测 `plan.concurrency=16→2`；`onBeforeRequest` 改写实测服务器收到 `REQ_XTEST=from-before-request` 与转发 UA；`block-html` 对 `text/html` 响应 Deny 且**不留残留文件**（0 进度失败会自动删预分配的空文件与 `.adl`）。
- **测试**：adl-core **66** + adl-plugin **13** 全绿；exe **≈3.02 MB**（含 QuickJS，仍在 5 MB 预算内；若要压回 3 MB 以下可考虑 M6 的 wasmi）。

**M4 实际交付（CLI 完整，可发布 v0.1）**（`crates/adl-app/src/{config,history,main}.rs`）：
- **配置文件（TOML）**：`config.rs`。路径优先级：exe 同级 `config.toml`（便携）→ `%LOCALAPPDATA%\ADL\config.toml`（Windows）/`$HOME/.local/share/adl/config.toml`。字段 `dir/connections/chunk_size/limit/user_agent/http1/proxy/mode/plugin_dir/history_enabled`，全部有默认值（`#[serde(default)]`）。**读取时剥掉 UTF-8 BOM**（防记事本/PowerShell 写出 BOM 导致解析失败）；解析失败只警告并回落默认，不让坏配置挡住下载。命令行显式参数永远覆盖配置同名项。`adl config --init` 生成带注释的模板。
- **下载历史（JSON）**：`history.rs`，`%LOCALAPPDATA%\ADL\history.json`，原子写（`tmp`+`rename`）。`TaskRecord{id,url,path,total,status,error_code,error,started_unix,elapsed_ms,sha256}`，`status ∈ completed|failed`。每次下载（成功或失败）在退出前追加一条，`history_enabled=false` 时不记录。
- **子命令**（`args_conflicts_with_subcommands`，`adl <URL>` 仍可直接下载）：
  * `adl list [-l N]` — 列出最近 N 条（默认 20），含状态/大小/耗时/相对时间/文件。
  * `adl resume <id>` — 按历史记录继续（用记录的 url + 目录 + 文件名重新走 `run_download`，命中 `.adl` 即断点续传）。**已完成且文件仍存在时直接提示"已完成"，不会重复下载。**
  * `adl remove <id> [--files]` — 删记录；`--files` 连带删已下载文件与 `.adl` 进度文件。
  * `adl clean` — 只清"已完成"的记录，失败/保留。
  * `adl config [--init]` — 显示配置路径与内容 / 生成模板。
- **测试**：adl-app **7**（config 3 + history 4）+ adl-core 66 + adl-plugin 13 全绿。实测（`LOCALAPPDATA` 指向临时目录隔离）：`config --init` 生成模板；配置里 `dir` / `connections=4` / `history_enabled=false` 全部生效（下载落到配置目录、实测 4 连接、不写历史）；`list` / `resume` / `remove --files` / `clean` 均按预期工作。

**M5 实际交付（GUI：窗口 + 托盘 + 三个页面）**（新 crate `crates/adl-gui` + `adl-app` 改 lib+bin + `web/` 前端）：
- **前端**：`web/`（Vue SFC + vite）。`npm run build` → `web/dist`（index.html 0.39 KB + CSS 2.6 KB + JS 73 KB）。为离线省内存，`web/node_modules` 用目录联接（junction）指向旧项目已有的 `E:\Aria2-Harness-Dev\client\node_modules`（vue 3.5.44 / vite 8.3.4 / @vitejs/plugin-vue 6.0.10），**不跑 npm install**。
- **服务方式**：不用 `include_dir!` 内嵌（离线缓存没有该 crate，且改 UI 要重编 Rust），改为 `crates/adl-gui/src/static_server.rs` 起 `127.0.0.1:0` 静态服务器托管 `web/dist`（SPA 回退 index.html、`..` 穿越拒绝、`Cache-Control: no-store`）。`find_web_root()` 查找顺序：`ADL_WEB_ROOT` → exe 同级 `web-dist`/`web` → cwd `web/dist`/`web`。
- **窗口/托盘**：`tao 0.37 + wry 0.57 + tray-icon 0.25`。⚠️ `tray-icon` 默认 feature 只含 Linux 后端（`muda-libxdo`/`libappindicator`），会把未缓存的 `libxdo`/gtk 拖进依赖解析导致离线构建失败 → 必须 `default-features = false`（Windows 不需要这些）。
- **IPC**：复用 `window.ipc.postMessage` → Rust channel → 主线程 `handle_ipc` → `window.__ipcResolve/__ipcEmit`；`evaluate_script` **只在主线程事件循环里调**（避免回调里死锁），下载进度经 `EventLoopProxy<UserEvent>` 投递后由主循环 eval。
- **命令**：`ping/get_tasks/get_settings/set_settings/add/pause/remove/open_dir`。`add` 从 `Config` 构造 `DownloadOptions` 并加载插件 hooks；进度 **150ms 节流**；暂停用 `handle.abort()`（进度在 `.adl`，重新添加即续传）。
- **三个页面**：任务列表（进度条/速度/暂停/移除/删除文件）、添加下载、设置（默认目录/并发/限速/代理/插件模式/强制 HTTP1/插件目录）。
- **实测（用 WebView2 远程调试 CDP 驱动真实窗口）**：DOM 挂载 ✓、`window.ipc` 存在 ✓、`get_tasks` → `[]` ✓、`get_settings` → `connections=16/mode=safe` ✓；经 GUI `add` 下载 8 MB 本地文件 → 状态 `completed`、**SHA256 与源文件完全一致**、服务器回显 UA 为 Chrome 浏览器 UA。`adl-gui.exe` ≈ **3.38 MB**（仍在 5 MB 预算内）。
- **开发/运行**：`cd web; npm run build`，然后运行 `adl-gui.exe`（或设 `ADL_WEB_ROOT` 指到 dist）。改 UI 只需重建 dist，不必重编 Rust。
- **省磁盘**：`web/node_modules` 是 junction（不占额外空间，删掉不影响源码）；构建产物可随时删 `web/dist` 与 `target/`（`cargo clean`）再重建。

**M6 实际交付（浏览器接管，未做剪贴板兜底）**（新 `crates/adl-gui/src/api_server.rs` + `browser-extension/`）：
- **本地 API**（`api_server::start(gui, port)`，默认端口 `ADL_API_PORT` 或 17800，只绑 `127.0.0.1`，每连接一线程）：
  - `GET /ping`（探活）、`GET /status`（版本 + 任务快照，免 token）。
  - `GET /auto-token`（下发随机 token；要求空 Origin 或 `chrome-extension://`/`moz-extension://`，否则 403）。
  - `POST /add`、`POST /probe`、`GET /check`（**必须带 `x-adl-token`**，401 拒；Origin 非扩展来源 403）。
  - `POST /add` 直接复用 GUI 的 `add_task`，额外接受 `referer` / `user_agent` / `headers`（对象）/ `cookies`（转成 `Cookie:` 头），使登录站与反盗链站点也能接管。
- **三重 CSRF 防护（缺一即漏洞）**：①只绑 127.0.0.1；②改状态接口必须带启动时生成的随机 token（32 hex，经 `/auto-token` 下发并缓存在扩展 storage）；③校验 Origin（普通网页无法省略 Origin，拿不到 token、调不动）。
- **扩展**（`browser-extension/`，MV3，Edge/Chrome 通用）：`downloads.onCreated` 捕获下载 → `POST /add` → 200 且 `ok:true` 才 `chrome.downloads.cancel()+erase()`；失败/ADL 未运行则**原样放行**不丢链接。右键链接菜单「使用 ADL 下载」（`contextMenus`）。需要登录的站由 `cookies.getAll({url})` 取 Cookie 一并转发。`popup.html`/`options.html` 可开关接管、设端口、测试连接。
- **实测**（`E:\ADL\probe\m6test.ps1`，本地 range-server + 真实 adl-gui.exe 进程）：`/ping` ✓；`/auto-token` 返回 32 字符 token ✓；伪造 `Origin: https://evil.com` → **403** ✓；错误 token → **401** ✓；`/add` 下载 8 MB → `completed`、文件 **8,388,608 B**、SHA 与源一致 ✓；扩展 3 个 JS 通过 `node --check`、manifest 为合法 MV3 ✓。
- **权衡**：不做剪贴板监听（用户明确否决：旧软件试过，随便复制链接就弹窗、难以控制）。
- **限制**：ADL 必须处于运行状态。**现已支持「关闭到托盘」**（见下节），关闭窗口不再退出进程，所以接管期间把窗口关掉也没关系。

**插件 UI 扩展点 实际交付（M6 之后，按用户"插件为大"的要求补上）**
- **目标**：让插件能改 ADL 自己的界面（加页面/按钮/设置项/命令，甚至在信任模式下替换内置页面），且**插件永远拿不到 DOM、不能注入 `<script>`、读不到 cookie**——插件返回的是**声明式 JSON 组件树**，由宿主用白名单渲染器画成真实界面。
- **manifest 新增 `[ui]` 段**（TOML）：`[[ui.pages]]`（`id/title/icon/replaces`，`replaces` 非空=替换内置页 `tasks|add|settings`）、`[[ui.actions]]`（`id/label/place=toolbar|task/icon`）、`[[ui.settings]]`（`key/label/kind=boolean|string|number|select/options/default`）、`[[ui.commands]]`（`id/title`）、`[ui.theme]`（`accent`）。
- **JS API**：`adl.onUiRender(req)` 返回组件树；`adl.onAction(req)` 处理按钮动作；`adl.onCommand(req)` 处理 Ctrl+K 命令。组件白名单：`text/heading/badge/divider/spacer/row/col/button/input/select/toggle/progress/list`。
- **分级（安全模式的基础，沿用"能拒绝的权限比能改写的权限安全一个数量级"）**：`safe` 只暴露页面（只读）与设置项，**不暴露** 动作/命令/替换内置页，设置只读；`trusted` 才暴露动作、命令、替换内置页、可编辑设置。
- **设置存储（分段集中）**：主 `config.toml` 只存每插件 `enabled` 开关（`[plugins.<id>] enabled=true`）；详细设置存各插件自己的 `%LOCALAPPDATA%\ADL\plugin-settings\<id>.json`。
- **代码**：`crates/adl-plugin/src/{manifest.rs(UiDecl/…),ui.rs(collect 聚合),plugin_hooks.rs(ui_snapshot/render/run_action/run_command),runtime.rs(PRELUDE 增 onUiRender/onAction/onCommand)}`；`crates/adl-app/src/config.rs(PluginCfg/plugins/plugin_enabled)`；`crates/adl-gui/src/main.rs(Gui.hooks、build_hooks、load_plugin_settings/save_plugin_setting、IPC 增 ui_snapshot/ui_render/run_action/run_command/plugin_setting_set、set_settings 后重建 hooks)`；前端 `web/src/RenderNode.vue`（递归白名单渲染器）+ `App.vue`（插件页侧栏、动作按钮、插件设置区、Ctrl+K 命令面板、trusted 替换内置页）。
- **示例插件**：`plugins/ui-demo/`（页面 + 工具栏动作 + 两个设置项 + 一个命令）。
- **实测**（CDP 驱动真实 WebView2）：`ui_snapshot` 返回 trusted/pages/actions/commands/settings；`ui_render` 返回组件树并在真实 DOM 渲染出 `示例插件页面 · demo`；`run_action`/`run_command` 返回插件消息；`plugin_setting_set` 写入 `plugin-settings/ui-demo.json` 并即时回显；`safe` 模式下 `trusted=false`、`actions=[]`、`commands=[]`、`settings[].editable=false`（页面仍在）；侧栏出现"插件页面"分组、设置页出现"插件设置"区（2 项）、Ctrl+K 命令面板可弹出（1 项）。`cargo test`：adl-app 7 + adl-core 66 + adl-plugin 13 全绿。

**桌面集成补强 实际交付（M6 之后）：单实例 / 关闭到托盘 / 休眠唤醒 / WebView2 降级**
- **新增 `crates/adl-gui/src/platform.rs`**（Win32 胶水，全用 `windows-sys 0.61.2`）：
  - **单实例**：命名互斥量 `Global\ADL_SingleInstance_v1`（`CreateMutexW` + `GetLastError()==ERROR_ALREADY_EXISTS`）；第二个实例通过命名事件 `Global\ADL_Wakeup_v1`（`OpenEventW` + `SetEvent`）唤醒第一个实例后退出。第一个实例起后台线程 `WaitForSingleObject` 等事件 → `UserEvent::Show`。创建互斥量失败（受限令牌）时**放行启动**，不挡用户。
  - **休眠/唤醒**：`PowerRegisterSuspendResumeNotification` + `DEVICE_NOTIFY_CALLBACK`（回调方式，**不用**需要窗口消息泵的 `RegisterSuspendResumeNotification`），回调里把 `PBT_APMSUSPEND(0x0004)` / `PBT_APMRESUMESUSPEND(0x0007)` / `PBT_APMRESUMEAUTOMATIC(0x0012)` 转成 `UserEvent::Suspend`/`Resume`。休眠时把所有进行中任务 `handle.abort()` 并置 `paused`（进度已在 `.adl`）。**唤醒后不自动续传**（用户要求：自动恢复时服务器可能已不发数据/链接失效，须手动点）。
  - **WebView2 检测**：先查 `C:\Program Files (x86)\Microsoft\EdgeWebView\Application\*\msedgewebview2.exe`（及 64 位目录），再查注册表三个视图（HKLM WOW6432Node / HKLM / HKCU 的 `EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}`）。
- **关闭到托盘（销毁/重建，避免白屏）**：`WindowEvent::CloseRequested` 不再 Exit，而是 `webview.take(); window.take();`（**先 drop webview 再 drop window**）——tao 的 `Window::drop` 只发 `Destroyed`，事件循环与 tokio 全存活；托盘「显示主界面」或第二个实例唤醒时用 `make_window(target,...)` **重新创建**窗口与 WebView（`EventLoopWindowTarget` 允许在运行中建窗）。因为前端走同一个本地静态服务器 URL，重建后状态由 `get_tasks`/`ui_snapshot` 拉回。
- **WebView2 缺失 → 浏览器模式（完整功能降级）**：检测不到 WebView2 时**不建窗口**，改为 `cmd /C start "" <url>` 用默认浏览器打开同一个本地 URL；前端 `web/src/ipc.js` 自动探测 `window.ipc`，没有就用 `fetch('POST /ipc')` 走**同一个 `dispatch_ipc` 后端**（静态服务器新增 `POST /ipc`，读 Content-Length 收 body，返回 `{id,payload}`），因此任务列表/添加/设置/插件 UI **全部照常工作**，只是界面在浏览器标签页里。`ADL_FORCE_BROWSER=1` 可强制走浏览器模式（测试用），`ADL_NO_OPEN_BROWSER=1` 跳过自动拉起浏览器。
- **实测**：单实例 ✓（第二进程打印「ADL 已在运行，已唤醒现有窗口。」并退出 0）；关闭到托盘 ✓（`WM_CLOSE` 后进程存活、CDP target 消失；再起第二实例 → target 重新出现、窗口重建）；浏览器模式 ✓（`POST /ipc` 的 `get_settings`/`ping`/`ui_snapshot` 全部正确、`GET /` 返回 index.html）；休眠/唤醒注册成功（运行日志打印「已注册系统休眠/唤醒通知」）。`cargo build --release` 无警告；exe ≈3.5 MB。

**M4 之后就可以开源。** UI 和插件生态是后续加分项。

---

## 9. 已验证的技术假设（全部实测通过）

| # | 假设 | 结论 | 证据 |
|---|---|---|---|
| 1 | QuickJS 能离线构建 | ✅ | rquickjs-sys 0.14.0 vendored 了完整 `quickjs.c`（2,146,468 B） |
| 2 | QuickJS 死循环能被中断 | ✅ | 301ms 中断，`Exception generated by QuickJS` |
| 3 | 越权调用被拒 | ✅ | 返回 `{"ok":false,"error":"权限不足"}` |
| 4 | tao + wry + tray-icon 共存 | ✅ | 托盘菜单点击 → `EventLoopProxy` 正常 |
| 5 | IPC 双向通道 | ✅ | 4 项测试全过（含错误码传播、主动 push） |
| 6 | `evaluate_script` 在回调里死锁 | ✅ | 必须 `proxy.send_event` 转事件循环 |
| 7 | Range 语义（206/416/精确字节） | ✅ | 4 段各 2,097,152 字节，合计 8,388,608 与源文件一致 |
| 8 | 全链路单 exe | ✅ | 托盘 + 窗口 + WebView + QuickJS + tokio + reqwest 同时跑通 |
| 9 | 体积 ≤ 3 MB | ✅ | CLI 2.06 MB；GUI 3.08 MB − vite 省的 103.6 KB ≈ **2.98 MB** |
| 10 | 零 CRT 依赖 | ✅ | 导入表 8–20 个系统 DLL，无 vcruntime / msvcrt / api-ms-win-crt |
| 11 | Vue SFC + vite 可构建 | ✅ | 只引 vue → 64,520 B JS + 278 B CSS + 290 B HTML |
| 12 | vite tree-shaking 有效 | ✅ | 零构建 166.6 KB → vite 63.0 KB，省 103.6 KB |
| 13 | **TLS 只有 platform-verifier 可用** | ✅ | webpki-roots → `UnknownIssuer`（缺 `CN=YR2`）；native-certs → `os error 5`，0 张证书；platform-verifier → `200 OK` |
| 14 | 续传字节精确 | ✅ | 两段 8 MiB 拼接 vs 整段 16 MiB：SHA256 均为 `13fb9acbb51070bca8f47e3f4e223821` |
| 15 | 中断后重连 Range 一致 | ✅ | 收到 1,064,589 B 后 drop，重连同 Range 拿到的 8,388,608 B 与前次完全一致 |
| 16 | h2 多流优于 h1.1 连接池 | ✅ | 5.44 MB/s vs 4.47 MB/s（**+22%**）→ `http2` feature 不能砍 |
| 17 | 每分片独立连接优于共享 | ✅ | 5.78 MB/s vs 5.44 MB/s → 多分片下载用 N 条 TCP，不靠 h2 多流 |
| 18 | 并发段数收益饱和 | ✅ | 1/2/4/8/16 段 ≈ 4.0–4.4 MB/s（波动）→ 期望上限默认 **16**（范围 1–64），按服务器实际放行量自适应 |
| 19 | debug 增量构建够快 | ✅ | 2.7 秒（release 增量 24.6 秒，全量 213 秒） |
| 20 | M1 引擎端到端可用 | ✅ | 48 单元测试全绿；本地 256 MB 下载 2.56 s / SHA256 一致；tuna 3.3 GB ISO 续传 6.3 MB/s；exe 2.10 MB |
| 21 | `If-Range` 会让服务器慢 7~9 倍 | ✅ | tuna 4.31→0.50 MB/s，ustc 4.40→0.50 MB/s（10 MB 封闭 Range）→ 改用"206 后比 ETag" |
| 22 | `trunc` 预分配在 NTFS 上真实占盘 | ✅ | `fsutil sparse queryflag` = NOT sparse；`compact /q` 报 3,303,444,480 bytes stored = 文件长度 |

探针代码在 `E:\ADL\probe\`（`qjs` / `trio` / `ipc` / `all` / `full` / `cli` / `tls` / `m1` / `h2` / `conn` / `conc` / `vue-vite-min` / `vue-zero-build`）。

---

## 10. 风险清单：难在哪、会出什么问题

按"出问题的概率 × 后果严重度"排序。

### 10.1 🔴 最高危：分片调度器写错 → 文件静默损坏

**为什么危险**：写坏的文件不会报错。用户下完一个 4 GB 的 ISO，校验和不对，但下载器显示"成功"。

**具体的坑**（上一版全部踩过）：
- 抢占时直接回 `Missing` 而不等 `Stopped` → 新旧两个 worker 交叉写同一区间
- 事件不带 `token` → 被抢占前发出的 `Progress` 事件污染新 worker 的进度
- 位图与控制文件的 `piece_length` 不一致 → 1 bit 对应错的字节区间
- 206 响应的 `Content-Range` 起点没校验 → 服务器返回错区间，照样写进去

**缓解**：
1. 单写者模型（§3.4），并发点从 N 降到 1
2. 抢占两阶段 + token 校验
3. 位图精度绑定 `piece_length`，不匹配拒绝续传
4. **M2 结束前必须做"下载 4 GB 文件 + 中途杀进程 5 次 + 续传 + SHA256 校验"的测试**
5. 可选 `--verify-sha256`：给一个期望值，下完自动比对

**这是唯一能让项目"看起来做完了但根本不能用"的风险。**

### 10.2 🟠 高危：同步 hook 卡住整个下载

**为什么会出问题**：`onBeforeRequest` 在每个分片请求前都跑。8 个并发分片，插件每次卡 500ms，下载速度直接掉一半。如果插件死循环而 `set_interrupt_handler` 没兜住（比如阻塞在 host 调用里），整个下载停摆。

**缓解**：
- 每个 hook 独立超时（3s / 1s），超时当作 Deny
- `onProgress` 走异步丢弃队列，**永不同步等待**
- 连续 3 次失败熔断，把插件禁用
- **M3 必须测**：插件里写 `while(true){}`，确认下载还能继续（只是这个 hook 被跳过）

### 10.3 🟠 高危：插件线程泄漏

**为什么会出问题**：`Runtime` 是 `!Send`，卸载要 `drop` + `join`。如果 `join` 卡住（插件在死循环里，interrupt handler 又没生效），UI 线程就僵住。热重载频繁改文件时最容易触发。

**缓解**：
- `join` 带 2s 超时，超时就 detach（线程泄漏总比 UI 卡死好）
- 热重载用 `new-before-swap`：新实例建好才换，失败则旧的继续跑
- `notify` 防抖 300ms，避免编辑器保存触发多次重载
- **必须测**：连续保存 20 次，看线程数是否稳定

### 10.4 🟡 中危：构建耦合 —— `cargo build` 不再等于"全部"

**为什么是问题**：`include_dir!` 要求 `web/dist/` 先存在。全新克隆的人只跑 `cargo build` 会失败；没有 Node 的人完全改不了前端。

**缓解**（三条护栏，§2.3）：`dist/` 提交进 git（65 KB）+ `build.rs` 缺文件时嵌入提示页而不是报错 + IPC 契约与框架无关（可逆）。

**次要代价**：两套工具链要同时活着（Node v24 已装，但 vite 8 将来可能要求 Node 26）。这是**唯一一条真正会随时间腐烂**的风险，缓解办法是钉死 `package-lock.json` 并把 `dist/` 一起提交。

### 10.5 🟡 中危：托盘 + 窗口销毁重建的坑

**上一版实测踩过的**：
- `set_visible(false)` 隐藏 → 唤回白屏（WebView2 合成器被挂起）
- `Arc<Mutex<Option<Window>>>` 装不下（`!Send`）
- 每次重建窗口都新绑端口 → 端口和线程泄漏
- 新建窗口可见后才加载完 → 白闪

**缓解**：§2.6 的方案（关闭即销毁、`OnceLock` 缓存 URL、`with_visible(false)` + `PageLoaded` + 1.2s 兜底）。

### 10.6 🟢 已解决：体积 3.08 MB 超 80 KB

**结论：vite 的 tree-shaking 已经解决了，不需要换 hyper，也不需要砍 http2。**

- 前端从零构建的 166.6 KB 降到 63.0 KB，省 **103.6 KB**
- GUI 版 3.08 MB − 103.6 KB ≈ **2.98 MB**，回到 3 MB 以内
- `http2` feature **必须保留**：实测 h2 多流 5.44 MB/s vs h1.1 连接池 4.47 MB/s（**+22%**）

剩下的可选项只有一个，且只在真的还差几十 KB 时才值得考虑：换 hyper 手搓替代 reqwest（约 −0.6 MB，但工作量 +3~5 天，要自己写连接池/重定向/TLS 配置）。**不建议做。**

### 10.7 🟢 低危但必须做：Windows 路径与文件系统边界

`guard_path` 5 层校验（上一版验证过）：
1. 空 / NUL / UNC / 设备命名空间
2. `..` 逐分量归一化
3. 分量含 `:` 判 ADS；基名大写比对 `CON/PRN/AUX/NUL/COM1-9/LPT1-9`
4. 与 `download_root` 做**分量前缀比对**
5. 对已存在最深祖先 `canonicalize` 后二次比对（`\\?\` 前缀要先剥）

### 10.8 🟢 低危：休眠 / 网络切换 / 移动硬盘拔出

| 场景 | 处理 |
|---|---|
| 休眠 | `PowerRegisterSuspendResumeNotification`；`PBT_APMSUSPEND` → 快照暂停列表 → 存会话 → `forcePauseAll`（**顺序不可换**） |
| 唤醒 | 恢复网络后 `unpauseAll`，但**只恢复休眠前在跑的任务**（别把用户手动暂停的也恢复） |
| 网络切换 | 只在 `ConnectivityLevel == InternetAccess` 时通知，且**不自动恢复**用户手动暂停的任务 |
| 移动硬盘拔出 | 判 `ERROR_DEVICE_NOT_CONNECTED` 等 → 报错，**不做自动重试**（设备不在，重试只会无界等待） |
| 文件被占用 | `ERROR_SHARING_VIOLATION` → 重试 3 次 × 200ms |

### 10.9 🟢 低危：单实例与唤醒

命名自动重置事件兼任单实例锁 + 唤醒：

```
CreateEventW(NULL, FALSE, FALSE, "Global\\ADL_Wakeup_v1")
if GetLastError() == ERROR_ALREADY_EXISTS(183) {
    AllowSetForegroundWindow(ASFW_ANY);   // 必须先于 SetEvent
    SetEvent(handle);
    exit(0);
}
```

> 创建失败（受限令牌）时**放行启动** —— 宁可多开一个，也不要因为拿不到全局命名对象就完全跑不起来。

### 10.10 不会出问题的地方（可以放心）

- **tao + wry + tray-icon 共存** —— 已实测（§9 #4）
- **QuickJS 离线构建** —— 已实测，vendored C 源码
- **IPC 双向通道** —— 已实测，协议直接复用上一版
- **Range 语义** —— 已实测，206/416/精确字节全对
- **零 CRT 依赖** —— 已实测，导入表干净
- **crt-static 在残缺 Windows 上跑** —— 已实测，这是上一版最大的兼容性收益

---

## 11. 未决问题

1. ~~**默认并发数**~~（已定，见 §M2.1）：期望上限默认 **16**（范围 1–64，可 `-x` 调）；引擎**自适应**——服务器只放行一部分时按实际放行数跑，稳定后慢慢试探 +1（9→10…），失败则退并指数拉长试探间隔，避免触发反爬。
2. **配置格式**：TOML（可读、注释友好）vs JSON（前端直接吃）。倾向 TOML 存储 + API 返回 JSON。
3. **插件目录约定**：`%APPDATA%\ADL\plugins\<id>\`。便携模式则用 exe 同级 `data\plugins\`。
4. **自动更新**：需要签名验证，工作量不小。第一版手动更新。
5. **WASM 后端要不要做**：M7 看有没有真实需求（比如想用 Rust 写高性能插件）。

> 原先第 6 条"`unsafe-eval` 还是 `h()` render"已随零构建方案一起作废 —— Vue SFC 由 vite 在构建期编译成 render 函数，运行时不需要 `eval`，CSP 可以是严格的 `script-src 'self'`。

---

## 12. 环境（实测）

- `rustc 1.99.0 (b940084d3 2026-09-28)`，host `x86_64-pc-windows-msvc`，内置 LLVM 23.1.1
- MSVC：`D:\Microsoft Visual Studio\18\Community\VC\Tools\MSVC\14.44.35207\bin\HostX64\x64\cl.exe`（另有 14.51.36231，**它触发 D8050，见 §7.2**）
- Windows SDK：`D:\Windows Kits\10`
- clang / lld-link：`D:\LLVM\bin\`（**QuickJS 不能用 clang 编译，必须 MSVC cl**）
- Node：`C:\nodejs\node.exe` v24.15.0，npm 11.12.1
- WebView2 运行时：`157.0.4341.60`（已装）
- 网络（2026-11-20 实测）：crates.io / `registry.npmjs.org` / `registry.npmmirror.com` / 清华 tuna **全部可达**
- 磁盘：Rust `target/` 单目录 673–694 MB（release），`cargo clean` 后全量重建 213 秒 → **定期清 target 即可，不必为磁盘改架构**

---

## 13. 原生 UI（egui / eframe）—— 彻底摆脱 WebView2

### 13.1 为什么换
M5 的界面是 tao + wry + WebView2 + Vue。WebView2 缺失或"残缺版 Windows"时只能降级到"用浏览器打开本地页面"，用户明确觉得"在网页里显示很怪"。于是改为**纯 Rust 原生 UI**：`eframe`（`egui` 立即模式 GUI），**同时编入 glow(OpenGL) 与 wgpu 两套渲染后端**，运行时可选。**不再依赖 WebView2、不再有 node/vite 构建链**，产物是单个 exe，跨 Windows / Linux / macOS（含 Apple Silicon）。

### 13.2 选型
- **egui / eframe**（MIT）：纯 Rust、单 exe、跨平台。
- 否掉 Slint：GPLv3 会传染，与项目 MIT 冲突。
- 否掉自绘 Win32：只支持 Windows，工作量大，且不支持 Linux/macOS。

### 13.3 关键 API（eframe 0.37，与旧版差异大，实测踩过）
- `trait App` 的入口是 **`fn ui(&mut self, ui:&mut egui::Ui, frame:&mut eframe::Frame)`**，不是 `update(&mut self, ctx, frame)`；可选 `fn logic(&mut self, ctx:&egui::Context, frame)`。
- 面板 `CentralPanel::default().show(ui, |ui| …)`、`SidePanel::left(id).show(ui, …)` **接收 `&mut Ui`，不是 `&Context`**。
- 样式：`ctx.style_of(egui::Theme::Light)` / `ctx.set_style_of(egui::Theme::Light, style)`（没有 `style()`/`set_style()`）。
- 窗口控制：`ctx.send_viewport_cmd(ViewportCommand::{Visible(bool), Minimized(bool), Focus, CancelClose, Close, …})`。
- `NativeOptions{ viewport: ViewportBuilder::default().with_inner_size([w,h]).with_min_inner_size([..]).with_title(..), .. }`；`run_native(name, opts, Box::new(|cc| Ok(Box::new(App::new(cc,…)))))`。
- 中文字体：默认字体不含 CJK，必须 `fonts.font_data.insert("cjk", FontData::from_owned(读 ttf))` 并插到 `Proportional` 首位；按平台依次找 `simhei.ttf`/`Deng.ttf`/`msyh.ttc`（Win）、Noto CJK（Linux）、PingFang/Hiragino（macOS）。

### 13.4 双渲染后端：默认 glow，可选 wgpu(Vulkan/DX12/Metal)

`eframe` 同时编入两套后端：`eframe = { version="0.37", default-features=false, features=["clipboard","glow","wgpu","default_fonts","links"] }`，运行时用环境变量 `ADL_RENDERER` 选择：

> 🔴 **`clipboard` 必须手动写进 features**。`eframe` 的 default 里有 `clipboard`，
> 一旦写 `default-features = false`，整组默认 feature 全部关掉 —— 包括剪贴板。
> 症状极其隐蔽：Ctrl+V 粘不进去、Ctrl+C 拷不出来，界面**没有任何报错**，
> 只是"按了没反应"（用户 m14849 报的"下载链接复制不上去"就是这个）。
> 打开后构建日志里会多出 `Compiling arboard v3.x`，这是最可靠的确认方式。
> 同一坑还适用于 `links`（点链接打开浏览器）。

| `ADL_RENDERER` | 后端 | 说明 |
|---|---|---|
| （未设）/ `glow` | glow(OpenGL) | **默认**，兼容性最好：虚拟机 / 远程桌面 / 老核显 / 无独显都能开 |
| `wgpu` | wgpu | 自动挑 Vulkan/DX12/Metal 中可用的一个 |
| `vulkan` | wgpu + 强制 `WGPU_BACKEND=vulkan` | 想强制走 Vulkan 时用 |

- **为什么默认 glow**：实测本机（无独显的远程会话）下 wgpu 曾出现"窗口能创建、API 能连，但约 5 秒后进程静默退出、无任何 stderr"（surface 丢失）。glow 在任何环境都能开，所以默认它兜底；想要 Vulkan/DX12 的用户可显式 `ADL_RENDERER=wgpu`。
- 实测：`glow` 稳定、窗口标题 `ADL 下载器`、`/ping` 正常；`wgpu` 在能拿到 DX12 适配器的会话里也能正常工作；`vulkan` 在本机**没有可用 Vulkan 驱动**，会拿不到适配器（此时退回 `ADL_RENDERER=wgpu` 或默认 glow 即可）。
- 体积：双后端比单 glow 大约 +3 MB（未 strip）。用户明确"体积不在意，解压后 <1 GB 即可"，双后端（~13 MB 未 strip）完全满足。
- 下载器 UI 用 GL 还是 Vulkan 性能无区别；Vulkan 的价值主要在特定系统/驱动上，代价是兼容面更窄，所以留成可选而非默认。

### 13.5 构建与体积
- `eframe` 首次需联网拉取（~200 crates，含 glutin/glow/egui_glow/wgpu/naga 等）；**离线下 `--offline` 会因 `accesskit_unix` 依赖的 `async-executor 1.14.0` 被 yank 而解析失败**，必须联网构建。
- 依赖 `muda = { default-features=false }`，否则默认 feature 拉入 Linux 的 `libxdo`，离线/跨平台解析失败。
- 编译开销：wgpu/naga/vello 是重灾区，单次全量 release 构建可达 20~40 分钟；迭代期可用 `CARGO_PROFILE_RELEASE_LTO=false` + `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` 加速（注意 profile 变化会触发全量重建）。fat LTO + 单 CGU 在本机会病理级慢，正式出包再开。
- release（`opt-level="z" + lto="fat" + strip`）体积见 §13.7 实测。
- 🔴 **启动时闪的几个黑框是 conhost，不是 PowerShell**（用户 m15179 问过）。
  crate 顶部没有 `#![windows_subsystem]` 时，PE 头是 **console 子系统**，Windows
  会给进程分配一个控制台窗口 —— 双击、`Start-Process`、甚至从资源管理器启动都会看到。
  修法是加一行（放在文档注释之后、`mod` 之前）：
  ```rust
  #![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
  ```
  这是 **exe 自身的 PE 属性，与打包工具无关**，所以打包之后同样生效。
  用 `cfg_attr(not(debug_assertions))` 而不是无条件加，是为了 debug 构建里还能看到
  `eprintln!` 与 panic 回溯（GUI 崩溃时唯一的线索）。

### 13.6 与后端的衔接
`adl-gui` 只负责"壳"，仍复用 `adl-core`（引擎）、`adl-plugin`（插件 + 声明式 UI）、`adl-app`（config/history）。浏览器接管 API（`api_server`）与 UI 同进程共享 `Arc<Gui>` 状态，功能不变。桌面集成：单实例（命名互斥量 + 命名事件唤醒）、关闭到托盘（`CancelClose` + `Visible(false)`）、托盘菜单（tray-icon + muda，显示主界面/退出）、休眠暂停。

### 13.7 界面骨架：左右式布局（侧边栏 + 顶栏 + 内容区）

按用户要求改成"左右式，顶上也加"（对齐当前 DeepSeek Harness 的形态，但不要左下角角色图）。落地如下：

```text
┌───────────────────────────────────────────────┐
│ 侧边栏(212px) │  顶栏(54px)：页标题 … 退出 / +添加下载 │
│  ADL 下载器   ├───────────────────────────────┤
│  导航         │                               │
│   任务列表 ●  │        内容区（C_BG 浅底）      │
│   添加下载    │        白色卡片 12px 圆角        │
│   设置        │                               │
│  插件页面/…   │                               │
│               │                               │
│  安全模式     │                               │
│  Ctrl+K       │                               │
└───────────────────────────────────────────────┘
```

- **egui 0.37 没有 `SidePanel` / `TopBottomPanel`**，统一成了 `egui::Panel::{left,right,top,bottom}`，且 `show()` 收 `&mut Ui`（不是 `&Context`）。
- **面板调用顺序决定占位**：先 `Panel::left` 再 `Panel::top`，顶栏才只横跨右侧区域；最外层不要先开 `CentralPanel`。
- 顶栏右侧按钮用**自绘**（`ui.interact` + `painter.rect_filled` + `painter.text`），坐标从 `available_rect_before_wrap()` 的右缘往左推。不用 `with_layout(right_to_left)` 或 `Sides`：前者在 `Panel::top` 的内边距里容易被裁，后者行为不稳定（实测右侧按钮会跑到面板外）。
- **emoji 一律不用**：加载的中文字体（simhei）没有 emoji 字形，`📥 ➕ ⚙ 🧩 ⏻` 全渲染成空方块。导航项改为纯文字 + 选中态左侧 3px 青绿竖条。
- **表格必须固定列宽**：`egui::Grid` 会按内容自适应，文件名一长就把整行宽度抢走，其余列被挤成竖排（实测 `test8m (2).bin` 会一个字一行）。改成 `ui.horizontal()` + 每列一个 `allocate_ui_with_layout(vec2(w,26), left_to_right)` 的定宽 `table_cell`；其中"文件"列吃剩余宽度（`w_name = available - 固定列总和 - 16`），并 `Label::truncate()` + 悬停显示完整 URL。
- **左对齐标签**：`ui.add_sized([w,h], Label::new(..).halign(Align::LEFT))` 观感是居中（各标签看起来像右对齐），必须显式用 `allocate_ui_with_layout(.., Layout::left_to_right(Align::Center), ..)` 包一层（`label_cell`）。
- 主题：`C_TEAL #3D8B7A`（强调）、`C_BG #F4F8F8`（内容底）、`C_CARD #FFFFFF`（卡片）、`C_LINE #E4EDEC`（描边）、`C_MUTED #8A9A98`（次要文字）、`C_INK #2A3333`（正文）。

### 13.8 截图验证与 DPI 陷阱（踩过的坑）

验证方式：`EnumWindows` 找出标题以 `ADL` 开头的窗口 → `PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT=2)` 存 PNG。

**🔴 关键陷阱**：PowerShell 进程默认 **DPI-unaware**。在 144 DPI 的屏幕上，`GetWindowRect` 返回**逻辑像素**（1055×737），而 `PrintWindow` 按**物理像素**渲染进传入的 DC —— 结果只截到窗口左上角一块。

这个假象一度让我误判"顶栏右侧的按钮不见了"、"布局坏了"，反复改了三版 topbar 代码。实际是截图脚本的问题：**UI 一直是对的**。

正确做法：`GetDpiForWindow(hwnd)` 拿到 dpi（本机 144），位图尺寸 = `logical * dpi / 96`（→1582×1106），再按这个尺寸建 `Bitmap`。

其它坑：
- `.ps1` **必须是纯 ASCII**：Windows PowerShell 5.1 按 GBK 读脚本，UTF-8 中文注释会被读坏并报一串 `Missing using directive`。
- 不要用 `Get-Content`/`Set-Content` 批量改 Rust 源文件里的中文 —— 会把 UTF-8 字符串写坏成 `\u{3220}` 之类，rustc 报 `unknown start of token`。用编辑工具改。
- 调试辅助：`ADL_TAB=tasks|add|settings` 可让程序直接落到指定页，省去模拟点击。

### 13.9 自研 UI 组件库（`crates/adl-ui`）

手写 egui 到第三页时已经明显低效：每加一行设置要写 `label_cell` + `add_sized` +
`end_row`，每加一列表格要写五遍 `table_cell`。所以把重复样板抽成独立 crate。

**为什么不直接用 `egui_extras`**：`TableBuilder` 自带虚拟化与列宽拖拽，但为列宽
拖拽要拉 `enum-map` 等依赖，而我们要的只是"固定列宽 + 一列吃剩余 + 截断"这种
最朴素的语义。自己的 `table.rs` 149 行、零新增依赖，正好够用。

**三层结构**（合计 854 行）：

| 文件 | 行数 | 职责 |
|---|---|---|
| `theme.rs` | 285 | 全部主题令牌：`Palette`（颜色）/ `Spacing`（间距）/ `Radius`（圆角）/ `TextSize`（字号），外加 `install_and_apply(ctx)` 一次性装好 `Visuals` 与 `TextStyle`。换肤只改这里 |
| `widgets.rs` | 176 | egui 表达力不足、需要反复手写的控件：`cell` / `label_cell` / `nav_item` / `small_button` / `mode_pill` / `badge` / `card` / `section_title` / `hint` / `empty_state`，后来又加了 `switch` / `more_button` / `heatmap` / `stat_card` / `sidebar_toggle` / `hairline` / `rule` |
| `form.rs` | 229 | `Field` 枚举 + `form()`：一个字段一行，自动画"标签格 + 控件 + 说明"；`Field::Text` 还能挂一个后缀按钮（`.action("选择…", "pick_dir")`），`form()` 返回被点的按钮 id |
| `table.rs` | 149 | `Column` / `table()` / `virtual_table()` / `truncated()`：定宽列 + 一列吃剩余 + 视口虚拟化 |

**收益（实测）**：

- `crates/adl-gui/src/main.rs` 从 1857 行降到 **1625 行**（−232 行）
- 胶水调用基本清零：`ui.end_row` 8→0、`Grid::new` 3→1（只在注释里）、
  `add_sized` 5→0、`table_cell` 15→0
- 设置页从 201 行降到约 45 行；任务列表从 176 行降到约 150 行（且列宽逻辑内聚）
- 体积代价：可忽略（exe 10.6 MB，比加组件库前的 12.45 MB 还小——省掉的重复
  代码与常量折叠都有贡献）

**新增一页的标准写法**：

```rust
let mut fields = vec![
    // `.action(按钮文案, 动作 id)` 会给这一行右侧挂一个按钮；
    // `form()` 返回被点按钮的 id，一个表里可以挂多个。
    adl_ui::Field::text("默认下载目录", &mut self.s_dir)
        .hint("留空 = 当前目录")
        .action("选择…", "pick_dir"),
    adl_ui::Field::number("并发数", &mut self.s_conn, 1..=64).note("服务器不给满会自动降"),
    adl_ui::Field::select("插件模式", &mut self.s_mode, &opts),
    adl_ui::Field::checkbox("HTTP/1.1", &mut self.s_http1, "强制使用 HTTP/1.1"),
];
if let Some(hit) = adl_ui::form(ui, "下载", &mut fields) {
    if hit == "pick_dir" { self.pick_rx = Some(start_pick_folder()); }
}
```

```rust
let cols = [
    adl_ui::Column::new("状态", 72.0),
    adl_ui::Column::remainder("文件"),   // 吃掉剩余宽度
    adl_ui::Column::new("进度", 150.0),
];
adl_ui::table(ui, &cols, tasks.len(), |ui, i, w| {
    adl_ui::widgets::cell(ui, w[0], |ui| { ui.label(&tasks[i].status); });
    // ...
});
```

**为什么这和插件 UI 是同一套**：`lib.rs` 的文档注释写明本体 GUI 与插件渲染器
共用这一套，所以插件的声明式组件树画出来与本体的界面是同一个视觉语言，而不是
"插件的东西看着像另一个软件"。

**踩过的坑**：

- `cell()` 里 `set_min_width` **必须**有：`allocate_ui_with_layout` 只给 max_rect，
  水平布局前进时用的是子 Ui 的"已用宽度"，表头文字窄就会各列挤在一起（这就是
  v4 之前六列全挤在左边的根因）。
- `label_cell` 不能用 `ui.add_sized([w,h], Label::new(..).halign(Align::LEFT))`：
  那样观感是居中（看起来像右对齐），必须显式建 `Layout::left_to_right(Align::Center)`。
- 表单的 `Field::Text { value: &'a mut String }` 在 `iter_mut()` 解构后是
  `&mut &mut String`，传给 `TextEdit::singleline` 要解两层（`&mut **value`）。
- 失败原因**不要**塞进"进度"列：150px 装不下，实测被截成"资源不存在（HTTP 4…"。
  改成进度列给短标记"已中断"，完整原因挂到状态列的悬停提示。

### 13.10 无边框窗口 + 极细线 + 渲染器词汇表

三件事一起做：**拆掉原生标题栏、把分隔线换成底色差、把插件渲染器补全**。它们
看起来无关，其实都是同一个原则：**界面里不要有"装饰性的线"，位置靠底色和留白
表达，线只在真的被截断时才出现**。

#### 13.10.1 自绘标题栏

`ViewportBuilder::with_decorations(false)` 之后，**系统连边框拖拽缩放都不提供了**。
winit 的 `WM_NCCALCSIZE` 会把客户区扩到整个非客户区（`event_loop.rs:1162`），
`to_window_styles()` 虽然仍设 `WS_CAPTION | WS_BORDER`，但 `adjust_rect()` 在
非 decorations 时把 `WS_CAPTION | WS_SIZEBOX` 清掉（`window_state.rs:435`）。
所以两件事必须自己补：

| 交互 | 实现 |
|---|---|
| 拖动窗口 | `Sense::click_and_drag()` 的不可见热区 + `drag_started()` → `ViewportCommand::StartDrag` |
| 双击最大化 | `drag.double_clicked()` → 翻转 `maximized` → `ViewportCommand::Maximized(b)` |
| 八向缩放 | `resize_borders()` 铺 8 个 5px 热区（`Sense::drag()`），hover 时换光标，`drag_started()` → `ViewportCommand::BeginResize(Dir)` |
| 最小化/最大化/关闭 | `adl_ui::window_button()` 三个自绘按钮 |

**图标必须手画，不能用字体符号**：中文字体（simhei）没有 `✕ ▢ ─` 这些字形，
渲染出来是空方块（`—` 能显示纯属意外，换个字体就没了）。`window_button` 里
全部用 `painter.line_segment` / `rect_stroke` 画，半边长 4.5px、`Stroke::new(1.2, fg)`。

**最大化状态要从系统同步回来**：`ui.ctx().input(|i| i.viewport().maximized)` 每帧
读一次写进 `self.maximized`，否则用户拖窗口到屏幕顶部触发系统贴边最大化后，
我们的按钮还显示"最大化"图标。

#### 13.10.2 分隔线 → 底色差

原来有三层都是白底 + `show_separator_line(true)`，于是出现两条明显的 1px 竖/横线
（用户截图里最刺眼的就是这个）。改法：

- `Panel::left` / `Panel::top` 全部 `show_separator_line(false)`
- 侧边栏、顶栏、标题栏**同色**（都是 `palette.card` 白）—— 它们本来就是一整块
  "外壳"，没有任何理由分开
- 内容区 `palette.bg`(#F4F8F8) —— 白外壳浮在浅灰底上，边界自然出现，不需要画线
- 新增 `palette.hair`(#EEF3F2)，比 `line`(#E4EDEC) 更淡；`hairline()` 画
  `Stroke::new(0.6, hair)`，**只在表头下沿**这一处保留
- `table()` 每行之间的 `ui.separator()` **全删**：行高 30px + 留白已经足够区分，
  每行一条线在浅底上像一道道沟
- `card_frame()` 描边从 `line` 降到 `hair`：卡片靠白底 + 圆角 + 极淡描边浮起来

#### 13.10.3 渲染器词汇表（29 个 type）

`render_node` 从 9 个 type 扩到 23 个，再到 29 个，且**宿主只用 `adl_ui` 的令牌与
控件**，观感与本体界面完全一致：

`text` / `label` / `heading` / `badge` / `status` / `divider` / `spacer` / `row` /
`col` / `card` / `grid` / `stat` / `kv` / `table` / `list` / `link` / `code` /
`timestamp` / `button` / `input` / `select` / `toggle` / `progress` /
`alert` / `collapse` / `scroll` / `steps` / `spinner` / `copy`

三条设计约束：

1. **`tone` 只用语义名**（`accent`/`warn`/`danger`/`muted`，别名 `primary`/`ok`/
   `completed`/`paused`/`error`/`failed`），**不允许插件传 RGB** —— 否则换主题时
   插件里那些硬编码颜色会变成一块块突兀的补丁。
2. **未知 type 画成 `[xxx]` 占位，绝不 panic** —— 新插件用新组件跑在旧宿主上时，
   只是少显示一点东西，不会整页崩。
3. **`input` 只读** —— 插件不能抢焦点，否则用户在插件页打字时按键会被吃掉。

**`grid` 必须用 `ui.horizontal_top`**：用 `ui.horizontal` 时各行是独立布局，
某一行卡片高一点就会把后面的行往下推，三张 stat 卡片会呈现"阶梯错开"。实测
第一版就是这个样子，改 `horizontal_top` 后立刻对齐。

#### 13.10.4 第二轮扩充：补"信息密度"类组件

第一批 23 个 type 覆盖了"展示数据"和"绑定设置"，但插件想写**日志面板、
多步流程、错误提示**时缺零件 —— 只能用 `code` 一行行堆，页面立刻失去层次。
补的 6 个都是"把已有信息重新组织"而不是新能力：

| type | 解决的问题 | 关键实现 |
|---|---|---|
| `alert` | 一段话的提示没法用 `badge` 承载 | `Frame::new().fill(底色).corner_radius(8).inner_margin(symmetric(14,9))`，底色按 `tone` 取 `err_bg`/`warn_bg`/`accent_soft`；左侧色条在 `Frame` **之外**用 `painter().rect_filled` 画，否则会和内容抢布局 |
| `collapse` | 长页面的次要信息占满首屏 | `CollapsingHeader::new(...).default_open(open).show_background(false).id_salt(format!("{plugin}.collapse.{title}"))` —— **`id_salt` 必须带插件名**，否则两个插件同名的折叠面板会互相串状态 |
| `scroll` | 插件塞长列表把整页顶出屏幕 | `ScrollArea::vertical().max_height(h).auto_shrink([false,false])`，可选 `id_salt` |
| `steps` | 下载流程这类"第几步"没法表达 | 手画：`circle_filled` 圆点 + `Align2::CENTER_CENTER` 序号 + `hline` 连接线；`i < current` 实心 accent，`i == current` 用 `tone`，`i > current` 用 `hair` 底 + `muted` 字 |
| `spinner` | 插件等异步结果时页面像卡死 | `egui::Spinner::new().size(s).color(pal().accent)` |
| `copy` | 哈希/路径只能靠用户手选 | `ui.ctx().copy_text(v.clone())` —— **剪贴板 API 只在 `Context` 上**，`Ui` 没有；插件本身拿不到剪贴板，必须由宿主代劳 |

顺带修掉一个旧 bug：**`table` 单元格的 `tone` 以前被解析后丢弃**（只取 `value`），
现在单元格可写 `{value, tone}` 真的上色了 —— 插件表格里"已完成/失败"那一列
终于和本体任务列表一样有颜色。

`copy` 的 `label` 为空时按钮文案是「复制」，非空则当按钮文字用；值本身用
`.monospace().small().color(muted)` 展示，方便核对哈希。

### 13.11 外壳重构：顶栏并入主区、添加下载弹窗化、主页与关闭询问

这一版把窗口"外壳"整个重排了，起因是用户看截图提的九条意见。记在这里
是因为其中几条踩坑与取舍并不显然。

#### 13.11.1 顶栏不再是独立 Panel

以前是三层横条叠着：`Panel::top(标题栏)` → `Panel::left(侧栏)` →
`Panel::top(顶栏白底)` → `CentralPanel(内容浅底)`。问题是三个 Panel 各自
有底色，接缝处出现横向白/灰分界带，看起来像三张纸拼起来。

现在：

```
Panel::top(标题栏, 白底)
Panel::left(侧栏, 白底)
CentralPanel(shell_frame: 浅底 + 左上圆角)
  ├── topbar(ui)     ← 透明，chips 那一行
  └── ScrollArea(内容)
```

`topbar_frame()` 改成**完全透明**（`Frame::new().inner_margin(symmetric(0,6))`），
让 `shell_frame` 的浅底透上来 —— 这样"顶栏 + 内容区"是同一块底，只有 chips
与卡片的浮起感来分层，不再有线。

**分区靠底色差，不靠线**（用户 m05639："分隔线太明显了…使用不同颜色的窗口
代表分隔线（一些要截断的地方可以使用特别细的）"）。于是：

- 表格里每行后面的 `ui.separator()` 全部删除，行间只靠 `row_h` 留白；
- 唯一的横线留在**表头下方**，用 `widgets::hairline`（`Stroke::new(0.6, palette.hair)`，
  `hair = #EEF3F2`，几乎和底色同色）—— 它只负责"这里开始是数据"，
  不是装饰；
- 页面标题与内容之间用 `widgets::rule`（`Stroke::new(0.8, Color32::from_black_alpha(22))`，
  比 `hairline` 略深一点的**浅黑线**，用户要求"浅一点的黑线"）；
- 其余分组全部靠 `card` 白底浮在 `bg` 浅底上，卡片本身没有描边。

`rule` 与 `hairline` 都是 `allocate_exact_size(vec2(w, 1.0), Sense::hover())` +
只画 `rect.center().y` 那一根 —— 分配 1px 高再画中间，在 2x DPI 下才不会变成
2px 粗线。

#### 13.11.2 左上角圆角与 eframe 的清屏色（踩坑）

`shell_frame()` 只切 `nw` 一个角（`CornerRadius{nw: card+4, ne:0, sw:0, se:0}`）；
另外三个角贴窗口边缘，切了会露白边。

**圆角外侧露出来的颜色是 eframe 的 `clear_color`，不是任何 Panel 的底色。**
eframe 默认给 `rgba(12,12,12,180)`（半透明深色），在浅色主题下那块圆角缺口
会变成一个**黑三角**。实测第一版就是这个样子。修法：

```rust
fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
    let c = pal().card;   // 与侧栏/标题栏同色
    [c.r() as f32/255.0, c.g() as f32/255.0, c.b() as f32/255.0, 1.0]
}
```

#### 13.11.3 侧栏：仿 DSH 的信息层级

- 最左上角是**折叠键**，与窗口三键同一条横条（`Panel::top` 里先画折叠键，
  再画右侧三个 `window_button`），不再让侧栏顶部单独占一行。
- 侧栏内部顺序：品牌行（只有 `ADL` 三个字，青绿 19px）→ **`+ 新建下载`** →
  主页 / 任务列表 / 插件 / 终端 → 插件页面（`hairline` 分隔后紧接，**不再有
  "插件页面"小字分组标题**）→ 底部 `Layout::bottom_up`（模式胶囊 / **消息** / **设置**）。
- **「消息」移到「设置」正上方**（用户 m11341）。`bottom_up` 里后 `add` 的在上，
  所以代码顺序是 `设置` 先、`消息` 后，视觉上才对。
- **底部的 `Ctrl+K 终端` 提示删了**（用户 m11341）。快捷键本身还在，只是不再占一行；
  侧栏底部本来就很挤，提示和模式胶囊叠在一起会压到窗口边。
- **品牌不再用方块图标**。第一版是"`A` 方块 + ADL / 下载器"两行，用户要求
  "直接写 ADL 就行了" —— 手画的方块字母和字体渲染的正文放一起永远对不齐，
  而且侧栏本来就是自己画的，不需要 logo 撑门面。
- **收起态 = 整个侧栏不渲染**（用户："侧栏收起后直接完全隐藏，不要窄轨"）。
  早先那套"56px 窄轨 + 首字当图标"的方案连同 `Spacing::sidebar_w_collapsed`
  令牌一起删除（中文字体没有图标字形，用单字当图标本来就只是妥协）。
  收起时**品牌字跟着一起消失**（用户："收起之后这个 adl 可以不用显示"），
  `titlebar()` 不再补画。
- **收起/展开有动画**（用户："这个收起/展开侧边栏没动画"）：`Panel::left` 一直存在，
  只把 `exact_size` 从 `sidebar_w` 动画到 0（`const SIDEBAR_SECS: f32 = 0.22`，
  `ctx.animate_value_with_time`，`|w - target| < 0.5` 时吸附）。`w <= 0.5` 就整块不渲染。
  ⚠️ 面板内部必须 `ui.set_clip_rect(ui.max_rect())` + 固定排版宽度，否则窄到一半时
  文字会换行、按钮被压扁。
  🔴 **排版宽度要用 `sidebar_w() - SIDEBAR_PAD * 2.0`**（`const SIDEBAR_PAD: f32 = 12.0`，
  与 `sidebar_frame()` 的 `Margin::symmetric(12, 14)` 对应）。写 `ui.set_width(sidebar_w())`
  会让内容比可用宽度宽 24px，**导航项右侧圆角正好落在裁剪矩形之外被切平** ——
  这就是用户报的"圆角给截断了"，靠 `map.ps1` 逐像素转 ASCII 才定位到。
- **折叠键图标固定成同一个**：`sidebar_toggle(ui, rect, _will_expand)` 永远画
  **带竖向分隔线的圆角矩形**。第一版按"点了会变成什么"画了两种图标（展开时方框+竖线、
  收起时汉堡），用户的反馈是收起后"图像变不一样了"，看着像换了颗按钮。
  参数保留 `_will_expand` 只为签名稳定，实际不再影响画法。
  收起的动作反馈交给**侧栏本身的宽度动画**（0.22s），不再靠图标变化提示。
- 侧栏不再有"添加下载"导航项 —— 添加改成了弹窗，入口是 `+ 新建下载`。
- **选中态是整块淡入**（不是从左到右擦入，见 §13.12）。

#### 13.11.4 添加下载 → Modal

`egui::Modal::new(Id::unique("adl_add_modal"))`，宽 520，两个 `TextEdit`
（`desired_width(f32::INFINITY)`，URL 很长不适合 `form()` 的定宽控件格），
地址框里按 Enter 直接开始。`ModalResponse::should_close()`（背板点击 / Esc）
等于取消。

#### 13.11.5 顶栏 chips（参考 DSH）

`with_layout(Layout::right_to_left(Align::Center))` 从右往左摆，第一个 `add`
就落在最右边 —— 比手算 `x -= width` 稳得多（手算版第一版就把最右一个 chip
挤出面板外了）。所以视觉顺序"限速 → 线路 → 总计"必须**倒着 add**。

三个 chip（早先还有一个 `任务列表` chip 负责回任务页，实测没人用 ——
侧栏已经有高亮的导航项，删掉了）：

| chip | 图标 | 含义 | 交互 |
|---|---|---|---|
| `标准模式` / `限速 2.0 MB/s` | `ChipIcon::Gauge` | 当前限速档位；**不限速时叫「标准模式」** | `Popup::menu` 选 不限速/1/2/5/10 MB/s，直接写 `cfg.limit` + 落盘 |
| `N 条线路` | `ChipIcon::Lines` | 所有进行中任务的活跃连接数之和（**服务器机架**图标，几个并排的机箱 + 状态点） | 悬停说明"服务器会限流" |
| `完成 N 总计 M` | `ChipIcon::Stack` | 任务计数（**上菱形 + 下两层 V**，见下） | 点开是任务卡片列表：状态圆点 + 文件名 + 大小/速度，整行可点跳任务列表，右上角「清空已完成」（只清界面，不删磁盘文件） |

**图标全部手画，不用字体符号**（`adl-ui` 的 `ChipIcon` + `paint_chip_icon`）：
simhei 里没有 `⚙ ⚡ ≡` 这些字形，用了会渲染成空方块。`Gauge` 是一段开口
圆弧（12 段折线拼，egui 没有 arc 图元）+ 指针 + 中心点。

`Lines` 的用户要求是"线路的图标你看看怎么做" —— 第一版画的是"一个节点分叉成
两个"的拓扑，12px 下和 `<` 分不开；第二版画人形（和 DSH 那排 chip 同构）但语义
不符；最终改成**服务器机架**：10.4×12.0 的描边外框 + 两条 0.9 高的横隔板 +
三个 r=1.0 的状态点。

`Stack` 前后改了三版，最后是拿参考图（23×31 PNG）**逐像素转 ASCII 量出来的**：

1. 第一版：实心菱形（`Shape::convex_polygon`）+ 两条横条 → 像"钻石加两道杠"。
2. 第二版：菱形改空心描边，横条改成等宽横条 → 上层对了，下层还是横条。
3. 最终版：**上层一个完整菱形描边，下面两层只画下半截的 V**（上半截被上层挡住）。
   参考图实测半宽 7 / 半高 4（**7:4，不是 2:1**），层间中线距 4 = 半个菱形高，
   于是上层菱形的下顶点正好落在下层 V 的两端连线上。

```rust
let h = 3.25; let w = h * 2.0; let y0 = c.y - h;
p.add(Shape::closed_line(vec![(c.x, y0 - h), (c.x + w, y0), (c.x, y0 + h), (c.x - w, y0)], stroke));
for i in 1..3 {
    let y = y0 + h * i as f32;
    p.add(Shape::line(vec![(c.x - w, y), (c.x, y + h), (c.x + w, y)], stroke));
}
```

教训：**"堆叠/层叠"这类图标靠猜画不准，量一遍参考图比改三版快**。

`N 条线路` 的数据源是新加的 `Progress::connections`：引擎在 `emit_progress`
里带 `conns: usize`（四个调用点都能直接拿到 `active.len()`），
`adl-plugin` 的 `on_progress` JSON 也同步加了 `connections` 字段。

#### 13.11.6 主页：统计卡 + 热力图

四张 `stat_card`（任务总数 / 已完成 / 失败 / 累计下载）+ `segmented` 切
周/月/年 + `heatmap`。数据源是 `history.json` 的 `started_unix`。

两个布局坑：

1. **统计卡宽度**：写 `(avail - gap*3)/4` 之后又在每张卡后面 `add_space(gap)`，
   等于吃了 4 份间距，最右那张被裁掉半个。正确写法是把间距交给
   `ui.spacing_mut().item_spacing.x = gap` —— `horizontal` 只在元素**之间**
   插间距，n 个元素天然 n-1 个间隙。
2. **热力图坐标系**：年视图是"一列一周、一行一天"（GitHub 那种），
   周/月视图是"一行一周、一格一天"。两者 `cells` 的 `(col,row)` 换算方向相反，
   写成同一个分支就会出现数据落在错格子。
3. **热力图要水平居中**（用户要求）。网格总宽 = `cols*cell + (cols-1)*gap`，
   先 `allocate_exact_size(vec2(full_w, h))` 拿到整行矩形，再让格子从
   `rect.left() + ((full_w - w) * 0.5).max(0.0)` 开始画 —— 直接 `ui.horizontal`
   会左对齐，而用 `Layout::centered_and_justified` 会把每个格子都拉伸变形。

#### 13.11.7 设置页：只给档位，不给自由输入

- **并发**：7 档 `segmented`（1/2/4/8/16/32/64），选的是**上限**；
  引擎按服务器实际放行量自动收敛，稳定后偶尔试探 +1。
  改档位立刻写 `cfg.connections` + 落盘，不需要点"保存设置"。
- **限速**：`DragValue`（按当前单位的数值）+ 单位 `ComboBox`（自动 / B/s /
  KB/s / MB/s / GB/s）。用户明确要求用英文单位，"兆字节/秒"读起来别扭。
  `format_speed_unit(bps, unit)` 负责显示，`auto` 时退化为自适应。
- **HTTP/1.1 开关已从界面移除**（用户："自动就行了"）。`Config.http1` 字段保留，
  保存设置时原样带上现值，不会被重置。
- **User-Agent 两处入口**（用户："有时候又特定的 user-agent 要自己输入的要添加一下，
  在新建下载，和设置里面"）：
  - 设置页「其它」卡片第三行 = **默认 UA**（`App.s_ua` ↔ `cfg.user_agent`）。
  - 新建下载弹窗第三段 = **单次覆盖**（`App.f_ua`，走 `args["user_agent"]`）。
  后端管道本来就通（`add_task` 先看 `args["user_agent"]`，再看
  `cfg.user_agent_opt()`，最后落 `http::DEFAULT_UA`），缺的只是这两个输入框。
  ⚠️ **空串等于"用内置 Chrome 串"**：`user_agent_opt()` 把空当 `None`，所以"清空输入框"
  不是"发空 UA 给服务器"，而是"回到默认伪装"。提示文案必须写清楚这一点，否则用户会
  以为自己填了个空 UA 生效了。
- **两个输入框右侧各挂一个按钮**（用户："默认下载目录可以加一个调用 win/mac 的选择
  文件夹窗口"、"user-agent 可以添加一个按钮默认添加 chrome 的，让用户在这基础上添加"）：
  - 「默认下载目录」→「选择…」：调系统文件夹对话框，选完回填（并把 `\` 换成 `/`，
    TOML 里反斜杠是转义符）。**只改草稿 `s_dir`，仍需点"保存设置"** —— 弹对话框不算
    用户确认保存。
  - 「User-Agent」→「填入 Chrome」：把 `adl_core::http::DEFAULT_UA` 抄进输入框，
    用户在它基础上改。用户要的是"起点"不是"开关"。
  - 实现：`adl_ui::Field::text(..).action("选择…", "pick_dir")` —— 给 `Field::Text`
    加了 `action: Option<(&str 文案, &str 动作 id)>`。`form()` 的返回值因此从
    `bool changed` 改成 **`Option<String>`（被点的动作 id）**：一个表单可能挂多个按钮，
    光知道"某个被点了"没法分辨是哪个。
- **目录对话框必须丢到子线程**：`SHBrowseForFolderW` 是**模态阻塞**的，在主线程调
  会把 egui 主循环整个卡住（窗口变"未响应"）。做法是 `std::thread::spawn` 里跑
  `platform::pick_folder()`，用 `mpsc` 把结果送回；主循环每帧 `try_recv()`，
  没结果时 `ctx.request_repaint_after(120ms)` 保活。
  ⚠️ Windows 侧用 `windows-sys` 的 `SHBrowseForFolderW`（系统自带、**零新依赖**），
  `CoInitializeEx` 成功后必须 `CoUninitialize`，PIDL 是 COM 分配、必须
  `CoTaskMemFree`。`BROWSEINFOW.pidlRoot` 要 `null_mut()` 而不是 `null()`（否则
  `E0308: types differ in mutability`）。
- **关闭行为**：只有两段（最小化到托盘 / 退出程序），对应 `cfg.close_action`
  （`"tray"` / `"close"`）。`""` 只表示"还没问过"，不是可选状态 ——
  **用户明确要求：问过一次之后就定死，不能调回"每次询问"**。
  设置页在未问过时把"最小化到托盘"显示为默认高亮，并附一句说明。

#### 13.11.8 关闭询问与 `closing` 闸门（踩坑）

用户要求"第一次点关闭时问一次，能记住选项"。实现时有个自锁陷阱：

```
close_requested → CancelClose → 弹窗 → 用户选"退出程序" → 再发 Close
                                                ↑ 又回到 close_requested
```

于是永远关不掉。修法是加一个 `closing: bool` 放行闸：确认退出后先置 `closing = true`
再发 `ViewportCommand::Close`，拦截处看到 `closing` 就放行不再拦。

🔴 **光有闸门还不够，动作本身也必须落在一条路径上**。第二版仍然"点了退出没反应、
还得再点 X"，根因在 `show_close_modal` 的分支：

```rust
if remember { self.remember_close_action(action) }   // ← 只写配置，连 Close 都没发
else { ... }                                          // ← 发了 Close 但没设 closing
```

勾了"记住"的那条路**根本没有退出**，只是把选择写进了 `config.toml`；没勾的那条路发了
`Close` 却没设 `closing`，下一帧又被自己的拦截抓住弹一次框。改成无论勾没勾都走同一段
收尾动作：

```rust
if let Some(action) = choice {
    let remember = self.close_ask.as_ref().map(|a| a.remember).unwrap_or(false);
    if remember { self.remember_close_action(action); } else { self.close_ask = None; }
    // 不管勾没勾都要立刻做完这一步：拦截逻辑只要 closing==false 就会再弹框
    if action == "tray" {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    } else {
        self.closing = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}
```

⚠️ **托盘菜单的「退出」也要先设 `closing`**。它走的是一条完全独立的路
（`MenuEvent::receiver()` 里直接发 `Close`），漏设就和弹窗那条路径一样被拦回来 ——
表现为"从托盘点退出没反应，得再点一次窗口的 X"。

⚠️ **`eframe` 的 `ViewportCommand::Close` 不会直接关窗**：它只是往
`ViewportEvent::Close` 里塞一个事件（`egui-winit-0.37.0/src/lib.rs:1955`），
下一帧再由 `viewport().close_requested()` 判定。所以"发了 Close 就以为窗口会关"
是错的 —— 中间还隔着一整帧的自定义拦截逻辑。

**弹窗内顺序**：标题 → 说明 → **勾选框** → 按钮。用户第一版报"上下位置反了"，
指的就是勾选框跑到了按钮下面：勾选项是对下面这几个按钮的修饰，读的顺序必须先有它。

#### 13.11.9 插件设置入口

侧栏的"`<插件名> 设置`"用的是伪页面 `Tab::Plugin("adl", "settings:<pluginId>")`。
`page_plugin` 一进来先认这个前缀，走 `page_plugin_settings(ui, plugin_id)` ——
宿主把该插件的 settings 项单独列成一页，而不是让插件自己渲染。
`page_title()` 同步识别这个前缀，顶栏标题显示 `<pluginId> · 设置`。

#### 13.11.10 任务卡片下拉与显示名兜底

点「剩余 N / 完成 M」弹出任务卡片列表，两个实现细节值得记：

1. **显示名不能直接用 `path`**。失败任务的 `path` 常常是 `None`（0 字节就中断了），
   退到 `t.url` 会把整条 `http://127.0.0.1:61243/test256m.bin` 塞进 340px 宽的面板，
   面板被撑到超出窗口。`display_name()` 的顺序是：落盘文件名 → URL 去掉
   query/fragment 后的**最后一段** → 原始 URL。
2. **`Popup` 里不能用 `self.xxx()` 改状态**。`Popup::menu(&resp).show(|ui| ...)` 的闭包
   借的是 `ui`，而 `self` 已被 `ui.horizontal` 的闭包可变借用占用。做法是把要改的事
   记到闭包外的局部变量（`go_tasks` / `clear_finished`），`show` 返回后再统一处理。

排序用 `(rank, id)`：`downloading`(0) → `paused|failed`(1) → 其他(2)，
所以失败任务浮在最上面，已完成沉底。

#### 13.11.12 任务列表的操作列与「复制」

用户 m14849 报「下载链接复制不上去」，追下来是**两层问题**，缺一不可：

1. **没有可复制的入口**：任务行只有「暂停」「删除」，URL 只挂在文件名列的
   `on_hover_text` 上 —— 那是悬停提示，选不中也复制不了。加了第三个
   `small_button("复制")` → `copy_url = Some(t.url.clone())`，循环外统一
   `ui.ctx().copy_text(url)` + `set_status("已复制下载地址", false)`。
   （`copy_text` 是 `egui::Context::copy_text`，把字符串推给 `PlatformOutput`，
   由 winit 的剪贴板后端落地 —— 所以它**依赖 `eframe` 的 `clipboard` feature**，
   见 §13.4 的 🔴。）
2. **剪贴板后端根本没编进来**：`eframe` 写的是 `default-features = false`，
   而 `clipboard` 恰好在 default 里 → `copy_text` 把内容塞进 `PlatformOutput`，
   却没有任何后端去接，**界面上完全没反应、也没有报错**。

- **操作列从 104 加宽到 152**：三个两字按钮（暂停/删除/复制）+ 两段
  `item_spacing.x = 6.0` 正好放下；104 时「删除」会被表格右缘裁掉
  （`virtual_table` 没有横向滚动，宽度是硬切）。
- 复制的是 `t.url` 原串（不是 `display_name`）：任务从浏览器接管进来常是
  带 token 的临时直链，要能原样拿到别处去用。
- **后来又改回两个格子**（用户 m15179「这些按钮有点挤和奇怪」）：操作列不
  再加宽，而是「暂停/继续」+ 一个 `⋯` 菜单。菜单项：打开文件所在位置 /
  查看详情… / 复制下载地址 / ─── / 删除任务…（红字，`ui.add_enabled(has_path, ..)`
  在还没有落盘路径时置灰）。动作靠六个收集器（`pause_id` / `resume_id` /
  `remove_id` / `open_dir_id` / `detail_id` / `copy_url`）在行循环外统一处理 ——
  行内的闭包已经借了 `self`，不能直接调 `self.pause_task` 之类。
- 🔴 **`⋯` 必须自己画**：`ui.small_button("⋯")` 里的 U+22EF 在 simhei 下没有
  字形，会渲染成一个空方块（用户截图里操作列那一格就是空白）。`adl_ui::widgets::more_button`
  用 `allocate_exact_size(vec2(30.0, 24.0), Sense::click())` + 三个
  `circle_filled(r = 1.5, x 间距 4.6)` 手画，hover 才画 `hover_bg` 圆角底。
  这也和 §13.10「图标全部手画」是同一条约束。


#### 13.11.13 进度条、任务详情页、删除询问、单文件目录

用户 m15179 一次提了九条，其中这四条都在任务相关的界面上。

**① 进度条画成了实心圆。** 只给 `desired_width` 时高度落到
`ui.spacing().interact_size.y`（主题里是 30），而 `ProgressBar` 的**默认圆角
就是高度的一半**（`progress_bar.rs:137-138`），于是填充宽度被
`min_width = 2 * 圆角 = 30`（`:142`）兜住 —— 17% 的进度画出来是个 30×30 的圆。

```rust
egui::ProgressBar::new(frac)
    .desired_width((w[2] - 52.0).max(40.0))
    .desired_height(8.0)                       // ← 关键
    .corner_radius(egui::CornerRadius::same(3)) // ← 关键
    .fill(teal())
```

百分比单独一个 `label`，不再用 `show_percentage()`（那样是画在条上的）。

**② 详情页（`Tab::TaskDetail(u64)`）。** 三张卡：顶部信息 / 分片热力矩阵 /
活跃线路。数据层要动引擎：

- `hooks.rs` 新增 `RunInfo { start, end, written }`，`Progress` 加
  `runs: Vec<RunInfo>`（**从 `Copy` 改成 `Clone`** —— 多了 `Vec`；而且引擎要在
  每个上报点把它同时交给插件 hook 和 GUI 回调，`Copy` 也不够用）。
- `engine.rs` 的 `emit_progress` 里把 `table.segments` 中
  `SegState::Active{..} | SegState::Reclaiming{..}` 的区间和 `written` 收集出来。
  给的是**真实在跑的区间**，不是按并发数平分的假数据。
- 🔴 **下载过程中 `Task.path` 还是 `None`**（路径要探测完才定），所以详情页
  一开始读不到 `.adl`、矩阵画不出来。加了 `Task.dir`（`opts.dir`）和
  `control_of(t)`：先按 `path` 读，失败再扫 `dir` 下的 `*.adl` 按 `cf.url` 比对
  （同引擎 `find_control_by_url` 的思路）。
- 🔴 **`runs` 会残留**：引擎在最后一批 worker 退出后不再 `emit_progress`，
  GUI 侧就停在上一次的值 → 完成的任务详情页挂着几十条 0 B 区间。所以
  `download(...).await` 返回后要 `t.runs.clear()`，`pause_task`/`pause_all` 也要
  清 `runs` 并把 `speed` 归零。
- 矩阵每格 1 MiB（= `DEFAULT_PIECE_LENGTH`），`cell = 12.0`、`gap = 2.0`，
  颜色 绿=完成 / 橙=正在下载 / 灰=未开始，高度超 `260.0` 就 `set_clip_rect` 裁。

**③ 删除询问 + 记住。** `struct DeleteAsk { id, name, has_file, delete_files, remember }`
+ `cfg.delete_files_choice: Option<bool>`（记住之后不再问）。`fn remove_task` 早就
支持 `args["files"]`，缺的只是 UI。`has_file == false` 时换成"这个任务还没有落盘
文件，只会删掉任务记录"，不显示那个复选框。

**④ 单文件目录。** 新建下载弹窗加第三段「保存到目录」（`App.f_dir`），
`do_add` 传 `"dir"`；`add_task` 本来就读 `args["dir"]`，只缺输入框。目录选择复用
设置页那套 `pick_rx`，靠 `pick_to_add: bool` 分流回 `f_dir` 还是 `s_dir`。

#### 13.11.11 淡入淡出与文本选择范围

用户原话：「可以加一些淡入淡出的动画，而且有些就是怎么说可以直接像浏览器文本框选
那样的，可以给他限制一下。」两件事。

**① 关掉全站文本选择。** egui 默认 `selectable_labels = true`，每个 `ui.label()`
都能被拖出一片蓝底，观感像网页而不是原生应用。在 `Theme::apply` 里改两行：

```rust
style.animation_time = 0.14;              // 默认 0.2 偏"拖"
style.interaction.selectable_labels = false;
style.interaction.multi_widget_text_select = false;
```

⚠️ `interaction` 是 **`Style` 的字段**（`style.rs:312`），不是 `Visuals` 的 ——
写 `v.interaction.…` 编译不过。`install_and_apply` 会给 Light/Dark 两份 style 都套，
所以一处生效。少数确实该能复制的文本（`render_node` 的 `code` / `copy`）用
`Label::new(..).selectable(true)` 显式放开，它的语义是
`self.selectable.unwrap_or_else(|| ui.style().interaction.selectable_labels)`，
**局部优先于全局**。

**② 弹窗淡入。** 这里有两个非显然的坑：

1. **`ctx.animate_bool` 不能用来做"打开时淡入"**。`animation_manager.rs` 里首次
   遇到某个 id 走的是 `None => insert(BoolAnim { last_value: end, .. }); end` ——
   **首帧直接返回终值**。而弹窗只在打开期间存在，每次都命中这个分支。所以改成
   自管时间戳：`struct Fade { key: u8, start: Option<Instant> }`，`track(key)` 在
   key 变化时重置，`alpha(dur)` 返回 `1 - (1-t)²`（缓出）。
2. **必须显式给 `Modal` 传 `frame`**。`Modal` 内部用 `Frame::popup(style)` 在
   **内容画完之后**才 `paint` 卡片，而 `ui.set_opacity()` 只作用于"之后画的图元"，
   管不到它。不传的话现象是「文字在淡入、白卡啪一下出现」。`fade_frame()` 把
   `fill`/`stroke`/`shadow` 的 alpha 一起降到 `a`，再配 `ui.set_opacity(a)` 让内容
   同步淡入。

另外**不能对白卡用 `gamma_multiply`**：它把 RGB 也一起乘，淡到一半白卡变**灰**卡，
像蒙了层脏东西。只改 alpha 要用 `Color32::from_rgba_unmultiplied(r, g, b, a)`。

状态条的 6 秒消失也在最后 `STATUS_FADE = 0.45s` 内线性降到 0，不再硬切。

**验证方法（值得复用）**：把 `FADE_SECS` 临时改成 60.0 编译一版，打开弹窗后 3 秒
截图 —— 卡片、文字、按钮整体接近全透明、只剩背板变暗，才说明 `fade_frame` 生效了。
只测 0.14s 的正常时长是看不出来的。

🔴 **拖选测试的两个陷阱**（都踩过）：
- 在 `ScrollArea` 里拖选会触发 **drag-to-scroll**，页面直接滚回顶部，看起来像
  "选择没生效"其实是被滚走了。要测选择得在不可滚动的区域拖，或先记下滚动位置。
- **负结果必须先做正对照**。第一次我在页面标题上拖、看到没有蓝底就以为改对了，
  其实顶栏标题是 `painter.text()` 画的，本来就不参与选择 —— 那次测试什么都没证明。
  把 `selectable_labels` 临时改回 `true`、在同一位置拖出蓝底，才算证明了检测手段有效。
  同理，`accent_soft`（#E2F1ED）的选中底色非常淡，肉眼容易漏看，用像素采样判定更可靠：
  代码行被选中后背景从 `244,248,248` 变成 `226,241,237`。

### 13.12 换页动效：竖条滑动、底色淡入、页面下刷

用户原话：「侧边栏的左边的小绿条也弄一下吧…我想的是这个小绿条下移之后到这个按钮
然后这个按钮亮起来（左到右）然后页面上到下刷新出来（可以快速一点，有微微的观感
就行）还有就是新建下载这个点出来有点奇怪，就是下载地址和下面哪个的输入框先出来
然后这个其他的才显示出来。」

三件事共用**一个时钟**：`tick_page()` 每帧返回 `page_fill`（0→1，缓出
`1-(1-t)²`），页签一变就重置起点。侧栏淡入和页面下刷都读它，才像"一次切换"。

**① 竖条必须跨行插值，所以不能由每一行自己画。** 这是整件事的关键：切页那一帧
旧选中行已经不渲染了，如果竖条还留在 `nav_item` 里，它只会"原地消失、在下一行
重新冒出来" —— 正是用户抱怨的"直接出现"。做法：

- `nav_item_anim(ui, selected, label, fill) -> Response` 只画行和底色，**不画竖条**；
- `sidebar` 里用一个闭包 `track` 统一调用，选中时记下 `(left, top, h)`；
- 整栏画完之后，才用 `animate_value_with_time(id, top, NAV_SLIDE_SECS)` 求出插值 y，
  交给 `nav_bar(ui, left, slide, h)` 画一次。

⚠️ `animate_value_with_time` **首帧直接返回目标值**（和 `animate_bool` 同样的坑），
所以用 `nav_slide: Option<f32>` 兜底：`None` 时直接 `= top`，否则第一次进侧栏
竖条会从顶上滑下来。

**② 底色是整块淡入，不是从左到右擦入。** 第一版做的是裁剪矩形擦入（记录在此，
作为"别再做回去"的参考）：

```rust
// 已删除：用户后来觉得"那块底色扫过来太抢眼"
let wipe = Rect::from_min_max(rect.min,
    pos2(rect.left() + rect.width() * fill, rect.bottom()));
pnt.set_clip_rect(pnt.clip_rect().intersect(wipe));
pnt.rect_filled(rect, CornerRadius::same(th.radius.nav), p.accent_soft);
```

现在直接按 `fill` 算 alpha 整块画：

```rust
let a = (fill.clamp(0.0, 1.0) * 255.0).round() as u8;
if a > 0 {
    let c = p.accent_soft;
    let fill = Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a);
    ui.painter().rect_filled(rect, CornerRadius::same(th.radius.nav), fill);
}
```

⚠️ **只能改 alpha，不能用 `Color32::gamma_multiply`**：它会把 RGB 一起乘下去，
淡到一半时 `accent_soft` 会变成发暗的脏青色，而不是"同一颜色更透明"。

**③ 页面刷新 = 只做淡入，不做位移。** 第一版是"淡入 + 8px 位移"，先
`ui.add_space((1-pf)*8.0)` 再 `ui.scope(|ui| { ui.set_opacity(pf); ... })`。用户反馈
「终端和其他页面整个如果是淡入淡出的话会出现闪烁」—— 根因就是那个 `add_space`：
它**每帧都在改布局高度**，内容每帧往下挪零点几像素，叠加半透明之后，相邻两帧的
位置差和 alpha 差在浅色底上会被眼睛读成"闪"。位移只有 8px，方向感几乎察觉不到，
换来的瑕疵却满屏都是，所以**直接删掉位移，只留透明度**。

⚠️ 另外 `Terminal | Tasks | Notices` 三页**不参与淡入**：`ui.set_opacity` 要挪到
这个 `matches!` 判断之后。终端是一整块深色底，半透明中间态会透出下面的浅色页面，
变成一块**灰板**；任务/消息是虚拟列表，首帧还在量尺寸，半透明会闪一下。
「自绘深色块 / 虚拟列表」这两类东西天生不适合整块淡入。

⚠️ 时钟必须在 `ui()` 里、**侧栏那个 `if` 外面**算（`self.page_fill = self.tick_page(&ctx)`），
否则侧栏收起时页面不刷新。

**④ 弹窗"分阶段出现"的真凶是背板。** 用户描述的"输入框先出来、其他后出来"，
实际是 `Modal` 的背板在 `Area::show` 里**最先画**，完全不受 `ui.set_opacity` 影响
（它只作用于之后画的图元）→ 观感是"背板啪一下变暗 + 内容慢慢浮出"。修法是给
`Modal` 也传 `backdrop_color(fade_color(Color32::from_black_alpha(100), a))`，让
背板和内容同步。

**验证方法**：把 `NAV_SLIDE_SECS`/`NAV_FILL_SECS`/`FADE_SECS` 临时放大到 1.2~1.6 秒，
用 `burst.cs` 连拍。实测 `burst-03.png`（t≈963ms）能同时看到：竖条停在"主页"与
"任务列表"之间、主页底色淡入到约 60%、页面内容半透明 —— 三项动效都在动。

### 13.13 常驻插件页与消息中心

**插件的代码在独立文件 `crates/adl-gui/src/plugins.rs`**（用户 m14683：「我们的插件页面
也可以从 main 里面单独拎出来变成一个 rs」），和 `terminal.rs` 同一个路数：

| 位置 | 内容 |
|---|---|
| `plugins.rs` 上半（自由函数） | `PluginsTab` / `is_builtin` / `str_list` / `permission_labels` / `plugins_root` / `disabled_plugin_entries` |
| `impl App { … }` 块 | `page_plugins` / `page_plugin` / `page_plugin_settings` / `save_plugin_setting` |

`plugins_root` 被 `main.rs` 的 `build_hooks` 用到，所以它是 `pub(crate)` 并在
`main.rs` 顶部 `use plugins::{plugins_root, PluginsTab};` 引进来。

**常驻「插件」页**（`Tab::Plugins`，`ADL_TAB=plugins`）

用户要的是"安装插件和管理插件的地方"。它和侧栏下面那些插件页是两件事：
`Tab::Plugin(id, page)` 是**插件自己声明的页面**（由插件返回组件树、宿主负责画），
而 `Tab::Plugins` 是宿主的管理页，**一个插件都没装也能进**。

页面布局照着 DSH 的插件页做：顶部「安装、启用和配置插件」+ 右侧「刷新」，
下面两个 tab（已安装 / 插件市场），列表项**名称在左、开关在右**。

- **「+ 添加插件」和「发现」都删掉了**（用户 m11341：添加插件用不上、发现也用不上）。
  顶部只留「刷新」；`PluginsTab` 从三个变体减到 `{ Installed, Market }`。
  少一个按钮就少一处"点了没反应"的猜疑 —— 装的唯一途径本来就是往插件目录放文件夹。
- **插件分成「内置插件」/「已安装插件」两组**：`is_builtin(v)` 按 id 前缀
  `com.adl.` 判定（内置的五个都是 `com.adl.*`）。用户原话："软件内置插件（这个可以显示一些
  自带的功能（不可在插件页面调整）），已安装插件（就是用户自己安装的）"。
  ⚠️ 第一版给内置组右侧画了个「内置」badge，用户说要"跟正常的插件一样显示，但是没有
  右边的开关就行了" —— **那一格直接留空**，不要用 badge 去填。分组标题已经说明了身份，
  卡片本身不该长得跟别人不一样。
- **safe 模式下内置插件已经调好，不给用户调**：`adl_plugin::ui::collect()` 里
  `"editable": trusted` 本来就实现了这一点，界面侧只要把 `!editable` 的控件
  `add_enabled(false, ...)` 并标「（只读）/（信任模式下才可改）」。开 `--trusted` 后
  同一份界面自动变成可编辑 —— 不需要另写一套。

- **「内置插件」组里混着不是插件的东西**：终端没有 `plugin.toml`、不走 QuickJS、
  也没有 hook，但它是程序自带的能力。用户 m14525 的原话是「假装是插件就行了，
  实际上不一定是要插件的，这些内置插件的意思就是我们自己换的」——所以
  `page_plugins` 在读完快照的 `all` 之后手工 push 一条：

  ```rust
  all.push(json!({
      "id": "com.adl.terminal", "name": "终端",
      "version": env!("CARGO_PKG_VERSION"),
      "has_ui": true, "trusted": false,
      "hooks": Vec::<String>::new(), "active_hooks": Vec::<String>::new(),
      "permissions": json!({ "net": false, "exec": false, "notify": false,
                             "fs_read": Vec::<String>::new(), "fs_write": Vec::<String>::new() }),
      "enabled_by_default": true,
  }));
  ```

  id 用 `com.adl.` 前缀，于是 `is_builtin()` 自然把它分进内置组，**也就自动没有右侧
  开关**（内置组的 `can_toggle = false`）——终端是页面，不是能启停的东西，正好对上。
  ⚠️ `"trusted"` 必须给 `false`：给 `true` 会多挂一个「信任模式」badge，而"信任模式"
  在 ADL 里专指 QuickJS 插件能改写请求，放在终端身上是误导（第一版就写错了）。
  这条不是从 `ui::collect()` 出来的，所以也不受"停用插件从目录补回"那套逻辑影响。

- **数据源**：`adl_plugin::ui::collect()` 新增的 `"all"` 键。原有的 `"plugins"`
  只收"有 UI 的"插件（`pages/actions/settings/commands` 任一非空），而真正干活的
  `ua-fixer`、`block-html` 恰好没有 UI —— 只列 `"plugins"` 的话管理页会空掉一半。
  所以 `collect()` 里把 push 提到 `if !has_ui { continue; }` **之前**。
- **停用的插件会从快照里消失**：`build_hooks` 在加载阶段就 `.filter(|p| cfg.plugin_enabled(&p.id))`，
  停用过的插件根本没被加载，也就不在 `"all"` 里 —— 表现是"点一次停用，这个插件就
  从列表里消失了，再也点不到启用"。修法是 `disabled_plugin_entries(root, known)`：
  扫插件目录、读 `plugin.toml`、跳过已在快照里的，按 `collect()` 同构补一条。
  坏 manifest 直接 `continue`（一个坏插件不该让整页报错）。
- **排序**：启用的排前面，同组按 id 排。否则开关一次，卡片会跳到列表另一头。
- **`enabled_by_default`**：manifest 新增字段（`#[serde(default = "default_true")]`，
  老 manifest 行为不变），配合 `Config::plugin_enabled_or(id, default)` 与
  `build_hooks` 里 `.filter(|p| cfg.plugin_enabled_or(&p.id, p.manifest.enabled_by_default))`。
  动机是重复通知：本体自己在下载完成/失败时已经发一条，`notify-on-complete` 再发一条，
  同一个文件就有两条消息（用户 m12538）。这个插件现在是 `enabled_by_default = false`，
  想要"完成时另外发一份"的用户自己去插件页打开。
  🔴 **这个键必须写在 `[permissions]` / `[[hooks]]` 之前**：TOML 里表头之后的所有裸键都
  归那张表，写到最后会被解析成 `permissions.enabled_by_default`，顶层永远读不到 ——
  第一版就是这么写的，表现为"改了 manifest 但插件照样默认启用"。
- **启停落盘**：`cfg.plugins.insert(id, PluginCfg { enabled })` → `cfg.save()` →
  `*gui.hooks.lock() = build_hooks(&new_cfg)` → 快照立即失效。
  卡片闭包里已经借了 `self.gui` 的锁，**在闭包里写配置会死锁** —— 点击结果先收到
  `let mut toggle: Option<(String, bool)>`，全部卡片画完再落盘。
- **插件市场曾长期是空壳**（源地址没定，用户计划接自己的 GitHub 仓库），当时故意
  不放假列表 —— 假数据会让人以为已经能装了。**现在已接通** `index.json`，
  实现见 §13.18.5；那一版历史保留在 §13.16/§13.17 的语境里。
- **新控件 `switch(ui, on) -> Response`**（`crates/adl-ui/src/widgets.rs`）：38×21
  圆角 11 的轨道 + r=8 白圆点，`animate_bool_responsive` 驱动平移。配一个
  `mix_color(a, b, t)` 做逐通道插值（`Color32` 没有 `lerp`）。

**消息中心**（`crates/adl-gui/src/notice.rs`，`Tab::Notices`，`ADL_TAB=notices`）

以前所有反馈都走底部状态条，6 秒后消失；用户切走了就再也看不到"那个到底下完没有"。

- `Level{Info, Ok, Warn, Error}` + `Notice{id, level, title, body, at, read}`，落盘到
  `%LOCALAPPDATA%\ADL\notices.json`（原子写 `.json.tmp`，读的时候剥 BOM，读坏当空库）。
- **上限 200 条**：这是下载器不是日志系统，留太多只会让「消息」页变成负担。
- 侧栏入口写 `消息 (N)`，N 是未读数；全部已读后回到纯"消息"。位置在「设置」正上方
  （`bottom_up` 里后 `add` 的在上）。
- **整页分两段滚动**：顶部统计卡固定，下面列表自己一个 `ScrollArea`
  （`id_salt("adl_notices_scroll")`）。条数被 200 卡住，不做变高虚拟化；关键是
  统计卡不该跟着消息一起滚走。
- **消息卡就是 alert 组件**（用户 m11341：「下载的提示可以使用图一这种去显示出来，
  就很好分辨」）：`Frame::new().fill(level_bg).corner_radius(same(8)).inner_margin(Margin::symmetric(14, 9))`
  + 左侧 3px 色条，与 `render_node` 的 `"alert"` 分支同一套结构，只是把 tone 换成
  `notice::Level`。四级配色：Info→`accent`/`accent_soft`、Ok→`#2E7D6B`/`ok_bg`、
  Warn→`warn`/`warn_bg`、Error→`danger`/`err_bg`。
- 🔴 **"已读压淡"只压标题和色条，不压正文与底色**。第一版把整条卡统一乘
  `alpha = 0.5`，结果旧记录正文灰到读不出来 —— 目的是"扫一眼分出读没读"，不是"藏起来"。
- **色条画在 `Frame` 之外**（`Rect::from_min_size(pos2(r.left()+5.0, r.top()+8.0), vec2(3.0, r.height()-16.0))`）：
  放进 `Frame` 里会和内容抢布局，左侧就多出一段内边距。

**toast 弹窗**

- `Area::new(Id::unique("adl_toast")).order(Order::Tooltip).anchor(RIGHT_BOTTOM, (-18,-18))`，
  4 秒后最后 0.35 秒淡出。淡出期间必须 `ctx.request_repaint()`，否则窗口静止时会停在半透明。
- **`Area` 自带 `fade_in` 会和外层 alpha 叠乘**（`area.rs` 在 ui 建好后自己
  `multiply_opacity`），toast 只活 4 秒，再叠一层入场淡入会显得发虚 → `.fade_in(false)`。
- 卡片底色/描边/阴影也要自己跟着 `alpha` 走（`fade_frame` 那套的 `fade_color`），
  否则会出现"文字淡了、白卡还在"。
- 点 toast 跳「消息」页并标记全部已读。

**后台线程 → 界面的通道**

下载任务跑在 tokio 上、插件跑在各自的 OS 线程上，它们都拿不到 `App`：

- `Gui::pending_notices: Mutex<Vec<(Level, String, String)>>`，`fn ui()` 每帧
  `std::mem::take` 取空后逐条 `self.notify(...)`。
- 插件侧走 `adl_plugin::hostapi::set_notify_sink(Some(Arc::new(...)))`：
  `adl.notify()` 从"写 stderr"升级成"落到界面上"。**用全局 `OnceLock` 而不是
  `HostCtx` 字段**，因为 `HostCtx` 在插件加载时就固定了，而宿主（GUI）比插件晚就绪。
  CLI 不注册 sink，就自然退化成原来的 stderr 行为。
- 下载完成的文案带"用时 X 秒"：`start.elapsed()` 是 spawn 里那个 `let start`，不是
  任务结构里的 `elapsed_ms`（后者是给界面进度条用的近似值）。

**文字太浅的修法**（用户 m09142 的第二条要求）

- `Palette::light().muted` 从 `#8A9A98` 压到 **`#5E6D6B`**：白底对比度 3.0:1 → 约 5.9:1，达 WCAG AA。
- `section_title` 改用 `ink`（小节标题本就该比正文重）。
- 🔴 **`.strong()` 必须同时 `.color()`**：`widget_text.rs` 里 `strong` 会走
  `visuals.strong_text_color()`，而它是 `widgets.active.text_color()`；本项目
  `theme.rs` 把 `active.fg_stroke` 设成白色（青绿按钮上要白字），于是**任何不带
  `.color()` 的 strong 文本都会画成白字**，在白卡上整行消失。这个 bug 让插件名
  整行空白了一轮，最后靠像素扫描才发现。

**插件卸载：标记 + 下次启动才删**（用户 m15179）

用户原话：「插件卸载的话可以卸载，但是正常还在跑，要等我们整个软件重启后删除
（怕用户还在使用）。」所以是两段式：

1. 点「卸载…」（只有 `can_toggle`，即用户自装插件的卡片才有）→
   `cfg.plugins.insert(id, PluginCfg { enabled: false })` + `cfg.pending_uninstall.push(id)`
   （去重）→ `cfg.save()` → 立刻重建 hooks 让它停用。**目录一个字节都不动** ——
   这个进程里它的 QuickJS 解释器可能还活着。
2. 下次 `App::new` 里 `run_pending_uninstall(&gui)`：扫 `plugins_root`，
   按 **`manifest.id`** 找目录（🔴 目录名不一定等于 id，用户可以把文件夹随便命名）
   `remove_dir_all`；删不掉就**保留标记下次再试**（宁可多留一轮，也别静默丢标记）。

### 13.14 终端页（替代 Ctrl+K 命令面板）

用户原话：「这个命令面板可以变成终端那种（win的powershell）单独页面。」

**实现在独立文件 `crates/adl-gui/src/terminal.rs`**（用户 m14518 要求拆分：
"现在可以吧这些做成单独的terminal.rs就行了"）。里面的分工是：

| 位置 | 内容 |
|---|---|
| `terminal.rs` 上半 | `LineKind` / `TerminalState` / `Completion` / `TERM_INPUT_ID` / `term_caret_to_end` / `TERM_COMMANDS` / `term_candidates` / `term_layouter` / `impl Default` |
| `impl App { … }` 块 | `page_terminal` / `term_complete` / `term_exec`（都是 `App` 的方法，搬走时用**独立的 `impl App` 块**，`main.rs` 只留 `mod terminal;`） |

拆的时候有两个必须处理的点：①`Tab::Terminal` 这个**枚举变体**和结构体 `Terminal`
同名，`use terminal::Terminal;` 会和它打架 → 结构体改名 `TerminalState`；
②跨模块用的东西（`LineKind`、`Completion` 及其字段、`TerminalState` 的六个字段、
`push`、`page_terminal`）都得标 `pub(crate)`，否则报 `E0603` / `E0616` /
`E0624`（方法默认私有）。搬错一行就是十几个编译错误，所以先编译再往下改。

原来的命令面板是个 `Window` 浮层：按 Ctrl+K 弹出、选一条就跑、关掉就没了。问题不在
交互而在**输出** —— 命令跑完的提示飘在状态条上 6 秒就消失，想翻上一条只能重跑。

- `Tab::Terminal`（`ADL_TAB=terminal`），Ctrl+K 改成"跳到终端页 / 已经在就跳回任务列表"。
  ⚠️ 必须是"当前就在终端才回退"，否则从别的页按 Ctrl+K 会被判成"关闭"。
- **终端自己管滚动、高度钉满视口**：外面那层页面 `ScrollArea` 要跳过
  （`if self.tab == Tab::Terminal { self.page_terminal(ui); return; }`）。套两层滚动区
  时 `PS>` 输入行会被视口边界切掉一半 —— 终端的输入框必须永远停在看得见的地方。
- 高度要先把 `Frame` 的内边距扣掉（`symmetric(14,10)` → 上下各 10），否则内容比框高
  20px，输入行画到框外看不见。`full_h = ui.available_height()`、`inner_h = (full_h - 20).max(160)`。
- **深色不跟主题**：这是浅色界面里的一个"深色控制台孤岛"，配色写死
  （`bg #17,0x1D,0x1C` / `out #DC,E3,E1` / `info #77,86,83` / `echo #8F,D3,C1` /
  `path #6F,A8,E8` / `err #E38686`）。
  要是跟着主题走，浅色下就成了"白底终端"，那种观感是错的。
- **没有描边**：第一版有 `.stroke(Stroke::new(1.0, border))`，用户的评价是
  "看着没那么分界感" —— 有描边就像另贴上去的一块黑板。去掉描边 + 底色压深之后，
  终端是"从页面里挖下去的一块"，不是"页面上贴的一张卡片"。
- **输入框与面板同底色、无边框**：
  `.frame(Frame::new().fill(bg).stroke(Stroke::NONE).corner_radius(CornerRadius::ZERO))`。
  ⚠️ 不能只设 `.background_color(bg)` —— 聚焦时 `TextEdit` 仍会自己画一圈圆角描边，
  终端里冒出一个表单输入框非常出戏。要给 `.frame(..)` 才能彻底接管。
- **输入行在日志区里面，不在框底固定**：用户原话「他是直接在里面输入的，而不是在
  底下固定一个输入的那种的」。真终端就是"在最后一行 `PS>` 后面接着打"，滚历史时
  输入行跟着一起走。所以 `TextEdit` 整段放进 `ScrollArea::vertical()
  .id_salt("adl_term_log")` 内部、紧跟日志循环之后，`max_height` 从原来的
  `log_h`（扣掉输入行高度）改成 `inner_h`（整个内部高度都给滚动区），靠
  `stick_to_bottom(true)` 保证它永远停在看得见的最底下。
- **敲过的行要连提示符一起留在屏幕上**（用户 m13399 第②条）：真 PowerShell 里
  敲完一边，那行 `PS C:\Users\33079> 123` 是原样留在日志里的。所以回显不是只存
  命令文本，而是 `format!("{PROMPT_DIR}\t{line}")` —— 用 `\t` 把"提示符"和
  "敲了什么"分开存，渲染时再 `split_once('\t')` 拆成 `"PS "` + `PROMPT_DIR` + `\t` 三段。
  🔴 **两处间距必须完全一致才有左对齐**：回显行与正在输入的那一行都要用
  `item_spacing.x = 0.0` + `"PS "`（**带尾随空格**）+ 提示符 + `add_space(6.0)` + 内容。
  最初回显行写成 `item_spacing.x = 6.0` 且 `PS` 不带空格，就差一个空格宽，
  输入的字和上面所有回显行差 6px 对不齐 —— 像素级验证过（三行的首字符都在 x=340）。
- **提示符最终定成 `PS ADL>`**（用户 m15179「这个我觉得可以变成 PS ADL>这样」）。
  中间一度显示成 `PS <绝对路径>>`，两个问题：
  1. 路径一长就折行，终端里每行都被占掉一截；
  2. Windows 的 `Path::canonicalize()` 返回的是 **verbatim 路径** `\\?\E:\...`，
     屏幕上显示成 `//?/E:/...`（用户 m15179 的截图就是这个）。
  现在的做法是**不显示路径**：`const PROMPT_DIR: &str = "ADL>";`，目录去 `cd`
  （不带参数 = 打印当前下载目录）或 `settings` 看。保留 `PS` 前缀是因为人认这个形状。
  回显行也跟着存 `PROMPT_DIR`，历史记录里看得到当时的提示符。
- **正在输入的那一行还要竖向对齐**（用户 m13562「输入的时候还在这上边呢」）：水平方向
  对齐之后，输入的文字仍然比左边 `PS 路径>` 高出 11 物理像素（144dpi，约 7.3 逻辑像素）。
  两个原因叠加：
  1. `TextEdit::font(TextStyle::Monospace)` 取的是 `style.text_styles` 里的 Monospace，
     而主题只覆盖了 Body/Button/Heading/Small 四项，**Monospace 仍是 egui 默认的 14.0**，
     提示符标签却是 12.5 —— 两边 galley 高度不同。
  2. `TextEdit` 的默认对齐是 `Align2::LEFT_TOP`，而 `interact_size.y = 30` 把它的框撑到
     30 高；文字贴在自己框的顶部，同排标签却在框里垂直居中。
  修法：`.font(egui::FontId::monospace(12.5))` 显式给字号 + **`.align(egui::Align2::LEFT_CENTER)`**。
  验证：像素扫描两行的白字顶部，回显行 `y 256`、输入行 `y 347`（各自与前一行蓝路径带
  同高），修前输入行白字顶部是 `y 336`。
- **程序化改内容之后要把光标拎到行尾**（用户 m13765「输入h点tab自动补全后，help
  但是这个输入还在h这里不是在p后面」）：`term_complete` / 翻历史 / Esc 都是直接
  替换 `self.term.input` 整个字符串，而 `TextEdit` 的光标状态存在 memory 里、按 id 复用，
  上一帧光标在字符索引 1 就还在 1 —— `h` 补成 `help` 之后看着像卡在 `h` 后面。
  修法三步，缺一不可：
  1. 给输入框钉死 id：`.id(egui::Id::unique(TERM_INPUT_ID))`（`Id::new` 已废弃）。
  2. 在控件**之外**改光标：`let mut st = TextEdit::load_state(ctx, id)?;`
     `st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
     egui::text::CCursor::end_of_str(text))));` `st.store(ctx, id);`
  3. 复位必须在 `TextEdit` 那一帧跑完之后做（它自己最后写入 memory），所以用
     `let mut caret_to_end = false;` 在闭包里记标记，`ui.horizontal` 结束后统一调。
  `CCursor.index` 是**字符**下标不是字节下标，中文目录不会切在半个字上。
- 🔴 **空输入的灰字提示已经整个删掉了**（用户 m15179「后面的这个输入help看命令可以删了，
  因为上面有提示了」）。在此之前这个提示让用户连着报了四轮「光标比灰字高/低」
  （m13765 / m14064 / m14285 / m14409），过程值得记下来：

  灰字和光标是**两套 galley**，谁也压不到一条线上 ——
  - 光标：`cursor_rect(galley, cursor, row_height)`（`text_cursor_state.rs:497`），
    高度取 `TextEdit` 自己的 `row_height`，纵向位置取 galley 的行；
  - 灰字：高度由**汉字回退字体**的行高决定，比 12.5 号 monospace 高 4~5px。

  试过并**全部失败**的三条路：①`.hint_text(..)`（atom 参与同一行布局，各自居中）；
  ②`.monospace().size(12.5)` 强制字号（汉字行高仍按回退字体算）；③`LayoutJob` +
  `TextFormat { line_height: Some(row_height) }` 钉行高再手工上抬 `HINT_LIFT = 0.7`
  （`text_layout_types.rs:486` 说"行高与字体高度不同时文字在给定行高内垂直居中"，
  钉完量到灰字 `y 254..273` vs `PS` `y 257..270`，抬 0.7 后带中心勉强对上，
  但用户肉眼看「还是靠下」）。
  中间还试过"只在失焦时画灰字"（避免两者同时出现），用户仍能看出差异。

  🔴 **真正的根因是空串的 galley 高度为 0**（不是灰字画得偏）：`LayoutJob` 没有
  section 时 `layout_section` 一次都不跑，`paragraph.empty_paragraph_height` 停在
  初始值 0（`text_layout.rs:81`），而光标位置是 `cursor_rect()` 用
  `cursor_pos.max.y.at_least(cursor_pos.min.y + row_height)` 算的
  （`text_cursor_state.rs:497`）——拿 0 高度的 galley 居中，左上角正好落在行中线上，
  再往下画满一个 `row_height`，光标就低了半行。**这才是"只有空输入才偏"的原因**。
  修法是给空串补一个零宽 section 并把 `line_height` 钉成 `row_height`，让空 galley
  也有行高（`term_layouter` 里 `if text.is_empty() { job.append("", 0.0, ..) }`）。

  🔴 顺带记一条排查结论：**光标在 `PrintWindow(PW_RENDERFULLCONTENT)` 抓的帧里根本
  不出现**（每次强制重绘把闪烁相位重置回同一位，连拍 8 帧逐列统计完全一致），
  所以"对比光标和灰字"这种验证方式本身不可靠。要看光标必须用
  `E:\ADL\probe\cap2.cs` 的 `[Cap2]::Shot(outPath, pid, delayMs)` —— 同一进程内
  `SetForegroundWindow` 之后立刻 `Graphics.CopyFromScreen`，另起进程会把焦点抢走、
  egui 就不画光标了。
- **实时语法着色走 `TextEdit::layouter`**：`PSReadLine` 也是这条路人肉上色的
  （它把 token 染好再写 console buffer），egui 侧对应的是
  `TextEdit::layouter(&mut dyn FnMut(&Ui, &dyn TextBuffer, f32) -> Arc<Galley>)`
  （`builder.rs:298`）。我们按词切分做 `LayoutJob`：
  第 0 词命中 `TERM_COMMANDS` → 绿（`ink_echo`）；`-` 开头 → 黄（`ink_warn`）；
  第 1 词命中子命令表 → 蓝（`ink_path`）；其余正文色。
  🔴 **`ui.fonts()` 拿不到可变引用**，`Fonts::layout_job` 要 `&mut self`（写字形缓存），
  必须走 **`ui.painter().layout_job(job)`**（内部 `fonts_mut`），否则
  `error[E0596]: cannot borrow *f as mutable`。
  ⚠️ 词间空白要原样 `job.append(&text[idx..start], ..)` 保留，否则多打的空格被吃掉。
- 命令：`help` / `clear` / `tasks|ls` / `add <url> [文件名]` / `pause <id>|all` /
  `resume <id>` / `rm <id>`（不删文件）/ `open <id>` / `settings` /
  `set dir|connections|limit` / `mode safe|trusted` / `plugin list` / `plugin run <p> <cmd>` /
  `cd [目录]`（不带参数 = 打印当前下载目录）/ `history`（列历史命令）/ `ver`。
  输出一律走 `self.term.push`，**不弹 toast、不写状态条** —— 终端页自己就是输出面板。
- **启动横幅只剩一行提示**（`LineKind::Info`）：`输入 help 看可用命令 · Tab 补全 · ↑/↓ 翻历史`。
  最早是照 PowerShell 的 `Windows PowerShell 5.1` + `Copyright (C) ...` 摆了两行，
  第一行写 `ADL 终端 <版本>`；用户 m14683 说「终端的最顶上的哪个 adl终端版本0.1.0可以删了」——
  版本在设置页和 `ver` 命令里都能看到，开机第一屏更希望直接看到「能敲什么」。
  `clear` 现在只保留这一行（`truncate(1)`），`LineKind::Banner` 仍留给 `help` 的小节标题用。
- **`help` 抄的是 `Get-Help` 的形状**：`主题` / `简短说明` / `详细说明` / `参数` /
  `联机帮助` 五个小节标题，正文两空格缩进、同色系，**没有色块、badge、圆角卡**。
  这是照用户 m12534 的实测截图改的：真 PowerShell 的 help 输出里，正文和小节标题几乎同色，
  只有小节头略亮一档；我们第一版那种"卡片 + 彩色标题"反而离得更远。
- 历史上限 500 行，`↑/↓` 翻历史，`Esc` 清空当前输入。
- **`help` 的命令表从 `TERM_COMMANDS` 常量生成**，与 Tab 补全共用一份 —— 两处各写一遍
  一定会出现"补得出来但 help 里没有"的命令。`cd`/`history`/`ver` 就是补进这个常量之后
  才想起来要实现的（补全的候选是死的会很难受）。
- **输出分级**：`Banner`（横幅/小节标题，最亮）/ `Echo`（回显）/ `Out`（正常）/
  `Info`（提示）/ `Warn`（警告）/ `Err`（错误）。`Warn` 单独一条是抄 PowerShell 的多流设计：
  「插件命令被 safe 模式挡住」既不是正常输出也不是错误，用红色会像程序出事了。
  配色 `warn = #E8,C4,6F`，对应 PowerShell 的 `WarningForegroundColor = Yellow`。
- **提示符是 `PS ADL>`**（用户 m15179 定的），`PS ` 用青绿、`ADL>` 用蓝。历史回显也
  带同样的提示符（不是第一版那个光秃秃的 `>`）。这个形状的出处是
  `InitialSessionState.cs:4885` 的 `DefaultPromptFunctionText`：
  `"PS $($executionContext.SessionState.Path.CurrentLocation)$('>' * ($nestedPromptLevel + 1)) "`
  —— 我们保留了 `PS ...>` 的骨架，把"当前路径"换成了固定的 `ADL`（理由见上文
  「提示符最终定成 `PS ADL>`」）。

🔴 **两个 egui 输入坑（都实测踩过）**：

1. **Enter 必须在建 `TextEdit` 之前读**。单行 `TextEdit` 收到回车会
   `consume_key(Enter)` 并 `surrender_focus`，等它返回之后再
   `ui.input(|i| i.key_pressed(Enter))` 永远是 `false` —— 第一次回车直接丢键。
   所以在 `ui.horizontal` 之前先把 `enter/up/down/esc` 一次读出来。
2. 判断"输入框是活动的"要用 `te.has_focus() || te.lost_focus()`：回车那一帧焦点已经
   交还了，只看 `has_focus()` 会漏掉这一下。

🔴 **另一个坑不在 egui，在自动化验证**：`WScript.Shell.SendKeys('help{ENTER}')` 里的
`{ENTER}` 与 `keybd_event(0x0D)` **不是等价路径**。实测把 `help` 和 `{ENTER}` 一起
SendKeys 时文字进去了、回车丢了（截图上输入框里躺着 `help` 但没有任何回显）；改用
`keybd_event` 发真键盘事件才提交。用合成键验证"输入框能不能用"时，先确认回车送得进去。

### 13.14.1 Tab 补全

用户要的是"抄 PowerShell"，而 PowerShell 最核心的交互其实不是配色，是 **Tab 补全**。

- **单行 `TextEdit` 默认把 Tab 当"切焦点"用**（`EventFilter.tab = false` 是默认值，
  `builder.rs:148` 的注释就写着 `// tab is used to change focus, not to insert a tab
  character`）。所以必须 `.lock_focus(true)`（= `event_filter.tab = true`）把这个键抢过来，
  否则一按 Tab 就跳到窗口右上角的按钮上去了。
- ⚠️ `EventFilter` 里 `true` 的语义是**"这个键归我，别拿去移动焦点"**，不是"插入字符"。
  设成 `true` 之后 Tab 事件仍然照常出现在 `ui.input()` 里（`memory/mod.rs:582` 的
  `if !event_filter.matches(event)` 才是焦点切换的判断入口），所以拿得到。
- **Tab 仍然要在建 `TextEdit` 之前读**，和 Enter 同一个理由。
- **候选存整行、不存片段**：`term_candidates(input)` 返回 `vec![整行候选]`，所以
  `plugin l` 一次补成 `plugin list`，而不是把 `plugin` 吃掉只剩 `list`。
- **循环补全**：第一次按 Tab 时把候选算好存进 `Terminal::comp: Option<Completion>`，
  后面每次只推进 `idx`（`(idx + 1) % cands.len()`）。不能每次重新算 —— 第二次算的时候
  输入框里已经是补完的结果，候选集会变，越补越乱。
- **打字要作废候选**：`if te.changed() { self.term.comp = None; }`。否则打完字再按 Tab
  会拿上一次的旧候选把新输入整个顶掉。`↑/↓` 翻历史、`Esc` 清空同样要作废。
- 补全范围只到第二级（`plugin list|run`、`set dir|connections|limit`、`mode safe|trusted`、
  `pause all`、`tasks ls`）。再往下是插件 id、任务 id，都是动态的，硬补没意义。

🔴 **验证 Tab 补全时别被"旧帧"骗**：第一次截图拍到的输入框里还躺着 `plug`，看着像
补全没生效；实际上补全已经改了 `input`（加临时 `ADL_DEBUG_TERM` 打印能看到
`input="plug"` → `input="plugin"`），只是那一帧截图早于重绘。**先打一个诊断输出确认
事件到没到，再看画面**，比反复调截图时机快得多。

🔴 **`keybd_event` 发 Tab 之前要 `AppActivate`**：窗口没在前台时键事件会送给别的窗口，
表现为"Tab 完全没反应"。同一个坑在 `[Scr]::Wheel` 上已经踩过一次。

### 13.15 长列表虚拟滚动

用户原话：「还有就是性能优化，比如虚拟滚动那些的。」

任务列表是唯一会长到几百行的列表（历史任务一直累积），一帧一帧全画出来在滚动时明显卡。
`adl_ui::table::virtual_table(ui, cols, row_count, |ui, i, widths| ...)`
（`crates/adl-ui/src/table.rs`）内部用 `ScrollArea::vertical().auto_shrink([false, false])
.show_rows(ui, pitch, row_count, ...)`，只画视口内的行；`pitch = row_h + 4.0`，
`header()` 仍画在滚动区上方。

- **三层"跳过页面级 ScrollArea"**：`fn ui()` 里 `Terminal | Tasks | Notices` 三个页签
  **不走**外部那层 `ScrollArea`，各自 `return`。理由不同：
  - 终端：输入行不能被两层滚动切掉（见 §13.14）；
  - 任务列表 / 消息：`show_rows` 必须自己拿到滚动区才知道视口在哪，外面再套一层
    会让内层的 `max_height` 变成无穷大、虚拟化失效。
- **消息页不做变高虚拟化**：条数被 `MAX_KEEP = 200` 卡住，只是把顶部统计卡移出滚动区
  （统计卡不该跟着消息滚走）。真要支持几千条再上看固定行高的方案。
- ⚠️ 虚拟化之后**行内不能放高度可变的东西**（比如会换行的 `label`）：
  行高靠 `row_h` 算，实际更高就会被裁。任务列表的文件名走 `table::truncated`
  （单行 + `on_hover_text`），正是这个约束下才站得住。

### 13.16 状态条、系统下载目录、插件能力扩展、压缩包安装

**状态条改成浮动小条**（用户 m16664：「顶上这个小提示有点突兀。就是感觉跟其他的有点
不适配」）

原来是 `egui::Panel::top("adl_statusbar")` 铺一条**通栏方角**的浅色带 —— 周围全是圆角
卡片，只有它是满宽硬边，一眼就看出来是"贴上去的"。现在换成和右下角 toast 同一套形态：

```rust
egui::Area::new(egui::Id::unique("adl_statusbar"))
    .order(egui::Order::Middle)
    .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 54.0))
    .fade_in(false)          // 见下
    .interactable(false)
    .show(&ctx, |ui| { /* 圆角 8 + 1px 描边 + 左侧 r=3.4 圆点 + 完成/失败 + 正文 */ });
```

- 顶部居中、**宽度随文字自适应**，不再占满一行；圆角 8 + 描边 + 左侧色点与 toast 同构，
  区别只有"锚在顶部"和"不接收鼠标"（`.interactable(false)`）。
- 🔴 **`.fade_in(false)` 是必须的**：`Area` 建好 ui 之后自己会 `multiply_opacity` 做入场
  淡入，和本项目的 `alpha` 淡出叠乘会显得发虚（toast 那边踩过同一个坑）。
- 🔴 `Area::show` 的第一个参数是 `&Context`，写 `ctx` 会报
  `error[E0308]: expected &Context, found Context` → `.show(&ctx, ...)`。
- 淡出仍是 `STATUS_SECS = 6.0` 最后 `STATUS_FADE = 0.45` 线性降到 0，`alpha < 1.0` 时
  每帧 `request_repaint()`（窗口静止也要继续画，否则停在半透明）。

**默认下载目录 = 系统的「下载」文件夹**（用户 m16664：「默认下载地址就是 windows 自带的
指定的下载地址（mac那些也是）」）

- `adl_app::config::system_download_dir() -> Option<PathBuf>`：Windows 走
  `SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, ..)` + `CoTaskMemFree`；
  Linux 读 `~/.config/user-dirs.dirs` 的 `XDG_DOWNLOAD_DIR`（支持 `$HOME` 前缀），
  其余回退 `$HOME/Downloads`。
  **不能拼 `C:\Users\<name>\Downloads`** —— 这个目录可能被 OneDrive 或各种"优化工具"
  搬走，只有已知文件夹 API 知道真实位置。
- `Config::default().dir` 用它（失败才退回 `"."`）；`dir_path()` 在 `dir` 为空串时也用它，
  于是 `config.toml` 里 `dir = ""` 就是"跟随系统"。
  `"."` 的问题很具体：双击 exe 时它是 exe 所在目录，从终端启动时它是终端的工作目录 ——
  同一个软件两处下到不同地方，用户只会以为"文件丢了"。

**插件能力扩展**（ffmpeg 插件的前置，用户 m16664 第②条）

旧项目 aria2-harness 的媒体转换插件要 `exec` / `fs.exists` / 知道自己装在哪儿，
这三样 M3 都没有，所以先补宿主：

| op | 权限门槛 | 说明 |
|---|---|---|
| `pluginDir` | 无 | 返回 `HostCtx.plugin_dir`（插件常要调随包分发的 `bin/ffmpeg.exe`） |
| `fs.exists` | trusted + `fs_read` | `{path} → {exists}` |
| `fs.writeBytes` | trusted + `fs_write` | base64 进、字节落盘（`fs.write` 只收 `&str`，写不了媒体文件） |
| `exec` | trusted + `declared.exec` | `{program,args,cwd,timeoutMs} → {ok,code,timedOut,stdout,stderr}` |

- `run_process()` 用 `std::process`（插件跑在各自的 OS 线程上，`invoke_sync` 那条路没有
  async 运行时）。Windows 必须加 `creation_flags(CREATE_NO_WINDOW = 0x0800_0000)` ——
  GUI 是 `windows_subsystem`，子进程默认会闪一个黑框。
- **stdout/stderr 各起一个线程 `read_to_end`**：不读的话子进程写满管道缓冲就卡死，
  然后被超时 kill 掉，看起来像"ffmpeg 卡住了"。
- 超时 `try_wait()` 25ms 轮询 + `kill()` + `wait()` 回收，`timeoutMs` 夹在 1s~1h。
- `path_allowed()` 支持 **`"*"` 通配**：媒体插件的输入输出在用户任意目录，写死前缀没法用；
  它本来就要 `exec`，再拿路径白名单当安全边界是自欺欺人。
- 🔴 **`run_process` 的返回 json 必须带 `"ok": true`**。JS 侧 `adl.exec` 的形状是
  `const r = ...; return (r && r.ok) ? r : { ok: false }` —— 宿主不回 `ok` 时它认为
  "程序没起来"，转码明明成功却报「ffmpeg 起不来：未知错误」。这个 bug 藏了两轮，
  因为失败信息本身看起来非常合理。

**`HookPoint::Action` / `Command`**（用户主动触发、不在下载管线里）

- 加进 `enum HookPoint` 并纳入 `needs_transform()`：manifest 里不声明
  `[[hooks]] point = "onAction"` 的话 `active_hooks` 是空的，插件页会显示"没挂任何 hook"，
  而 `ui.collect()` 又只在 trusted 下输出 actions —— 两边不一致会让人以为插件坏了。
- 任务行「⋯」菜单里插一条每个 `place == "task"` 的插件动作
  （`snapshot["actions"]` → `run_task_action(plugin, action, task_id)`）。
- 🔴 **`run_task_action` 必须丢子线程**：`PluginHooks::run_action` 是同步等 JS 返回的，
  而转码一个 1 GB 视频要几分钟，在 UI 线程直接调整个窗口就冻住。状态条先给
  「已交给插件处理」，完成/失败由 `pending_notices` 通道回到消息中心。
- payload 主动带上 `taskId/url/name/path/dir/status/total`：插件的 `getTask` 还是空实现，
  它自己拿不到全局任务表。

**从压缩包安装插件**（用户 m16664：插件以压缩包传到 GitHub Releases，ADL 侧下载解压，
「记得安装完成后删除压缩包」）

`crates/adl-gui/src/install.rs`：

- `install_zip(zip_path, root) -> Result<Installed, String>`：找 `plugin.toml`
  （**根目录或第一层子目录都认** —— GitHub 打的包常多套一层 `<repo>-<tag>/`）→
  用 `adl_plugin::Manifest::parse` 取 `id`（借插件自己的解析器，别再写一份 TOML 规则）→
  目标 `plugins/<id>/` 已存在就报「先卸载再装」→ 解包 → **`remove_file(zip_path)`**。
- `safe_join()` 挡 zip slip：只接受 `Component::Normal` / `CurDir`，且最后
  `out.starts_with(base)` 再确认一次（`../evil`、`C:/Windows/...`、`/etc/passwd` 全拒）。
- 解包中途失败 `remove_dir_all(dest)` 回滚，不留半个插件。
- 依赖：`zip = { version = "9.1.2", default-features = false, features = ["deflate-flate2"] }`。
  🔴 **不能开 default**：会拉 `bzip2`/`lzma`/`ppmd`/`zstd`/`aes-crypto`，离线环境装不上。
- 🔴 `zip 9.x` 的 `ZipFile::name()` 返回 `ZipResult<Cow<'_, str>>`，不是 `&str`。
- 🔴 单测不能用 `std::env::temp_dir()`：本机 `%TEMP%` 对 Rust 进程是拒绝访问
  （`Os { code: 5 }`），用 `CARGO_MANIFEST_DIR/../../target/test-tmp`。
- 选文件用 `platform::pick_file()`（Windows `GetOpenFileNameW`），与 `pick_folder` 一样
  是**模态阻塞**的，整条"选文件 + 解包"链路丢 `std::thread` + mpsc，UI 只收结论。

### 13.17 Linux / BSD 的构建前置（已补）

`platform.rs` 的 Win32 部分早就用 `#[cfg(windows)]` 隔离了，但**依赖声明**本身还有两处
在非 Windows 上会直接编不过，本轮补上：

- **`eframe` 的 `x11` / `wayland`**（`crates/adl-gui/Cargo.toml`）：这两个本来在
  `eframe` 的 `default` 里，我们 `default-features = false` 时一并关掉了 →
  Linux 上 `winit` 建不出窗口，启动即 panic。它们对 Windows / macOS 是空操作
  （内部按 `cfg(unix)` 才编 `x11-dl` / `wayland-client`），所以**无条件开着**。
- **`tray-icon` 的 `ksni` 后端**：`tray-icon-0.25.1/src/lib.rs:128` 有
  `compile_error!("either the \`libappindicator\` or \`ksni\` feature must be enabled on Linux and BSD")`，
  而我们是 `default-features = false`。补一张只对
  `cfg(all(unix, not(target_os = "macos")))` 生效的表加 `features = ["ksni"]`
  —— 选 `ksni` 不选 `libappindicator`：前者是纯 Rust（zbus/DBus StatusNotifier），
  不用发行版装 GTK3 / libappindicator / libxdo；后者会连带 `muda-gtk3`。
- 🔴 **`[target.'cfg(..)'.dependencies]` 表必须放在文件最末尾**：TOML 里表头之后的
  裸依赖全都会并进这张表，第一版把它插在 `serde`/`hex`/`zip` 前面，结果这三个
  变成了 unix-only 依赖，Windows 上直接 `cannot find crate serde_json / hex / zip`（31 个错误）。
- `muda` 在 Linux 上仍 `default-features = false` → 走它自己的 `noop` 平台实现：
  菜单项画不出来但**不 panic**。要真能弹右键菜单得引 `gtk3`，那是发行版级 C 依赖，
  暂时不做（托盘图标本身由 `ksni` 提供，可用）。

**验证到了什么程度**（本机只有 Windows，没有 WSL / docker）：

- `rustup target add x86_64-unknown-linux-gnu` 失败：`~/.cargo/config.toml` 把 crates
  源指到 tuna，dist 也走 tuna，而**tuna 镜像缺
  `rust-std-1.99.0-x86_64-unknown-linux-gnu.tar.xz`（404）**；`RUSTUP_DIST_SERVER`
  改不掉（rustup 从 channel manifest 里取 xz_url）。绕法：直接下官方的
  `https://static.rust-lang.org/dist/2026-10-01/rust-std-1.99.0-x86_64-unknown-linux-gnu.tar.xz`，
  解包后把 `rustlib/x86_64-unknown-linux-gnu/` 拷进 `$(rustc --print sysroot)/lib/rustlib/`
  —— 手动补组件，`cargo` 就认得这个 target 了。
  🔴 手动拷进去的组件 **rustup 不知道**（`rustup target list --installed` 仍只列
  `x86_64-pc-windows-msvc`），所以 `rustup update` / 换工具链会把它清掉，得重拷一次。
- 补上之后能跑 `cargo check --target x86_64-unknown-linux-gnu`（不链接）：
  - ✅ `adl-ui` 全绿（egui/epaint 这条链在 Linux 下没问题）。
  - ✅ 单独的 `eframe` 探针（与本项目同样的 features 列表）全绿，
    `wayland-client` / `x11-dl` / `glutin` / `winit` 全部编过 —— 证明 `x11`/`wayland`
    这两个 feature 补对了。
  - ✅ 单独的 `tray-icon` 探针全绿，`ksni v0.3.7` 被正确拉进来 —— 证明
    `compile_error!` 那一关过了，且 Windows 侧不受影响。
  - ❌ `adl-core` / `adl-plugin` / `adl-app` / `adl-gui` 编不过，**卡在 `ring v0.17.14`
    的 build script**：它要调 `x86_64-linux-gnu-gcc` 编汇编（rustls 的加密后端），
    而 Windows 上没有 Linux 的 C 交叉编译器（`cc-rs: failed to find tool`）。
    这不是我们代码的问题，装个 `x86_64-linux-gnu-gcc` 也不解决（后面还要 Linux
    链接器和图形库）。**结论：语法级交叉检查到此为止，真验证必须上真机或 CI。**

### 13.18 队列、任务持久化、搜索筛选排序、插件市场、自动更新

用户 m18583：「先把明显缺口补充了，任务列表可以添加筛选和排序（对了记得默认的下载最顶上
的是正在下载的，而不是已完成的。）批量添加的话可以添加一下多行黏贴。剪切板不要做！……
插件市场仍是空壳，我们不是已经差不多弄好了嘛？软件自动更新的话就接入我们的 github
自动更新吧。浏览器扩展的话可以先等等……不过遗留代码可以先删了。」

#### 13.18.1 任务落盘与恢复（`crates/adl-app/src/tasks.rs`）

- `SavedTask` 把**每任务的全部参数**写进去，不只是 url：`out_name` / `dir` /
  `user_agent` / `referer` / `headers` / `cookies` / `status` / `completed` / `total` /
  `path` / `error` / `added_unix`，全部 `#[serde(default)]`（老文件缺字段不报错）。
  以前重启只能"拿同 URL 重新 add"，登录站点的 Cookie、自定义 UA 全丢。
- 落盘时机**只挑用户看得见的状态变化**：加、开跑、暂停、继续、删除、完成、失败。
  **不跟进度每秒写** —— 进度本来就在 `.adl` 控制文件里，写盘频率降下来磁盘才安静。
- 启动恢复（`restore_tasks`）：`completed` / `failed` 原样保留，其余（downloading /
  queued / paused / 未知）**一律转成 `queued`**。理由：如果原样恢复成 downloading，
  开机就会一口气拉起十几条把带宽打满；转队列后由 `pump_queue` 按上限慢慢放。
- 原子写：先写 `<path>.json.tmp` 再 `rename`，中途崩溃不会留下半个 JSON。

#### 13.18.2 队列与"同时下载"上限（`crates/adl-gui/src/queue_fn.rs`）

- 状态机扩成五态：`downloading | queued | paused | completed | failed`。
  队列上限是 `cfg.max_concurrent_tasks`（默认 3，设置页 1/2/3/5/8/12/16 七档）。
  它和「并发上限（`cfg.connections`：一条任务开几条连接）」是**两个东西**，
  设置页的 hint 里专门写清了。
- 🔴 **`add_task` 里新任务必须先记成 `queued`，再调 `pump_queue`**。最初的实现是
  `status: if queued { "queued" } else { "downloading" }`，而 `pump_queue` 只捞
  `status == "queued"` 的任务 —— 于是"没排队"的那几条**永远不会被任何人启动**。
  症状极有迷惑性：`/status` 显示 `downloading`、速度 0、进度 0，目标目录根本没被创建，
  服务端日志里一条引擎请求都没有。这个 bug 是靠"下完看文件在不在"才抓出来的，
  光看界面会以为在正常下载。
- `pump_queue` 循环里**先把状态改成 `downloading` 再 `launch_task`**，否则下一轮扫描
  又会挑到同一条，死循环。
- `launch_task` **从 `Task` 自己的字段读参数**（不是从 `args`）：排队任务被拉起时
  那个 `serde_json::Value` 早就没了。
- 「继续」不再是"按同 id 的 url 重新 add 一条新任务"，而是把本行改回 `queued`。
  旧做法会让列表里多出一行、原行还挂着「已暂停」，看着像下了两遍。

#### 13.18.3 搜索 / 筛选 / 排序（任务列表顶部工具栏）

- 搜索框匹配**文件名与 URL**（都转小写），筛选六项（全部/下载中/排队中/已暂停/
  已完成/失败），排序五项（按状态/按添加时间/按文件名/按大小/按进度）。
  选中的筛选与排序写回 `cfg.task_filter` / `cfg.task_sort`，下次启动还是这套。
- **默认排序「按状态」的序是 `downloading(0) → queued(1) → paused|failed(2) → 其它(3)`**
  —— 用户明确要"最顶上是正在下载的，而不是已完成的"。别按 id 排，
  id 序会让刚下完的沉底、老任务浮上来。
- 右侧「全部暂停 / 全部继续」两个批量动作。`right_to_left` 布局里要**倒着 add**
  才是视觉顺序（先 add「全部继续」，再 add「全部暂停」）。
- 列表为空时分两种文案：真没任务 vs「没有符合当前筛选条件的任务」——
  后者再点「清空筛选」也找不回来，用户会以为任务丢了。
- `status_style` 补 `queued => ("排队中", #5E6D6B)`：排队态不可见的话，
  用户点了下载看不出反应。

#### 13.18.4 批量添加（多行粘贴）

- 新建下载弹窗的地址框从单行改 **`TextEdit::multiline`**（默认 1 行高，
  输入框里出现换行就长到 5 行），提示「粘贴多行可以一次添加多条」，
  下方实时显示「已识别 N 条地址，会一起入队」。
- `do_add` 里 `self.f_url.contains('\n')` 就走 `add_batch`：逐行、去空白、
  跳过空行与 `#` 开头的注释行、**跳过重复行**（从网页复制下来的列表里重复很常见，
  重复入队等于下两遍）。
- 单行时仍然保持"回车即提交"，多行时回车只换行 —— 不然粘贴完最后一下回车就误提交了。

#### 13.18.5 插件市场（`crates/adl-gui/src/market.rs`）

- 清单直接读扩展中心的
  `https://raw.githubusercontent.com/KralisXC/adl-extensions/main/index.json`
  （可用 `cfg.market_url` 换源，留空即默认）。结构：
  `{api_version, plugins:[{id,name,version,description,zip,sha256,size_mb,min_api,needs_trusted}]}`。
- `parse_index` 做三道过滤：`api_version > 本程序 API_VERSION` 直接整体拒绝
  （「索引要求的 API 版本 N 比本程序支持的 M 新」）；缺 `id`/`zip`/`sha256` 的条目和
  `min_api` 超版的条目进 skipped 列表并在界面上说明跳过了几条。
- 安装链路：下载到 `app_data_dir()/cache/<id>-<version>.zip` → `hash_file` 比对
  **sha256（不符即删包并报「插件包校验失败」，绝不解包）** → `install::install_zip`
  （装完它自己删 zip）。
- 界面在「插件市场」页签：清单卡片（`id` · `size_mb` MB · `API n+`）、`needs_trusted`
  的挂「需信任模式」badge、已装的挂「已安装」、安装中按钮变「安装中…」并禁用所有
  其他安装按钮（一次只装一个）。
- 🔴 拿到结果后必须把 `market_rx` / `market_install_rx` 置 `None`：不清的话每帧都
  认为还在等，失败时会变成死循环反复打 GitHub。

#### 13.18.6 软件自动更新（`crates/adl-gui/src/update.rs`）

- 数据源是 GitHub 的 `releases/latest`（`https://github.com/KralisXC/ADL/releases/latest`），
  **不自建版本文件**。三条硬约束：
  1. **只认 asset 里的 `.exe`**。没挂 exe 的 release（例如只挂源码包）退化成
     「打开发布页」，比下一个不知道该怎么装的 zip 强。
  2. 只读元数据、**不做静默更新**：检查是自动的（`cfg.check_update`，默认开），
     下载与替换必须用户点。
  3. 换文件用"**先改名再写回**"：Windows 不允许删正在运行的 exe，但**允许改名**。
     把当前 exe 改名为 `.old` → 拷新的到原路径 → 拉起新进程 → 走正常退出路径。
     拷贝失败就把 `.old` 改回去并报「已回滚」——绝不能把用户搞成"双击没反应"。
     `.old` 留到下次启动由 `cleanup_old()` 删（运行时它自己删不掉自己）。
- `is_newer` 是**分段数字比较**，不是完整 semver。🔴 必须先砍掉 `-`/`+` 之后的部分
  再分段：`0.2.0-beta.1` 里的 `beta.1` 会被当成第四段 `1`，把预发布判成比正式版还新。
- 点「重启并安装」后：`swap_and_spawn` → `self.closing = true` +
  `ViewportCommand::Close`。**不能直接 `exit`** —— 会跳过配置落盘，还会和刚拉起的新
  进程抢单实例锁。
- 下载校验：`expect_size > 0` 时字节数不符直接丢弃并报「安装包大小不符」。
  GitHub 的 release asset 没有独立的哈希字段（`digest` 只在 API 里给），
  所以这里只做长度校验；插件市场那边有 `sha256` 字段，那边才做真校验。

#### 13.18.7 清理与实测

- 删掉 `web/`（Vue 遗留 8 个文件）—— 用户「遗留代码可以先删了」。
  `static_server.rs` 更早之前就删了，README 里那段历史说明保留。
- 实测：`POST /add` 连加 4 条（上限 3）→ 3 条立刻开跑、第 4 条 `queued`，
  跑完 `pump_queue` 自动接上，四条全部 `completed`，文件齐全；
  强杀进程重启 → stderr `[tasks] 从 tasks.json 恢复了 4 条任务`，四条状态完整。
- `cargo test --release -p adl-core -p adl-plugin -p adl-app` → 8 / 68 / 13 全绿；
  `cargo test --release -p adl-gui --bin adl-gui` → 7 passed（install 2 + market 2 +
  update 3）。

### 13.19 插件目录固定、设置草稿模式、托盘与程序图标

这一批全是「用起来不对劲」的细节，改动零散但每条都踩过坑。

#### 13.19.1 插件目录固定为 exe 同级 `plugins/`

用户 m19629：「我们的插件储存位置还是直接固定吧（放在 exe 同根目录的 plugins 文件夹）」。
于是 `Config::plugin_dir` 字段、`plugin_dir_opt()`、`plugin.toml` 模板里那一行、
设置页的「插件目录」输入框全部删掉，只留：

```rust
// crates/adl-gui/src/plugins.rs
pub(crate) fn plugins_root() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("plugins")))
}
```

- 设置页改成只读显示「插件目录：`<绝对路径>`」，省得用户怀疑插件装到哪去了。
- 终端 `settings` 命令同样打印这个路径。
- CLI 的 `--plugin-dir` 保留，那是开发/测试用的临时覆盖，不是用户配置。
- 🔴 **插件必须跟着 exe 走**：改完之后 `E:\ADL\target\release\plugins\` 是空的，
  复制 exe 之后要一并 `Copy-Item 'E:\ADL\plugins\*' 'E:\ADL\target\release\plugins\' -Recurse`，
  否则界面上一片插件都看不见、`build_hooks` 也不加载任何 hook。

#### 13.19.2 GitHub 自动更新的 406

用户 m19629：「github自动更新的话现在获取的是返回http 406」。

根因：`https://github.com/KralisXC/ADL/releases/latest` 是**网页端点**，浏览器请求会
302 到 HTML；非浏览器 UA 直接被 GitHub 回 406。改用 API 端点：

```rust
pub const DEFAULT_RELEASES_API: &str = "https://api.github.com/repos/KralisXC/ADL/releases/latest";
```

`fetch_latest()` 按状态码分派文案，不再一律「GitHub 返回 HTTP N」：

| 状态 | 文案 |
|---|---|
| 404 | 这个仓库还没有发布任何 release |
| 406 | GitHub 拒绝了这次请求（406）…（提示改 API 端点） |
| 403 / 429 | GitHub 接口调用太频繁了，过一会儿再试 |
| 其它非 2xx | GitHub 返回 HTTP `{code}` |

另外 `parse_release` 的错误里只要提到 `tag_name`，一律翻成「这个仓库还没有发布任何 release」——
因为 `api.github.com/.../releases` 在零 release 时返的是 **200 + `[\n\n]`**，
不是 404，光靠状态码分不出来。

#### 13.19.3 设置页草稿模式（改绿 / 原黄）

用户 m19629：「我们在设置直接改的是预更改，点了保存才是正式更改（改了就是绿色的
（原来的可以显示黄色））」。

- `App` 里所有设置项都本来是草稿字段（`s_dir`/`s_conn`/…），这次把剩下五个
  「改一下就立刻 `cfg.save()`」的补上：并发上限、限速、同时下载、启动时检查更新、
  关闭行为。现在**只有「保存设置」一处落盘**。
- `fn settings_dirty_count()` **每帧现算**，不缓存脏标记：把值改回原样时计数必须自己减回去，
  缓存一个 `dirty: bool` 就得在十几个地方记得清。
- `fn settings_bar()` 画在页面级 `ScrollArea` **外面**（`main.rs` 里 `rule(ui)` 之后、
  `let pf = ...` 之前），否则一滚就跟着跑。左边「没有未保存的更改」/「已更改 N 项」，
  右边 `right_to_left` 里**先 add「保存设置」再 add「取消」**才是视觉顺序。
- 卡级高亮：`fn dirty_title(ui, title, dirty)` —— 改过的卡标题用 `pal().accent` + 挂
  「已修改」badge；原值用 `widgets::hint_was()` 画成 `pal().warn` 的小字「原：16」。
  🔴 **用 `warn` 不用 `muted`**：灰色会被当成又一条 hint 略过。
- `adl_ui::form::Field` 加 `mark: Option<&'a str>` 与链式 `.mark(orig)`：`form()` 里
  标签变强调色、控件下面补一行「原：xxx」。私有 getter 必须叫 `mark_of` 而非 `mark`，
  否则与链式构造器同名，`&mut Field` 上调用会解析成构造器，报
  `E0599: form::Field<'_> is not an iterator`。
- 🔴 **`segmented` 的交互 id 必须带 `id_salt`**：原来每格是 `ui.scope_id().with(("seg", i))`，
  而同一张页面里所有卡片的 `scope_id()` 完全相同 → 「并发上限」和「同时下载」两行的格子
  逐格撞车，点一个另一个跟着动（用户 m21220 报的真 bug）。签名改成
  `segmented(ui, id_salt: &str, current, items)`，四个调用点各给一个 salt。
- `segmented` 每格补无障碍信息，供 UI Automation 用：
  ```rust
  resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, on, *label));
  ```

#### 13.19.4 `accesskit` feature（自动化验证的前提）

`eframe` 的 `accesskit` 在 `default` 里；我们 `default-features = false` 时它一并被关掉，
后果是**egui 界面在 Windows UI Automation 里完全不可见** —— 只能截图 + 猜坐标。
本机 DPI 150%、窗口物理原点每次启动都变（实测出现过 38/114/304/501 四种），
猜一次错一次。feature 列表里显式加上 `"accesskit"` 之后，
`Snapshot(use_ui_tree=true)` 就能按控件名读写：

```
window "ADL 下载器"
├── [#14] (1654,431) 按钮 "保存设置"  [action: click]
├── [#13]..[#7] 单选按钮 "1/2/4/8/16/32/64"（16 selected）
└── [#6]..[#0]  单选按钮 "1/2/3/5/8/12/16"（3 selected）
```

这比任何像素法都可靠，**以后要自动化点界面先确认这行 feature 还在**。

#### 13.19.5 运行时数据全部搬到 exe 同级 `data/`

用户 m21598：「除了默认下载位置是放在win自动那边，其他的数据全都放我们自己的文件夹里面」。

- `adl_app::config::app_data_dir()` 重写：先试 `current_exe().parent()/data`，
  **能不能写靠实写一个探针文件 `.adl-write-probe` 判断**（`fn dir_writable`），
  不看 ACL —— 有 Deny ACE、只读卷、OneDrive 占位文件这些情况光看权限位判断不出来。
  写不进去才回退 `%LOCALAPPDATA%/ADL` → `$HOME/.local/share/adl` → cwd，
  并打印一行提示。`OnceLock` 缓存，避免每次调用都建探针。
- `config_path()` 仍然**优先认 exe 同级的裸 `config.toml`**（早期便携模式，老用户升级不受影响），
  否则用 `data/config.toml`。
- 跟随生效（都走 `app_data_dir()`）：`config.toml` / `history.json` / `tasks.json` /
  `notices.json` / `plugin-settings/` / `cache/`（插件市场）/ `update/`（更新包）。
- 默认下载目录不变：仍是 `system_download_dir()`（Windows 是
  `SHGetKnownFolderPath(FOLDERID_Downloads)`）。
- `Config::save()` 的错误信息全部带上具体路径，且 **`rename` 失败时退回直接覆盖写**：
  目录有 Deny ACE、只读卷、杀软占句柄时改名会失败，但 `fs::write` 往往仍可行。
  两路都失败才报「保存到 {path} 失败: {write_err}（改名也失败: {rename_err}）」。
  用户 m21507 报的「保存设置 os error 5」就是在这里被修掉的（旧版只给一句光秃秃的
  `拒绝访问`，且数据还在 `%LOCALAPPDATA%`）。

#### 13.19.6 托盘图标：GUID 身份、透明图标、失败兜底

- `TRAY_GUID`（`0x4144_4c31_0000_4000_8000_0000_0000_0001`）：不传 GUID 时托盘的
  身份是「exe 路径 + 进程序号」，每次启动都是新图标，用户拖出溢出区之后下次又回去。
- `make_icon()` 原先画的是**满幅不透明方块**（alpha 全 `0xFF`），托盘里就是一块青色方片。
  重写成圆角矩形 SDF + 向下箭头，圆角外 `alpha = 0`，并拆出 `icon_rgba(size)` 让
  托盘图标（32）与窗口图标（64）共用同一套几何。
- 🔴 **`tray-icon 0.25.1` 会把 `NIM_ADD` 的失败完全吞掉**（`platform_impl/windows/mod.rs:159-162`：
  `if !register_tray_icon(...) { /* 等 TaskbarCreated 重注册 */ }`），所以 `build()`
  永远返回 `Ok`。`build_tray()` 因此拆成两层：先带 GUID 建一次，确认真的注册上了就返回；
  没注册上才退回不带 GUID 的老式 `hWnd + uID` 身份再试一次。
- 🔴 **判据不能用 `TrayIcon::rect()`**（踩过：这一版让图标彻底消失）。`rect()` 内部走
  `Shell_NotifyIconGetRect`，而图标被折叠进**溢出区**（任务栏那个 `^` 后面）时它恒定返
  `E_FAIL`。于是注册成功也被判失败 → `build_tray()` 丢掉刚建好的实例（`Drop` 里
  `NIM_DELETE` 把图标删掉）→ 再建一个无 GUID 的 → 用户永远看不到图标。
  **正确判据是 `set_tooltip()`**：它走 `NIM_MODIFY`，图标没登记时必然
  `os error 5 (拒绝访问)`，登记了就一定成功，跟图标摆在哪无关。见 `fn tray_registered()`。
  `rect()` 只在注册成功后用来"猜"图标是不是在溢出区（写进日志给人看，不当判据）。
- **为什么注册会失败**（实测结论，对排查同类问题有用）：`Shell_NotifyIconW(NIM_ADD)`
  在 **Low 完整性级别**（`S-1-16-4096`）的进程里返回 `FALSE` + `GetLastError() = 5`
  （`ERROR_ACCESS_DENIED`）；同样的代码在 Medium（`S-1-16-8192`）下成功。
  与 GUID、图标像素、ACL、Job 的 `uiRestrictions` 都无关 —— 同一个 Job 里的 pwsh
  明明 `uiRestrictions = 0x00003FFE` 却注册成功，唯一差别就是完整性级别。
  > 这条也是「受限沙箱里看不到托盘图标」的通用解释：不是软件 bug。
- **诊断手段**：release 版 `windows_subsystem = "windows"` 没有控制台，`eprintln!` 全丢。
  `crates/adl-gui/src/logfile.rs` 把启动过程写进 `data/startup.log`（每次启动截断重写），
  第一行就记 `进程完整性级别: S-1-16-xxxx (Medium/Low)`（`platform::integrity_level()`，
  `OpenProcessToken` + `TokenIntegrityLevel` + `GetSidSubAuthority`）。用户报"没有托盘图标"
  时先看这份日志：Low 就是环境限制，Medium 还失败才是代码问题。

#### 13.19.7 程序图标（PE 资源 + 窗口图标）

用户 m21290：「要，一起做」——资源管理器 / 任务栏 / Alt+Tab 都要有图标。

- `crates/adl-gui/assets/adl.ico`：7 个尺寸（16/24/32/48/64/128/256），
  由 `probe/make_icon.py`（Pillow，8× 超采样 + LANCZOS）生成；
  底 `#2E7D6B`、箭头 `#F2F7F6`。
- `crates/adl-gui/assets/adl.rc` 三处必须这么写，否则 rc.exe 静默产出坏资源：
  1. 🔴 **不要 `#include <winres.h>`**：`embed-resource` 只在它自己找 rc.exe 的分支里
     才把 SDK 的 Include 塞进 `%INCLUDE%`，环境里一旦有 `RC` 变量就走另一条路 →
     `RC1015: cannot open include file 'winres.h'`。改用字面量
     `VOS_NT_WINDOWS32 = 0x40004L` / `VFT_APP = 0x1L` / `VS_FFI_FILEFLAGSMASK = 0x3FL`。
  2. 🔴 **必须 `#pragma code_page(65001)`**：rc.exe 默认按系统 ANSI 代码页（本机 936）
     读源文件，中文 `FileDescription` 的 UTF-8 字节会把解析搞崩，
     报 `RC2133: unexpected value in value data`。
  3. 🔴 **资源 id 写 `1 VERSIONINFO`，不能写 `VS_VERSION_INFO VERSIONINFO`**：
     `VS_VERSION_INFO` 是 winver.h 里的宏（= 1），写成字符串后资源名成了字符串，
     而 `version.dll` 按**整数 ID 1 + RT_VERSION** 找，于是属性页里版本字段全空
     （`GetFileVersionInfoSize` 返 `ERROR_RESOURCE_TYPE_NOT_FOUND`）。
- `build.rs` 用 `embed_resource::compile(&rc, embed_resource::NONE).manifest_optional()`：
  `compile` 返回 `#[must_use]` 的 `CompilationResult`，`manifest_optional()` 把
  `NotWindows`/`Ok`/`NotAttempted` 都当成功（找不到 rc.exe 只是没图标、不该编不过）；
  出错也只 `cargo:warning`。依赖写在 `[target.'cfg(windows)'.build-dependencies]`。
- 窗口图标是**另一处**：`ViewportBuilder::with_icon(make_window_icon())`（64×64）。
  PE 资源里的图标只有在资源管理器/任务栏/Alt+Tab 用，窗口自己不会自动拿。
- 验证方法（不用打开资源管理器）：
  `[System.Drawing.Icon]::ExtractAssociatedIcon($exe)` 看像素、
  `[System.Diagnostics.FileVersionInfo]::GetVersionInfo($exe)` 看版本字段。

#### 13.19.8 代码签名（自签名，仅供本机）

用户 m22170：「我看运行的时候 win 一直说没签名，要不先签个名？棱汐 risk？」

- 主体 `CN=棱汐 Risk, O=KralisXC`，RSA 4096 / SHA256 / 10 年，EKU = Code Signing。
  `scripts/new-codesign-cert.ps1` 一次生成证书并导出 `certs/adl-codesign.{cer,pfx}`
  （`.pfx` 含私钥，`.gitignore` 已挡 `/certs/` 与 `*.pfx`）。
- 🔴 **装 Root 不能用 `Import-Certificate`**：PS 5.1 在非交互会话报
  `UI is not allowed in this operation.`（该 cmdlet 走 UI 型导入）。
  改用 `certutil.exe -user -addstore Root <cer>`（TrustedPublisher 同理，各一次）。
- 🔴 **`.ps1` 带中文注释必须写 UTF-8 BOM**：PS 5.1 按系统 ANSI（本机 936）读，
  没 BOM 的 UTF-8 中文变乱码 → `Unexpected token ... in expression or statement.`。
  与早前"`.ps1` 只写纯 ASCII"是同一条坑的两种解法。
- 🔴 调脚本必须 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File script.ps1`；
  直接 `& script.ps1` 报「未对文件进行数字签名…UnauthorizedAccess」。
- `scripts/sign.ps1`：从注册表 `KitsRoot10` 拼 `bin\<最新>\x64\signtool.exe`
  （本机 SDK 在 D 盘，写死 C 盘路径找不到）；签完自校验 `Status -ne 'Valid'` 就 throw。
  变量名不能叫 `$args`（PS 自动变量）。
- 时间戳服务器会抖：`timestamp.digicert.com` 偶报
  `The specified timestamp server either could not be reached or returned an invalid response.`，
  重试或换 sectigo/globalsign 即可，不是配置错。
- **自签名治不了 SmartScreen**：SmartScreen 的判据是「文件有没有信誉」而不是「签名有效」。
  截图里已经显示「发行者: KralisXC, 棱汐 Risk」（说明签名链被认出）却仍然拦，
  因为自签名永远拿不到信誉。信誉按文件哈希累积、微软没有人工提交通道；
  真要不弹只有 EV 证书（即时信誉）或 SignPath（免费但要走 CI 且审批自由裁量）。
  当前只有 `CurrentUser` 三个存储，`LocalMachine` 没有 —— SmartScreen 以 SYSTEM 跑、
  看机器级存储，装到机器级也许有一点用，但换机器仍归零。

#### 13.19.9 开机自启动与托盘状态回显

用户 m22520：「记得加一个是否自启动的设置」。用户 m22554：「我使用了管理员权限
打开就有图标了…我的想法是在我们安装的时候就使用管理员权限」。

- **托盘不显示的真正根因：目录被打了 Low 完整性标签。**
  `E:\ADL` 及整个子树的 ACL 里带一条 `Mandatory Label\Low Mandatory Level:(OI)(CI)(NW)`，
  Windows 创建新进程时会**继承父目录的完整性标签**，于是从那里启动的 `adl-gui.exe`
  一律是 `S-1-16-4096 (Low)`。而 `Shell_NotifyIconW(NIM_ADD)` 在 Low 完整性下
  恒定失败并返回 `ERROR_ACCESS_DENIED(5)`，`tray-icon` 又把这条错误吞掉了。
  修法：`icacls E:\ADL /setintegritylevel '(OI)(CI)Medium'`（子项自动继承）。
  改完 `startup.log` 立刻变成 `S-1-16-8192 (Medium)` + `托盘图标已注册（任务栏可见）`。
  🔴 排查这类问题的顺序：先看 `startup.log` 里的完整性级别，再看 `[tray]` 那几行；
  不要一上来怀疑图标格式/GUID/ACL —— 那三样都试过，全不是原因。
- **自启动开关只在 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 写一个值**
  （值名 `ADL`，数据 `"<exe 绝对路径>" --auto-start`）。不需要管理员权限：
  开机自启是每个用户自己的事，写到 HKLM 反而让普通用户改不动、还逼软件提权。
- **状态以注册表为准，配置项只记"意愿"**。`platform::auto_start_enabled()` 用
  `RegGetValueW` 现读；`settings_dirty_count()` 也拿它比，不跟 `cfg.auto_start` 比 ——
  任务管理器「启动」页关掉自启动时只删注册表项、不改 `config.toml`，
  只信配置的话界面会显示"开着"但实际不会自启。
- **`--auto-start` 决定要不要静默起**：出现该参数时第一帧 `ViewportCommand::Visible(false)`
  缩到托盘，不弹主窗口。🔴 前提是 `_tray.is_some()`：托盘没起来还藏窗口 = 用户
  再也叫不出界面（只能进任务管理器）。所以托盘不可用时宁可弹窗。
- **托盘状态回显到设置页**：`build_tray()` 返回 `(Option<TrayIcon>, String)`，
  那句话（`已注册（任务栏可见）` / `没注册上：…（进程完整性级别低时会被系统拒绝）`）
  直接显示在「启动」卡最底下。release 版是 `windows_subsystem = "windows"`，
  stderr 全丢，不这么做用户只能自己去翻 `data/startup.log`。
- `data/startup.log`（`crates/adl-gui/src/logfile.rs`）每次启动截断重写，
  记 `main 开始` / `进程完整性级别` / 单实例锁 / 数据目录 / 插件目录 / `[tray]` 判定 / `[boot]` 静默起。
- **GitHub Actions**（`.github/workflows/release.yml`）：打 `v*` tag 时
  `windows-latest` 上 `cargo build --release -p adl-gui` + `-p adl-app` + 冒烟测试
  → 产物作为 release asset 上传（自动更新只认 asset 里的 `.exe`）。
  同一个 workflow 里留了 SignPath 签名 job（`if: false` 占位）—— SignPath Foundation
  的免费签名**只对 CI 构建产物**签发，没有这条流水线连申请都没法填。

#### 13.19.10 托盘三种点击语义与「启动后显示主界面」

用户 m23062：「单击还是双击都是弹右键菜单，我想的是双击左键可以唤醒这个软件，
右键就是菜单，单击左键没反应」。

- **根因**：`tray-icon` 的 `TrayIconAttributes` 默认 `menu_on_left_click: true`
  且 `menu_on_right_click: true`，Windows 后端在收到 `WM_LBUTTONUP` 时无条件
  `show_tray_menu(...)`（`platform_impl/windows/mod.rs:501-507`），于是单击、双击都弹菜单。
- **修法三处**：
  1. `build_tray_inner` 里 `.with_menu_on_left_click(false)` —— 左键不再绑菜单，
     单击因此自然"没反应"，不需要在别处吞事件。
  2. `fn ui` 里读 `TrayIconEvent::receiver()`，只认
     `TrayIconEvent::DoubleClick { button: MouseButton::Left, .. }` →
     `Visible(true)` + `Minimized(false)` + `Focus`。
  3. `use tray_icon::{MouseButton, TrayIconEvent, ...}`。
- 🔴 `TrayIconEvent::DoubleClick` 是 **Windows Only**（`lib.rs:614-667`）。
- **`show_on_auto_start`**（配置项）：`true` = 开机那次照常弹窗，`false`（默认）=
  缩到托盘后台跑。只在带 `--auto-start` 参数时生效 —— 手动双击永远开窗口，
  否则用户会以为程序没启动。UI 上这项放在「启动」卡第二行，且用
  `add_enabled_ui(self.s_auto_start, ..)` 在"不自启"时灰掉，省得用户以为
  勾这个就能开机弹窗。

#### 13.19.11 最小化时双击托盘唤不出：两处真因

用户 m23610：「最小化后双击左键托盘还是没法唤醒。」

**真因一：最小化时 `ui()` 根本不被调用，没人读托盘事件。**

`eframe` 的 `epi_integration.rs` 里，窗口被最小化或完全遮挡时走
`update_logic_only`，只调 `App::logic(ctx, frame)`，**不调 `App::ui(ui, frame)`**
（`glow_integration.rs:711-742` 的 `if !show_ui { ... update_logic_only ... }`）。
托盘事件轮询原先写在 `ui()` 里 → 最小化后事件堆在 `TrayIconEvent::receiver()`
的 channel 里没人取，表现为"双击毫无反应"。

- 修法：托盘/菜单/唤醒/静默启动四段全部搬进 `fn logic(&mut self, ctx, _frame)`
  （`epi.rs:170` 的 trait 默认空实现）。`logic()` 里只能碰 `ctx`，不能碰 `Ui`。

**真因二：egui 没输入就不重绘，`logic()` 也跟着不跑。**

只有真因一修完还不够：最小化后既没有鼠标事件也没有动画，egui 一帧都不再画，
`logic()` 一样不会被调用。实测证据 —— 最小化时连点托盘十几次，
`data/startup.log` 里一条 `[tray]` 都没有；从外部 `ShowWindow(SW_RESTORE)`
把窗口捞起来之后，积压的事件才被一次读完。

- 修法：`logic()` 开头 `ctx.request_repaint_after(Duration::from_millis(250))`。
  最小化时 eframe 走 `update_logic_only`，不跑 UI 也不提交绘制，代价极低；
  换来托盘响应延迟不超过四分之一秒。

**第三处：winit 的 `set_minimized` 不可靠，要自己打 HWND。**

`ViewportCommand::Minimized(false)` → `egui-winit` 的 `window.set_minimized(v)`
→ `winit/src/platform_impl/windows/window.rs:650-665`：它先把内部 flag 设成
*当前实际*状态（把差异吞掉），再设成目标值；`window_state.rs:372-380` 只在
flag 真的变化时才 `ShowWindow(SW_RESTORE)`。无边框窗口被用户最小化后，
winit 记的状态和 Windows 实际状态常对不上，于是命令发了、`logic()` 也确实跑了
（日志有 `[tray] 双击托盘：唤醒主窗口`），窗口却仍 `IsIconic() == TRUE`、
位置停在 `(-21333, -21333)`。

- 修法：`platform::force_show_main_window()` —— `EnumWindows` 遍历本进程顶层窗口，
  按 `class == "Window Class" && title == "ADL 下载器"` 定位主窗口（⚠️ 不能按
  `MainWindowHandle` 找，那拿到的是 `Winit Thread Event Target`，22×22；也不能按
  rect 大小找，`tray_icon_app` 的 rect 每次都不一样），再
  `ShowWindow(SW_RESTORE)` → `ShowWindow(SW_SHOW)` → `SetForegroundWindow`。
- 还必须**延后**：`logic()` 里发的 `ViewportCommand` 是在 logic 返回后才由
  eframe 依次执行（`glow_integration.rs:735-739`），同步调用会被随后的
  `Visible/Minimized` 按回最小化。`platform::schedule_force_show()` 起子线程，
  先睡 30ms 打一次、再睡 120ms 打一次，最后把"之前/之后是否最小化"写进
  `startup.log`（`ShowWindow` 的返回值不可信，它返回的是上一次的可见状态）。
- 用户 m23767 指定的顺序 `unminimize -> show -> set_focus` 就是这里的三步。
- 三条 egui 命令**仍然保留**，让 winit 内部状态跟着同步，否则它下次自己发
  `SW_MINIMIZE` 时会因为"觉得已经是最小化"而什么都不做。

### 13.21 浏览器接管：单开关扩展 + 桌面端配置 + `adl://` 拉起

用户 m24075：「我们的浏览器插件我想的是特别简洁的，意思就是在浏览器上只有
开启接管和关闭接管和获取页面的这些，就如同 idm，只有开启关闭……其他的我想能
在我们的软件插件连接浏览器插件调整」。用户 m24107：「如果我没开软件但是浏览器
插件开了接管可以直接打开我们的软件」。

分工就一句话：**扩展管"要不要接管"，ADL 管"怎么接管"**。

#### 13.21.1 端口发现：17800 永远应声

`api_server::start()` 先绑配置端口（`cfg.browser_port`，默认 17800）；如果实际
绑到的不是 17800，**再在 17800 上绑一个别名监听器**（绑不上只 `eprintln!`，不致命）。
两个监听器共用同一个 `Arc<Gui>`、同一个 token、同一份 `BridgeCfg`。

`GET /bridge` 返回 `{ok, api, version, port, send_cookies, min_mb, notify_fail, allow_launch}`，
其中 `port` 是**真实端口**。所以：

- 扩展不需要用户填端口；
- 用户把端口改成 17841 之后扩展也不失联 —— 它先问 17800，拿到 17841 再去投递；
- `BRIDGE_API = 1`，将来接口不兼容就 +1，扩展发现值过大只保留浏览器原生下载。

`/bridge` **不要 token**（只读 + 校验 Origin）：扩展刚启动、ADL 刚被拉起时还不知道
token，而那时候正需要它来问地址和配置。

#### 13.21.2 桌面端「浏览器接管」页

`Tab::Browser`（`crates/adl-gui/src/main.rs::page_browser`），四张卡：

1. **本地接口** —— `TcpStream::connect_timeout(127.0.0.1:<草稿端口>, 120ms)` 实测探活
   （不要猜"配了但没生效"），圆点 + `127.0.0.1:port` + 「正在监听 / 没在监听」badge；
   端口 `DragValue(1024..=65535)`，改了就提示「要重启 ADL 才生效」。
2. **接管行为** —— Cookie 转发 / 失败提醒 / 允许拉起，三张 checkbox。
3. **接管范围** —— 「小于 N MB 的下载不接管」，0 = 全部接管。
4. **浏览器扩展** —— 说明 + 「打开扩展目录」按钮 + 当前插件模式。

这一页和「设置」**共用同一条顶部 `settings_bar`**（草稿 + 已更改 N 项 + 取消）：
两者改的是同一份 `Config`，各留一套保存按钮只会让人搞不清存了没。
`Config` 新增五个字段：`browser_port: u16` / `browser_send_cookies: bool` /
`browser_min_mb: u64` / `browser_notify_fail: bool` / `browser_allow_launch: bool`。

#### 13.21.3 `adl://` 协议（扩展拉起 ADL）

`platform::register_url_scheme()` 写 `HKCU\Software\Classes\adl`：
默认值空串 + `"URL Protocol"` 空值 + `shell\open\command = "<exe>" --from-browser "%1"`。
**只写 HKCU**：不需要管理员、不影响别的用户；绿色版首次运行就注册上。
`main()` 里每次启动检查 `url_scheme_registered()`，没注册才写（幂等，也少一次被
安全软件拦的机会）。

`--from-browser` 与 `--auto-start` 分开判断：`boot_hidden = (launched_by_auto_start()
&& !cfg.show_on_auto_start) || launched_by_browser()` —— 被浏览器拉起时**必须静默**
（用户正在浏览器里点下载，弹个主窗口盖上来是纯打扰）。

#### 13.21.4 扩展侧

`browser-extension/` 从"能用的 demo"改成真能上架的东西：

- **极简 popup**：状态圆点 + 一个接管开关 + 「用 ADL 下载当前页」+ 「打开 ADL」。
  端口输入、`测试连接` 全部删掉（搬到桌面端了）。
- 删掉 `options.html` / `options.js` —— 没有可配的东西，留着只会和桌面端打架。
- `manifest.json` 加 `icons`（16/32/48/128，由 `probe/make_ext_icons.py` 从
  `crates/adl-gui/assets/adl.ico` **按尺寸抽帧**，不重新缩放 —— 重缩会把 16×16 的箭头糊掉）。
  🔴 **不写 `key`**：扩展要发到 Edge 商店（用户 m24576 已在合作伙伴中心建了草稿），
  商店自己会给扩展分配公钥和 ID；本地塞一个 `key` 反而和商店版本冲突，
  导致"加载解压缩的扩展"和商店安装是两套 ID、storage 不互通。
- `background.js` 的 `getBridge()` 是唯一配置来源，`chrome.storage.local` 只存
  `enabled` 和 `lastPort`（后者只省一次探测，不作数）。
- `chrome.downloads.onCreated` 里按 `min_mb` 决定接不接管；投递失败
  `POST /notify` 让用户在 ADL 消息中心看见（扩展控制台的 `console.warn` 没人会翻）。
- ADL 没在跑：先 `GET /bridge` 问策略，`allow_launch` 不为 false 才
  `chrome.tabs.create({url:"adl://open"})`，然后 **500ms × 24 次**轮询等它绑定端口。

#### 13.21.5 实测

- `GET :17800/bridge` 与 `:17841/bridge` 都返回 `"port":17841`（别名监听生效）。
- `Start-Process 'adl://open'` → ADL 被拉起，`startup.log` 出现
  `[browser] 已注册 adl:// 协议` + `[boot] 已缩到托盘`，API 绑在 17800。
- 注册表确认：`HKCU\Software\Classes\adl\shell\open\command` =
  `"E:\ADL\target\release\adl-gui.exe" --from-browser "%1"`。
- 从 17800 用 token `POST /add` → `{"id":1,"ok":true}` → `completed` 325754 B。

### 13.22 安装包（Inno Setup）

用户 m23062 说「Inno Setup 我是有的在 D:\Inno Setup 7 这个地方」，m24576 又说
「到时候安装自动安装到 edge 这个插件」。两块合起来就是一个正经的 Windows 安装器。

#### 13.22.1 为什么按当前用户装，而不是 Program Files

`PrivilegesRequired=lowest` + `DefaultDirName={localappdata}\Programs\ADL`。
用户 m22554 当时的想法是「安装的时候用一次管理员权限」，这确实是装到
`Program Files` 的常规做法，但我们不能这么做，原因在 `data/`：

程序把配置、任务表、`startup.log`、插件设置、市场缓存、更新包全放在
**exe 同级的 `data/`** 里（用户 m21598 明确要求「其他的数据全都放我们自己
的文件夹里面」）。装到 `Program Files` 的话普通用户写不进去，
`config::app_data_dir()` 里的写探针会失败 → 回退到 `%LOCALAPPDATA%\ADL`
→ 用户刚要求的「数据放自己文件夹」当场被破坏，而且界面上不会有任何提示。

按用户装还顺带省掉 UAC：装的时候一次都不弹。代价是不能被多个用户共享 ——
对这个软件（单用户下载器）来说不是问题。

想改成机器级安装：把 `adl.iss` 顶部的 `#define InstallScope "user"` 改成
`"machine"`，脚本里对应的 `[Setup]` 分支会自动切到 `PrivilegesRequired=admin`
+ `DefaultDirName={autopf}\ADL`。

#### 13.22.2 打包用白名单，不打包 `target\release`

`scripts\build-installer.ps1` 把东西先拷到一个干净的 `dist\stage\`，只放：
`adl-gui.exe`、`adl.exe`、`LICENSE`、`README.md`、`plugins\`（六个随程序分发的
插件，含 media-converter 自带的 68 MB ffmpeg）、`browser-extension\`。
然后清掉 `*.pdb` / `*.bak` / `*.tmp` / `*.old`，再让 ISCC 从这个目录取文件。

直接把 `target\release` 塞进安装包的坏处：里面有几万个中间文件、几个 GB 的
`deps`，还混着 `.pdb` 和早前的测试残留（`config.toml.tmp`、`_mv2.txt` 就是
这么来的）。白名单还有个好处 —— 加文件必须改脚本，不会不知不觉把调试产物
发给用户。

#### 13.22.3 `.iss` 里的三个坑

1. 🔴 **`UninstallDisplaySize=0` 不是合法值**。ISCC 7 报
   `Value of [Setup] section directive "UninstallDisplaySize" is invalid`。
   这个指令只接受"字节数"或"带单位的字符串"，0 不在白名单里。要改显示大小
   就干脆去掉它（Inno 会自己算）。
2. 🔴 **`Tasks: xxx` 参数引用的任务必须真实存在**。`[Tasks]` 里的 `edgeext`
   被 `#if EdgeExtPublished 0` 关掉之后，`[Registry]` 里两行还写着
   `Tasks: edgeext` → `Directive or parameter "Tasks" expression error:
   Parameter "Tasks" includes an unknown task`。**条件编译要把任务定义和
   引用一起包住**，不能只关一边。
3. 🔴 **`.iss` 是 UTF-8 无 BOM 存的，中文没问题**，但 `.ps1` 必须带 BOM
   （同 §13.19.8 那条教训）。`build-installer.ps1` 里因此专门写了
   `[System.IO.File]::WriteAllText($f, $t, (New-Object Text.UTF8Encoding($true)))`。

#### 13.22.4 Edge 扩展的自动安装

用 **`ExtensionSettings`**（按扩展 ID 做子键）而不是 `ExtensionInstallForcelist`：

```
HKCU\Software\Policies\Microsoft\Edge\ExtensionSettings\<扩展ID>
    installation_mode = force_installed
    update_url        = https://edge.microsoft.com/extensionwebstorebase/v1/crx
```

`ExtensionInstallForcelist` 靠 `"1"`/`"2"`/`"3"` 这类序号定位，机器上已经装过
别的强制扩展时很容易把别人的项覆盖掉；`ExtensionSettings` 按 ID 索引，不冲突
（[Edge 策略文档](https://learn.microsoft.com/deployedge/microsoft-edge-policies/extensionsettings)、
[强制安装示例](https://alb.ghostery.com/enterprise-privacy-solutions/documentation/edge)）。

写 `HKCU` 而不是 `HKLM`：Edge 两个位置都读，`HKCU` 下不需要管理员权限，
正好配合按用户安装 —— 全程零 UAC。旧版 `ExtensionInstallForcelist` 在
`HKCU\Software\Policies\Microsoft\Edge` 下同样有效（[Trend 的修复文档](https://success.trendmicro.com/zh-TW/solution/ka-0021157) 里就是这么写的），
但既然我们用 ID 索引的方式，`ExtensionSettings` 更干净。

**`update_url` 必须是商店的 CRX 端点**：自建 update URL 需要额外的
`update.xml`，而 `ExtensionSettings` 的 `override_update_url` 对 Edge 附加组件
网站 URL 是忽略的（[策略文档](https://learn.microsoft.com/deployedge/microsoft-edge-policies/extensionsettings) 原话），所以别指望用它绕开商店。

⚠️ **扩展还没上架前不能开这个选项**：`EdgeExtPublished` 现在还是 `0`，
[Tasks] 与 [Registry] 里那段会被整个编译掉。指向商店的强制安装策略在扩展
未发布时只会让 Edge 报"找不到扩展"，用户还以为是我们装坏了。上架拿到最终
CRX ID 之后，把 `#define EdgeExtPublished 1` 和 `#define EdgeExtId` 一起改掉。

#### 13.22.5 卸载时保留 `data\`

`[UninstallRun]` 先 `taskkill /IM adl-gui.exe /F`（否则 exe 被占用删不掉），
然后 Inno 删自己装的所有文件；`data\` 不在 `[Files]` 里，所以天然留下。
`CurUninstallStepChanged` 在 `usPostUninstall` 弹一句"你的配置、任务列表和日志
还留在 …，这是有意保留的，重装后能接着用"。

注册表清理：`adl://` 的 key 带 `uninsdeletekey` 会被删掉，
`Run\ADL`（开机自启）用 `uninsdeletevalue` 删值。

#### 13.22.6 实测

静默装到 `E:\ADL\probe\install-test`：

```
exit: 0
adl-gui.exe  11,342,880 B   ← 已签名 Valid
adl.exe       3,382,304 B
plugins\  6 个目录（含 media-converter）
browser-extension\  9 个文件（含 icons/ 四个 png）
```

- 直接跑装好的 `adl-gui.exe` → `startup.log` 显示 `数据目录:
  E:\ADL\probe\install-test\data`（**数据跟着 exe 走，没有跑到 %LOCALAPPDATA%**）、
  `[api] 浏览器接管 API 监听 127.0.0.1:17800`、托盘 `已注册（任务栏可见）`。
- `/bridge` 返回 `port:17800`；`/status` 200。
- 杀掉进程后 `Start-Process 'adl://open'` → 装好的那份被拉起
  （`pid 9696 E:\ADL\probe\install-test\adl-gui.exe`），`startup.log` 末行
  `[boot] 已缩到托盘` —— **安装器写的 `adl://` 注册表项能独立工作**，
  不需要先手动开一次程序。
- 卸载：`exit 0`，`adl-gui.exe` 删除、`HKCU\Software\Classes\adl` 消失、
  `Run\ADL` 消失、开始菜单/桌面快捷方式消失，`data\config.toml` 我特意造了一个
  —— **卸载后还在**。

### 13.23 任务多选、`#N` 编号回收、扩展开关挪到图标

这一轮（用户 m24756 / m25107 / m25147）补齐三件"用得久了才发现缺"的东西。

#### 13.23.1 多选管理

任务表最前面加一列 34px 的勾选框（`Column::new("", 34.0)`），原有六列的
`w[i]` 下标全部后移一位 —— 这类"插一列"的改动最容易漏掉某处还在用旧下标
（进度条宽度曾是 `w[2] - 52.0`，要跟到 `w[3]`）。

勾选状态存 **`BTreeSet<u64>`（任务 id）而不是 `BTreeSet<usize>`（行下标）**：
列表每帧都可能因为搜索/筛选/排序重排，存下标等于"勾着勾着勾到别人身上"。
每帧开头用当前快照里的 id 集合 `retain` 一遍，把已经被删掉的 id 清出去，
否则「已选 N 条」会一直挂着一个不存在的任务。

「全选」「反选」放在搜索/筛选工具条里，不放在表头 —— `adl_ui::table::Column`
只有静态标题字符串，为一个复选框去改整个 `table` 的签名不值当。

多选操作条只在 `selected.len() > 0` 时渲染（否则白占 30px 行高）。
批量删除走独立的 `BulkAsk` 弹窗，**不问「记住我的选择」**：那个选项的语义
是"以后删除都按这个来"，批量选择不该顺手改掉单条删除的习惯。
批量删除默认 **不勾**删文件 —— 一次十几条误勾代价太大。

#### 13.23.2 `#N` 编号回收

用户 m25147：「下载了东西之后一定时间清理这个 id 就行了，就是之后的 id
还是会从 1 开始」。

- `SavedTask` 加 `done_unix`（**不是**复用 `added_unix`：大文件可能下了两小时，
  刚下完就该过一会儿清掉，不能因为"添加得早"立刻消失）。下载成功/失败的收尾
  分支各写一次 `t.done_unix = adl_app::history::now_unix()`。
- `Config.auto_clean_completed`（默认 `true`）+ `auto_clean_minutes`（默认 30）。
- `App::run_cleanup()` 在 `fn logic` 里 60 秒节流跑一次：把
  `status ∈ {completed, failed} && done_unix > 0 && now - done_unix >= 阈值`
  的任务从列表里**移走（不删文件）**；**整张列表清空时**才 `next_id.store(1)`。
  只清一部分就归 1 会让新任务和老任务撞号。
- 🔴 `run_cleanup` 必须写在第二个 `impl App` 里，不能写进 `impl eframe::App`：
  后者是 trait 实现，会报 `E0407: method is not a member of trait 'eframe::App'`。
- 🔴 `struct TaskView`（快照）不要加 `done_unix` —— 只写不读会
  `warning: field 'done_unix' is never read`；清理逻辑直接读 `self.gui.tasks`。

实测：列表空了但只删任务时 `next_id` 仍停在 4（清理才归 1）；把阈值调成 1 分钟、
等 100 秒后 `tasks.json` 变成 `{"tasks":[],"next_id":1}`，再 `POST /add` 拿到 `id:1`。

#### 13.23.3 自绘勾选框

🔴 本主题下 `ui.checkbox` **几乎看不见**：egui 0.37 的复选框填充取
`widget_visuals.bg_fill`、描边取 `bg_stroke`（`egui-0.37.0/src/theme/default_style.rs:192-200`），
而 `crates/adl-ui/src/theme.rs` 把 `inactive.bg_fill` 设成了 `accent_soft`（#E2F1ED）、
又没设 `bg_stroke` → 白卡上就是一块极淡的浅青方块。用户以为没有多选功能。

修法：`adl_ui::widgets::check(ui, on)` 自绘 18×18 —— 未选 = 白底 + `muted` 描边，
已选 = `accent` 底 + 白勾（`animate_bool_responsive` 淡入，**不做缩放**，
缩放会让虚拟滚动的每一行各自算一次尺寸、滚动时轻微"呼吸"）；
禁用态压成 `bg`/`line`。

`widgets::checkbox(ui, &mut bool, label)` 是带文字的版本：方块与文字**整行可点**
（没人愿意盯着 18px 的方块戳）。设置页、两个删除弹窗、插件 `boolean` 选项
全部换成它，`crates/adl-ui/src/form.rs` 的 `Field::Check` 也换了。

`CheckboxStyle.checkbox_frame.fill` 不随 checked 变化（provider 只知道 `state`），
所以"勾上=青绿底"没法靠 `add_widget_theme` 解决，只能自绘。

#### 13.23.4 扩展开关挪到图标 + 误接管第三道闸

用户 m24756：「点一下就能直接选择开启接管和关闭接管不用这个页面（左下角添加
一个 on 与 off 就行）」。→ 删掉 popup/options 与 `action.default_popup`，
`chrome.action.onClicked` 直接切开关，角标 `ON`/`OFF` 显示状态。

🔴 **误接管历史下载**（用户踩了两次，一屏 `E_downloadxxxxx` 被塞进 ADL）：
Chrome/Edge 重启后会续传上次没下完的下载、在下载历史页点「重新下载」也会再触发
`onCreated`。原来的 `looksResumed` 三条判据（`exists` / `bytesReceived>0` /
`startTime` 超过 3 秒）不够 —— 续传时 `startTime` 可能被刷成"现在"。

第三道闸：`chrome.storage.session` 记本次浏览器会话的 boot 时刻，
`startTime` 早于它（留 5000ms 余量，SW 唤醒可能略晚于 `startTime`）就当历史丢弃。
🔴 必须用 `storage.session`（MV3 内存级）而不是 `storage.local`：后者持久化，
读到的是"三天前那次开机"，闸永远不生效。

### 13.24 本地接口自动选端口、内置插件按标记判定、扩展改走商店

用户 m26072：「还有图二的这个浏览器扩展其实不用了，到时候我们直接让用户安装
浏览器 edge 的商店插件就行了（也可以留一个备用就是让谷歌其他那些浏览器安装的）。
本地接口的话就自动吧，不用让人调了。还有内置插件都是像终端那种的，其他的都是
已安装插件了。」

#### 13.24.1 本地接口端口自动化

原来 `Config.browser_port` 既是"默认端口"又是"用户可调端口"，设置页摆一个
`DragValue`。问题是它只对**没占用的端口**有效：17800 一旦被别的程序听着（本机
经常是另一个 aria2 前端），`TcpListener::bind` 直接失败，接管整条链路失效，
而界面上还写着 17800，用户完全没法判断为什么连不上。

- `api_server::bind_auto(preferred)`：从首选端口往上**试最多 20 个**，第一个
  绑上的就用。只往一个方向、范围也小 —— 端口号要给人看，扫一大片会让"到底听在
  哪个"变得不可预测。
- `Gui.api_port: AtomicU64` 存**实际**端口（0 = 没起来）。`App::new` 时监听器
  还没建，所以界面不读配置、读这个原子量，`main()` 里 `start()` 返回后才 store。
- `Config.browser_port` 保留，但**只当首选值**（默认 17800），界面上不再出现。
  设置页第一张卡改成只读：`● 127.0.0.1:17801 正在监听` + 「端口自动选：优先
  17800，被占了就顺延。浏览器扩展自己会问出实际端口，不用填。」
- `App.s_browser_port` 整个删掉 —— 连带草稿重置、`settings_dirty_count` 比较、
  `settings_json`/`set_settings` 的键。留着一个永远等于配置值的草稿字段只会在
  "已修改 N 项"里制造幽灵计数。
- 别名监听器保留：实际端口不是 17800 时仍在 17800 上再绑一个，因为**已安装的
  扩展是硬编码往 17800 问的**（`DISCOVER_PORT`），它靠 `/bridge` 回的真实端口
  跳到正确地址。

实测：`Start-Job` 用 `TcpListener(IPAddress.Loopback, 17800)` 占住端口 → 启动 →
`startup.log` 写 `127.0.0.1:17801`，`GET :17801/bridge` 回 `{"port":17801,...}`，
界面显示 `127.0.0.1:17801 正在监听`。

#### 13.24.2 内置插件不再看 id 前缀

原来 `plugins.rs::is_builtin()` 判 `id.starts_with("com.adl.")`。但 `plugins/`
目录里本来就躺着五个用同一前缀的**真插件**（auto-concurrency / block-html /
notify-on-complete / ua-fixer / ui-demo），于是它们永远被当成"软件自带、不给调"，
用户装了也找不到开关。

改成看记录里的显式标记：`v.get("builtin").and_then(|x| x.as_bool()).unwrap_or(false)`。
只有"假装是插件"的页面（终端这种不走 QuickJS 的）在 `collect` 时手工带
`"builtin": true`，其余一律进「已安装插件」组、有开关。

> 语义修正：内置 = **软件自己实现的功能**，不是"名字带我们前缀"。前缀是可以
> 被任何人用的字符串，拿它当权限判据必然出错。

#### 13.24.3 扩展渠道：商店为主，目录备用

用户在 Edge 合作伙伴中心建了草稿条目，扩展 ID 由商店分配
（`ojmgmjjeikafpmldfmlebakickaknmoe`）。所以：

- 「浏览器扩展」卡以商店为主：`const EDGE_STORE_URL` 指向**扩展详情页**（不是
  搜索结果页 —— 结果列表会随排序变化，还可能混进别人的同名扩展），按钮
  「打开扩展商店」走 `platform::open_in_browser()`。
- 解压版降级为「打开扩展目录（备用）」`small_button` + 一句说明，给商店里没有
  的 Chromium 变体（Chrome / Brave）走"开发者模式 → 加载解压缩的扩展"。
- 🔴 `platform::open_path()` 会 `create_dir_all` 且走 `cmd /C start ""`，拿它
  打开一个 URL 会先建一个叫 `https:` 的目录；开网址必须用 `open_in_browser()`。
- `manifest.json` 不写 `"key"`：本地 key 算出的 ID 与商店分配的不一致，加载
  解压版和商店版会变成两套 ID、`chrome.storage` 不互通。

### 13.25 CORS 预检漏了一个自定义头，导致扩展"看起来没连上"

用户 m26472：「额现在插件和软件好像没连上，浏览器插件 on 了下载没弹软件的。」

#### 13.25.1 现象与误判方向

桌面端一切正常：`GET /bridge`、`GET /auto-token`、`POST /add` 用命令行带
`Origin: chrome-extension://...` 打过去全部 200，GUI 也确实弹出了预填好的
「新建下载」。所以第一反应会去猜扩展侧——端口不对？SW 没唤醒？`looksResumed`
把新下载当续传拦了？`blob:` URL 被 `/^https?:/` 拒了？商店版和解压版并存？

这些都是错的。**问题在桌面端，而且不是逻辑，是一行响应头。**

#### 13.25.2 根因

扩展每个请求都带自定义头 `X-ADL-Client: extension`（`background.js:72`，用来在
服务端日志里区分是谁调的）。带自定义头就不再是 CORS 的"简单请求"，浏览器会先
发 `OPTIONS` 预检，并且**必须在预检响应的 `Access-Control-Allow-Headers` 里
看到这个头名**，否则浏览器直接掐掉真实请求，`fetch` 抛 `TypeError`。

而 `api_server::write_resp()` 写的是 `content-type, x-adl-token` —— 漏了
`x-adl-client`。于是：

```
probeBridge() → fetch 抛错 → catch 返回 null
   → getBridge() 返回 null
      → deliver() 先看 policy，拿不到就直接 return false
         → 浏览器自己下，ADL 一声不响
```

角标照样显示 ON（那是 `chrome.storage.local` 的本地状态，跟连接无关），
体感就是"开关开着但没反应"。更坑的是**这个失败在服务端日志里完全看不见**：
预检通过之前真实请求根本没发出，`handle_conn` 一次都没被调用。

命令行 `curl`/`Invoke-RestMethod` 测不出来，因为它们不做 CORS 检查 —— 这也
是为什么我先前那轮"全链路验证"全绿却仍然是坏的。

#### 13.25.3 修法

`write_resp()` 现在把允许头改成两段拼接：

1. 固定兜底：`content-type, x-adl-token, x-adl-client`；
2. **回显浏览器预检里自报的 `Access-Control-Request-Headers`**（小写归一、
   去重）。

第 2 条让扩展以后再加请求头时不用同步改桌面端。回显前过滤字符集
（`is_ascii_alphanumeric` / `-` / `_`、长度 ≤ 64），因为响应头里混进 CR/LF
会被解析成新的头——那是一个注入面。

顺带补了三个头：

- `Access-Control-Max-Age: 600` —— 预检结果缓存 10 分钟，省掉每 30 秒问一次
  策略时的额外往返。
- `Access-Control-Allow-Private-Network: true` —— Chromium 的 Private Network
  Access：公网页面/扩展访问 `127.0.0.1` 时（PNA 全面启用后）需要这个头，
  否则本地接口会被当成"私有网络请求"拦掉。现在不启用，先写着无害。
- `Vary: Origin, Access-Control-Request-Headers` —— 响应内容跟着这两个请求头
  变，不能被中间层缓存成一份复用。

单测钉住三条（`crates/adl-gui/src/api_server.rs` 的 `mod tests`）：
`allow_headers_covers_extension_custom_header`（回归钉）、
`allow_headers_echoes_preflight_request`、`allow_headers_rejects_illegal_names`。

#### 13.25.4 复用教训

- **浏览器扩展 + 本地 HTTP 服务的任何"连不上"，先抓预检。** 判据不是"curl
  能通"，而是"预检响应的 `Allow-Headers` 覆盖了请求里所有非 safelisted 头"。
- 非 safelisted 头包括：任何 `x-*`、以及 `content-type` 只要不是
  `text/plain` / `application/x-www-form-urlencoded` / `multipart/form-data`。
  `application/json` 就是非 safelisted —— 所以发 JSON 也一定触发预检。
- 桌面端看不到请求 = 预检就被拒了，不是"扩展没发"。这两个方向的排查成本差了
  一个数量级，先看预检。

### 13.26 「新建下载」改成 IDM 式独立小窗

用户 m27046 原话：

> 「这个新建的弹窗没有置顶，还是在后台静默弹窗新建下载的……而且我想我们下载东西会
> 多点好几次就是每次弹窗都是一个新建下载（不是固定一个窗口，是可拖动的多个窗口，
> 就如同 idm）这个新建下载可以优化一下，不用这么大，而且可以显示下载的文件和名字
> 那些的（先提前发一个过去获取文件名字那些的然后显示到我们这边新建下载，其他的
> user-agent 那些可以塞到新建下载的高级选项就是开一个手风琴的那种）」
>
> 后续 m27685：「展开了高级选项了之后再收起来会把窗口拉长，需要修复一下，还有我们
> 可以不用这个 win 自带的标题那些，我们就留一个自己的关闭按钮在右上角就行了，
> 就这个新建下载类似于固定大小的卡片一样的就行。」

#### 13.26.1 为什么不能再是 Modal

原来 `show_add_modal` 用 `egui::Modal` —— 它画在**主窗口的绘制层**里，所以：

- 主窗口在浏览器后面 → 弹窗也在后面，用户点了下载"没反应"（m27046 报的就是这个）。
- 一次点三个下载 → 三条都塞进同一个表单，只能一条一条改，没法并排看。

改成真 OS 窗口就都不成立了：`Context::show_viewport_immediate` 每次调用开一个
独立的 winit window，`with_always_on_top()` 压住浏览器，任务栏里能单独切换。

#### 13.26.2 每个下载一个窗，且同一个地址只留一个

`App.add_wins: Vec<addwin::AddWin>` + `add_seq: u64` 取代了原来的
`add_open: bool` 与 `f_url/f_out/f_ua/f_dir/f_referer/f_cookies` 六个字段。
`Gui.pending_prefill` 被**取空**（`std::mem::take`）后一条一个窗口 ——
一次连点三个不同下载就该出现三个窗。

但同一个地址连点几下（用户以为没反应就多点了几次）不该堆出三个一模一样的窗，
所以收到 prefill 时先按 `url.trim()` 查已在开的窗：命中就**只更新字段**
（`out`/`ua`/`referer`/`cookies` 非空才覆盖 —— 浏览器这次带来的是新的，
例如换了账号就是新 Cookie）、清掉 `probed_url` 重新探测、置 `reactivated = true`
让下一帧 `with_active(true)` 把它提到前面；没命中才 `push` 新窗。

#### 13.26.3 预探测：先把文件名和大小拿到，再让人点「开始下载」

窗口一打开就在 `gui.rt` 上跑 `adl_core::probe::probe()`（和正式下载同一个探测
函数，`Range: bytes=0-0`），把三个东西拿回来填进窗口：

| 来源 | 用途 |
| --- | --- |
| `ProbeMeta.content_disposition` → `filename_from_content_disposition()` | 文件名优先取响应头（比 URL 末段准，重定向站点尤其明显） |
| 兜底 `display_name_of_url()` + `sanitize_name()` | 响应头没给的时候从 URL 猜 |
| `Probe::total()` | 右上角 `badge` 显示 `64.0 MB` / `大小未知` |
| `Probe::supports_ranges()` | 提示「服务器支持分段，会用多连接下载。」 |

探测失败**不阻断**（只记 `error` 显示一行红字）：有些站对 `Range: bytes=0-0`
返 403、但普通 GET 能下，这种时候拦着不让点就是帮倒忙。

输入有 **700ms 防抖**：`last_edit` 记最后一次改动时刻，`url != probed_url`
且停手够久才发探测，否则边打字边发请求。

#### 13.26.4 两档固定高度，不做"按内容长高"

🔴 第一版是"内容比窗口高就 `ViewportCommand::InnerSize` 长高、只增不减"，结果
**展开高级选项再收起来，窗口永远停在展开时的高度**（用户 m27685 报的）。
根因：那种写法只能往大里长，收起来时内容变矮，条件不成立，就没人把窗口缩回去。

现在窗口是**两档固定尺寸的卡片**（`addwin::WIN_W/COLLAPSED_H/EXPANDED_H` =
440 / 320 / 520），两个方向都精确落到目标值，而且**只在档位切换的那一帧发一次
`InnerSize`**（每帧发会让用户手动拖拽失效）：

```rust
let want_h = if w.advanced { EXPANDED_H } else { COLLAPSED_H };
if w.size_for != w.advanced {
    w.size_for = w.advanced;
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(WIN_W, want_h)));
}
```

`ViewportBuilder` 侧对应 `.with_resizable(false)` + 三个尺寸都写死，用户拖不动边。

#### 13.26.5 无边框之后的三件事全得自己补

`.with_decorations(false)`（m27685：「可以不用这个 win 自带的标题那些」）之后：

1. **拖动** —— `ui.interact(bar, .., Sense::click_and_drag())`，
   `drag_started()` 时发 `ViewportCommand::StartDrag`，hover 变 `CursorIcon::Grab`。
2. **关闭按钮** —— 右上角 22×22 自绘，hover 才显出 `#C42B1C` 红底 + 白叉
   （和主窗口的 `window_button` 同一套观感）。
3. **背景** —— 🔴 独立 viewport **不继承主窗口的面板/卡片框架**，第一版直接拿主
   窗口主题的 `ink`（深色）画字，落在 eframe 默认清屏色 `rgba(12,12,12,180)` 上
   完全看不见。现在 `draw()` 开头先
   `painter.rect_filled(full, CornerRadius::same(10), pal.bg)` 铺底 + 描边。

#### 13.26.6 复用教训

- **`badge(ui, text, color)` 的 `color` 同时当文字色和底色**（内部
  `color.gamma_multiply(0.12)` 做浅底）。传 `pal.accent_soft`(#E2F1ED) 就成了
  "近白字贴白底"，徽章等于消失。要传 `pal.accent`。
- **`ui.id()` 已废弃** → `ui.scope_id()`（eframe 0.37 会报 deprecated warning）。
- **手绘三角**：simhei 没有 `▸`/`▾` 字形，手风琴箭头必须
  `Shape::convex_polygon` 自己画（收起朝右三点、展开朝下三点，9×9 区域）。
- **自动化测子窗口**：`EnumWindows` 按标题过滤 `新建下载` 能列出所有 add 窗。
  🔴 **杀进程后旧窗口句柄可能还在**（同标题），点它会"没反应" —— 这是我这次
  误判"按钮点不动"的真正原因。每次复测前先确认只有预期数量的窗口。
- `cap.ps1` 只截主窗口；子窗口要自己 `GetWindowRect` + `Graphics.CopyFromScreen`，
  而且 C# 里**不能引用 `System.Drawing`**（PS 5.1 的 `Add-Type` 编不到），
  P/Invoke 只给坐标，截图用 PowerShell 的 `[System.Drawing.Bitmap]`。

### 13.27 先掐浏览器、再投递；新建下载不再常驻置顶

#### 13.27.1 现象：小文件"浏览器下完了我们才弹窗"

用户 m28163：「会出现浏览器下载完成了，然后我们的下载器才弹出来下载（小文件）。
本质问题就是浏览器下载了我们软件才弹出来就是两个一起下」。

根因是**顺序**，不是逻辑：旧的 `onCreated` 是

```
投递（/bridge → /auto-token → POST /add）→ 成功才 cancel + erase
```

投递是纯网络往返，正常情况下十几毫秒，但这条链路上有三个会拖时间的点：

1. `getBridge()` 首次没有缓存时要去探端口；
2. `fetchToken()` 每次拉起浏览器会话都要新取一次 token；
3. ADL 没在跑时 `launchAdl()` 会轮询 **24 × 500ms = 12 秒**等它把接口绑好。

小文件在这段时间里早就被浏览器下完了，用户看到的就是"两份一起下"，
而且浏览器那份还会留在下载列表里（我们 cancel 得太晚）。

#### 13.27.2 修法：cancel 提到投递之前，失败再还回去

```js
// 先掐断浏览器这条（`onCreated` 里最早的一步）
try { await chrome.downloads.cancel(item.id); } catch (e) { ... }

const ok = await deliver(item.url, { size, referer, out });

if (ok) {
  await chrome.downloads.erase({ id: item.id });          // 投递成功：擦掉记录
} else {
  await chrome.downloads.erase({ id: item.id });          // 投递失败：还回浏览器
  await chrome.downloads.download({ url: item.url, conflictAction: "overwrite" });
}
```

实测（隔离 profile + CDP 装 `onCreated`/`onChanged` 双探针，`probe/lat.mjs`）：
`created at T` → `changed interrupted/USER_CANCELED at T+3ms`（第二次跑 T+11ms）。
也就是说浏览器那条在**下载真正开始之前**就没了，ADL 之后弹窗根本不影响它。

🔴 **`cancel` 必须在 `deliver` 之前**，这是唯一一处在"还没确认对方能不能接"时
就先动手的代码，所以必须有回滚：`deliver` 返回 false 就 `downloads.download()`
把文件还给浏览器。少了回滚，ADL 没开/被 `min_mb` 拦下的下载会**凭空消失**。

#### 13.27.3 三道前置闸，避免"掐了又重下"

`cancel` 提前之后，凡是被规则判定"留给浏览器"的下载都不能先掐。所以
`onCreated` 里在 `cancel` 之前依次判：

1. `if (item.byExtensionId === chrome.runtime.id) return;` —— 自己兜底发的，防死循环；
2. `if (item.state && item.state !== "in_progress") return;` —— 已结束的条目；
3. `if (looksResumed(item, bootAt)) return;` —— 续传 / 历史（只看 `startTime`，
   见 §13.23.4，🔴 不能看 `item.exists`）；
4. **`if (!/^https?:/i.test(item.url || "")) return;`** —— `blob:` / `data:` 这类
   我们根本交不出去，掐了就再也发不出来（用户会真丢文件）；
5. `min_mb` 阈值 —— 先在 `onCreated` 里读一次 `getBridge()` 的**缓存**判断，
   不到阈值直接 `return`，别走"先掐后还"这条回头路。

#### 13.27.4 「新建下载」不再常驻置顶

用户 m28163：「这个新建弹窗一直是置顶的有点难受，可以不用让他一直置顶」。

`m27046` 当时要求"不要后台静默弹"，实现用了 `with_always_on_top()`，结果窗口
一直压在浏览器上面，连切到其他程序都不下去。

改法：**去掉 `with_always_on_top()`，只保留首帧的 `with_active(true)`**。
`with_active(true)` 会让窗口一出现就拿到焦点并提到前台（解决了"看不见"），
但之后它就是个普通窗口，用户切走它就下去。

验证：`GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST` 为 0（旧版是 1）。

🔴 这一版随后被用户 m28371 反馈"有时候不置顶" —— 单靠 `with_active(true)` 压不住
浏览器，见 **§13.28**（首次弹出置顶 600ms 再降回 Normal）。

#### 13.27.5 复用教训

- 凡是"先破坏、再确认"的流程，**必须有一条回滚分支**，且回滚要在同一次事件里
  写完（不要指望下一次 `onCreated` 会补）。
- 扩展里的每一步 `await` 都是一个可见的延迟窗口。判断"能不能接"要尽量用
  **已缓存的信息**（`getBridge()` 的 30 秒缓存），把网络往返留在真正投递那一步。
- 统一版本号：改 `background.js` 就必须同步递增 `manifest.json` 的 `version`
  （0.3.1 → 0.3.2），否则 Edge 按 `扩展 id + version` 复用旧 service worker 脚本，
  磁盘上换了代码也不生效（这个坑在 m27023 踩过一次：当时改成 0.3.0 → 0.3.1 才生效）。

### 13.28 首次弹出置顶一小段，到点自己降回去

用户 m28371：「我的想法是第一次弹出来的的时候置顶（就是点下载的时候），后面可以
不用强制置顶，现在好像又一个小问题就是不会置顶」。

#### 13.28.1 为什么 `with_active(true)` 不够

§13.27.4 把 `with_always_on_top()` 去掉之后只剩首帧的 `with_active(true)`。
但在 Windows 上 `with_active` 只是"请求激活"：真正落到窗口上是 winit 的
`Window::focus_window()`（`winit-0.30.13/src/platform_impl/windows/window.rs:1016`），
它的前提是 `is_visible && !is_minimized && !is_foreground` —— **窗口刚被创建、
还没 `ShowWindow` 完成的那一刻，这个条件不成立，调用直接被跳过**。
所以"有时候置顶、有时候不置顶"，取决于这一帧和窗口真正 visible 谁先谁后。

winit 内部的 `force_window_active()` 用的是"模拟 `VK_LMENU` 按下+抬起再
`SetForegroundWindow`"这套绕前台锁的手法，本身是可靠的；不可靠的是**调用时机**。

#### 13.28.2 改法：用窗口层置顶兜住开头 600ms

`crates/adl-gui/src/main.rs`：

- 常量 `const TOP_HOLD: Duration = Duration::from_millis(600);`（`FADE_SECS` 旁边）。
- `AddWin` 加两个字段（`crates/adl-gui/src/addwin.rs`）：`focus_until: Option<Instant>`、
  `demoted: bool`。
- 首次出现（`!w.activated`）与"同地址重复点"（`w.reactivated`）两条路径都：
  `with_window_level(WindowLevel::AlwaysOnTop)` + `w.focus_until = Some(now + TOP_HOLD)`
  + `w.demoted = false`。
- 每帧在 `show_viewport_immediate` 之后：到点就
  `send_viewport_cmd_to(vid, ViewportCommand::WindowLevel(WindowLevel::Normal))`
  并置 `demoted = true`（只发一次）；没到点则补一次
  `ViewportCommand::Focus`（兼管键盘焦点，用户能直接改地址或按回车）+ 
  `request_repaint_after(until - now)`（否则空闲时这段代码根本不会再跑）。

#### 13.28.3 🔴 `with_window_level` 只在创建时生效

第一版把重复激活那条路径写成 `vb.with_active(true).with_window_level(AlwaysOnTop)`，
实测**完全没效果**：`GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST` 一直是 0。

原因：`ViewportBuilder` 只在 `show_viewport_immediate` **创建** viewport 那一次被消费，
已有 viewport 的窗口属性必须走 `ViewportCommand`。改成
`send_viewport_cmd_to(vid, ViewportCommand::WindowLevel(..))` 后立刻正常。

这条对所有"已存在的子窗口改属性"都成立（`InnerSize`、`Visible`、`Decorations` 同理）。

#### 13.28.4 实测

用 `EnumWindows` + `GetWindowLongPtrW(GWL_EXSTYLE)` 直接读 `WS_EX_TOPMOST`：

```
--- new window t=200ms ---            26545076 | topmost=1 | fg=1 | 新建下载 - test16m.bin - ADL
--- after 1.1s ---                    26545076 | topmost=0 | fg=1 | 新建下载 - test16m.bin - ADL
--- reactivated same url t=200ms ---  26545076 | topmost=1 | fg=1 | 新建下载 - test16m.bin - ADL
--- reactivated after 1.1s ---        26545076 | topmost=0 | fg=1 | 新建下载 - test16m.bin - ADL
```

同批回归：多窗口各弹各的（第二个窗出现时第一个自动 `topmost=0, fg=0`）；
点「开始下载」后任务 `id=1 completed=16777216 speed=53430266`，落盘正常。

### 13.29 接管要快：先 pause 再判断，把浏览器下载界面整个藏掉

用户 m28550：「在下载的时候会出现浏览器下载然后看着哪个东西然后给没了，给我们
接管的」；紧接着 m28671：「速度还是不够快，就是现在我们还是会弹出浏览器的下载」。

#### 13.29.1 两个不同的"慢"

① **字节已经流出去了**：`onCreated` 里 `cancel()` 之前压着
`await sessionBootAt()`、`await getEnabled()`、`await getBridge()` 三个异步读，
小文件在几十~几百毫秒里已经收完，用户眼看着进度在跳，然后忽然消失。

② **下载界面闪了一下**：即使字节一个都没下，Edge 的「下载」面板/气泡也已经在
`onCreated` 之前就创建好了 —— `downloads.onCreated` 是渲染完下载界面之后才发的
通知，早于它的只有 `webRequest`，而那一层还拿不到 download id，没法 pause。

#### 13.29.2 ① 的修法：pause 提到所有 `await` 之前

IDM 的扩展（`E:\ADL\6.43.18_0\background.js` 第 47 行 `n.kb`）就是这么干的：
`downloads.onCreated` 里**第一条语句**是 `browser.downloads.pause(c, Hb)`，
之后才判断要不要接管；不接管就 `resume`。

`browser-extension/background.js` 照抄：三道同步闸（`byExtensionId` /
`state !== "in_progress"` / `^https?:`）之后立刻
`chrome.downloads.pause(item.id)`，并定义 `release()` 负责 `resume()`；
三条放弃分支（`looksResumed` / `!getEnabled()` / `min_mb` 不足）都先
`await release()` 再 `return`；决定接管则 `cancel()` 成功后才算"这条归我了"，
`cancel` 失败也要 `release()` 兜底。

实测（`probe\lat2.mjs`，SW 里装 `onCreated`/`onChanged` 双探针）：
`created` → `paused:true` 间隔 **0~10ms**，→ `interrupted/USER_CANCELED` **2~55ms**。
改之前这段是一次完整的网络往返。

#### 13.29.3 ② 的修法：`downloads.setUiOptions({enabled:false})`

IDM 的 `zb()` 第一件事就是
`browser.downloads.setUiOptions || browser.downloads.setShelfEnabled(!b)`
（`E:\ADL\6.43.18_0\background.js` 第 26 行），也就是**接管开着时把整个下载界面关掉**，
所以它接管时用户屏幕上什么都看不到。

ADL 同样处理：新增 `applyUiOptions(enabled)`（`setUiOptions` 优先，老浏览器退回
`setShelfEnabled`），在 `setEnabled()`、`onInstalled`、`onStartup` 以及 SW 每次
醒来时都调一遍（浏览器重启后界面状态会丢，必须重新对齐）。

🔴 `setUiOptions` 需要 manifest 里额外申请 **`downloads.ui`** 权限 —— 只加
`"downloads"` 会报 `downloads.setUiOptions requires the "downloads.ui" permission`，
而且**静默失败**（Promise reject，没人 catch 就当没调用）。`setShelfEnabled`
对应的是 `downloads.shelf`。

交接管失败要还回浏览器时，必须**先 `applyUiOptions(false)` 再
`chrome.downloads.download(...)`**，否则浏览器在后台默默下完、屏幕上什么都没有，
比"闪一下下载面板"更糟。

#### 13.29.4 实测（对照实验）

同一台机器、同一个隔离 profile、同一个链接，只改一个变量：

| 条件 | 点击下载后 Edge 右上角 |
| --- | --- |
| 接管关闭 + `setUiOptions({enabled:true})` | 弹出「下载」面板，列出 `probe-dl (4).bin` 等条目 |
| 接管关闭 + `setUiOptions({enabled:false})` | **完全不弹**，整块区域只有工具栏 |
| 接管开启（0.3.4） | **完全不弹**，同时 `新建下载 - test8m.bin - ADL` 正常出现 |

截图对照：`probe\ui-s2-tr.png`（有面板）vs `probe\v34-2-tr.png`（无面板）。
`E:\downloads` 里也没有留下浏览器那份文件。

#### 13.29.5 复用教训

- **先破坏、后判断**：能"瞬时按住"的动作（`pause`）放在所有 `await` 之前，
  后面再决定留还是还。反过来先算完再动手，用户一定先看到流出字节。
- **`await` 都是延迟窗口**：`storage.get`、`fetch`、`launchAdl` 的 12 秒轮询，
  每一个都在放大"已经开始下载"的可见时长。
- **下载界面是浏览器画的，不是字节流决定的**：光 pause 不够，必须主动关掉 UI。
- 🔴 **改 `background.js` 必须递增 `manifest.json` 的 `version`**：MV3 的
  service worker 按「扩展 id + version + 脚本 URL」注册，版本号不动的话浏览器
  一直跑旧脚本，改多少次都没效果（本轮踩过一次：0.3.0 改了 `looksResumed`
  却仍打印旧日志）。本轮一路升到 **0.3.4**。

### 13.30 插件生态补四块：`httpGet`、风险分级、索引验签、内置与外置的分界

用户 m29085 一次点了七件事，其中四件落在插件体系上。

#### 13.30.1 `adl.httpGet`：插件终于能自己发请求了

M3 时代 `httpGet` 是个桩：`hostapi.rs` 里直接
`json!({"ok": false, "error": "httpGet 在 M3 尚未实现"})`，manifest 里
`net` 权限的注释也写着"暂未实现实际请求，仅记录"。现在补上：

- **权限双闸**：`declared.net` 必须为真（manifest 声明），且当前必须是
  `--trusted` 模式。少一个都拒绝，错误文案分别点明"没声明 net"和
  "safe 模式不允许联网"。
- **同步阻塞实现**：插件跑在自己的 OS 线程上，宿主只能同步回话
  （`invoke_sync` 走 `sync_channel`），所以 `http_get` 内部临时建一个
  `current_thread` 的 tokio runtime 跑 `block_on`。跟 `exec` 同一条路子。
- **8 MiB 上限**（`MAX_HTTP_BYTES`）：插件拿网络是问 API、取 JSON，
  不是当第二个下载器；真要下文件走 `download` 链路（分段/断点/限速全都有）。
  读满置 `truncated: true`，不靠 `content-length`（chunked 时它不准）。
- JS 侧在 `PRELUDE` 里补了 `adl.httpGet(url, opts)` 薄封装，`opts` 支持
  `method` / `headers` / `body` / `timeoutMs` / `maxBytes`。
- 单测：`http_get_requires_declaration_and_trust`（safe 拒绝、缺 net 拒绝）、
  `http_get_rejects_empty_url`。

#### 13.30.2 风险分级：只看 manifest，不看插件自己写的好话

`adl_plugin::manifest::Risk { Low, Medium, High }`，`Manifest::risk()` 的判据：

| 级别 | 条件 |
| --- | --- |
| **High** | `exec = true`，或 `fs_read`/`fs_write` 里有 `"*"` |
| **Medium** | `net = true`，或声明了任何目录读写，或有 `needs_transform()` 的 hook |
| **Low** | 其余（只发通知、只看下载过程） |

三个设计取舍：

1. **只算声明，不算运行模式**。用户要先看到"它想要什么"才知道该不该开
   信任模式；safe 模式下 hook 被挡这件事由「生效几个 hook」那一行单独表达，
   两种信息不该混在一个徽章里。
2. `as_str()` 返回 `"low"/"medium"/"high"`，**这个名字是协议**：UI 侧按字符串
   判等选颜色，改名等于改协议。
3. `explain()` 给一句人话（"能执行外部程序，或能读写任意路径 —— 等于交出了
   这台机器"），挂在 badge 的悬停提示上，不占版面。

#### 13.30.3 索引验签：sha256 挡不住"索引本身被改"

以前的防线只有"比对 zip 的 sha256"，而 sha256 是 `index.json` 自己写的 ——
谁改了索引就能指定任意 zip 并配上一个对得上的哈希，这条防线等于零。

现在的做法：

- `index.json` 旁边必须有 `index.json.sig`（对**索引原始字节**的 ed25519 签名，
  base64 单行）。**没有签名文件的源直接拒绝**，不是"警告后继续"。
- 公钥硬编码在 `crates/adl-gui/src/market.rs` 的 `INDEX_PUBKEY_B64`。
  私钥离线保存（`probe/adl-index-priv.pem`，**不入库**），发布用
  `node scripts/sign-index.js <index.json> [私钥]`。
- 用 `ring::signature::ED25519` 而不是 `ed25519-dalek`：ring 本来就在依赖树里
  当 rustls 的加密后端，引它几乎零成本；dalek 是一条全新依赖链。
- 🔴 **签的是字节，不是 JSON**。第一次签名失败就是踩在这里：本地文件是 CRLF、
  GitHub 存的是 LF，签出来的 `.sig` 永远对不上远端内容。**先取远端实际字节
  再签**（本轮 `remote-index.json` 591 字节 vs 本地 607 字节）。
- 🔴 raw.githubusercontent 有 CDN 缓存，推完立刻验证会拿到旧 `.sig`；
  等约 1 分钟，或者用 commit sha 直链（`.../adl-extensions/599405b/index.json.sig`）
  绕过缓存。

#### 13.30.4 内置 ≠ 名字带前缀

上一版靠 `id.starts_with("com.adl.")` 判断内置，结果把四个真正随包分发的小插件
（auto-concurrency / block-html / notify-on-complete / ua-fixer）也算成了"用户装的"，
而它们其实是 exe 自带。用户 m29085 原话：「我们现在的内置插件只有终端嘛，
我想我们这里又有的已安装插件可以变成内置插件就是集合到里面」。

改成 manifest 里显式声明 `builtin = true`（`#[serde(default)]`，缺省 false），
判据变成"是不是随发行包分发"。三个衍生规则：

- 内置组**不给卸载按钮**，也不给开关 —— 但**出厂就关着的那个例外**：
  `notify-on-complete` 的 `enabled_by_default = false`，它必须有开关，
  否则用户永远打不开。所以渲染条件是 `card_toggle = can_toggle || !enabled_by_default`。
- `ui-demo` 与 `com.kralisxc.media-converter` 仍归「已安装」：前者是示例，
  后者是真正从市场装的第三方插件。
- 内置组的 hint 要写清"出厂关着的那个仍可自己打开"，否则用户找不到开关会以为坏了。

#### 13.30.5 m3u8 / HLS：让 ffmpeg 去拉分片，ADL 不碰

`-c copy` 那套对单个 `.ts` 早就能用（`VIDEO_EXT` 里一直有 `ts`），但 `.m3u8`
不行：ADL 会把 playlist 当普通文件下成 200 字节的文本，插件又因为 `m3u8`
不在 `VIDEO_EXT`/`AUDIO_EXT` 里而 `classify()` 成 `unknown`，报
`Error when loading first segment` / `exit=-1094995529`。

修法不是让 ADL 自己下分片（那要重做一套播放列表解析 + 并发 + 合并），
而是**把 playlist 的 URL 直接交给 ffmpeg**：

```
-f hls -protocol_whitelist file,http,https,tcp,tls,crypto -i <m3u8>
-c copy -bsf:a aac_adtstoasc -movflags +faststart
```

`payload.url` 本来就在 `run_task_action` 给的 payload 里，所以插件只需在
`adl.onAction` 开头判 `if (/\.m3u8(\?|#|$)/i.test(url))`，把 `url` 而不是
`path` 传下去。`outDir` 用 `payload.dir`，文件名从 URL 末段推（`stemFromUrl`），
重名加时间戳，绝不覆盖。

实测：本地 playlist（相对段）与远程 playlist（相对段，range-server）都
`exit=0`，输出 94,589 B 可直接播。🔴 插件自带那个 ffmpeg 没有 libx264
（造测试流只能用 `h264_mf`），但 `-c copy` 不需要编码器。

### 13.31 自动更新：走镜像加速，但只信 GitHub 给的摘要

#### 13.31.1 直连下不动

用户 m29921 原话：「额，这个下载是不是太慢了，要不要加一个镜像加速？」

实测直连 `https://github.com/KralisXC/ADL/releases/download/v0.2.0/adl-gui.exe`
（11.4 MB）：`System.Net.WebClient.DownloadData` **180 秒都没返回**，移到后台 job
仍然挂住 —— 设置页一直停在「正在下载…」不是逻辑卡住，是 GitHub 在这条线路上
就是不通。

四个镜像各发一次 `Range: bytes=0-1023`：

| 镜像 | 首字节 | 结论 |
| --- | --- | --- |
| `gh-proxy.com` | 1007 ms | 最快，全量实测 11,439,648 B / 2160 ms ≈ **5.05 MB/s** |
| `ghfast.top` | 3375 ms | 次选 |
| `ghproxy.net` | 6090 ms | 备选 |
| `gh.llkk.cc` | 10049 ms 超时 | 不用 |

#### 13.31.2 信任链：清单来自 api.github.com，字节来自镜像

镜像站是第三方，它完全可以给你一个别的 exe。凭什么是安全的：

GitHub 的 release asset 现在带 **`digest: "sha256:<hex>"`** 字段
（`api.github.com` 返回，走 TLS 校验过的官方 API）。所以判据是：

1. **清单**（哪个版本、哪个 URL、多大、摘要多少）从 `api.github.com` 拿 —— 可信。
2. **字节**从镜像拿 —— 不可信。
3. 下完本地算 `sha256`，和清单里的 `digest` 比对，**对不上就删掉重试下一个源**。

`update.rs` 因此多了两样东西：`ReleaseInfo.exe_sha256`（解析 asset 的 `digest`，
只认 `sha256:` 前缀且长度 64、全 hex，别的算法一律当没有）和
`download_exe(client, url, size, expect_sha256)`。

🔴 **没有 digest 就只走直连**，绝不因为"慢"而信任镜像。老 release 没有这个字段，
那条路就是"慢但安全"。

#### 13.31.3 「下载更新」按钮点不中

UI Tree 里 `[#1] (548,785) 按钮 "下载更新"`，但 `Click(loc=[548,785])` 没反应 ——
`loc` 是屏幕绝对像素，而这个按钮的可点区域比看到的文字块窄。**用
`mcp__windows__Click(label=N)`** 才稳定。

#### 13.31.4 🔴 换完文件，程序整个消失

换 exe 是成功的：`adl-gui.exe` 变成 11,439,648 B（0.2.0），旧的变成
`adl-gui.exe.old`。但新进程起来后 `startup.log` 写着：

```
=== ADL 0.2.0 启动 ===
[..] main 开始
[..] 已有实例在运行，唤醒它并退出（本次不建窗口、不建托盘）
```

然后 `Get-Process adl-gui` 一个都不剩 —— 用户看到的是"更新完程序没了"。

**根因**：`swap_and_spawn` 是"换好文件 → 立刻 `spawn` 新进程"，而**本进程这时
还活着**（调用方收到 `Ok` 之后才走关闭流程，中间还要存配置、销毁托盘、放锁）。
单实例互斥量 `Global\ADL_SingleInstance_v1` 还在旧进程手里，新进程
`CreateMutexW` 拿到 `ERROR_ALREADY_EXISTS`，于是把自己当成第二个实例，
`signal_existing_instance()` 唤醒旧进程然后 `return Ok(())` 退出。而旧进程正
忙着退出，根本不会理这条唤醒。两边都没了。

**修法（两道）**：

1. `platform::release_single_instance()` —— 新增，`swap_and_spawn` 在 `spawn`
   **之前**主动 `CloseHandle` 掉互斥量。这是主修：老版本（0.1.x）不认识任何新
   参数，也必须能被新版本顺利接管，所以不能只靠"新进程会等"。
   为此互斥量句柄从 `SingleInstance { _mutex: HANDLE }` 挪到全局
   `static INSTANCE_HANDLE: AtomicIsize`，`SingleInstance` 变成空结构。
2. `--wait-lock` —— 新进程带这个参数时，拿不到锁就在 15 秒内每 120 ms 重试，
   而不是立刻自杀。这是双保险：`CloseHandle` 到内核真正回收句柄之间不是同一
   瞬间，有它在，那几十毫秒的空档不会翻车。

顺手修掉一个泄漏：`acquire_single_instance` 在 `ERROR_ALREADY_EXISTS` 分支
原来直接 `return None`，**把刚拿到的句柄扔了**。单进程只泄漏一次无所谓，但
`--wait-lock` 会反复重试，一轮下来能漏上百个内核句柄 —— 现在先 `CloseHandle`
再返回。

实测（`probe\uptest`，0.1.9 → 0.2.0）：

- 只带 `--wait-lock`、旧实例还活着：新进程等到 15 秒超时，走"已有实例"分支
  退出 —— 这条单独不够用，证明主修必须是主动放锁。
- 旧实例被杀掉后新进程立刻接手，日志出现
  `等到了旧实例退出，单实例锁已拿到（自动更新）`。
- 全链路（点「下载更新」→ 镜像我 11,439,648 B → 点「重启并安装」）：
  `adl-gui.exe` 11,439,648 / `adl-gui.exe.old` 14,013,440，新进程 pid 10664，
  `/status` 回 **0.2.0**。✅

#### 13.31.5 复用教训

- **凡是"我起一个新进程，然后我退出"的地方，都要想清楚锁/端口/文件句柄谁先放手。**
  顺序错一步，用户看到的就是"程序把自己弄没了"。
- 让"新版本配合"来修"旧版本升级到新版本"这个场景是循环依赖 —— 老版本不会为了
  被你替换而先打补丁。**必须由旧版本自己能做的事来兜底**（这里是主动放锁），
  新版本的适配只能是锦上添花。
- 镜像测速用 `Range: bytes=0-1023` 就够，比全量下载快两个数量级。
- PS 5.1 里 `[System.Net.Http.HttpClient]::new()` 会报"找不到类型"，必须
  `New-Object System.Net.Http.HttpClient`。

### 13.32 exe 版本信息必须跟着 `Cargo.toml` 走

#### 13.32.1 现象

0.2.0 / 0.2.1 发布后，`/status` 报的是 0.2.1，但 Windows 资源管理器 → 属性 → 详细信息里
「文件版本」「产品版本」都还是 **0.1.0**。用户拿属性页核对版本、贴问题现场时会对不上号，
而且安装包（Inno Setup 读的是同一个资源段）也一起错。

#### 13.32.2 根因

`crates/adl-gui/assets/adl.rc` 里 `FILEVERSION 0,1,0,0` / `PRODUCTVERSION 0,1,0,0` /
`VALUE "FileVersion", "0.1.0"` 全是**硬编码**（这个文件是 0.1.0 那会儿写的，之后每次
`Cargo.toml` 涨版本都没人回来改它 —— 因为它不在 Rust 代码里，改版本号时想不到）。

#### 13.32.3 修法

`crates/adl-gui/build.rs` 在编译期把 `CARGO_PKG_VERSION` 展开成四段数字
（`"0.2.1"` → `0,2,1,0`；预发布后缀忽略，PE 版本字段塞不进 `-beta`），替换模板里的
那四行，写到 `OUT_DIR/adl_gen.rc` 再交给 `embed_resource::compile`。源码树里的 `.rc`
保持"模板"身份，注释里记的坑（不要 `#include <winres.h>`、`#pragma code_page(65001)`、
资源 ID 写 `1 VERSIONINFO`）原样保留。

🔴 两个坑：

1. **生成的 rc 在 `OUT_DIR`，`1 ICON "adl.ico"` 是相对路径** → rc.exe 按 **rc 文件所在目录**
   去找图标，报 `RC2135: file not found`，`embed_resource` 返回
   `Failed("RC.EXE failed to compile specified resource file")`，而 `build.rs` 里那句
   `cargo:warning=` 只出现在 warning 里、**构建照样成功** —— exe 就变回没图标了。
   修法是把图标路径换成绝对路径，并且**反斜杠要双写**（rc 字符串里 `\` 是转义符）。
2. 读模板或写 `OUT_DIR` 失败时**退回源码树里的那份 rc**：版本号旧总比编不出 exe 好。

验证方式不是看 `build.rs` 的 warning，而是看产物：

```powershell
(Get-Item .\target\release\adl-gui.exe).VersionInfo.FileVersion   # 0.2.2.0
(Get-Item .\target\release\adl-gui.exe).VersionInfo.FileDescription # ADL 下载器
```

#### 13.32.4 复用教训

- **凡是"两处写同一个数字"的地方，早晚会不一致。** 版本号在 `Cargo.toml`（真源）、
  `.iss`（安装包）、`.rc`（PE 资源段）三处出现；前两处有 `build-installer.ps1`
  比对报错兜底，`.rc` 没有 —— 现在它也从 `CARGO_PKG_VERSION` 派生，只剩两处真源。
- Cargo 的 `build.rs` 一定能拿到 `CARGO_PKG_VERSION`，PE 版本信息这种"编译期常量"
  就该在那里算，不要指望人记得手工同步。

### 13.33 内置插件再分两档：固定不可改 / 可开可关

用户 m30554：「对了我们内部插件是有分类的，就是固定不可改的（比如终端），还有就是可开可关的内置插件比如下载好发系统通知。」m30651 又补了一句：「内置的也把可调整和不可调整的分开，就如同已安装插件与内置插件那样，只是再加一个细分。」

#### 13.33.1 之前是怎么判的（以及为什么不够）

上一轮（§13.30.4）只区分了「内置 / 已安装」两档，判据是 manifest 的 `builtin`。
内置组里"能不能开关"是靠 `enabled_by_default == false` 反推的：

```rust
let card_toggle = can_toggle || !enabled_by_default;
```

`enabled_by_default` 表达的是**出厂默认为开还是关**，不是**能不能让用户调**。
这两件事只是恰好在那一个插件（Notify On Complete）上重合，换个插件就错：
以后若有个内置插件出厂默认开、但用户应该能关，这行代码会把它锁死。

#### 13.33.2 现在的三档

`Manifest` 新增一个显式标记（`crates/adl-plugin/src/manifest.rs`）：

```rust
/// 内置插件里是不是"固定不可改"的那一档。
#[serde(default)]
pub builtin_fixed: bool,
```

插件页按 `builtin` × `builtin_fixed` 分三组（`crates/adl-gui/src/plugins.rs`）：

| 组 | 判据 | 开关 | 卸载 |
|---|---|---|---|
| 内置插件 · 不可调整 | `builtin && builtin_fixed` | 没有 | 没有 |
| 内置插件 · 可调整 | `builtin && !builtin_fixed` | 有 | 没有 |
| 已安装插件 | `!builtin` | 有 | 有 |

`card_toggle` 也跟着改成显式判定，不再看 `enabled_by_default`：

```rust
let builtin_fixed = p.get("builtin_fixed").and_then(|x| x.as_bool()).unwrap_or(false);
let card_toggle = can_toggle || (is_builtin(p) && !builtin_fixed);
```

`crates/adl-plugin/src/ui.rs::collect()` 与 `plugins.rs::disabled_plugin_entries()`
两处快照都补了 `"builtin_fixed"` 键（停用的插件也要能算对分组）；终端那条手工 push
的 JSON 写 `"builtin_fixed": true`（它是页面，不是能开关的东西）。

现有插件的归属：

- **不可调整**：`auto-concurrency`（并发策略）、`block-html`（拦 HTML 假下载，安全性兜底）、
  `ua-fixer`（改 UA 是"能下下来"的前提）、终端。
- **可调整**：`notify-on-complete`（本体已发完成通知，它出厂关着，但用户可能就想要系统通知）。
- **已安装**：`ui-demo`（示例）、`com.kralisxc.media-converter`（外部插件）。

#### 13.33.3 复用教训

- **「默认值」和「权限」是两件事，不能互相推导。** `enabled_by_default` 是数据，
  `builtin_fixed` 是策略；用数据推策略，只在当前这一组数据上碰巧成立。
- 分组文案也要跟着改：不能只写一句"程序自带的功能只做展示"，因为可调整那一组
  明明有开关。现在各有各的 hint（不可调整说"关掉只会让人以为程序坏了"，
  可调整说"右侧可以开关，不能卸载 —— 删了程序就残了"）。

### 13.34 免确认拉起程序：native messaging，不是 `adl://`

用户 m30744：「还有就是没开软件的时候会这样弹，不能直接开软件吗？」

那个「此站点正在尝试打开 ADL 下载器」不是我们画的，是 Chromium 的外部协议
拦截（用户 m30742 的截图里连"始终允许"复选框都没有）。只要走 `adl://` 就一
定会弹。

#### 13.34.1 先试了 Edge 策略，撞在 ACL 上

官方给的免确认办法是 [AutoLaunchProtocolsFromOrigins][alpo]：

[alpo]: https://learn.microsoft.com/en-us/deployedge/microsoft-edge-policies/autolaunchprotocolsfromorigins

```text
HKCU\Software\Policies\Microsoft\Edge
  AutoLaunchProtocolsFromOrigins = [{"protocol":"adl","allowed_origins":["chrome-extension://<id>"]}]
```

`platform::register_edge_autolaunch()` 按这个写了（读出现有的 JSON 数组、只滤掉
自己那条、别人的规则原样保留）。实测本机直接失败：

```text
[browser] 写 Edge 自动放行策略失败: 建不了 Edge 策略项（错误码 5）
```

`Get-Acl 'HKCU:\Software\Policies'` 显示当前用户只有 `ReadKey`
（`NT AUTHORITY\RESTRICTED ReadKey` / `Administrators FullControl`）。三条写
法（`New-Item` / `New-ItemProperty` / `Registry::CurrentUser.CreateSubKey`）全是
"访问被拒绝"。**这不是注册表全禁** —— 同一时刻
`HKCU\Software\Microsoft\Edge\NativeMessagingHosts` 是可写的。

代码保留（失败只写一行日志），但项目坚持零 UAC，不能靠提权解决。

#### 13.34.2 真正的主力：`connectNative`

IDM 的插件从来不弹那个框，因为它根本不走协议：`manifest.json` 里带着
`nativeMessaging` 权限，用 `chrome.runtime.connectNative()` 直接和本地 exe
开一条管道。这条路不需要管理员，也不经过任何对话框。

落到我们这边是两半：

**宿主侧**（`crates/adl-gui/src/native_host.rs`，`adl-gui.exe --native-host`）
- Chromium 的帧格式：4 字节小端长度 + UTF-8 JSON。长度 0 或 > 8 MiB 直接放弃
  （畸形长度不能先分配再校验）。
- 命令：`launch` → `current_exe()` 起自己、回 `{"ok":true}`；`ping` → 回版本号。
- 🔴 **绝不能往 stdout 写别的**，一帧污染整条管道就废了；日志一律进文件。
- 🔴 宿主会被浏览器随时回收（`port.disconnect()` / SW 休眠），读到 EOF 就退出，
  不要赖着。

**注册侧**（`platform::register_native_host()`）
- 清单写 `<data>\native-host\com.kralisxc.adl.json`，`path` 指向自己的 exe，
  `allowed_origins` 精确列扩展 id（商店版 + 解压版两个），**不能用通配**。
- 注册表 `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.kralisxc.adl`
  默认值 = 清单绝对路径。这一支不需要管理员。

**扩展侧**（`background.js::launchViaNativeHost()`）：先 `connectNative`
发 `{"cmd":"launch"}`，成功就不碰协议；失败（宿主没注册 / 被安全软件拦）才退回
`chrome.tabs.create({url:"adl://open"})`。上限 3 秒。

#### 13.34.3 🔴 浏览器不会给宿主传参数

第一次接上后 `connectNative` 仍然报
`Error when communicating with the native messaging host.`，`startup.log` 里
是 `已有实例在运行，唤醒它并退出` —— 宿主进程走了主程序那条路。

原因：清单里 `path` 只能指向一个 exe，**Chromium 自己会追加扩展的 origin 作为
第一个参数**（Windows/Linux 都这样）。`--native-host` 这个标志浏览器永远不会
传。所以判据得改成"第一个参数是不是扩展 origin"：

```rust
let first_arg = std::env::args().nth(1).unwrap_or_default();
let native_host_mode = first_arg == "--native-host"
    || first_arg.starts_with("chrome-extension://")
    || first_arg.starts_with("moz-extension://");
```

而且这段分流必须放在**单实例锁之前** —— 宿主和主程序要能同时存在。

#### 13.34.4 🔴 宿主不能截断主程序的日志

`logfile::init()` 是"截断重写"语义（要的是"这次启动发生了什么"）。宿主是独立
进程，共用它就会把主程序刚写的启动记录整个抹掉，而排查"扩展连不上宿主"时两边
日志都要看。

现在拆成 `init()`（`startup.log`，截断）与 `init_host()`（`native-host.log`，追加）。

#### 13.34.5 实测

| 项 | 结果 |
| --- | --- |
| 手工帧 `{"cmd":"ping"}` | `{"ok":true,"version":"0.2.2"}` |
| 手工帧 `{"cmd":"launch"}` | `{"ok":true}`，主程序真被拉起 |
| 手工帧 `{"cmd":"bogus"}` | `{"error":"不认识的命令：bogus","ok":false}` |
| 关 stdin | 进程退出（`exited=True`） |
| 扩展 `connectNative`（ADL 在跑） | `MSG {"ok":true,"version":"0.2.2"}` |
| **端到端**（ADL 未运行 → 页面点下载） | ADL 被拉起、新建下载窗预填 `test8m.bin` / 8.0 MB、**`adl://` 标签页 0 个** |

#### 13.34.6 复用教训

- **"官方推荐"不等于"能落地"**：策略键在 `Software\Policies` 下，很多机器对
  普通用户只读。写之前先 `Get-Acl` 看一眼，别写完才发现永远失败。
- **`connectNative` 的失败信息很不具体**（只有一句
  `Error when communicating with the native messaging host.`）。定位靠两头：
  宿主自己的日志 + 浏览器到底传了什么参数。
- **一个 exe 分饰两角时，分流点要放在最前面**：比日志初始化还早，比单实例锁更早。

### 13.35 暂停要「收线」，不能 `abort()`；顺带把分片几何对齐

这一节记的是用户 m31707 报的「暂停之后改线程数再继续，文件某个节点坏了」，
以及查这个问题时连带改的其他几处。

#### 13.35.1 先说结论：分片几何曾经真的会漂

初版建表用的是 `SegmentTable::split(total, pieces)`，它走 `path::split_segments`，
按**等字节**切（`base = total / n`，最后一段吃余数）。而续传时
`ControlFile::resume_table` → `SegmentTable::from_bitfield` 恢复出来的是
**按 1 MiB 片对齐**的表。

两套几何不一致，`to_bitfield` 原来又是「段和片有交集就置位」——于是**段尾那片里
没下载的字节被标成 Done**，续传跳过，`set_len` 预分配出来的零字节就成了永久空洞。

修法三处：

1. 新增 `SegmentTable::split_pieces(total, piece_length)`，实现就是
   `Self::from_bitfield(total, piece_length, &[])` —— **复用同一条路径**，
   初始表和续传表不可能再漂。
2. `engine.rs` 建表改用 `split_pieces`。原来的 `split` 保留但加了警告注释：
   段边界不对齐 `piece_length`，不要再拿它建初始表。
3. `to_bitfield` 判据收紧成「整片被 Done 段逐字节覆盖才置位」
   （`piece_fully_done`，游标单调推进）。宁可少标一片多下一次，也不能多标
   导致数据永久缺失。

对应测试 `crates/adl-core/tests/resume_geometry.rs`（3 条）：初始表与位图恢复
逐段相等、位图声称完成的字节数不超过实际写入、等字节切分全 Done 时位图必须全置位。

#### 13.35.2 🔴 但那次「复现」是误判 —— 半成品被当成损坏

排查到一半用真实 GUI 复现出了「8 片首字节为 0」，差点当成新 bug。**是假象**：

- 控制文件位图 `ffffffffffbf0200` 解出来 Done 0–45 / Missing 46 / Done 47–49 /
  Missing 50–55 / Missing 56–63；
- 坏掉的 8 片**全部落在 Missing 区间**，本来就是没下的片；
- 而当时的测试样本 `test64m.bin` 每 1 MiB **只有片首一个非零字节**
  （其余全 0），于是「没下（预分配 0）」和「少写了首字节」在字节层面完全不可区分。

教训：**造测试数据不能用退化样本**。现在测试统一用 `(i*31+7) % 251`（每字节都不同）
或 `os.urandom`。另外判「下完了没」要看状态，不能看文件长度 —— `set_len` 预分配
之后，暂停态文件的长度**总是**等于总大小。

#### 13.35.3 真正的两个缺陷

1. **终端 `resume <id>` 丢参数**。旧实现是「取到 URL 再 `add_task` 一次」，
   新任务没有 `dir` / `out`，回落到全局默认目录 + URL 末段文件名 ——
   于是同一个文件在 `C:\Users\...\Downloads` 又下一份，而原任务永远停在 `paused`。
   用户看到的「坏了」有一半来自这个走错目录的分身。
   现在改调 `queue_fn::resume_task`：**同 id 原地复用**，`dir`/`out_name` 都不丢，
   与界面上的「继续」按钮走同一条路径。
2. **`pause_task` 用 `JoinHandle::abort()`**。`abort()` 只取消 `download()` 这个
   future，真正写盘的 worker 是 `tokio::spawn` 出来的、句柄早丢了，只能靠
   `stop_rx` 在**下一个 chunk 边界**退出（慢速服务器上这个窗口有好几秒）。
   abort 之后控制文件不会保存最后那点进度，旧 worker 还可能和新一轮下载
   同时写一个文件。

#### 13.35.4 优雅收线：`DownloadOptions::cancel`

给 `DownloadOptions` 加了 `cancel: Option<Arc<AtomicBool>>`。引擎主循环里：

```rust
if !cancelling {
    if opts.cancel.as_ref().map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
        cancelling = true;
        for r in active.values() { let _ = r.stop_tx.send(true); }
    }
} else if active.is_empty() {
    cf.update_from(&table);
    let _ = cf.save(&target_path);
    return Err(AdlError::Cancelled);
}
```

并把派发条件从 `while active.len() < ctrl.effective` 改成
`while !cancelling && active.len() < ctrl.effective` —— 否则退一批又派一批，
永远停不下来。

`AdlError::Cancelled` 这个变体早就在 `error.rs` 里躺着（`aria2_code` 31）
但一直没人构造，正好给它一个语义。GUI 侧收尾时把它当「已暂停」而不是失败：

```rust
Err(adl_core::AdlError::Cancelled) => {
    t.status = "paused".into();
    t.error = None;
}
```

界面多一档「正在暂停」（`status_style_task`）：点暂停到引擎真退出之间，任务在
内存里仍是 `downloading`、还占并发名额、也确实还在写盘。显示「下载中」会让
用户以为按钮没生效，然后去点第二次。

#### 13.35.5 测试矩阵

| 文件 | 条数 | 覆盖 |
| --- | --- | --- |
| `tests/resume_geometry.rs` | 3 | 几何不漂 / 位图不谎报 / 等字节切分全 Done |
| `tests/resume_abort.rs` | 3 | `abort()` 后换并发续传（老路径）、位图诚实性、**`cancel` 后换并发续传** |
| `tests/resume_race.rs` | 1 | abort 后**不等**立刻换并发（16/8/4/2 逐轮比对） |
| `tests/resume_gui_path.rs` | 2 | 完全照 GUI 参数 4 → 16 并发，随机载荷 + 稀疏载荷各一遍 |

真实 GUI 也验过一遍：64 MiB、`connections = 4` 跑到 62.6 MiB 点暂停 →
改成 16 → 终端 `resume 21` → 完成后 **sha256 与源文件一致**，控制文件被正常清掉。

### 13.36 内置插件改用 Rust 原生，`plugins\` 只放用户插件

用户 m32176：「内置插件可以全部改成 rust 原生，但是单独开文件夹」+「外面的这个
plugins 是给用户加插件用的」。

新 crate `crates/adl-builtin`，**只依赖 `adl-core` + `serde_json`** ——
不能依赖 `adl-plugin`，那是反向依赖（`adl-plugin` → `adl-core` 是单向的）。

- `plugins.rs`：`CATALOG: &[BuiltinInfo]` 四条元数据（id / 名字 / 说明 / 版本 /
  `fixed` / `enabled_by_default` / 声明的 hook 名），顺序即展示顺序。
- `hooks.rs`：`BuiltinHooks { auto_concurrency, block_html, ua_fixer,
  notify_on_complete, notify: Option<NotifyFn> }`，`impl Hooks`。
  四个原 JS 插件的行为照搬：并发上限（`github.com`/`githubusercontent.com`/
  `sourceforge.net` → 4，`tencent` → 1，命中多条取 **min**）、
  `text/html` 拦成 Deny、UA 换成 Chrome/131 串、完成通知。
- `crates/adl-gui/src/hooks_all.rs`：`GuiHooks { builtin, plugins }` 把两层合成一个
  `Hooks`。顺序按原 JS 的 priority 定：`on_resolve` 用户插件先、内置只补空缺；
  `on_before_request`/`on_response` 内置先，非 Allow 直接返回。

🔴 `on_plan` 拿不到 URL（`DownloadPlan` 原来只有 total/segments/concurrency…），
而「按域名压并发」必须要 host。给 `DownloadPlan` 加了 `pub url: String`
（`engine.rs` 唯一构造点补上）。这是这次唯一一处动 `adl-core` 的接口。

`plugins\` 下五个 `com.adl.*` 目录（auto-concurrency / block-html / ua-fixer /
notify-on-complete / ui-demo）**全部删除**，`ui-demo` 按用户要求直接不要了。

### 13.37 单次授权：不用信任模式也能跑带权限的插件

用户 m32088 / m32176：要弹窗确认、**一次放行对本次运行有效**，重启再问。

原来信任是三层硬闸，而且**在加载期就固化了**（`LoadedPlugin.mode`）：

1. `PluginHooks::run_action` / `run_command` 开头 `if !p.mode.trusted()`
2. `HostCtx::respond` 的每个能力分支各查一次 `mode.trusted()`
3. `Manifest::active_hooks(trusted)` 决定哪些 hook 注册

改法：新增进程级登记簿 `hostapi::GRANTS`（`HashMap<plugin_id, Arc<AtomicBool>>`），
`HostCtx` 加 `granted: Arc<AtomicBool>` 字段（构造时按 id 取同一份），
`fn allowed(&self) -> bool { self.mode.trusted() || self.granted.load(..) }`，
七处 `if !self.mode.trusted()` 全换成 `if !self.allowed()`。

🔴 键必须是**插件 id** 而不是目录：重扫插件（`build_hooks` 重建）会重新
`load_plugin`，新 `HostCtx` 得继承刚才那次放行。

`ui.rs::collect` 的 `if trusted { actions / commands }` 包裹整块删掉 ——
现在 actions **无条件输出**，每条多一个 `needs_trusted`，界面据此把按钮画成
「可点但会弹确认」。`settings` 的 `editable` 也从 `trusted` 改成 `trusted || granted`
（以前安全模式下连「关掉通知」都做不到）。

GUI 侧：`GrantThen::{Action, TaskAction, Command}` + `GrantAsk{plugin,name,why,then}`
+ `show_grant_modal`。三个入口（`run_action`/`run_task_action`/`run_command`）
先过 `needs_grant`，需要就先记下 `then`、弹框，用户点「允许并继续」才真正执行。

🔴 自动转码那条路**不弹框**：`spawn_auto_actions` 里
`if !trusted && !is_granted(plugin) { continue }` —— 弹窗出现在用户没看着屏幕的
时候（下载刚完成）等于替他点「允许」。要么事先允许过，要么就是信任模式。

### 13.38 m3u8：任务行一个「转 MP4」，开关默认关

`.m3u8` 落到本地只是几百字节的播放清单，双击播放器打不开 —— 用户看到的就是
「下完了但播不了」。视频真身在服务器分片里，所以必须**把 URL 交给 ffmpeg 自己拉**。

- `Completed` 加 `pub url: String`（四处构造点补上）。插件据此判断「这东西其实
  是 HLS 播放列表」—— `path` 可能是用户改过的任意名字，看不出来源。
- 任务行「进度」列：状态是 `completed` 且 `is_hls_url(&t.url)` 时，横向多一个
  「转 MP4」小按钮，直接调 `HLS_PLUGIN = "com.kralisxc.media-converter"` 的
  `to-mp4`。写死 id 是刻意的：这个按钮专为 HLS 场景，通用动作仍在「⋯」菜单里
  由 `[[ui.actions]]` 生成。
- 插件侧 `plugin.toml` 加 `[[ui.settings]] key = "auto_convert"`，
  **默认 `false`**。`spawn_auto_actions` 查表：声明了这个 key 的插件必须用户
  亲手拨到开才自动跑；没声明的（老插件）保持「声明了 `auto_ext` 就等于要自动跑」。

端到端实测：勾上开关后加 m3u8 任务，`remote.m3u8`(144 B) 落地后 12 秒
自动出现 `remote.mp4`(94,589 B)，全程不用点。

### 13.39 界面缩放与最小窗口

用户 m32132：「也不是字体缩放，就是类似 win 的那种缩放的」。
用户 m32176 第 5 条：可以跟随系统，也可以手动开大。

`Config` 加 `ui_zoom: f32`，**`0.0` = 跟随系统**。`Config::zoom_factor()`
把 0/负数/非有限值都当 1.0，并夹在 0.5–3.0 之间（手改配置写成 `ui_zoom = 100`
会让界面变成一屏一个字，比不缩放还糟）。

🔴 这里的手动倍率是**叠加**在系统缩放之上，不是绝对值。原因在 egui 的实现：
`pixels_per_point = zoom_factor * native_pixels_per_point`，而
`native_pixels_per_point` 只能由后端写入、改不了，多显示器切换时它还会变。
所以系统 150% + 这里 150% = 实际 225%，设置页的 hint 里写清楚了。

应用点在 `fn ui` 开头每帧对齐一次（`set_zoom_factor` 内部判等，值没变就是空操作）。
放这里而不是启动时设一次，是为了「点保存立刻看到效果」。

最小窗口从 760×520 提到 **1000×640**：任务页工具条是
搜索框(220) + 筛选(96) + 排序(104) + 条数 + 全选/反选 + 右侧全部暂停/继续，
760 宽时右边两个按钮会被裁掉一半（用户 m32072 的截图就是）。

### 13.40 插件动作：进度条、超时、命名、不重复通知

用户 m34152：「转换我觉得可以加进度条，不然用户不知道转换多少了，还是有没有转换的」。
用户 m34428：「名字都叫 index.mp4 是不是有点问题？而且中间会出现插件动作没有返回结果…
这个提醒是否会误会？」。用户 m34590：「这两个信息是不是重复了？可以删一个」。

#### 13.40.1 进度条：三条链路各管一段

1. **插件**：ffmpeg 参数后追加 `-progress pipe:1 -nostats -loglevel error`，
   `adl.exec` 带 `progress: { title, totalMs }`。`-nostats` 是必须的 —— 不关的话
   ffmpeg 会同时往 stderr 打一份统计，两边抢带宽反而让 `out_time_us=` 读不及时；
   `-loglevel error` 是为了不让常规日志把 stdout 淹掉。
2. **宿主**（`crates/adl-plugin/src/hostapi.rs`）：`run_process` 多两个参数
   `(plugin, Option<(标注, 总时长毫秒)>)`，stdout 读线程改成 `BufReader::read_line`
   逐行找 `out_time_us=`，`frac = us / (total_ms * 1000)`，**变化 <0.5% 不推**
   （7 秒的转码会推出上百次，界面每帧重绘没必要）。拿不到总时长（HLS 的
   `format=duration` 常常是 `N/A`）就推 `frac = -1.0` + `detail = "已处理 M:SS"`。
3. **界面**（`crates/adl-gui/src/main.rs`）：`Gui.job_progress:
   Mutex<BTreeMap<String, (f32, String, Instant)>>`，键 `"{plugin}\u{1}{title}"`，
   `draw_job_progress` 画在任务页工具条下方，8 秒 TTL 兜底。
   🔴 **清除用 `f32::NAN` 当哨兵**，不用超时：成功时进度停在 100%，
   用户会以为"卡在最后一秒"；动作结束就 `clear_progress(plugin)` 一条都不留。

🔴 总时长靠 `ffprobe -show_entries format=duration` 另起一个进程问。
值得多起一个进程的理由：ffmpeg 的 `-progress` 只给"处理到第几微秒"，不给总长。

#### 13.40.2 超时：动作和管线 hook 不能用同一个预算

`Limits` 新增 `action_timeout_ms`（默认 **30 分钟**），与 `timeout_ms`（默认 3 秒）分开。
`onAction` / `onCommand` / `onUiRender` 走 `action_timeout_ms`，其余 hook 仍走 `timeout_ms`。
判定在 `crates/adl-plugin/src/runtime.rs::is_action_hook`。

🔴 为什么必须分：之前 `invoke_sync` 拿 `self.timeout_ms` 去等 `onAction`，而
media-converter 的 `plugin.toml` 写的是 `timeout_ms = 5000`。转一个 10 秒的 HLS
要 7.3 秒 → 5 秒时 GUI 侧 `recv_timeout` 先返回 `None` → 界面弹出
「插件动作没有返回结果」；几秒后插件的 `adl.notify` 又到了，于是"报告失败，
结果又来了"（用户 m34428 就是这么被误会的）。
现在只有真卡住（插件线程没了或超过 30 分钟）才报，文案也改成
「插件没有应答（可能卡住了，或者已经崩溃），这个动作的结果不确定」。

#### 13.40.3 命名：HLS 输出优先用任务名

🔴 根因：HLS 分支原来用 `stemFromUrl(input)`，而 `input` 是 **URL**。
`https://…/720p-10s/index.m3u8` 的末段就叫 `index` → 输出 `index.mp4`。
用户下两个不同的 HLS 流，两份都想叫 `index.mp4`（m34428）。

`outputStem(input, shownName)`：**优先 `payload.name`**（任务自己的文件名，
用户在「新建下载」里填的 `out`），没有才退回 URL 末段。
`payload.name` 由 `crates/adl-gui/src/queue_fn.rs` 的 `spawn_auto_actions` 和
`crates/adl-gui/src/main.rs::do_run_task_action` 从 `Task` 带进来。

还有第二种"三个文件"：用户把任务名起成 `loremfile-720p.mp4`，
下载本体就写出一个 258 B 的同名文件（其实是 m3u8 文本），转换时
`adl.fs.exists(out)` 为真 → 加时间戳变成 `loremfile-720p-1796176569928.mp4`。
修法：`convert(kind, input, outDir, shownName, ownPath)` 多收 `payload.path`，
目标名与 `ownPath` **同一个文件**（`samePath` 归一化大小写与斜杠）时直接覆盖 ——
那份本来就是几行文本，不是用户的成果。

#### 13.40.4 不重复通知

插件成功时原来既 `adl.notify("媒体转换", …)` 又 `return {ok, message}`，
宿主拿到结果再推一条「插件名 · 任务名 / 结果」→ 消息中心并排两条一样的（m34590）。
保留宿主那条（它带插件名和任务名，能定位到是哪次下载），
**插件侧不再自己 notify**。

#### 13.40.5 不重复转换

`main.js` 里 `const DONE = {}` 记 `输入 -> 输出`。同一次运行内同一输入再转，
且目标文件还在 → 直接返回「已经转好了，没有重复转换」。
`auto_convert` 开着时用户又手点「转 MP4」正是这个场景（m34152 的两份 mp4）。
🔴 刻意**不**用"目标文件在不在"当判据：用户可能想重转上次转坏的；
只拦"同一次运行内转两遍"，重启 ADL 即清空。

实测（loremfile 10 秒 HLS，`out = loremfile-720p.mp4`）：
第一次转 → `E:\ADL\probe\hlsdl\loremfile-720p.mp4` 3,997,313 B；
第二次点 → 消息「已经转好了，没有重复转换：…」，目录里始终只有 1 个 mp4。

### 13.41 台账、历史页、消息分组、批量转换、回退安全模式、渲染后端

这一节是用户 m34668 一次提的八条（B 站视频提取被 m34641 明确延后）。

#### 13.41.1 热力图不亮 / 累计下载删任务就归零：GUI 从来没写过 `history.json`

`crates/adl-app/src/history.rs` 的 `History`/`TaskRecord` 一直是**只有 CLI 在写**
（`crates/adl-app/src/main.rs` 下载完 `History::add`）。GUI 侧的 `queue_fn::launch_task`
收尾只改 `Task` 的内存状态，从来没往 `history.json` 里记一笔，于是：

- `page_home` 的热力图 `History::load()` 永远是空的 → 一格都不亮；
- 「累计下载」卡是 `snapshot()` 里现存 `completed` 任务的 `total` 求和 →
  用户在任务列表里删一条，累计数就少一截。

修法（`crates/adl-gui/src/queue_fn.rs`）：

- `launch_task` 里 `gui.rt.spawn` 之前取 `let started_unix = adl_app::history::now_unix();`
  （**不能在收尾时取**，那是完成时刻，热力图按"启动日期"归档）；
- 收尾 `match &res` 三个分支各调 `record_history(...)`：`Ok(r)` → `"completed"`；
  `Err(AdlError::Cancelled)` → **不记**（用户暂停后点继续会再走一次 `download()`，
  记两次会让热力图把同一次下载数成两笔）；`Err(e)` → `"failed"` + `(aria2_code, 文案)`。
- 🔴 `AdlError::aria2_code()` 返回 `u16`，`TaskRecord::error_code` 是 `Option<i32>`，
  要 `as i32`。

`page_home` 的累计数改成读台账：
`History::load().tasks.iter().filter(|t| t.status == "completed").map(|t| t.total).sum()`，
并加一行「共 N 条历史记录，删掉任务列表也不会少。」+「查看下载历史」按钮进新页。

#### 13.41.2 新增「下载历史」页（`Tab::History`）

`page_history`：顶部一张卡（`‹ 主页` / `共 N 条 · 成功 M 条 · 累计 X` /「清空历史」），
下面 `virtual_table` 五列 `状态 / 文件 / 大小 / 用时 / 时间`。

- 文件名用 `truncated_link`，点一下：有 `path` 就 `platform::open_path(dir)`
  （**文件可能早被用户删了，这很正常，不打扰他**）；没有 `path` 就复制 URL。
- 「时间」用 `history::format_ago`（N 秒前/分钟前/小时前/天前）。
- 「用时」用新加的 `format_elapsed(ms)`：`0` → `—`，`<1s` → `<1 秒`，
  其余 `N 秒` / `M:SS` / `H:MM`。
  🔴 第一版直接 `(ms + 500) / 1000`，实机两条记录全是 12ms/195ms → 整列显示「0 秒」，
  看着像没记。补了 `—` 与 `<1 秒` 两档才像话。

#### 13.41.3 启动落在主页

`initial_tab` 的兜底分支从 `_ => Tab::Tasks` 改成 `_ => Tab::Home`。
`ADL_TAB` 环境变量仍优先（`home/tasks/plugins/notices/terminal/settings/browser/plugin:<id>:<page>`），
自动化测试照旧能直接落在任意页。

#### 13.41.4 消息：滑到就当作已读 + 按时间分组

- `notice.rs` 新增 `mark_read_at(id) -> bool`、`bucket(unix) -> usize`（0=1天内 / 1=7天内 /
  2=30天内 / 3=很久以前）、`bucket_label(idx)`。
- `page_notices` 用**矩形与滚动视口相交**判"看过了"：先把 `ui.max_rect()`（滚动区自身的
  矩形）存下来，画每条卡片后 `if !n.read && viewport.intersects(rect) { seen.push(id) }`，
  循环结束再统一 `mark_read_at` + `save()`。
  🔴 不能写在循环里边走边改 `self.notices`（`items` 是 `cloned()` 出来的快照，
  而且 `mark_all_read` 那种写操作会让这一帧的列表跳位）。
  🔴 也不用 `clicked()`：用户要的是"点过去看到哪一条就哪一条已读"（m34668），
  滚动过去同样算看到。
- 分组标题按 `bucket` 变化插入一次（「1 天内 / 7 天内 / 30 天内 / 很久以前」），
  比每条都写"3 小时前"更好扫。

#### 13.41.5 切回安全模式：把已放行的插件收回去

`hostapi` 新增 `revoke_all()`（遍历 `GRANTS` 每个 slot `store(false)`）。
`set_settings` 里 `mode` 从 trusted 变 safe 时调它 —— 只改 `cfg.mode` 不够：
`allowed()` 是 `mode.trusted() || granted`，而 `granted` 是进程级的，
用户点过一次「允许」之后就一直有效，切回安全模式那些要 exec/fs 的开关照样能用。
反方向（safe → trusted）不用做任何事，`mode` 一变就全通了。

实测（用户 m35280 手动确认）：信任模式下「本地媒体转换 设置」的勾选框可点；
切回安全模式 + 保存后，同一个勾选框**变灰点不动**，并显示提示
「（要信任模式，或先在任务上点一次它的动作并允许）」。

#### 13.41.6 插件设置卡片右侧溢出

`plugins.rs::page_plugin_settings` 原来是 `label_cell(210.0) + cell(280.0) + hint(...)`
横排，`210 + 12 + 280 = 502` 再加提示文字，超过卡片可用宽度就顶出右边界（用户 m34668
的截图）。改成 `LABEL_W = 160.0`、控件宽 `(available_width - 4).max(120)`、
`ComboBox` `(available_width - 6).clamp(120, 320)`、`TextEdit` 用 `available_width - 6`，
并且把「（要信任模式…）」和 `note` 都挪到**下一行**（`add_space(LABEL_W + GAP)` 后再 `hint`）。

#### 13.41.7 批量转换

任务页多选工具条在「继续所选」后加一个按钮：只统计选中里 `status == "completed" &&
is_hls_url(url)` 的，文案 `批量转 MP4（N 条）`；有部分不可转时显示 `转 MP4（M/N 条）`，
`on_hover_text` 说明为什么少了。

点击后不直接连开 N 个，而是 `bulk_convert = Some(ids)` + `pump_bulk_convert()`：
- 第一条走 `run_task_action`（会正常弹一次授权框）；
- 授权通过后 `GrantThen::TaskAction` 分支里跑完第一条再 `pump_bulk_convert()` 取下一条。

🔴 不能在点按钮那一刻就 `for id in ids { self.run_task_action(...) }`：
`run_task_action` 在没放行时会把 `grant_ask` 覆盖成最后一条，用户只看到一次弹框、
但只有最后那条真的执行了。串行泵可以保证"一次授权、逐条跑完"，
且进度条（`job_progress`）也只有一条在动，不会互相覆盖标题。

实测：两条 HLS 任务（`hls-a.mp4` / `hls-b.mp4`）批量转完各 3,997,313 B，
`ffprobe` 都是 `duration=10.026667`，目录里各只有一份，通知也只有两条。

#### 13.41.8 渲染后端默认改成 wgpu/DX12（🔴 崩溃是 Intel OpenGL 驱动）

用户 m35151「程序未响应」。事件日志 `Application` Id 1000 给的是：

```
Faulting module name: ig11icd64.dll, version: 31.0.101.2125
Exception code: 0xc0000005   Fault offset: 0xb963a0
Faulting application: adl-gui.exe 0.2.2.0
```

`ig11icd64.dll` 是 Intel 核显的 **OpenGL** 驱动（ICD）。30 天内的同类崩溃：
`11/27 18:35` 同模块同 offset 一次、`11/21` 十三次 `igvk64.dll`（Vulkan 后端试验期）、
`11/29 03:36` 一次是我们自己的代码（0.1.0）。

所以不是我们的代码崩，是 glow(OpenGL) 后端把进程带下去了。改动：
Windows 默认 `eframe::Renderer::Wgpu` + 未显式指定时 `WGPU_BACKEND=dx12`；
`ADL_RENDERER=glow` 作为显式回退口子保留（旧显卡/Linux 上更稳）；非 Windows 仍默认 glow。

实测：`ADL_RENDERER=wgpu` 连跑 30 秒、再三轮八页全导航压测，`Responding=True`、
内存稳定 73 MB；改默认后启动日志 `[gui] 渲染后端: Wgpu`，用户确认「现在正常，没卡」。

### 13.42 历史页筛选、浏览器拉起不再弹「另存为」、视频站下载、三处界面修补

#### 13.42.1 历史页的搜索与分类

`page_history` 原来一把梭全渲染。现在两个控件，都照抄任务页的写法：
搜索 `TextEdit::singleline(&mut self.hist_search).desired_width(220.0)`，
分类 `ComboBox::from_id_salt("adl_hist_filter").width(96.0)` 四档
`全部 / 已完成 / 失败 / 已取消`。

- 筛选与搜索是**叠加**的（先分类后关键字），关键字同时比 `url` 与 `path` 的小写形式。
- `cancelled` 这一档用**排除法**判（`status != "completed" && status != "failed"`），
  因为台账里根本没写过这个状态 —— `queue_fn` 里 `Err(AdlError::Cancelled)` 是
  **不记台账**的（见 §13.41.1，暂停后继续会再来一条，热力图会数两遍）。
  真出现其他状态时也不会被漏掉。
- 只在 `shown != total` 时显示「筛出 N 条」，避免正常状态下多一行噪音。
- 两个字段 `hist_search` / `hist_filter` 与任务页的 `task_search` / `task_filter`
  分开存：两页的过滤是各自的事，共用一个字段会让"在历史页搜了 hls，回任务页
  列表也只剩 hls"。

#### 13.42.2 浏览器拉起时不再弹 Windows「另存为」

用户报的链路：退出 ADL → 在浏览器里点下载 → 浏览器的下载弹窗被强制关掉 →
**弹出 Windows 的"另存为"对话框** → 卡一会儿 ADL 才出来。

根因在 `background.js` 的 `onCreated` 收尾原来写法是「先 cancel、后 deliver，
失败了再 `downloads.download` 重下」：

1. `cancel` 把那条下载连同它的「另存为」对话框一起关掉；
2. `deliver` 要等 ADL 起来（native host 3 秒超时 + 最多 12 秒轮询 `/bridge`）；
3. 真的没投递成功时走兜底 `chrome.downloads.download({url, conflictAction})`
   —— 在开了「每次询问保存位置」的 Edge 上，**这一步就是那个"另存为"框**。

改法：**先投递，投递成功才 cancel**。

```js
const ok = await deliver(item.url, { ... });
if (!ok) { await applyUiOptions(false); await release(); return; }
try { await chrome.downloads.cancel(item.id); } catch (e) { ... }
held = false;
try { await chrome.downloads.erase({ id: item.id }); } catch (e) { ... }
```

理由是这条下载全程 `paused`（`held === true`），字节一个都没流出去，投递花多久
都不影响正确性；失败时 `resume()` 是静默的，**不会弹任何对话框** —— 用户只会看到
下载自己继续。

冷启动实测：`Start-Process` 到 `GET /bridge` 首次 200 只要 **668 ms**。所以"卡很久"
不是我们启动慢，是上面那条链 + 浏览器自己的对话框。（另：宿主 `spawn_main()`
用 `current_exe()` 不带任何参数 —— Chromium 调宿主时只追加扩展 origin，
**浏览器不会给宿主传参**，所以没法靠加 `--from-browser` 让主程序区分。）

#### 13.42.3 视频站：走官方接口拿单文件 mp4

B 站播放器是 MSE，`<video src>` 是 `blob:` 地址，悬停吸附那套完全拿不到真链接。

- `content.js` 的 `biliBvid()` 只认 `location.pathname` 里的 `/video/BV…`
  （不看播放器容器 —— 容器 id/class 一直变，URL 形状最稳）；据此放宽
  `onOver` 的判据：`VIDEO` 且 `biliBvid()` 非空时就显示按钮，不看 `mediaUrl`
  （它对 `blob:` 必返 null）。
- 点按钮发 `adl-bili` 给 background，由 `biliResolve(bvid)` 调官方接口：
  `/x/web-interface/view` 拿 `cid` 与 `title`，`/x/player/playurl?...&fnval=1`
  拿 **`durl[0]`（单文件 mp4）**。`fnval=1` 是关键 —— `fnval=16`/`4048` 给 dash，
  音视频拆两路要 ffmpeg 合并，而 ADL 只会下一个 URL。

三条实测得到、写进注释的硬约束：

1. **接口必须在 background 里调**。`api.bilibili.com` 响应**没有** `Access-Control-Allow-Origin`，
   内容脚本 `fetch` 会被页面 CORS 拦掉；background 有 `host_permissions: ["<all_urls>"]`，不受限。
2. **CDN 必须带 `Referer: https://www.bilibili.com/`**。实测：不带 → `403 Forbidden`
   （第二次 `503`）；带 → `206` + `Content-Range: bytes 0-1023/51973319`。
   浏览器 `fetch` 改不了 `Referer`（forbidden header），只能由 ADL 的 reqwest 发。
3. **地址带 `deadline=` 签名会过期**，拿到立刻投递，不能缓存。

实测数据：`BV1GJ411x7h7` → `cid=137649199`、`length=213000`、`durl.size=51973319`、
`quality=64`。同时确认 CDN 支持 Range，所以多线程分片直接可用。

#### 13.42.4 「打开文件所在位置」不再闪 cmd 窗口

`platform::open_path` 走的是 `cmd /C start "" <dir>`。crate 加了
`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` 只让**我们自己**
不带控制台，子进程 `cmd.exe` 照样会新建一个黑框。修法：

```rust
use std::os::windows::process::CommandExt;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
std::process::Command::new("cmd")
    .args(["/C", "start", "", &dir.display().to_string()])
    .creation_flags(CREATE_NO_WINDOW)
    .spawn()?;
```

同一处理已在 `native_host::spawn_main()` 与插件 `exec` 里用过。

#### 13.42.5 任务行「⋯」菜单要能看到 hover

菜单项原来全是 `egui::Button::new(..).frame(false)` —— 去掉按钮框后就**没有任何
hover 反馈**，鼠标在哪一项上看不出来。新增自由函数 `menu_item(ui, label, danger)`：
`egui::Button::new(RichText::new(label).color(ink/danger)).frame(true).frame_when_inactive(false)`
—— 平时无底色，hover/按下时由 egui 画主题的按钮底色，`danger` 只改文字色。

#### 13.42.6 插件动作按扩展名过滤（`UiAction.ext`）

转码插件声明了两条 `place = "task"` 的动作，它们对 `.exe`/`.zip` 这种任务毫无意义，
详情页里摆一排点不动的按钮只会让人怀疑点错了。

`manifest::UiAction` 新增 `#[serde(default)] pub ext: Vec<String>`。与 `auto_ext`
是两个方向：`auto_ext` 说"下完自动跑"，`ext` 说"按钮给谁看"。空 = 全都显示。

`fn task_actions_for(snapshot, url)` 多收一个 `url`，在 `place == "task"` 之后再按
URL 扩展名（切 `?`/`#` 后 `rsplit_once('.')` 小写）过滤。转码插件两条动作都加了
`ext = ["mp4","mkv","webm","mov","avi","flv","ts","m4v","mp3","m4a","flac","wav","ogg","aac","m3u8"]`。

实测：`.mkv` 任务的「⋯」有「无损转 MP4」「提取音轨（m4a）」；`.exe` 任务的「⋯」
只有 打开文件所在位置 / 查看详情… / 复制下载地址 / 删除任务…。

### 13.43 探测也要带请求头（站点 CDN 403 的真根因）

#### 13.43.1 现象与误判

用户 m35334 要「B 站视频下载」，浏览器侧已经把 `durl[0].url` 解出来了，
交给 ADL 却**在 0 字节处失败**：`资源不存在（HTTP 403）`，`total = 0`。

第一反应是"URL 签名过期"或"CDN 拒绝非浏览器 UA"，都不是。真正的原因是：
**同一条 URL，worker 带 Referer 能下，探测不带就 403。**

#### 13.43.2 为什么只有探测被拒

`crates/adl-core/src/engine.rs` 的 `do_run` 里一直有

```rust
if let Some(r) = &ctx.referer {
    if !r.is_empty() { req = req.header("Referer", r.as_str()); }
}
```

而 `crates/adl-core/src/probe.rs` 的 `probe_once` 只发 `Range: bytes=0-0` +
`Accept-Encoding: identity`，**一个自定义头都不带**。探测是下载的第一步，
它在 403 处就返回了，worker 根本没机会启动 —— 所以看到的是"整个任务失败"
而不是"下到一半 403"。

B 站 CDN 的防盗链判据就是 Referer：实测同一条地址 `HEAD`/`GET` 不带 Referer
都是 403，带上 `https://www.bilibili.com/` 都是 206。

#### 13.43.3 修法

`probe.rs` 新增

```rust
pub async fn probe_with(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
    extra: &[(String, String)],
) -> Result<(Probe, ProbeMeta)>
```

`probe(client, url)` 保留为不带头的薄封装（内部转调 `probe_with(.., None, &[])`），
`probe_once` 相应加两个参数：先按 `extra` 逐个塞头，再塞 `Referer`。
`engine.rs` 的探测调用改成

```rust
probe::probe_with(&client, &url, opts.referer.as_deref(), &opts.headers).await?
```

这样探测和 worker 用的是**同一套请求头**，不会再出现"窗口说获取不到、点开始
却又能下"的自相矛盾。

#### 13.43.4 「新建下载」窗的预探测同理

`crates/adl-gui/src/addwin.rs::spawn_probe` 原来只有 `(gui, url)` 两个参数，
同样不带 Referer —— B 站视频弹出来会显示"获取文件信息失败"。改成

```rust
pub fn spawn_probe(gui: &Arc<Gui>, url: String, referer: String, cookies: String)
    -> Receiver<ProbeOut>
```

Cookie 走 `extra`（`("Cookie", ...)`）而不是拼成一行塞给 reqwest —— 和
`DownloadOptions.headers` 的处理方式对齐。

另外 `needs_probe()` 的判据从"地址变没变"改成 `probe_key()`：
`url \u{1} referer \u{1} cookies`。只比地址不够 —— 用户把 Referer 补上以后
地址没变，但能拿到的结果完全不同，不重探就永远停在 403。

#### 13.43.5 实测

- 同一 B 站 URL 带 `referer`：`failed 资源不存在（HTTP 403）` → `downloading`
  → `completed 51973319/51973319`，落盘 `bili-test.mp4` 51,973,319 B，
  与 `durl[0].size` 逐字节一致。
- 预探测（`confirm` 模式弹出的「新建下载」窗口）：文件名 `137649199_da2-1-192.mp4`、
  徽章 `49.6 MB`、「服务器支持分段，会用多连接下载。」全部正确显示。

#### 13.43.6 复用教训

**凡是"探测"和"真下载"走两个函数的地方，都要检查两边的请求头是否一致。**
这次的代价很直接：功能在扩展侧已经做完、URL 也解对了，却卡在一个 403 上，
而且错误信息（`资源不存在`）指向的是"链接错了"，与真实原因（缺 Referer）
完全不相干。

### 13.44 dash 音视频分离、合并、以及扩展侧的 Referer

#### 13.44.1 为什么不能只用 `fnval=1`

`fnval=1` 的 `playurl` 给的是一个**音视频已经压在一起**的 mp4，看着最省事，但它
天花板很低：未登录只到 480P，登录也就 720P；而且换画质要整条重下。

要高画质只能走 `fnval=4048` 的 dash，返回的是**两条独立的流**：
`dash.video` 和 `dash.audio`（都是扁平数组，同一画质会给出 `avc1` / `hev1` /
`av01` 两三份编码）。所以要 ADL 下视频轨、再用 ffmpeg 把音频轨合进去。

画质档位（`id` 越大越清晰）：`120` 4K / `112` 1080P+ / `80` 1080P / `64` 720P /
`32` 480P / `16` 360P。选流规则：`id` 降序 → 同档 codec 偏好
`avc1` > `hev1|hvc1` > `av01`（H.264 兼容性最好，Windows 自带能播）→
`bandwidth` 降序。

#### 13.44.2 音频轨怎么过河

音频 URL 和视频 URL 一样受防盗链保护，所以不能直接扔给 ADL 当第二个任务
（那会变成两个任务、两份进度、用户还得自己合）。做法是**把音频地址随任务带下来**：

- `SavedTask` / `Task` / `Prefill` / `AddWin` 各加一个 `audio: Option<String>`
  （纯透传字段，界面上不可编辑 —— 它是扩展解析出来的，用户能改的只有文件名和目录）；
- `spawn_auto_actions` 和 `do_run_task_action` 构造的 payload 里带上 `"audio"`；
- 插件 `mergeDash()` 先用 ffmpeg 把音频轨**直接拉到本地临时文件**（带
  `-headers "Referer: ...\r\nUser-Agent: ..."`，因为 ffmpeg 的 http 协议能自己带
  这些头），再 `-c copy` 把它合进视频轨。

这样只需要一个任务、一份进度条，中间文件也只有音频那一个临时文件（合完删掉）。

#### 13.44.3 三个把功能卡死的 bug

**① `needs_trusted` 读错了键。** `spawn_auto_actions` 原来读
`a.get("trusted")`，但 `trusted` 这个键在**插件条目**上，动作条目里只有
`needs_trusted`（`ui.collect` 算好的 `!trusted && !granted`）。恒为 `false`
的后果是：信任模式下自动转码也被跳过 —— 视频下完了、合并从没跑，落盘的 mp4
只有画面没有声音。改成读 `needs_trusted`。

**② ffmpeg 拒绝输出到输入的同名路径。** 实测
`ffmpeg -y -i x.mp4 -i a.m4a -c copy -movflags +faststart x.mp4` 直接
`Output x.mp4 same as Input #0 - exiting` / exit `-22`。而合并时 `out` 通常
**正好等于**视频轨路径（视频轨就叫 `<名字>.mp4`），必然踩中。改成先写
`<名字>.merged.mp4`，成功后再改名盖过去。

**③ 宿主没有改名能力。** 为了②新增 `fs.rename`（`hostapi.rs` +
`runtime.rs` 的 PRELUDE）。注意 **Windows 的 `rename` 不覆盖已存在的目标**，
所以要先 `remove_file(to)` 再 `rename`。

#### 13.44.4 扩展侧：`fetch` 设不了 `Referer`

`biliReachable()` 用 `fetch(url, {headers:{Referer, Range}})` 探活，在隔离 Edge
里**永远返回不可达**，10 轮后报「CDN 节点都连不上」。原因是 **`Referer` 是
forbidden header**，扩展里 `fetch` 设了也会被浏览器丢掉（页面上下文里同一个
`fetch` 却能看到 206 —— 因为页面本来就在 `bilibili.com` 源下）。

正路是 `declarativeNetRequest` 的 `modifyHeaders`：

```js
chrome.declarativeNetRequest.updateDynamicRules({
  removeRuleIds: [1],
  addRules: [{
    id: 1, priority: 1,
    action: { type: "modifyHeaders", requestHeaders: [
      { header: "referer", operation: "set", value: BILI_REFERER },
      { header: "origin",  operation: "set", value: "https://www.bilibili.com" } ] },
    condition: {
      requestDomains: ["bilivideo.com", "bilivideo.cn", "mountaintoys.cn"],
      resourceTypes: ["xmlhttprequest"],   // 不碰 media，别搅页面自己的播放
    },
  }],
});
```

`manifest.json` 必须加 `"declarativeNetRequest"` 权限，否则 `updateDynamicRules`
直接 reject（且静默 —— 只在 catch 里打一行 warn）。规则是**动态规则**，浏览器
重启后还在，但扩展重载/首装会清掉，所以在 `biliResolve` 开头和 SW 末尾自检时
各补一次（幂等）。

另外：**视频轨和音频轨的可用 CDN 集合几乎不重叠**（视频常落在
`b-*.edge.mountaintoys.cn`，音频常落在 `x5zu89j.*` / `svxm5w.*`）。早期实现要求
"同一次 `playurl` 里两路都通"，实测 12 轮配不上一次。改成**各自独立找第一个
可达节点**，两个都有了就返回。

#### 13.44.5 下载按钮插进播放器控制条

用户 m36047 要「图标放在视频中间那排按钮那边」。实测 B 站播放器结构：
`.bpx-player-control-bottom` 是 flex 三块（left 上一集/播放/时间、center 空
375px、right 画质/选集/倍速/字幕/音量/画中画/网页全屏/全屏），用户看到的那排
"中间图标"其实是 **bottom-right**。所以按钮插进
`.bpx-player-control-bottom-right`、位置在 `.bpx-player-ctrl-pip` **之前** ——
永远在全屏按钮左边，不会挡。

两个必须的细节：

- 🔴 宿主 `div` 要显式 `display:inline-flex`。该容器在某些皮肤下是
  `display:block`，默认 block 的子元素会**撑满整行 901px**，按钮贴在整条最左、
  离全屏按钮隔一大片空白。
- 🔴 度量要照抄原生按钮：`36×22`、`padding:0`、`border-radius:0`、
  `background:transparent`、`color: rgba(255,255,255,.8)`，图标用 16×16 的
  `currentColor` SVG。不这么做就是一块比别人大一圈的绿色胶囊。

全屏时 B 站会整块重建控制条，节点会丢 → 监听 `fullscreenchange` 重新
`attachBar()`；B 站是 SPA，站内换视频不重载页面 → 监听 `popstate` 后 300ms 再
`attachBar()`。

#### 13.44.6 实测

- 扩展 → `adl-bili` → 弹出「新建下载 - DMSO为什么总是除不掉.mp4」（徽章
  `24.7 MB`）→ 开始下载 → 48.8 秒完成；
- 落盘 `DMSO为什么总是除不掉.mp4` **30,233,257 B**，`ffprobe` 两条流：
  `h264 480x852` + **`aac`**，`duration=278.384580`；
- 目录里只剩最终 mp4，`.audio.m4a` / `.merged.mp4` 均已被清掉；
- 通知链共三条：`无损转 MP4：正在处理` → `下载完成：… 24.7 MB · 用时 48.8 秒`
  → `无损转 MP4 | 已合并音轨：…`。

#### 13.44.7 复用教训

**"内容在别的域、而且那个域校验 Referer"的时候，扩展的 `fetch` 帮不上忙 ——
`Referer` / `Origin` / `Cookie` 都是 forbidden header，只有 `declarativeNetRequest`
能改。** 这条适用于所有防盗链的 CDN，不止 B 站。

### 13.45 没有转换插件时，至少要说清楚差哪一步

用户 m37230 直接问了：「如果我们没安装这个 ffmpeg 的插件我们下载 b 站那些视频还有
m3u8 应该会出问题的吧？这个有治法吗？」答案是**会**，而且此前界面上完全看不出来：

- `.m3u8` 下下来只是几百字节的**播放列表文本**，双击打不开；
- B 站 dash 下的是**纯视频轨**（`.m4s` / 无声 mp4），能播但没有声音。

用户 m37250 定了调子：「一些简单的内置没事但是我不想让软件太臃肿」——所以
**不把 33 MB 的 ffmpeg 塞进本体**（那是「自带一个转换器」的方案，被否）。
用户 m37291 选了 A + D：内置一个小检测 + 明确提示 + 一键跳去装。

#### 13.45.1 守卫是内置插件，不是散落在引擎里的 if

新增第五条内置插件 `com.adl.media-guard`（`crates/adl-builtin/src/plugins.rs` 的
`CATALOG`），`fixed: false` / `enabled_by_default: true` / `hooks: ["onComplete"]`。
它落在「内置插件 · 可调整」组，用户可以关掉，但不用装、不占体积（纯 Rust 判断
扩展名）。执行体在 `crates/adl-builtin/src/hooks.rs`：

```rust
fn needs_converter(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "m3u8" => Some("这是播放列表，不是视频文件本身，直接打不开"),
        "m4s" => Some("这是分开的视频轨，没有声音"),
        _ => None,
    }
}
```

只认这两种扩展名：`.ts`（HLS 分片，装不装插件都放不了）、`.mp4`（可能本来就完好）
都不猜。`onComplete` 尾部判 `media_guard && !converter_present` 才说话。

#### 13.45.2 「装了没放行」和「压根没装」是两件事

第一版只有 `converter_present: bool`，用户看到的是同一句「还差一步」。可是:

- 没装 → 该去市场装；
- 装了、但安全模式下没放行 → 该点一次「允许」，去市场等于让他装第二遍。

所以拆成两个字段：`converter_present`（装了**且**放行 / 信任模式）、
`converter_installed`（装了没有）。`build_hooks`（`crates/adl-gui/src/main.rs`）里
一次算好：

```rust
let converter_present = plugins.contains(HLS_PLUGIN)
    && (cfg.mode_trusted() || plugins.is_granted(HLS_PLUGIN));
let converter_installed = plugins.contains(HLS_PLUGIN);
```

🔴 `a && b || c` 会按 `(a && b) || c` 结合 —— 信任模式下插件**没装**也会判成
"在"，必须写括号。`PluginHooks::contains` 是为此新加的（问的是"真正加载进来
的那一份"，不是磁盘上有没有目录：用户关掉插件，守卫就该重新开口）。

#### 13.45.3 黄条画在「新建下载」窗，不画在任务里

任务已经下完了才提示「还得转一下」，用户已经困惑过一次。提示要出现在**他要下
这个文件的那一刻**——`crates/adl-gui/src/addwin.rs` 里判：

```rust
let wants_converter = {
    let path = w.url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    path.ends_with(".m3u8") || !w.audio.trim().is_empty()
};
```

`w.audio` 非空就是 B 站 dash（扩展把音频轨一起传过来了，见 §13.44.2）。

#### 13.45.4 三条把界面弄坏的坑（都实测踩过）

1. 🔴 **不能用 `horizontal_wrapped` 再套 `right_to_left`**：换行时右边那段会被排到
   **下一行的行首**，按钮直接压在第二行文字上（第一版「去插件市场…」糊在
   「插件后，在这条任务上点…」上面）。必须给文字块一个算好的定宽（`text_w =
   available_width - btn_w - 8`），按钮才有自己的位置。
2. 🔴 **正文必须压成一行**（约 25 个汉字以内）：正文折成两行，黄条高度就超过
   `BAR_EXTRA_H = 66.0`，底部「开始下载」被挤出窗口（实测过一次）。所以正文只
   说"为什么打不开"，下一步动作交给按钮文案（「去插件市场…」/「去插件页…」）。
3. 🔴 **窗口高度是按需发的**：`AddWin.size_for` 从 `bool` 改成 `f32`（记"上次设
   成多少"），`want_h = 档位高度 + 有黄条时 BAR_EXTRA_H`，只在**变化那一帧**发
   `ViewportCommand::InnerSize`。`with_max_inner_size` 同步放到 `MAX_H`，否则
   黄条一出窗口就被夹回去。

#### 13.45.5 「去插件市场」不能只改 tab

市场页的自动拉取挂在 `plugins.rs` 的

```rust
let enter_market = t == PluginsTab::Market && self.plugins_tab != t;
```

——它判的是「用户点了分段控件、而且和上一次不同」。黄条直接把
`self.plugins_tab` 设成 `Market`，那一帧判定等于"没有切换"，**清单永远不拉**，
界面停在「还没有清单」（实测截图就是这个）。所以黄条那条路要自己发起：

```rust
if self.market_rx.is_none() && self.market_entries.is_empty() {
    self.market_note = None;
    self.market_rx = Some(market::start_fetch(&self.gui, self.market_url.clone()));
}
```

已经有清单（用户之前逛过）就不重拉，省一次 GitHub 请求。同理「去插件页放行」
送去 `PluginsTab::Installed` 并把 `plugin_snapshot_at` 拨老，强制重扫一次。

#### 13.45.6 复用教训

**「下完才发现用不了」是最难补救的一类提示。** 凡是"下载产物需要二次加工才能
用"的情形（HLS 播放列表、dash 分轨、分卷压缩包、需要密码的加密包），都应该在
**新建下载**这一步就把话说清楚，而不是等到完成回调里补一条消息。完成回调那条
也要留着（用户可能从命令行/浏览器批量丢进来，没走弹窗）。

### 13.46 「先弹窗、后解析」：一单两包，以及它引出的三个坑

浏览器接管的路数变了：**先把窗摆出来，地址随后补进去**。用户 m38046 的原话
是「为啥点下载视频按钮（b站的）要等这么久才能弹窗出来呢？不能先弹窗再等下载
吗？」—— 慢的从来不是投递，是解析（要问 `playurl`，再挨个试 CDN 节点，实测
常 6~10 轮，好几秒里屏幕上什么都不动，用户以为点丢了就又点几下）。

实现上是**一单两包**：

| 包 | `key` | `url` | `defer` | 作用 |
| --- | --- | --- | --- | --- |
| 占位包 | `bili:<bvid>` | 空 | `true` | 把窗摆出来，「开始下载」置灰 |
| 地址包 | 同一个 `key` | 真地址 | 不带 | 填字段、解除转圈、可以开下了 |

桌面端按 `key` 认窗（`crates/adl-gui/src/main.rs` 的 `pending_prefill` 消费循环），
所以第二包落在**同一个**窗里，不会开出第二个。

#### 13.46.1 🔴 迟到的那包会把取消掉的窗变回来

`WinAction::Cancel` / 关窗走 `add_wins.retain(...)` 把窗删掉。B 站解析十秒上下，
用户早关窗了它才回来 —— 这时按 `key` 找不到窗，于是**又开一个新的**。用户
「点下载 → 取消 → 再点 → 再取消」（m38338）就攒出一串没人要的窗：一个窗一个
真 OS viewport，还要 `with_icon()` 造一次图标，越点越慢直到卡死。

修法是**墓碑**（`App.add_cancelled: HashMap<String, Instant>`）：

- 关窗时把该窗的 `key` 记进去（`CANCEL_TTL` = 120 秒）；
- 地址包到达时先查墓碑，命中就 `continue`（丢弃，不开窗）；
- **占位**包（`defer && url` 为空）到达时把墓碑清掉 —— 那是用户确实又点了一次，
  是新的意图，不该被上一次的取消挡住；
- 过期清理挂在 `fn logic` 的 60 秒例行里，不依赖"关窗那一刻顺便清"
  （用户可能开个窗就再也没关，程序挂到明天）。

#### 13.46.2 🔴 每次点击都从头开一趟解析，三样东西各自堆积

扩展侧三处，任一处单独看都不致命，叠在一起就"越点越慢"：

1. `biliResolve()` 的 `for (i < 10)` 每轮一次 `playurl` + 一次带 `Range: bytes=0-1`
   的 CDN 请求（实测 321~415 ms）—— 连点三次就是三趟独立跑十几轮，抢 socket。
   **修法**：`biliInflight: Map<bvid, Promise>`，同 bvid 的并发请求并到同一个
   promise 上（`finally` 里只清自己那一格，别把后来者的抹掉）。
2. `ensureRefererRule()` 每次都 `updateDynamicRules({removeRuleIds:[1], addRules:[1]})` ——
   先删后加，并发两个就是自己跟自己抢，中间那一下请求没有规则 → CDN 403。
   **修法**：模块级 `refererRuleReady`，成功一次就不再重挂。
3. `keepAlive()` 每次起一个新的 `setInterval(20000)`。
   **修法**：全局一个定时器 + 引用计数（`aliveTimer` / `aliveUsers`），最后一个
   用完才 `clearInterval`。

#### 13.46.3 🔴 视频轨必须 206，音频轨 200 也行

`biliReachable()` 早先返 bool（`206 || 200`），把"忽略 Range 回 200 整包"的节点
也当可用。ADL 的分片下载硬要求 206（`engine.rs` 的 `RangeIgnored`），于是任务
一开就 `failed`：`服务器忽略了 Range 请求（期望从 4194304 开始，返回 200）`。

改成**返回状态码**：视频轨判 `=== 206`，音频轨判 `> 0`（音频由 ffmpeg 整段拉，
200 完全够用）。

#### 13.46.4 🔴 MV3 的 SW 会被回收，占位窗就永远转圈

`sendResponse()` 一返回，那条消息不再算"活跃"；解析跑到一半 SW 被杀，
`biliResolve()` 的 promise 连同后面那句 `fillPlaceholder()` 一起消失 → 窗口
永远停在「正在解析视频地址」。用 `keepAlive()` 每 20 秒调一次极轻的扩展 API
把空闲计时器按回去，`finally` 里停掉。

#### 13.46.5 实测

| 场景 | 结果 |
| --- | --- |
| 连点 5 次（同一视频，解析中） | `addWins=1`，只有一窗 |
| 「点→取消」6 轮 | 每轮 `whileResolving=1` / `afterCancel=0`；`/bridge` 全程 3~8 ms |
| 迟到地址包（关窗后 0.8 秒到达）6 轮 | `afterLateFill=0`，窗没复活 |
| 取消后同 key 再点占位 | `addWins=1`，墓碑被清、新窗正常出来 |
| 真机 B 站（隔离 Edge + CDP 真实触发） | 占位窗即时出现 → 数秒后变成 `新建下载 - DMSO为什么总是除不掉.mp4 - ADL` |

**复用教训**：凡是"先给用户看、内容稍后到"的交互，都必须回答三个问题 —— ① 迟到的
内容落到哪儿（这里：按 `key` 认窗）；② 用户中途取消后它还要不要（这里：不要，
用带 TTL 的墓碑挡住）；③ 用户反复点会不会堆东西（这里：窗口按 key 去重、解析按
key 合并、定时器和规则各只留一份）。

### 13.47 守卫只看「装没装」，放行问在真要转的时候

用户 m38685 的原话是："我们现在有媒体文件守护，我现在下载了转换工具，现在我要下载
b 站视频，现在还是会弹还差一步的提醒。所以我想转换工具可以加一个消息提示给媒体文件
守护，然后让弹窗说可以转换了。而且转换的时候要弹哪个警告用户安装的插件行动，让用户
是否继续运行。"

#### 13.47.1 上一版的错：把"允许"拦在了下载之前

`build_hooks` 里原来算的是

```rust
let converter_present = plugins.contains(HLS_PLUGIN)
    && (cfg.mode_trusted() || plugins.is_granted(HLS_PLUGIN));
```

守卫（§13.45）拿它决定黄条要不要出现。于是 safe 模式下**装了插件也照样弹**：放行状态
存在进程内存里（`hostapi::GRANTS`），重启就清空，用户装完、下完、重启一次，黄条又来。
用户看到的不是"差插件"，而是"我明明装了"。

#### 13.47.2 现在的分工

| 时机 | 谁说话 | 说什么 |
| --- | --- | --- |
| 新建下载（地址刚到手） | 守卫黄条 | 只在**压根没装**转换插件时出现：这份文件下下来打不开/没声音，去市场装 |
| 下载完成、真要转换 | 放行确认框 | 这个动作要跑外部程序，允许吗？允许并继续 / 取消 |

`converter_present = plugins.contains(HLS_PLUGIN)` —— 只问"在不在"。允许那一步交给
真正要跑的时候问，理由：① 用户此刻才有明确动机（文件已经下好了）；② 没装东西却先要
一次允许，等于把"要不要装"和"要不要信任"混成一件事；③ safe 模式的默认姿态不变。

#### 13.47.3 自动转码怎么把"要不要放行"问出来

自动动作原来在没放行时是**静默 `continue`**（`queue_fn.rs::spawn_auto_actions`）——
用户完全不知道发生过什么。现在改成入队一个请求：

```rust
if needs_grant && !adl_plugin::hostapi::is_granted(plugin) {
    let head = why.trim_end_matches(|c: char| c == '。' || c == '.');
    q.push(crate::GrantReq {
        plugin: plugin.to_string(), name: pname,
        why: format!("{head}。下载已经完成了，要现在让它处理这个文件吗？"),
        action: action.to_string(), task_id: id,
    });
    continue;
}
```

三条要点：

- **同一个 task + plugin 只问一次**（按 `task_id` + `plugin` 去重），否则批量转十个文件
  会连弹十个框；
- `risk_explain` 自带句号，`trim_end_matches` 削掉再接，不然界面出现「…这台机器。。
  下载已经完成了…」；
- GUI 侧把请求放进 `Gui.pending_grant` 而不是直接弹 —— `spawn_auto_actions` 跑在
  下载线程里，没有 `App`。`fn ui` 里消费时如果已经有一个确认框挂着，就**放回队列下帧
  再问**：覆盖会等于让用户点了他没看见的事。

#### 13.47.4 实测

| 场景 | 结果 |
| --- | --- |
| 插件在位，下 `.m3u8` | 新建下载窗 660×480，**无黄条** |
| 临时移走插件目录，同一请求 | 660×579，黄条「还差一步才能用 / 这是播放列表… / 去插件市场…」 |
| 本地 HLS 下载完成（safe 模式、未放行） | 主窗弹「允许「本地媒体转换」运行吗？」+ 风险说明 + 允许并继续/取消 |
| 点「允许并继续」 | 输出 `grant-test.mp4` 141,104 B，`ffprobe` h264 6.000s + aac 6.037s |

### 13.48 守卫常开、站名泛化、清掉三处死代码（2026-12-04）

用户 m39073：「真转换时弹吧，然后就是你看着修bug吧，还有就是可以不用指定b站，不然目的太明显了。还有媒体守卫的话我觉得固定常开吧？」

#### 13.48.1 守卫改 `fixed: true`

`crates/adl-builtin/src/plugins.rs` 里 `com.adl.media-guard` 的 `fixed` 从 `false` 改 `true`。
理由（写在源码注释里）：它只是把「下载成功」和「能看」之间的落差说出来，关掉它唯一的
后果是用户对着一个打不开的文件猜半天 —— 没有让人想关的理由。

测试跟着改：`media_guard_is_toggleable_and_on_by_default` → **`media_guard_is_fixed_and_on_by_default`**，
断言 `g.fixed`。另外新增 `only_notify_on_complete_is_toggleable`，遍历 CATALOG 断言
「`!info.fixed` 等价于 `id == "com.adl.notify-on-complete"`」—— 把"哪些能关"钉进测试，
免得以后又悄悄多一个可关的。

#### 13.48.2 站名泛化

用户的意思是**别让人一眼看出这软件专为某一家做的**。做法分两层：

- **标识符**（`browser-extension/{background,content}.js`）：`biliResolve→resolveMedia`、
  `biliReachable→probeTrack`、`biliApi→siteApi`、`biliBvid→pageVideoId`、`BILI_REFERER→SITE_REFERER`、
  `pickDash→pickTrack`、消息类型 `adl-bili→adl-media`、字段 `bvid→vid`、占位 key 前缀
  `bili:` → `page:`。
- **注释与界面文案**：统一说「音视频分离的站点」「分轨视频」「视频页」「这个站点的 CDN」。

🔴 **必须保留的**：`SITE_REFERER = "https://www.bilibili.com/"`、`api.bilibili.com`、
DNR 的 `requestDomains: ["bilivideo.com","bilivideo.cn","mountaintoys.cn"]`、
`content.js` 里的 `/(^|\.)bilibili\.com$/i` 与 `/video/(BV[0-9A-Za-z]+)/`。
这些不是"点名"，是实现本身 —— 换掉就不工作了。泛化的是**措辞**，不是能力。

🔴 改含中文的 `.js` 一律用 Node 脚本逐字面量替换。这一轮第一次用 PowerShell 顺手做了
`s.replace(/ {2,}/g, " ")`，把整份 JS 的缩进吃掉了，只能 `git checkout --` 回滚重来。

#### 13.48.3 三处死代码

都是 `cargo build` 的 warning 指出来的，删掉不动行为：

| 位置 | 处理 |
|---|---|
| `crates/adl-gui/src/static_server.rs`（171 行） | **整个删除**。M5 时给 Vue 用的静态服务器，`main.rs` 从来没 `mod` 它，不参与编译。README 里那段"已被原生界面取代"的历史说明保留。 |
| `crates/adl-gui/src/main.rs` 的 `fn run_command` | 删掉。终端那条路（`crates/adl-gui/src/terminal.rs` 的 `plugin run`）改成直接调 `self.run_command(p, c)`，闸门（`needs_grant` → 确认框 → `GrantThen::Command`）就只有一份了。 |
| `crates/adl-gui/src/hooks_all.rs` 的 `has_ui`/`is_empty`/`len`/`converter_installed` | 删掉前四个。`converter_installed` 从 m38685 起和 `converter_present` 恒等（守卫只看装没装），留着只会让人以为两者有区别。 |

`build_hooks` 里那两个恒等的局部变量也顺手合成一个。

#### 13.48.4 复用教训

- **"固定常开"和"默认开"是两种语义**：`enabled_by_default: true` 只是初始值，用户仍能关；
  `fixed: true` 才是界面上连开关都不画。写测试要断言 `fixed`，不能只断言 `enabled_by_default`。
- **泛化站名要先分清楚"措辞"和"实现"**：域名、请求头、正则属实现，删了功能就坏；
  注释、提示语、变量名属措辞，改了只是更中性。一刀切替换会连带把功能改死。
- **死代码是 warning 报出来的，不是猜出来的**：`cargo build` 的 `never used` 列表就是清单，
  一条一条消，别顺手重构。

### 13.49 消息页虚拟滚动：只画看得见的那些

#### 13.49.1 触控板滑得快才卡，鼠标不卡

用户 m39501 / m39508：「消息栏那边滑动快的话会卡一下在上去，就是有延迟」，
而且**只有触控板有、鼠标滚轮没有**。

三件事叠在一起：

1. `page_notices` 每帧 `items.iter().rev().cloned().collect()` 克隆最多 200 条，
   然后**全部 200 条都画**：每条一个 `egui::Frame` + 两三个 label + 一段 `rect_filled`。
2. 滚动跨过未读条目时走 `mark_read_at` + `notices.save()`，
   而 `save()` 是 `serde_json::to_vec_pretty` → 写临时文件 → rename，
   **滚动中每帧都可能落一次盘**。
3. Windows 上 `egui-winit` 不区分设备来源（`lib.rs:1066`，只有 macOS 给
   `Trackpad`），触控板发的是 `PixelDelta` → `MouseWheelUnit::Point`，
   而 `wheel_state.rs` 的 `is_smooth` 对 `Point` 判 `delta.length() < 8.0`：
   触控板小步长常满足 → 直接进 `smooth_wheel_delta`（不衰减、一帧吃掉一大坨）；
   鼠标是 `LineDelta` → 进 `unprocessed_wheel_delta`，按 0.9/0.1s 摊到多帧。

于是"只有触控板卡"：它一帧跨过的条目多，上面两条（画 200 张卡 + 落盘）同时被触发。

#### 13.49.2 三条把画面弄坏的坑

- 🔴 `ui.set_height(total_h.max(ui.available_height()))` 会虚高：滚动区内部的
  可用高度是外层剩下的一大片，撑进去之后内容高度虚高，**滚到下面就整片空白**。
  必须只报真实内容高度 `ui.set_height(total_h)`。
- 🔴 时间分隔标题必须在**预扫**里算完。虚拟滚动每帧只画视口内的几条，
  如果"是不是分组第一条"靠绘制顺序判断，滑到中间时每帧看到的"第一条"都在变，
  标题忽有忽无、块高跟着抖。改成 `tops[i]`（起始 y）与 `heads[i]`（该条前面
  标题占的高度）两个预扫数组。
- 🔴 裁剪比较必须用**内容坐标**：`tops[i]` 对 `viewport.min.y / max.y`。
  拿 `top = top0 + tops[i]`（屏幕坐标）去比，滚到下面时
  `ui.max_rect().top()` 变成负几千，永远判"在视口上方"，同样整片空白（实测踩过）。

#### 13.49.3 已读落盘改到 `logic` 里节流

`mark_read_at` 只改内存，攒一个 `notices_dirty_at`；`fn logic`（每 250ms 醒一次）
里判断 `!ctx.input(|i| i.is_scrolling()) && 距上次 >= 300ms` 才 `save()` 一次。

放 `logic` 不放 `page_notices`：用户滚完立刻切页的话，靠页面自己下次被调用
就永远等不到落盘。

#### 13.49.4 实测

- 52 条消息，滚轮 40 格到底：视口内正常出内容（深色像素比 0.0423），不再是 0.008 的空白。
- 滚回顶部正常（0.0387）。
- 复用教训：**"虚拟滚动"不是换个 API 就完了**——坐标系、分组标题、内容总高，
  三样都要在预扫里一次算清，才不会"某些滚动位置是空的"。

### 13.50 交付物：一次打包四样东西（2026-12-04）

用户 m40483：「你清理一下项目其他的东西，让后重新弄一个浏览器插件zip和软件exe放文件夹，
我准备上传浏览器插件了」—— 要的不是"随时能编出来"，而是**一个可以直接拿走的目录**。

#### 13.50.1 目录形状

`dist/ADL-0.2.5/` 四样平铺，不带子目录：

| 文件 | 大小 | 用途 |
|---|---|---|
| `adl-gui.exe` | 11,564,064 | 图形界面本体（已签名，`FileVersion 0.2.5.0`） |
| `adl.exe` | 3,414,560 | 命令行（同一份源码、同一张证书） |
| `adl-browser-bridge-0.4.9.zip` | 39,974 | 浏览器扩展包，**zip 根目录直接是 manifest.json**，不能有外层文件夹，否则商店/开发者模式都认不出 |
| `ADL-Setup-0.2.5.exe` | 30,007,288 | 安装包（内部同样签名，`FileVersion 0.2.5`） |

#### 13.50.2 三个必须记住的坑

1. **构建 release 前先清掉三个环境变量**：`CARGO_TARGET_DIR` / `CARGO_PROFILE_RELEASE_LTO` /
   `CARGO_PROFILE_RELEASE_STRIP`。开发时为了快把它们设成 `probe\eguiprobe\target` + 关 LTO，
   忘了清就会得到 14.1 MB 的调试式产物，而不是 11.0 MB 的发行版。
2. **自签名 + 时间戳 ⇒ 同一份源码每次编出来的 sha256 都不同**。这次 `adl-gui.exe` 是
   `82292e38…`，已发布 asset 是 `f267d965…`，大小一致、签名都 `Valid`。所以
   "重编一遍能复现 Release 字节"是错的；要逐字节相同只能直接复用 Release 里的文件。
3. **`cap.ps1` 依赖 `probe\shot.cs`，别顺手删 `probe` 里的 .cs/.ps1**。这次清理把 `shot.cs`
   删掉了，截图立刻报 `Add-Type : Cannot bind parameter 'Path' … does not exist`。
   已改成用 `cap2.cs`（`[Cap2]::Shot(outPath, pid, delayMs)`：设 DPI 感知 → 前置窗口 →
   抓窗口矩形），少一个依赖。

#### 13.50.3 清理的边界

按"能不能再生成"划一刀，而不是按"看起来像不像是垃圾"：

- **删**：`target/`（2.5 GB 构建缓存）、`probe/eguiprobe`（5.0 GB 快速构建目录）、
  隔离 Edge 的 profile（`edge-bh*` 共 1.2 GB）、测试样本与产物（`probe\data`、`hlsg`、
  `hlsout`、`mtest`、`burst-*`）、`dist\stage`、以及第三方参考源码
  （`PowerShell-master` 65.9 MB、`6.43.18_0`）。合计约 8.5 GB。
- **留**：`probe/` 里那十来个自己写的 C#/PS1 工具（截图、点击、列窗口）、
  `probe/adl-index-priv.pem`（**扩展索引签名私钥，删了就再也签不出能被客户端接受的 index.json**）、
  `certs/`（代码签名 pfx）、`scripts/`、`docs/`、`installer/`。
- 复用教训：**清理前先给每个待删目录做一次 `Resolve-Path` 前缀校验**（必须 `E:\ADL\` 开头），
  再删；否则一条写错的 `Remove-Item` 就是不可逆的事故。

### 13.51 分轨视频的合并不该被「自动转换」开关拦掉（2026-12-05）

#### 13.51.1 现象

用户装了「本地媒体转换」插件，下分轨视频，落盘仍然只有画面没有声音。
`D:\ADL\data\notices.json` 只有「下载完成」没有「已合并音轨」；`tasks.json` 里那两条任务的
`audio` 字段明明是有值的（音频轨 URL 在）。

#### 13.51.2 根因

`crates/adl-gui/src/queue_fn.rs::spawn_auto_actions` 里，自动动作的放行判据是：

```rust
if let Some(on) = auto_switch.get(plugin) {
    if !on { continue; }
}
```

`auto_convert` 的默认值在插件自己声明的 `[[ui.settings]]` 里是 `"false"`。
于是**所有**自动动作都被这一条拦掉了 —— 包括「把下载来的音频轨合进视频轨」。

这是把两件不同的事当成一件：

| 动作 | 关掉它的后果 |
|---|---|
| 顺手转个格式（`.mkv` → `.mp4`、抽音轨） | 用户拿到原文件，能自己转，**没有损失** |
| 合并音轨（分轨视频 + 音频轨） | 用户拿到**放不出声音的废文件**，且不会意识到差一步 |

#### 13.51.3 修法

在 `for a in arr` 循环**之前**先把这一单的 `audio` 取出来（原来在函数后段才取），
让放行判据能用上它：

```rust
// 有配套音频轨的这一单不受"自动转换"开关管：开关关着只该让
// "顺手转个格式"不发生，不该让成品缺声音。
if let Some(on) = auto_switch.get(plugin) {
    if !on && audio.is_empty() { continue; }
}
```

判据写成 `!on && audio.is_empty()`，即「开关关着 **且** 这单不需要合并」才跳过。
不需要合并的单维持原行为（用户没开自动转换就不动他的文件）。

#### 13.51.4 实测

用本地 Range 服务器（`E:\ADL\probe\dashfix\range_srv.js`，node 手写 206）喂两条
`ffmpeg` 生成的样本：`v.m4s`（320×240 / 3 s / 57,283 B）+ `a.m4a`（440 Hz aac / 48,961 B）。

`POST /add` 带 `audio` → 下载完成 → **主窗口立刻弹「允许「本地媒体转换」运行吗？」**
（放行框照旧，因为真要跑外部程序）→ 点允许 → 107,094 B，
`ffprobe` 两条流 `0,h264,video,320,240,3.000000` + `1,aac,audio,3.000000`，
目录里只剩最终 mp4（`.audio.m4a` / `.merged.mp4` 都已清掉）。

#### 13.51.5 复用教训

**「默认关」的开关，要先问它关掉的是可选的锦上添花，还是必需的一步。**
同一个 hook 队列里混着这两类动作时，开关不能只看一项配置就统一放行或统一跳过 ——
判据要带上「这一单到底需要什么」。

### 13.52 解析提速，以及「允许它运行」要说清楚是为了哪件事（2026-12-07）

用户 m41095：

> 我发现几个问题，就是这个b站视频下载的这个解析很慢能不能加速一下？还有这个合成的
> 时候需要用户权限但是这个权限不知道是干什么的就说了是要权限去适应本地媒体转换
> 工具，我觉得可以加一个大标题写是要干什么。

两件事互不相干，但都指向同一个毛病：**用户要等，或者用户不知道自己在等什么。**

#### 13.52.1 慢在哪：一轮只试一条地址

`resolveMediaOnce()` 原来的循环：

```js
for (let i = 0; i < 10; i++) {
  const play = await siteApi(`/x/player/playurl?...&fnval=4048...`);  // 一次往返
  if (!bestV) { const v = pickTrack(dash.video); if (v && (await probeTrack(v.url)) === 206) bestV = v; }
  if (!bestA) { const a = pickTrack(dash.audio); if (a && (await probeTrack(a.url)) > 0)  bestA = a; }
  if (bestV && bestA) break;
}
```

三个串行点叠在一起：

1. `pickTrack()` 只返回**一条**（排第一的那条）。它探不通，这一轮就白跑 —— 得回
   到循环开头重新问 `playurl`，而每次 `playurl` 给的都是一组**全新的 CDN 子域**，
   所以"换一轮"实际上就是在赌下次运气好一点。
2. 视频轨和音频轨的探测是 `await` 一个再 `await` 另一个，明明互不依赖。
3. 每一轮至少三次往返（`playurl` + 视频探 + 音频探），十轮上限就是最坏三十次。

站点 CDN 的可用比例本来就不高（见 §13.44.4：坏节点会连不上、会回 503、会忽略
`Range` 回 200），所以"一条一条试"在这件事上必然慢。

#### 13.52.2 改成「一批候选、并发探、先到先用」

- `rankTracks(list, limit)` 取代 `pickTrack(list)`：同一套排序（`id` 降序 → 编码
  `avc1` > `hev1|hvc1` > `av01` → 码率降序），但返回**前 N 条**，并按 URL 去重
  （同一个地址可能在列表里出现多次，重复探没有意义）。
- `firstReachable(cands, ok)`：把候选全部派出去，**第一个让 `ok(状态码)` 成立的
  立刻 resolve**，不等剩下的。全都不行才 resolve null。它自己不会 reject ——
  `probeTrack()` 已经吞掉异常并返回 0。
- 视频轨用 4 个候选、判据 `st === 206`（ADL 的分片下载硬要求 Range，200 的节点
  拿到也用不了，见 §13.46.3）；音频轨用 3 个候选、判据 `st > 0`（音频由 ffmpeg
  整段拉，200 也行）。
- 视频与音频两组的 `firstReachable` 用 `Promise.all` 并行，两路互不等待。
- 轮数上限 10 → **6**：现在一轮能试遍四五个节点，不需要那么多轮。

代价是并发请求数略增（一轮最多 7 个 `Range: bytes=0-1` 的小请求，每个只读 2 字节），
换来的是绝大多数视频**第一轮就定下来**。仍然保留"两路各自独立找"这条 —— 视频和
音频的可用集合几乎不重叠（见 §13.44.4），硬凑同一轮反而永远配不上。

实测（`E:\ADL\probe\speed_old.mjs` 与 `speed_probe.mjs`，同一台机器、同一个视频、
同一时刻先后跑，Node 侧复刻两套算法）：

| 算法 | 结果 | 耗时 |
|---|---|---|
| 旧的（`pickTrack` 一条、两路串行、10 轮） | **失败**，10 轮都没凑出一对 | **116,585 ms** |
| 新的（4/3 条候选并发、`Promise.all`、6 轮） | 第 **1** 轮命中 `id=32` + 音频 `30280` | **576~839 ms** |

旧算法那 10 轮的 `playurl` 单次就 10~21 秒（B 站对连续取流会拖慢），所以它不是"慢在
探测"，是"慢在为了换一条地址而反复问接口"。新算法第一轮就把 4 条候选同时摊开，
一次命中。这一条比任何单次请求的微优化都值钱。

#### 13.52.3 确认框：先说要干什么，再说要什么能力

原来的标题是 `允许「本地媒体转换」运行吗？`，正文是 manifest 里的 `risk_explain`
（「能执行外部程序，或能读写任意路径 —— 等于交出了这台机器」）。这两句都没回答用户
真正的问题：**这次是要拿它干什么？**

`GrantAsk` 加两个字段：

```rust
struct GrantAsk {
    plugin: String,
    name: String,
    title: String,   // 这次要干什么，一句话（大标题）
    what: String,    // 具体对象：文件名，可为空
    why: String,     // 它要什么能力（manifest 的 risk_explain）
    then: GrantThen,
}
```

标题从哪来，按入口分三种：

| 入口 | 标题 | 文件名 |
|---|---|---|
| 任务上的动作（「⋯」菜单 / 详情页 / 批量转换） | 有配套音频轨 → **「把音轨接上，做成能播的视频」**；否则用插件 `[[ui.actions]]` 里的 `label`（如「无损转 MP4」），再退回「处理这个文件」 | `display_name(task)` |
| 下载完成后的自动动作 | 同上（走 `GrantReq`，标题在 `queue_fn.rs` 入队时就算好） | `r.path` 的文件名 |
| 插件页的通用动作 / 命令 | `label` / `运行命令：<command>` | 空 |

「有音频轨就用固定标题」是刻意的：那一单落盘的只是**视频轨**，用户此刻最需要知道的
是"这条下载还缺声音"，而不是插件叫什么名字。插件名和它的能力放在下面两段照旧说明。

弹框版式（`show_grant_modal`）：

```
┌──────────────────────────────────────────┐
│ 把音轨接上，做成能播的视频        ← section_title（大标题）│
│ demo.mp4                          ← 文件名，muted 小字  │
│                                          │
│ 要让「本地媒体转换」来做这件事，它需要下面这些能力：      │
│ 能执行外部程序，或能读写任意路径 —— 等于交出了这台机器。   │
│                                          │
│ 允许之后本次运行期间不再询问（关掉软件就失效）。…        │
│ [允许并继续]  [取消]                        │
└──────────────────────────────────────────┘
```

`GrantReq` 同步加 `title` / `what` 两个字段（这是后台线程 → 界面线程的队列，
`spawn_auto_actions` 在 tokio worker 上、拿不到 `App`，标题只能在入队时算）。

#### 13.52.4 复用教训

**"再快一点"往往不是优化常数，而是把一个串行的赌局改成一次并发的采样。**
一条一条试的循环，问题不在单次请求多慢，而在于**每次失败都要从头再来一遍**；
把候选一次摊开、让最快的那个先回答，同样的网络条件就能快一个数量级。

**权限对话框的第一行必须是"为什么"，不是"是什么"。**
"需要运行外部程序"是能力描述，用户没法拿它做判断；"把音轨接上，做成能播的视频"
才是他在做的事。凡是要用户点"允许"的地方，先回答"你正在帮我做哪一步"。

### 13.53 安装包里不塞插件（2026-12-07）

用户 m41415：

> 其实我们这个exe安装包不用压缩这个plugins这个里面的插件，就是用户自己安装的插件。
> 把这个插件上传到插件市场就行了到时候让用户自己下就行了。

#### 13.53.1 问题的量级

`plugins\com.kralisxc.media-converter\` 是 68.4 MB，其中 `ffmpeg.exe` 33.5 MB、
`ffprobe.exe` 33.2 MB、9 个 MinGW 运行时 DLL —— 全是那个插件自己带的。安装包原本
`Source: "{#StagingDir}\plugins\*"` 整目录打进去，结果一个 11 MB 的程序配了
**28.6 MB** 的安装包，多出来的体积是给**还没决定要不要转码**的用户预装的转码器。

#### 13.53.2 改法：安装包只带程序，插件交给市场

- `installer/adl.iss` 删掉 `Source: "{#StagingDir}\plugins\*"`，`[Files]` 只留
  `adl-gui.exe` / `adl.exe` / `LICENSE` / `README.md` / `browser-extension\*`。
- 新增 `[Dirs]` 一条 `Name: "{app}\plugins"` —— **建空目录**。理由：`load_dir()`
  读不到目录时只 `eprintln!` 然后返回空列表，不会崩，但插件市场首次安装要往这个
  路径写东西，父目录不存在就得先 `create_dir_all`；装的时候就建好，后面省一层。
- `scripts/build-installer.ps1` 的暂存阶段不再 `New-Item ... 'plugins'`、不再拷
  `plugins\*`，改成一并打印 `browser-extension` 的体积。

体积：**28.6 MB → 6.5 MB**。

#### 13.53.3 顺带碰到的两个坑

1. 🔴 **`build-installer.ps1` 必须带 UTF-8 BOM**。用 `edit` 工具改完这个文件后
   BOM 丢了（首字节变成 `35 20 65 68` = `# E`），`powershell -File` 就按 GBK 读
   中文注释，报 `UnexpectedToken` 而完全看不出是编码问题。修法：
   `[System.IO.File]::WriteAllText($p, $t, (New-Object System.Text.UTF8Encoding($true)))`。
2. 🔴 **静默装到自定义目录要先杀进程**。`InitializeSetup()` 里 `tasklist` 命中
   `adl-gui.exe` 会弹 `MsgBox`，`/VERYSILENT` 下这个框没人点 → 安装器退出码 **1**、
   什么也不装、日志也没有。杀干净再装，`exit=0`。

#### 13.53.4 复用教训

**"顺手装上"和"按需下载"是两种不同的产品承诺。** 装机包里预置一个大依赖，
等于替用户决定了"你一定会用到它"，而绝大多数人第一次打开只是想下个文件。
把选择权交回用户，安装包小四倍，插件市场那条链路也顺带被真正用起来 ——
不然它永远只是个摆设。

### 13.54 换源：把三个写死的地址交出来（2026-12-07）

用户 m41579：「插件中心的换源没地方改，你在设置添加一下……这个换源就是更改
下载的加速那些的（自动更新地址也可以换源）」。

#### 13.54.1 三个地址，一处改

| 项 | 原来 | 现在 |
|---|---|---|
| 自动更新接口 | `update::DEFAULT_RELEASES_API` 常量 | `Config.update_api`，空 = 常量 |
| 下载加速镜像 | `update::MIRRORS` 常量，`download_exe` 直接读 | `Config.mirror_prefixes`，空 = 常量 |
| 插件市场索引 | `Config.market_url` 已有，但**设置页没有输入框** | 同一张「换源」卡 |

前两个是真的写死：`update::MIRRORS` 是 `&[&str]`，`market::download_and_install`
与 `update::download_exe` 都直接遍历它。国内直连 GitHub 只有 12 KB/s，镜像
是可用性的前提，但镜像会挂 —— 挂的时候只能等作者发新版本，这就是问题。

#### 13.54.2 镜像列表的规范化放在 `Config` 里

`Config::mirror_prefixes_or(fallback)` 干四件事：`trim`、丢空行、**缺尾斜杠
自动补 `/`**、去重；结果为空才回退 `fallback`。

补斜杠不是洁癖：`mirror_url(prefix, url)` 是 `format!("{prefix}{url}")`，
少了斜杠会拼出 `https://a.comhttps://github.com/...` —— 一个语法合法但永远
连不上的地址，报错还长得像"镜像挂了"。

规范化放在 `Config` 而不是调用点，是因为三个调用点（`update::start_download`、
`market::start_install`、将来的新调用方）都应该拿到同一个形状的列表。

#### 13.54.3 多行输入框的坑

加速镜像是多行（一行一个），用 `TextEdit::multiline`。自动化测试时踩到：

- `SendKeys` 打 ASCII 字母会被**中文输入法**吞进候选窗（实测输入 `https`
  变成「偷偷爬上」）；
- 多行 `TextEdit` 里 `Ctrl+A` 注入偶尔不生效，表现为"追加"而不是"替换"。

结论：注入文本一律走 `keybd_event`（`VkKeyScanW` 取虚拟键），清空用
`End` + 连续退格，多行内容用剪贴板 `Ctrl+V`。这套工具在
`E:\ADL\probe\scr.cs`（`[Scr]::TypeAscii` / `ClearByBackspace` / `Paste`）。

#### 13.54.4 保存链路

三处地址都是草稿字段（`s_update_api` / `s_mirrors` / `s_market_url`），
走和并发、限速一样的「改了 → 显示已更改 N 项 → 点保存才落盘」。
`do_save_settings` 里 `s_mirrors` 先按行拆、去空、再进 `json!`；
`set_settings` 侧再 `trim` 一次（外部 API 调用方可能不干净）。

`market_url` 保存后必须同步 `App.market_url`（启动时算的那个快照），
否则插件页还拿旧地址去拉 —— 而空串要翻译成 `market::DEFAULT_INDEX_URL`，
这个翻译只在 `App::new` 里做过一次。

#### 13.54.5 复用教训

**凡是"用户装不到东西时唯一的出路"的地址，都不能是常量。** 镜像、索引、
更新接口都属于这一类：它们坏掉的那天，恰恰是用户最需要换掉它们的那天，
而那天用户手上只有一个连不上的程序。把它们和并发数、UA 放在同一张设置页里，
不是功能，是留一条退路。

### 13.55 渲染后端交出来：默认省内存，崩了自动进安全启动（2026-12-07）

#### 13.55.1 为什么要把默认改回 glow

用户 m42099 问「为什么打开 GUI 就 287 MB」。实测同一份二进制、同一台机器（Intel Iris Plus 核显）：

| 后端 | 任务管理器「内存」 | 关键 DLL |
|---|---|---|
| wgpu / DX12 | 282 MB | `igc64.dll` 55.6 + `igd12dxva64.dll` 48.9 + `igd12um64icl.dll` 10.3 + D3D 运行时 14.5 |
| glow / OpenGL | 75.5 MB | `igc64.dll` 55.6 + `ig11icd64.dll` 17.1 |

差的那 200 MB 是 Intel 的 DX12 驱动套件，不是我们的代码 —— 任何 DX12 程序在这台机器上都会拉进来。不是泄漏：glow 启动后 0/15/30 秒为 143.7/145.4/147.1 MB（含共享页），wgpu 稳定 322 MB 不涨。

之前默认 wgpu 的唯一理由是 §13.41 记的那次崩溃：glow 走的 `ig11icd64.dll`（31.0.101.2125）会偶发 `0xc0000005` 访问违例，表现为窗口「程序未响应」后进程消失。用户 m42187 定的方案是**两者都要**：平时用省内存的 glow，真崩了才自动升到 wgpu，并让用户自己决定留不留。

#### 13.55.2 崩溃检测：一个标记文件，不是猜

`crates/adl-gui/src/boot.rs`：

```rust
fn marker_path() -> PathBuf            // app_data_dir()/boot.lock
pub fn take_crash_flag() -> bool       // 存在 = 上次没正常退出；读完后立刻重写（内容是 pid）
pub fn clear_crash_flag()              // 正常退出时删
pub fn restart_self() -> Result<(), String>
```

- 标记在 `data/` 而不是 `%TEMP%`：本机 `%TEMP%` 对 Rust 进程是拒绝访问（Os error 5），而且 `data/` 本来就是"这个安装的运行状态"该待的地方。
- `take_crash_flag()` **读完就重写**，而不是等退出时创建：这样启动到一半再崩，下次仍然算崩过。
- `clear_crash_flag()` 挂在 `eframe::App::on_exit`。🔴 eframe 0.37 的签名带参数：`fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>)` —— 少写一个参数是 `E0050`（需要 2 个参数）。
- `main()` 里判断：`let crashed = boot::take_crash_flag(); let recovered = crashed && cfg.renderer_choice() != "wgpu";` —— 已经在安全模式里就不重复提示。

#### 13.55.3 配置项与"保存即重启"

`Config` 新增 `renderer: String`（`""` = 正常 / `"wgpu"` = 安全启动），配套两个方法：

```rust
pub fn renderer_choice(&self) -> &'static str   // ADL_RENDERER > self.renderer > "glow"
pub fn renderer_from_env(&self) -> bool          // 设置页据此提示"当前由环境变量决定"
```

`renderer_choice()` 里认不出的值一律当正常模式 —— 拼写错误不该变成永久安全模式。

设置页「渲染后端」用 `segmented(ui, "renderer", cur, &[(0,"正常模式（省内存）"),(1,"安全启动（wgpu）")])`，走的是和界面缩放同一套草稿 + 「已更改 N 项」+ 黄字「原：…」。

**保存后重启**分两步，不能在 `do_save_settings` 里直接 spawn：

1. 保存时比对 `self.s_renderer_safe != (cfg.renderer_choice() == "wgpu")`，变了就置 `self.restart_pending = true`；
2. `fn ui` 开头看到 `restart_pending` 才 `restart_on_exit = true; closing = true; ctx.send_viewport_cmd(ViewportCommand::Close)`；
3. `on_exit` 里 `clear_crash_flag()` 之后若 `restart_on_exit` 才 `restart_self()`。

理由：`restart_self()` 要先 `platform::release_single_instance()` 再 spawn，而此刻旧进程还握着锁和窗口；在保存那一帧直接 spawn，新进程会撞上单实例锁（这正是 §13.2 记的"更新后程序消失"同一个坑）。走"关窗 → on_exit → spawn"这条现成路径，锁和标记的顺序天然是对的。`--wait-lock` 参数仍然传，留给 15 秒内还没退干净的情况。

#### 13.55.4 询问框

`fn show_safe_boot_modal`：`egui::Modal` + `fade_frame`/`fade_color`，宽 430，标题「上次没有正常退出」，两段说明后两个按钮：

- 「用正常模式启动（省内存）」→ `set_settings({"renderer": ""})` + `restart_pending = true`；
- 「继续安全启动」→ `set_settings({"renderer": "wgpu"})` + `restart_pending = true`；
- 叉 / Esc（`resp.should_close()`）→ 只关框，不动配置 —— "这次先这么用着"。

#### 13.55.5 实测

隔离目录 `E:\ADL\probe\sbtest\`（`LOCALAPPDATA` 指向其 `data\`）：

1. 首次启动 → `data\boot.lock` 出现，内容为 pid；
2. 设置页点「安全启动（wgpu）」→ 顶部「已更改 1 项」、卡片带「已修改」、黄字「原：正常模式（省内存）」；
3. 点「保存设置」→ 软件自己重启（新 pid），`config.toml` 落 `renderer = "wgpu"`；
4. 手改回 `renderer = ""` 后 `Terminate` 硬杀 → `boot.lock` 留下；
5. 再启动 → `startup.log` 出现 `[boot] 上次没有正常退出，本次先进安全模式（wgpu）`，主页弹出询问框；
6. 点「继续安全启动」→ 重启，`config.toml` 保持 `renderer = "wgpu"`。

#### 13.55.6 复用教训

- **"内存大"要拆开看**：任务管理器那个数字里有一大半是显卡驱动的 DLL 映像。不查 `$p.Modules | Sort-Object ModuleMemorySize` 就只会怀疑自己泄漏。
- **崩溃恢复不要靠猜**：标记文件 + `on_exit` 清除，比"上次退出码"可靠（进程被杀根本没有退出码可看）。
- **改启动参数要重启，就得走正常关闭路径**：直接 `Command::spawn` 新进程会撞单实例锁，而"发 Close → on_exit 里 spawn"复用了更新流程里已经验证过的顺序。

### 13.56 待续


- macOS / Linux 的**真机**构建验证仍未做（本机只有 Windows；M 芯片 Mac 无法在本机测）。
  交叉编译也不能替代：`eframe` 的 glow/wgpu 后端要链接平台图形库。
  用户 m18452 已明确「只做 win 先」，这条暂时搁置。
- **剪贴板与 `links` 靠 `eframe` feature 编入**（见 §13.4 的 🔴 警告）：现在是显式写在
  features 列表里的，以后谁再动这行，构建日志里没有 `Compiling arboard` 就说明又关掉了。
- **剪贴板监听（自动嗅探复制的 URL）明确不做**（用户 m18583：「这个是吃力不讨好的，
  随便复制一个网址就弹出来了很难弄的」）。Ctrl+V 粘贴是另一回事，那个一直在。
- `render_node` 已改用 `adl_ui` 的 `badge`/`card`/`hairline`，但 `table`/`kv`/`grid`
  仍是自己算列宽（插件表格要支持任意列数与单元格节点，与 `adl_ui::table` 的
  `FnMut(ui, i, widths)` 签名不同构）；后续可抽公共的"均分列宽"函数。
- 顶栏"完成 N 总计 M"chip 已能点开任务卡片列表；下一步可给每行加"暂停/删除"
  小按钮（目前要跳任务列表操作）。- 关闭询问弹窗只在"还没有记忆选择"（`cfg.close_action == ""`）时出现；
  之后只能在「最小化到托盘 / 退出程序」之间切换，**没有"改回每次询问"这个状态**
  （用户明确要求）。
- 自绘标题栏的**边缘缩放热区**（`resize_borders`，8 个 `G = 5.0` 的条）只在
  窗口非最大化时铺；最大化下要跳过，否则鼠标贴屏幕边缘会误触 resize 光标。
- 侧栏"完全隐藏"后没有保留任何窄轨，所以**折叠键是唯一入口** —— 它必须
  一直画在标题栏里，`titlebar()` 不能因为侧栏隐藏就少画那一块。
  侧栏收起/展开现在是 0.22 秒的宽度动画（`Panel::left` 一直存在、只动 `exact_size`），
  面板内部必须 `set_clip_rect` + `set_width(sidebar_w())` 固定排版宽度，否则文字会
  在中途换行、按钮被压扁。
- 文本选择已全局关闭，只对 `code`/`copy` 放开。若以后加了"日志"类页面想让整段
  可选，记得用 `Label::new(..).selectable(true)` 逐个放开，别把全局开关又打开。
- 淡入覆盖三个 overlay（添加下载 / 关闭询问 / 消息 toast）、状态条和换页。换页走 §13.12
  的通道，但**只有透明度、没有位移**（位移会闪）；`Terminal | Tasks | Notices` 三页
  主动不参与淡入。
- 消息中心现在支持"滑到即已读"与按时间分组（见 §13.41.4），但仍**没有按级别过滤**，
  也没有单条删除。条数上限 200 已经够用，真要翻旧账再补。
- 插件卸载已经做了（标记 + 下次启动删目录，见 §13.13），但**没有"移到回收站"这个选项**：
  现在是直接 `remove_dir_all`。真要稳妥，得先定回收站方案（Windows 是 `SHFileOperation`
  或 `IFileOperation`，跨平台没统一 API）。
- 插件通知目前都是 `Level::Info`。`notify` 权限没带级别字段，若要区分
  "警告/错误"，得先在 manifest 或 `adl.notify()` 的 payload 里加 `level`。
- 插件市场的索引签名已做（§13.30.3）。仍开着的口子：**公钥只能在发新版本时换**，
  一旦私钥泄露没有吊销机制（除非发一个把公钥设成空的版本，代价是所有人暂时装不了
  市场插件）。要更稳妥得引入多把公钥 + 版本化签名，暂时不做。
- 终端页的命令是硬编码的 `match`，没有子命令级别的 `--help`、没有把插件命令
  动态列进 `help`（`plugin list` 只列 id，不带命令）。Tab 补全只到第二级，
  插件 id / 任务 id 这类动态参数没补。语法着色也是"按词查表"这种最粗糙的实现，
  没有真正的 token 化（引号里的内容、管道、重定向都没区分）。


