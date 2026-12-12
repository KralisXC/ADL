# ADL

**A** **D**ownloader, **L**ightweight —— 一个小、快、插件优先的 HTTPS 下载器。

纯 Rust（`tokio` + `reqwest` + `rustls`），单 exe、零运行时依赖，绿色便携。界面是纯 Rust 的 egui 自绘，**不依赖 WebView2**；下载引擎、分片调度、断点续传、路径清洗、校验、插件宿主全部自己写，不打包 aria2。Windows 上是主目标，Apple Silicon 的 macOS 也能构建运行（见[构建](#构建)）。

> 定位：自用向的轻量下载器，不是 aria2 的替代品。核心是可靠的多连接分片下载、断点续传，以及一个能真正插手下载流程的插件系统。

---

## 目录

- [特性](#特性)
- [构建](#构建)
- [命令行](#命令行)
- [图形界面](#图形界面)
- [浏览器接管](#浏览器接管)
- [插件](#插件)
- [配置文件](#配置文件)
- [项目结构](#项目结构)
- [文档](#文档)
- [许可](#许可)

---

## 特性

### 下载

- **多连接分片**：文件按 **1 MiB** 切片（和续传位图同粒度，绝不漂移），多 worker 并发拉，单写者调度，慢连接两阶段抢占 —— 一条慢线路不拖累整体。
- **自适应并发**：`-x` 是**期望上限**（1–64，默认 16），不是强制值。服务器只放行一部分时自动收敛到它接受的量，稳定后隔一阵试探 +1，失败就退回并把间隔翻倍（20s → 封顶 300s）。不会顶着上限猛冲触发反爬。
- **断点续传**：进度记在 `<文件>.adl`（原子写：先 `.tmp` 再 rename）。暂停、崩溃、`Ctrl+C` 之后都能接着下；续传时按**文件长度**判断服务器有没有换文件，变了就整单重下，不写坏文件。不比 `ETag` / `Last-Modified` —— 有些 CDN 按分块缓存，这两个头随 Range 偏移就变，拿它当依据会把正常下载判成"服务器忽略了 Range"。
- **暂停是收线，不是砍线程**：取消信号发给每个 worker，等它们各自在下个 chunk 边界退出、存盘，再返回。不会留下写了一半的片。暂停只记一条灰色的「已暂停」，不当作失败。
- **外来文件标记**：下载成功后在 Windows 上写 `<文件>:Zone.Identifier`（`ZoneId=3` + `HostUrl`），系统会把它当"来自 Internet"的文件对待。写失败（FAT32、网络共享不支持备用数据流）只忽略，不影响任务结果。
- **重名不覆盖**：目标已存在自动落成 `name (1).ext`；`--restart` 才显式覆盖。
- **服务器校验**：响应带 `Digest` / `Content-Digest` / `Content-MD5` 就自动比对，不一致删文件报错。
- **反爬保护**：连续 60 秒没有新字节 → 判定服务器停发，存进度退出，不做无意义重试。并发被服务端拒绝（`403` / `429` / `503`）时只退连接、不判失败 —— `503` 往往只是"你问得太密"。
- **默认冒充浏览器 UA**：很多站点直接拒绝 aria2 类 UA。设置页和「新建下载」窗都能改，留空 = 内置 Chrome 串。
- **错误码兼容 aria2**：内部是 23 个语义化 `AdlError`，对外映射成 aria2 的数值码（1/2/3/6/8/10/22/23/29/31/33/34/35/36 等），方便脚本迁移。

### 界面

- 主页（任务统计、下载热力图、最近任务）、任务列表、任务详情（分片热力矩阵 + 每条活跃线路）、下载历史、插件（三组）、插件市场、消息中心、终端、浏览器接管、设置。
- 「新建下载」是 IDM 式的独立小窗：可拖动、首次弹出短暂置顶、预先探测文件名和大小，**先弹窗后解析**（点下载按钮窗口立刻出来，地址随后填）。
- 无边框窗口：标题栏拖动、边缘缩放、最小化/最大化/关闭全部自绘，图标全部手画。
- 主题、状态条、消息卡、插件渲染器共用一套自研组件库（`crates/adl-ui`）。

### 桌面集成

- 单实例（重复启动只唤醒已有窗口）。
- 托盘：双击唤醒、右键菜单、关闭到托盘（下载继续跑）。
- 开机自启动（写 HKCU Run，不需要管理员）。
- 自动更新：读 GitHub Releases，走镜像加速，用官方 `digest` 校验后**跑安装包**（`ADL-Setup-x.y.z.exe`）来装，不原地替换 exe。安装包会顺手把 `adl://` 协议、原生消息宿主、`plugins\` 空目录和卸载信息一起理好；只有 release 没挂安装包时才退回替换 exe。
- 挑镜像看实测吞吐而不是写死的顺序：下载前并发各拉 256 KB，谁快用谁；下载本身走分片引擎（多连接），因为镜像限的是每条连接的速度。
- `adl://` 协议 + native messaging 宿主，浏览器没开 ADL 也能把它拉起来。
- 接管**不只认 Edge**：Edge / Chrome / Brave / Vivaldi / Arc / Chromium 六家各写一份宿主登记，把其中任何一家设成默认浏览器都能接上。商店装的和「开发者模式 → 加载已解压」装的都支持 —— 后者的扩展 ID 是按目录绝对路径算出来的（Windows 按 UTF-16、其它系统按 UTF-8），每次启动按当前路径重算。
- Safari 单独一份（`packaging/safari/`，产物在 `dist/ADL/browser-extension-safari/`）：Safari 没有 `downloads` 权限，浏览器自己发起的下载**拦不到**，所以那边改成拦页面里「一眼能认定是文件」的链接点击。两份目录刻意不同名，删哪个都不会连着另一个。Firefox 不支持（扩展体系不通用），设置页里直说。

### 插件

- QuickJS 沙箱，TOML manifest，**11 个 hook 点**（含两个用户触发的 `onAction` / `onCommand`）。
- 安全模式（默认）只放行观察/拦截；信任模式才允许改写请求。**声明 ≠ 授权**，还支持「单次放行」（点一次允许，本次运行有效，重启失效）。
- 插件能返回**声明式 JSON 组件树**来画自己的页面 —— 拿不到 DOM、注入不了 `<script>`、读不到 cookie。
- 插件市场 + zip 安装 + ed25519 验签的索引 + 风险分级徽章。
- 内置功能也用同一套 `Hooks` 实现（`crates/adl-builtin`，Rust 写，不走 QuickJS）：自动并发、拦截 HTML 错误页、伪装 UA、媒体文件守卫、完成通知。

### 浏览器接管

- MV3 扩展把浏览器下载转交给 ADL：接管时**先 `pause` 按住**，投递成功才 `cancel`，并把浏览器自己的下载面板整个藏掉。
- 站点扩展：媒体悬浮按钮（视频/图片）、视频站播放器控制条内嵌下载按钮。
- 高清视频：走 dash 音视频分轨下最高画质，下载完用 ffmpeg 合并成 mp4（需要转换插件）。

---

## 构建

需要 Rust 稳定版（本仓在 `rustc 1.99` / MSVC 工具链上开发）。Windows 上要能离线构建，请确保本机有 VS 的 `cl.exe`（`rquickjs` 用它编译内嵌的 QuickJS C 源码）。

```bash
cargo build --release -p adl-gui    # 界面（target/release/adl-gui.exe）
cargo build --release -p adl-app    # 命令行（target/release/adl.exe）
```

体积优化已在根 `Cargo.toml` 配好（`opt-level="z"` + `lto="fat"` + `panic="abort"` + `strip`），默认 `crt-static`，不依赖 VC++ 运行库。产物约 14 MB（界面）/ 3.4 MB（命令行）。

Linux / BSD 需要额外装 `libxkbcommon`、`wayland`、`x11` 的头文件（eframe 的 `x11`/`wayland` feature 已开，`tray-icon` 在 Linux 走 `ksni`，不依赖 GTK）。

### macOS（Apple Silicon）

在 Mac 上直接跑 `scripts/build-macos.sh` 就会组装出三样东西：

| 产物 | 给谁 |
| --- | --- |
| `dist/ADL-<版本>-macos-arm64.pkg` | **普通用户**。双击进系统安装向导，点「继续」装完，顺手清掉隔离标记 |
| `dist/ADL-<版本>-macos-arm64.dmg` | 习惯用 Finder 的人。打开后把 `ADL.app` 拖进「应用程序」，或双击里面的 `安装 ADL.command` |
| `dist/ADL-<版本>-macos-arm64.zip` | **不要给用户**。自动更新拿它当更新载荷（`update.rs` 只认 zip），顺带供 CI 解包 |

脚本做七件事：按 `aarch64-apple-darwin` 编 → 搭 `.app` 骨架 + 从 `packaging/macos/Info.plist` 生成清单（版本号现填）→ ad-hoc 签名 → `ditto` 打 zip（用 `ditto` 而不是 `zip`，后者会丢可执行位）→ `hdiutil` 做 dmg → `pkgbuild` + `productbuild` 做 pkg。

**为什么还要 pkg**：dmg 是"拖进去"，pkg 是"点下一步"。pkg 的用户什么都不用想，而且它的 `postinstall` 脚本能在文件落盘**之后**做两件事 —— `xattr -dr com.apple.quarantine` 清隔离标记（否则用户第一次打开要自己去隐私设置里点「仍要打开」），以及 `lsregister -f` 让 `adl://` 立刻生效（不然第一次从浏览器点下载会收到"没有应用能打开此地址"）。这两件事 dmg 的 `.command` 也能做，但前提是用户愿意双击它。

pkg 是两层：`pkgbuild` 打「组件包」（只铺文件，没界面），`productbuild` 套上 `packaging/macos/pkg/distribution.xml` 才有欢迎页和完成页。直接发组件包也能装，但装完什么都不说，用户不知道东西放哪、扩展在哪。

dmg 里除了 `ADL.app` 还有两样东西：一个指向 `/Applications` 的替身（能拖），和一个 **`安装 ADL.command`**（能双击）。后者会退出正在跑的实例、把程序 `ditto` 进 `/Applications`、清隔离标记、再启动。`.command` 的注释里写了为什么必须 `chmod +x`：dmg 或 zip 传一手常丢执行位，丢了双击就是没反应。

跨平台差异，用之前值得知道：

| 项目 | macOS 上的行为 |
| --- | --- |
| 数据目录 | `~/Library/Application Support/ADL/`（配置、任务表、历史、插件都在这） |
| 插件目录 | `~/Library/Application Support/ADL/plugins/` |
| 窗口 | 保留系统标题栏（红黄绿三个圆点），因此不再自绘最小化/最大化/关闭按钮，也没有边缘拖拽缩放（AppKit 自己管） |
| 渲染后端 | 默认 wgpu（走 Metal）；glow 在 macOS 上是已弃用的 OpenGL |
| `⌘K` | 打开终端页 |
| `adl://` | 由 `Info.plist` 的 `CFBundleURLTypes` 声明，首次打开应用时由 LaunchServices 登记 |
| 原生消息宿主 | 写 `~/Library/Application Support/<厂商>/NativeMessagingHosts/`，六家（Edge / Chrome / Chromium / Brave / Vivaldi / Arc）各一份 |
| 托盘 | 菜单栏图标；单击（抬起）即唤醒主窗口 —— `DoubleClick` 事件是 Windows 独占的 |
| 关闭窗口 | 选了「缩到托盘」时 mac 上是**最小化进 Dock**（不是隐藏）：macOS 的"隐藏"`orderOut` 之后没有任何一条命令能把窗口拿回来，点 Dock 图标也不会（eframe 没接 `Reopen`）。这点和 Windows 不同，详见 `docs/DESIGN.md` §13.67 |
| 选目录 / 选文件 | 原生 `NSOpenPanel`，默认开在「下载」，语言跟系统走 |
| 自动更新 | 认 release 里的 `ADL-<版本>-macos-arm64.zip`，下完验 sha256，点「重启并安装」后由一个独立 shell 等程序退出、整包替换、`open -a` 拉起 |
| 暂未实现 | 窗口最小化后的「第二实例唤醒」、电源事件（睡眠时暂停） |

包是 **ad-hoc 签名**（没有 Apple 开发者证书），所以第一次打开会被 Gatekeeper 拦一次。三种装法从省事到麻烦：双击 `.pkg` 走安装向导（推荐，会顺手清隔离标记）；双击 dmg 里的 `安装 ADL.command`；或者手动拖 `ADL.app` 进「应用程序」后右键 → 打开，或执行 `xattr -dr com.apple.quarantine /Applications/ADL.app`。

CI 里 `release.yml` 有独立的 `macos` job（`macos-latest` = arm64 runner），打 tag 时会自动产出上面三样并挂到 release 上。

### 打安装包

装了 [Inno Setup](https://jrsoftware.org/isinfo.php) 就能一键出 Windows 安装程序：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
# 产物：dist\ADL-Setup-<版本>.exe
```

脚本依次做：编译 → 按白名单拷到 `dist\stage\`（不带 `.pdb`）→ 签名 → 调 `ISCC.exe`。常用开关：`-NoBuild`、`-NoSign`、`-SignSetup`、`-Iscc <路径>`。

安装**按当前用户**装到 `%LOCALAPPDATA%\Programs\ADL`，全程不弹 UAC —— 因为配置和任务表都在 exe 同级的 `data\` 里，装进 `Program Files` 反而会因写不进去而回退到 `%LOCALAPPDATA%\ADL`。要机器级安装就改 `installer\adl.iss` 顶部的 `#define InstallScope "machine"`。卸载删程序但**保留 `data\`**。

安装包顺带写 `adl://` 协议和原生消息宿主注册项，装完立刻能从浏览器拉起；Edge 扩展的强制安装项由 `adl.iss` 里的 `EdgeExtPublished` 开关控制（未上架前设 0，否则只会让 Edge 报错）。

**安装包里不带 `plugins\`** —— 只建一个空的 `{app}\plugins`。第三方插件（包括带 68 MB ffmpeg 的「本地媒体转换」）一律由用户在「插件」页的插件市场自己装。这也是安装包只有 6.5 MB 的原因：程序本体 11 MB，压完就是这么点。

---

## 命令行

```bash
adl <URL>                       # 下载（默认存到系统的「下载」文件夹）
adl <URL> -d D:\Downloads       # 指定目录
adl <URL> -o movie.mp4          # 指定文件名
adl <URL> -x 16                 # 期望最多 16 连接（默认 16）
adl <URL> --limit 5M            # 限速
adl <URL> --http1               # 强制 HTTP/1.1
adl <URL> --proxy http://127.0.0.1:7890
adl <URL> -H "Referer: https://example.com/" -H "Cookie: ..."
adl <URL> --restart             # 不续传，从头下
adl <URL> --trusted             # 信任模式（允许插件改写请求）

adl list                        # 列出下载历史
adl resume <id>                 # 继续某条历史（断点续传）
adl remove <id> [--files]       # 删除历史记录（--files 同时删文件）
adl clean                       # 清空已完成的历史
adl config [--init]             # 查看/生成配置文件
```

命令行显式参数覆盖配置文件里的同名项。

---

## 图形界面

`adl-gui.exe` 是纯 Rust 原生界面（`eframe`/`egui`），同时编入两套渲染后端：

| 后端 | 选择方式 | 内存 | 说明 |
|---|---|---|---|
| glow | 默认（设置页「渲染后端」= 正常模式） | 约 75 MB | OpenGL |
| wgpu | 设置页「渲染后端」= 安全启动，或 `ADL_RENDERER=wgpu` | 约 280 MB | Windows 上强制 `WGPU_BACKEND=dx12`；多出来的是显卡驱动的 DX12 那套 |
| vulkan | `ADL_RENDERER=vulkan` | 约 280 MB | 强制 `WGPU_BACKEND=vulkan` |

窗口默认 1040×700，最小 1000×640（再小会把任务工具条右侧的按钮压掉）。

渲染方式只能在启动时定，所以设置页改完「渲染后端」保存会直接重启软件。默认选 glow 是因为它省内存；代价是 Intel 核显的 OpenGL 驱动（`ig11icd64.dll`）会偶发访问冲突，表现为窗口「程序未响应」。

> **安全启动**：程序在 `data/boot.lock` 留一个运行标记，正常退出时删掉。下次启动如果发现标记还在，说明上次是崩溃/被杀掉的，这一次强制用 wgpu 起来，并弹框问用户「用正常模式启动（省内存）」还是「继续安全启动」。`ADL_RENDERER` 环境变量优先于设置页。

### 页面

| 侧栏 | 页面内容 |
|---|---|
| 主页 | 任务总数 / 已完成 / 失败 / 累计下载四张统计卡（累计数字可点进历史页）、下载热力图（年/月/周）、最近任务、查看下载历史入口 |
| 任务列表 | 搜索、状态筛选、五种排序、全选/反选、批量暂停/继续/删除/转 MP4；表格 7 列（勾选 / 状态 / 文件 / 进度 / 速度 / 大小 / 操作）；点文件名直接进详情 |
| 插件 | 三个分组：**内置插件 · 不可调整**（自动并发、拦截 HTML 错误页、伪装成浏览器、媒体文件守卫、终端）、**内置插件 · 可调整**（完成通知）、**已安装插件**（自己装的，带开关）；顶部两个页签「已安装 / 插件市场」 |
| 终端 | 行内输入（跟在日志末尾）、边打字边着色、Tab 补全、`Esc` 清空；命令：`help` `clear` `tasks` `add` `pause` `resume` `rm` `open` `settings` `set` `cd` `mode` `plugin` `history` `ver` |
| 浏览器接管 | 本地接口状态（实际端口）、接管行为四个开关、接管范围、扩展安装入口 |
| （下载历史） | 从主页累计卡片进；分类筛选 + 搜索；五列（状态 / 文件 / 大小 / 用时 / 时间） |
| （任务详情） | 从任务行点文件名进；分片热力矩阵、活跃线路列表、插件动作按钮 |
| （消息） | 下载完成/失败、插件通知；按一天内/七天内/三十天内/更久分组；滚动看过自动已读 |
| 设置 | 草稿模式（改完点保存才生效，标题栏显示「已更改 N 项」，可取消）：并发上限、限速、同时下载、软件更新、其它（默认目录 / 代理 / UA / 插件模式）、启动（开机自启 / 启动后显示）、删除任务时、关闭窗口时、界面缩放、接管行为、接管范围 |

### 窗口与交互

- **无边框自绘**：`with_decorations(false)` 之后系统不再给边缘缩放和标题栏拖动，这两件事自己补（`ViewportCommand::StartDrag` / `BeginResize`）。缩放热区只在非最大化时铺。macOS 上反过来保留系统标题栏，这一套自绘按钮不画（红黄绿三个圆点已经在那里了）。
- **分区不画分隔线**，靠底色差；只有表头下方和主页标题下方各一条极细线。
- **侧栏可收起**，宽度做动画（0.22s），收起后完全隐藏不留窄轨。
- **页面切换只做透明度淡入，不做位移** —— 位移会和半透明叠加成满屏抖。
- 任务列表、终端、消息中心用**虚拟滚动**（只渲染可见行）。

### 数据目录

所有运行时数据都在 **exe 同级的 `data/`**，绿色版整个文件夹拷走即可（macOS 上是 `~/Library/Application Support/ADL/`，见上文）：

| 路径 | 内容 |
|---|---|
| `data/config.toml` | 主配置 |
| `data/tasks.json` | 任务列表（重启恢复） |
| `data/history.json` | 下载台账（历史页与热力图的数据源） |
| `data/notices.json` | 消息中心 |
| `data/plugin-settings/<id>.json` | 每个插件的独立设置 |
| `data/native-host/` | native messaging 宿主清单 |
| `data/cache/` | 插件市场下载的临时包 |
| `data/update/` | 自动更新的新 exe |
| `data/startup.log` | 启动日志（托盘注册失败、API 端口等） |

只有**默认下载目录**跟着系统走（Windows 的「下载」文件夹、macOS `~/Downloads`、Linux 的 `XDG_DOWNLOAD_DIR`）。`data/` 写不进去时（比如装在 `C:\Program Files`）会回退到 `%LOCALAPPDATA%\ADL` 并打印提示。

---

## 浏览器接管

ADL 启动后在本机起一个 HTTP 接口（首选 `127.0.0.1:17800`，被占就顺延，界面上显示实际端口；17800 上永远留一个别名监听器供扩展发现），配合 MV3 扩展把浏览器下载转交给 ADL。

**浏览器里只有一个开关**（点扩展图标切换，角标显示 `ON`/`OFF`），其余行为全在 ADL 的「浏览器接管」页。

### 接管流程

1. 浏览器产生下载 → `downloads.onCreated`。
2. 扩展**立刻 `pause` 按住这条下载**（在任何 `await` 之前），字节一个都不往外流。
3. 依次判断：是不是自己发起的 / 状态是否 `in_progress` / 是否续传（`looksResumed`）/ 接管开关是否开着 / 是否小于 `min_mb`。
4. 都通过 → `POST /add` 投递给 ADL → 成功才 `cancel + erase` 掉浏览器那条。
5. 任一步不通过 → `resume` 原样放行，用户无感。

跳过的判据里**故意不看 `item.exists`** —— 浏览器在 `onCreated` 那一刻已经建出目标文件，新下载也是 `exists: true`。只看 `startTime` 与本次 SW 启动时刻的比较。

### 不闪、不弹框

- **藏掉浏览器下载界面**：`downloads.setUiOptions({enabled:false})`（需 `downloads.ui` 权限），否则即使字节没下，Edge 也已经先画出那个框了。
- **ADL 没开也不弹确认框**：优先用 **native messaging**（`chrome.runtime.connectNative("com.kralisxc.adl")`，宿主登记写在 `HKCU\Software\<厂商>\NativeMessagingHosts`，Edge / Chrome / Chromium / Brave / Vivaldi / Arc 各一份），这条管道不经过任何浏览器对话框。宿主没注册上才退回 `adl://`，那条路 Chromium 一定会弹提示。

### Safari

Safari 没有 `downloads` 命名空间，**浏览器自己发起的下载拦不到**（连商业下载器在 Mac 上也做不到），所以那边换了条路：

- **拦页面里的文件链接**：内容脚本在捕获阶段听 `click`，只有「一眼能认定是文件」才拦 —— 链接带 `download` 属性，或者路径末尾是本清单内的扩展名（压缩包 / 安装包 / 文档 / 影音 / 字幕）。命中就 `preventDefault()` 并把地址交给 ADL，弹「新建下载」；**没交出去就把这次点击补回来**（新标签打开），不能点了什么都不发生。
- 认不出来的（普通网页链接、`blob:`、`data:`、跨域跳转、看起来像文件其实不是的路径如 `/v1.2/changelog`）**一律放行让 Safari 自己下** —— 宁可少拦，不能把导航拦坏。
- 拦不到的：JS 自己发起的 `location.href`、表单提交产生的下载、PDF 预览里的下载按钮。这些在页面层看不到点击。
- 媒体悬浮按钮、视频站控制条按钮、右键菜单这些照旧能用。

装法见 [`dist/ADL/browser-extension-safari/README.md`](browser-extension/README.md)：Safari 18.4+ 可以「开发 → 允许未签名扩展」直接加目录（重启即失效），长期用则走 `xcrun safari-web-extension-converter` 打成 `.app`。

### 站点扩展

- **媒体悬浮按钮**：鼠标停在 ≥120px 的视频/图片上，浮出「↓ ADL」按钮（闭合 shadow DOM，不污染页面）。点了有「已发送… / 已提交」的三态反馈。
- **视频站**：按钮直接插进播放器控制条右侧、画中画左边，跟原生图标同尺寸（36×22）。
- **站点知识在插件里**：认页、调接口、挑画质、探节点都由 [`com.kralisxc.site-resolver`](plugins/com.kralisxc.site-resolver/) 干，插件用 `[[ui.sites]]` 声明"认哪个域、视频号在路径哪、接口和 Referer、按钮插哪儿"，桌面端把这张表经 `/bridge` 下发给扩展。**本体和扩展里一个站点名都没有** —— 站点改版更新插件就行，不用等发版。
- **高清画质**：走播放接口的 dash 分轨，选最高画质并自动降级（没登录一般到 480P，登录后更高；登录 Cookie 由扩展从浏览器取来一起递过去）。CDN 节点轮换且有坏节点，视频轨和音频轨**各自**找第一个可用的，都探不通才重新问接口。下载完由转换插件的 ffmpeg 合并成 mp4、删掉中间文件。

### 安全

本地 API 只绑 `127.0.0.1` + 每次启动随机 token + Origin 校验；只读的 `/ping` `/bridge` 不要 token（扩展刚起来时还不知道 token）。CORS 预检的允许头会**回显**浏览器自报的 `Access-Control-Request-Headers`，插件/扩展加新请求头不用同步改桌面端。

> 扩展源码在 [`browser-extension/`](browser-extension/)，单独的说明见 [browser-extension/README.md](browser-extension/README.md)。Safari 版共用同一份源码，只换清单（`packaging/safari/manifest.safari.json`），打法是 `scripts/build-safari.sh`。

---

## 插件

插件放在 `plugins/<id>/`，由 `plugin.toml` + `main.js` 组成。

```toml
id = "com.example.hook"
name = "示例插件"
version = "0.1.0"
api_version = 1          # 必须等于 1
entry = "main.js"
kind = "quickjs"

# 只给某些系统打包时写这行（不写 = 全平台）。
# 不匹配当前系统的插件**根本不加载**，界面上标「不支持当前系统」且不给开关。
platforms = ["windows", "macos", "linux"]

[[hooks]]
point = "onBeforeRequest"
priority = 100

[permissions]
notify = true

[limits]
timeout_ms = 3000            # 下载管线里的 hook 预算
action_timeout_ms = 1800000  # 用户点出来的动作（转码可以跑几分钟）
memory_mb = 32
```

> `platforms` 必须写在**第一个表头之前**，写成 `[permissions]` 之后再写会被解析成 `permissions.platforms`，顶层读不到。

```js
adl.onBeforeRequest((ctx) => {
  // ctx = { url, segIndex, start, end }
  return { action: "pass" };                       // 或 { action: "deny", reason }
  //      或 { action: "rewrite", headers: {...} }
});
```

### Hook 点

| 类别 | 钩子 |
|---|---|
| 观察 | `onProgress` `onRetry` `onPreempt` `onDegrade` `onComplete` |
| 拦截 | `onResponse` `onBeforeRequest` |
| 改写 | `onResolve` `onPlan` `onBeforeRequest` |
| 用户触发 | `onAction` `onCommand` |

安全模式下只放行观察与拦截类，声明了改写的插件会被跳过；信任模式才全放。

### 宿主 API

| JS 侧 | 权限 | 需要信任/放行 |
|---|---|---|
| `adl.notify(title, body)` | `notify` | 否 |
| `adl.pluginDir()` | — | 否 |
| `adl.httpGet(url, opts)` | `net` | 是 |
| `adl.exec({program, args, cwd, timeoutMs, progress})` | `exec` | 是 |
| `adl.fs.read/exists/write/writeBytes/remove/rename` | `fs_read` / `fs_write` 白名单 | 是 |
| `adl.settings.get(key, dflt)` | — | 是 |

`exec` 的子进程不弹黑框（`CREATE_NO_WINDOW`），带超时与 kill，stdout/stderr 并发读不会卡管道；`httpGet` 默认 15 秒超时、8 MiB 上限。

### 插件 UI

插件返回**声明式 JSON 组件树**，宿主用白名单渲染器画成真实界面 —— 插件拿不到 DOM、注入不了 `<script>`、读不到 cookie。

```js
adl.onUiRender(() => ({
  type: "col",
  children: [
    { type: "heading", value: "示例页面" },
    { type: "progress", value: 42, total: 100 },
    { type: "button", label: "点我", action: "hello" },
  ],
}));
```

- 白名单 29 种：`text / label / heading / badge / status / divider / spacer / row / col / card / grid / stat / kv / table / list / link / code / timestamp / button / input / select / toggle / progress / alert / collapse / scroll / steps / spinner / copy`。未知类型画成 `[xxx]`，不会 panic。
- 颜色只能用语义名（`accent` / `warn` / `danger` / `muted` 及别名），**不接受 RGB** —— 否则换主题时插件就成了硬编码补丁。

### 安全模型

- **声明 ≠ 授权**：manifest 里写了才可能被允许，写了也不是自动允许。
- **单次放行**：点一次「允许」，本次运行期间不再问，重启后重新问；切回安全模式立刻收回。
- **弹框先说要干什么**：确认框的大标题写这次具体要做的事（比如「把音轨接上，做成能播的视频」）并列出文件名，正文才说这个插件要什么能力 —— 不然只看到「需要运行程序」没法判断该不该点。
- **风险分级**：只看声明。`exec` 或 `fs_*` 含 `"*"` → 高风险；`net` / 目录读写 / 能改写请求的 hook → 中风险；只发通知、只看进度 → 低风险。
- **索引验签**：插件市场的 `index.json` 必须带 `.sig`（ed25519），sha256 是索引自己写的，所以清单本身也要验签；没有签名文件的源直接拒绝。

### 内置插件

内置功能也写成插件（dogfood），但用 Rust 实现（`crates/adl-builtin`），不走 QuickJS：

| id | 名称 | 能否关闭 | 干什么 |
|---|---|---|---|
| `com.adl.auto-concurrency` | 自动并发 | 不能 | 按域名压并发（github 4、tencent 1，取最小值） |
| `com.adl.block-html` | 拦截 HTML 错误页 | 不能 | 200/206 但 content-type 是 HTML 时拦下 |
| `com.adl.ua-fixer` | 伪装成浏览器 | 不能 | 统一改 UA |
| `com.adl.media-guard` | 媒体文件守卫 | 不能（固定常开） | 下到 m3u8 / 分轨视频却没有转换插件时，在新建下载窗里说清楚差哪一步 |
| `com.adl.notify-on-complete` | 完成通知 | 能（默认关） | 下完发通知 |

> 「固定常开」和「默认开」是两件事：前者界面上连开关都不画，后者只是初始值、用户仍能关。目前只有完成通知可以关。

外部插件在另一个仓库：[**KralisXC/adl-extensions**](https://github.com/KralisXC/adl-extensions)。目前有一个 `com.kralisxc.media-converter`（ffmpeg 无损转封装 / 抽音轨 / m3u8 与 dash 合成 MP4），在本体的「插件」页里直接从插件市场装。

---

## 配置文件

`adl config --init` 生成的模板（实际文件里带完整注释）：

```toml
dir = ""                          # 空 = 系统的「下载」文件夹
connections = 16                  # 期望最大并发（1–64），引擎会自适应收敛
chunk_size = 0                    # 单请求分块，0 = 自动
limit = 0                         # 字节/秒，0 = 不限
user_agent = ""                   # 空 = 内置浏览器 UA
http1 = false                     # 强制 HTTP/1.1
proxy = ""                        # 例如 "http://127.0.0.1:7890"
mode = "safe"                     # safe | trusted
history_enabled = true
close_action = ""                 # ""=每次问 / "close"=退出 / "tray"=最小化到托盘
limit_unit = "auto"               # auto | B/s | KB/s | MB/s | GB/s（只影响显示）
sidebar_collapsed = false
max_concurrent_tasks = 3          # 同时下载几条（1–16）
task_sort = "status"              # status | name | size | added | progress
task_filter = "all"
check_update = true
auto_start = false
show_on_auto_start = false        # 开机自启时是否露界面
market_url = ""                   # 空 = 官方扩展中心索引

# ── 换源（设置页「换源」卡）──
update_api = ""                   # 空 = api.github.com；只填 API 端点，填网页地址会被 406
mirror_prefixes = []              # 空 = 内置三个镜像；按顺序试，以 / 结尾

# ── 浏览器接管 ──
browser_port = 17800              # 首选端口，被占就顺延
browser_send_cookies = true
browser_min_mb = 0                # 小于这个大小不接管
browser_notify_fail = true
browser_allow_launch = true
browser_confirm_first = true      # 接管时先弹「新建下载」等确认
auto_clean_completed = true       # 下完一段时间自动从列表清走（不删文件）
auto_clean_minutes = 30
ui_zoom = 0.0                     # 0 = 跟随系统；1.15 / 1.5 = 在系统缩放之上再乘
```

---

## 项目结构

```
crates/
  adl-core/       下载引擎：分片账本、调度、探测、续传、限速、重试、路径清洗、校验
  adl-app/        命令行 + 配置 + 任务表 + 历史台账
  adl-plugin/     QuickJS 宿主：manifest、宿主 API、运行时、hook 合成、UI 快照
  adl-builtin/    内置插件（Rust 实现）
  adl-ui/         自研 egui 组件库：主题令牌、控件、声明式表单、虚拟表格
  adl-gui/        egui 界面 + 本地 HTTP API + 平台集成
browser-extension/  Edge / Chromium 扩展（MV3）
plugins/            插件源码（不进安装包，由插件市场分发）
installer/          Inno Setup 脚本
scripts/            签名、打安装包、索引签发
docs/               变更清单
```

引擎与界面之间只有三层契约：`Hooks` trait（下载管线上的 9 个观察/拦截/改写点）、`Progress`（进度快照）、`DownloadOptions`（一次下载的全部参数）。插件、内置插件、界面都实现同一套 `Hooks`，所以「内置功能也是插件」不是口号。

---

## 文档

| 文档 | 内容 |
|---|---|
| [docs/CHANGELOG.md](docs/CHANGELOG.md) | 变更清单：按时间倒序，一行一条，只写用户能感知的变化 |
| [browser-extension/README.md](browser-extension/README.md) | 扩展的权限说明、接管策略、消息协议、版本记录 |
| [plugins/README.md](plugins/README.md) | 插件开发说明 |

---

## 许可

MIT，见 [LICENSE](LICENSE)。

## 免责声明

仅供个人学习与自用。请遵守目标站点的服务条款与当地法律，不要用它做批量抓取或绕过付费墙。下载得到的文件版权归原作者所有。
