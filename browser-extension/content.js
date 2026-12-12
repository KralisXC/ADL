// ADL 媒体吸附（用户 m30744：「浏览器的跟 idm 差不多的那种视频下载图片下载的吸附」）
//
// 做什么：鼠标停到页面上的 <video> / <img> 上时，在它右上角浮一颗「↓ ADL」
// 小按钮，点一下就把这张图 / 这段视频交给 ADL 下载。这是 IDM 那个黄色浮动
// 条最核心的一半，另一半（嗅探 m3u8 / 分片清单）在 background.js 里靠
// webRequest 做，因为内容脚本看不到网络请求。
//
// 三条硬约束：
//   1. **只在接管开着时出现**。浏览器里只有一个开关（用户的明确要求），所以
//      每次要显示按钮前都要问一次 background 的 enabled，关了就不画。
//   2. **不能污染页面**。按钮放在 Shadow DOM 里，页面 CSS 摸不进来，我们的
//      样式也漏不出去；`all: initial` 兜底清掉继承属性。
//   3. **不能拖慢页面**。监听 `mouseover` 用捕获 + passive，只在命中
//      video/img 且尺寸够大时才动 DOM；`blob:` / `data:` 直接跳过（那种地址
//      出了页面就取不到，交给 ADL 也下不了）。
//
// 两种形态（用户 m36047 / m36218）：
//   · **自己画播放器控制条的站点** —— 按钮直接**插进播放器右下那排图标
//     里**（画中画 / 网页全屏 / 全屏 的左边），跟原生按钮一起出现、一起隐藏。
//     用户原话：「放在视频中间的这两个按钮那边（多加一个图标）」。这样它
//     既不会挡全屏，也不会在鼠标移动时闪。
//   · **其它站点** —— 保持浮动按钮（视频贴左下角，图片贴右上角）。
//     视频不能贴右下：那里通常是站点自己的全屏按钮。

(() => {
  if (window.__adlMediaHover) return;
  window.__adlMediaHover = true;

  // 小于这个尺寸的不算"媒体"：图标、占位图、1×1 追踪像素全在这条线下。
  const MIN_SIDE = 120;
  // 同一个元素上连续滚动时不要每帧都重新量位置。
  const REPOSITION_MS = 60;

  // 按钮的三态（用户 m36009：「下载按钮点一下会闪好几次都不清楚点了没有」）。
  //   idle  —— 可以点
  //   busy  —— 已经发出去了，等 background 回话；期间**不许被任何自动逻辑收起来**
  //   done  —— 回话说成功，显示「已提交」一小会儿再收
  let state = "idle";
  let resetTimer = 0;
  const DONE_MS = 1100;

  let enabled = false;
  // 这个浏览器有没有 `chrome.downloads`（Safari 没有）。为 true 时启用
  // 「拦页面里的文件链接」那条路，见 interceptClick。Chromium 上恒为 false。
  let safariMode = false;
  let host = null;
  let btn = null;
  let svgEl = null;
  let label = null;
  let target = null;
  let lastReposition = 0;
  // 按钮此刻是不是挂在站点播放器控制条里（而不是浮在视频上）。
  let inBar = false;
  let barTimer = 0;
  // 桌面端下发的站点表（来自插件声明的 `[[ui.sites]]`）。
  //
  // 用户 m46604 把站点知识整体挪进了插件：认哪个站点、视频号在路径哪里、
  // 按钮插进哪个容器、插在哪个按钮前面，全由插件给。这个文件里因此不再
  // 出现任何具体站点的名字和 class —— 站点改版只需更新插件。
  let sites = [];

  // ── 问 background：接管开着吗 ──
  function refreshEnabled() {
    try {
      chrome.runtime.sendMessage({ type: "adl-state" }, (res) => {
        if (chrome.runtime.lastError) return;
        enabled = Boolean(res && res.enabled);
        // Safari 没有 `downloads` 命名空间，浏览器自己发起的下载拦不到。
        // 那边靠内容脚本在页面层拦"长得像文件"的链接点击（见 interceptClick）。
        safariMode = Boolean(res && res.safari);
        if (!enabled) teardown();
        else refreshSites(false);
      });
    } catch (_) {
      /* 扩展被重载时 context 会失效，静默即可 */
    }
  }

  /**
   * 拿站点表。
   *
   * 内容脚本没有 `host_permissions`，去不了桌面端的本地端口，所以只能请
   * background 转一手（它有）。拿不到就把本地那份留着 —— ADL 没开的时候
   * 页面上的按钮该照常出现，点了才提示去开软件。
   */
  function refreshSites(force) {
    try {
      chrome.runtime.sendMessage({ type: "adl-sites", force: Boolean(force) }, (res) => {
        if (chrome.runtime.lastError) return;
        if (res && res.ok && Array.isArray(res.sites)) {
          sites = res.sites;
          // 站点表变了（刚装了插件 / 换了插件），把已经插进去的按钮重新挂一次。
          if (inBar) {
            detachBar();
            if (pageHit()) setTimeout(attachBar, 30);
          }
        }
      });
    } catch (_) {}
  }

  /**
   * 当前页面命中了哪个站点、视频号是多少。
   *
   * 匹配规则全来自插件：`host` 是主机名后缀，`videoPath` 是一段 JS 正则在
   * 路径上抠号。插件把正则写错了就 `try/catch` 当成没认出 —— 不能让它把
   * 整个内容脚本带崩，那样连图片悬浮按钮都没了。
   */
  function pageHit() {
    const host = location.hostname.toLowerCase();
    for (const s of sites) {
      const want = String(s.host || "").toLowerCase();
      if (!want) continue;
      if (host !== want && !host.endsWith("." + want)) continue;
      let vid = null;
      const src = String(s.videoPath || "");
      if (src) {
        try {
          const m = location.pathname.match(new RegExp(src));
          if (m) vid = m[1] || m[0];
        } catch (_) {
          vid = null;
        }
      }
      if (vid) return { site: s, vid };
    }
    return null;
  }

  /** 只是个"这是不是某个站点的视频页"的布尔版，给各处判断用。 */
  function onSiteVideoPage() {
    return Boolean(pageHit());
  }

  // ── Safari 专用：拦页面里"看起来是文件"的链接点击 ──
  //
  // 为什么只有 Safari 需要（用户 m54865/m54882）：Safari 没有 `downloads`
  // 命名空间，浏览器自己发起的下载拦不到，新建下载窗永远不会弹。所以退一步：
  // 用户在页面里点时，如果我们能**一眼认定**这是个文件下载，就把它转给 ADL。
  //
  // 保守到什么程度（用户 m55885：「加一般可以识别出来的就行了，识别不出来
  // 那就让他自己下吧」）—— 必须同时满足：
  //   1. 是 `<a href>` 且链接是 http(s)（blob:/data:/javascript: 一律放行，
  //      那种地址出了页面就取不到，拦了反而让用户真的下不了）；
  //   2. 没有 `target=_blank` 之外的复杂情况不管，但**带 `download` 属性
  //      一定算**（那是开发者明说要下载）；
  //   3. 否则看路径末尾的扩展名，且必须在白名单里 —— 白名单是硬编码的
  //      "确定是文件"的扩展名，绝不用"看起来像"去猜（`/v1.2/changelog`
  //      这种路径会被误判成文件）；
  //   4. 链接指向别的站点（跨域）时不管：跨域链接点了通常是跳转，不是下载。
  //
  // 覆盖不到的（Safari 自己会下）：JS 自己发起的 `location.href`、表单提交、
  // `blob:` 链接、PDF 预览里的下载按钮。这些在页面层根本看不到点击。
  const FILE_EXT = [
    // 压缩包 / 镜像
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "img", "dmg", "pkg",
    // 安装包 / 可执行
    "exe", "msi", "msix", "appx", "deb", "rpm", "apk", "ipa", "jar", "whl", "crx", "xpi",
    // 文档
    "pdf", "epub", "mobi", "azw3", "djvu", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp",
    // 影音 / 字幕
    "mp4", "mkv", "webm", "mov", "avi", "flv", "ts", "m4v", "wmv", "mpg", "mpeg",
    "mp3", "m4a", "flac", "wav", "ogg", "aac", "opus", "m3u8",
    "srt", "ass", "vtt",
    // 其它确定的文件类型
    "bin", "dat", "db", "sqlite", "torrent", "vhd", "vhdx", "qcow2", "ova", "ovf",
  ];

  /** 从 URL 路径里取小写扩展名（不吃 query / hash）。 */
  function extOf(u) {
    try {
      const p = new URL(u).pathname;
      const seg = p.split("/").pop() || "";
      const dot = seg.lastIndexOf(".");
      if (dot <= 0 || dot === seg.length - 1) return "";
      return seg.slice(dot + 1).toLowerCase();
    } catch (_) {
      return "";
    }
  }

  /** 这个链接是不是"一眼能认定是文件"。 */
  function looksLikeFile(a, href) {
    // 开发者写 `download` 属性 = 明说要下载，最可信。
    if (a.hasAttribute && a.hasAttribute("download")) return true;
    if (!/^https?:/i.test(href)) return false;
    return FILE_EXT.includes(extOf(href));
  }

  /**
   * 点链接时先问一句：这是文件吗？
   *
   * 命中就 `preventDefault()` 并交给 ADL —— 交给 ADL 失败（软件没开、用户
   * 关了接管）时**必须自己再跳一次**，否则用户点了什么都没发生，比不下还糟。
   */
  function interceptClick(e) {
    if (!enabled || !safariMode) return;
    // 只认左键单击、不带功能键。中键/Shift 点击是"新标签打开"，别抢。
    if (e.defaultPrevented || e.button !== 0) return;
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;

    const a = e.target && e.target.closest ? e.target.closest("a[href]") : null;
    if (!a) return;
    const href = a.href || "";
    if (!href) return;

    // 跨域链接不当下载处理：那通常是跳转。`download` 属性除外（上面已判）。
    let sameOrigin = true;
    try {
      sameOrigin = new URL(href).origin === location.origin;
    } catch (_) {
      return;
    }
    if (!sameOrigin && !(a.hasAttribute && a.hasAttribute("download"))) return;

    if (!looksLikeFile(a, href)) return;

    // 到这里认定是文件：掐掉浏览器的默认行为，改投 ADL。
    e.preventDefault();
    e.stopPropagation();

    const name = (a.getAttribute("download") || "").trim() || undefined;
    try {
      chrome.runtime.sendMessage(
        { type: "adl-deliver", url: href, referer: location.href, out: name },
        (res) => {
          if (chrome.runtime.lastError || !(res && res.ok)) {
            // 没交出去就把这次点击补回来（新建标签打开，避免打断当前页）。
            window.open(href, "_blank", "noopener");
          }
        }
      );
    } catch (_) {
      window.open(href, "_blank", "noopener");
    }
  }

  // ── Shadow DOM 里那颗按钮 ──
  function ensureButton() {
    if (host) return;
    host = document.createElement("div");
    host.id = "adl-media-hover";
    host.style.cssText =
      "position:absolute;top:0;left:0;width:0;height:0;z-index:2147483647;pointer-events:none;";
    const root = host.attachShadow({ mode: "closed" });
    btn = document.createElement("button");
    btn.type = "button";
    // 箭头用 SVG 画，不用 `↓` 字符：站点常自带 icon font（FontAwesome /
    // Material Icons 之类），它们会把 U+2193 抢过去渲染成别的东西（实测
    // 在本地测试页上 `↓` 变成了 `¡`）。SVG 不参与字体选择。
    //
    // 描边用 `currentColor`：两种形态都要靠改 `color` 换色（控制条里是
    // 站点的白色图标，浮动形态是绿底白字），写死颜色就得改两处。
    btn.innerHTML =
      // 图形要在 viewBox 里画满：原来只占 60%（y=2.7~9.8），塞进 22px 高
      // 的控制条后比它自己的图标小一圈，和旁边的实心图标一比就露馅
      // （用户 m37230）。这里箭头拉到 y=1.8~11、底托拉到 x=2.6~13.4，
      // 笔画配 1.6，视觉重量才跟原生图标接近。
      '<svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">' +
      '<path d="M8 1.8v9.2M4.3 7.5 8 11.2 11.7 7.5M2.6 14.2h10.8" fill="none" ' +
      'stroke="currentColor" stroke-width="1.6" stroke-linecap="round" ' +
      'stroke-linejoin="round"/></svg>' +
      "<span>ADL</span>";
    svgEl = btn.querySelector("svg");
    label = btn.querySelector("span");
    // 浮动形态用 11px 的小图标（跟着 12px 文字走）；控制条里再放大到 16px。
    if (svgEl) {
      svgEl.setAttribute("width", "11");
      svgEl.setAttribute("height", "11");
      svgEl.style.verticalAlign = "-1px";
      svgEl.style.marginRight = "3px";
    }
    btn.style.cssText = [
      "all: initial",
      "position: fixed",
      "box-sizing: border-box",
      "display: none",
      "padding: 5px 9px",
      "border: 0",
      "border-radius: 7px",
      "background: #2E7D6B",
      "color: #F2F7F6",
      "font: 600 12px/1.2 system-ui, 'Segoe UI', sans-serif",
      "letter-spacing: .2px",
      "cursor: pointer",
      "pointer-events: auto",
      "align-items: center",
      "box-shadow: 0 3px 10px rgba(0,0,0,.34)",
      "white-space: nowrap",
      "opacity: 0",
      "transition: opacity .09s linear",
    ].join(";");
    btn.addEventListener("mouseenter", () => {
      // 控制条里只把图标提亮到纯白（原生图标 hover 就是这个效果），
      // 不给底色 —— 播放器画面上突然冒出一块绿会很难看。
      if (inBar) {
        if (state === "idle") btn.style.color = "#FFFFFF";
        return;
      }
      btn.style.background = "#3A9A84";
    });
    btn.addEventListener("mouseleave", () => {
      if (inBar) {
        paintBar();
        return;
      }
      btn.style.background = state === "busy" ? "#5E6D6B" : "#2E7D6B";
    });
    btn.addEventListener("mousedown", (e) => {
      e.preventDefault();
      e.stopPropagation();
    });
    btn.addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (state === "busy") return;
      // 站点视频页走另一条路：不把 `blob:` 交给 ADL，而是把"哪个站点、哪个
      // 视频号"报上去，由桌面端找声明了该站点的**插件**解析真地址
      // （用户 m46604：解析归插件，好的话就用、不好的话就不用）。
      // 内容脚本自己 fetch 站点接口会被 CORS 拦，background 虽然有权限，
      // 但它现在也不解析了 —— 解析在插件里、在 ADL 进程里跑。
      const hit = pageHit();
      if (hit) {
        setState("busy");
        send(
          {
            type: "adl-media",
            vid: hit.vid,
            site: hit.site.id,
            host: location.hostname,
            key: `page:${hit.site.id}:${hit.vid}`,
            ua: navigator.userAgent,
            referer: location.href,
          },
          settle
        );
        return;
      }
      const url = mediaUrl(target);
      if (!url) return;
      setState("busy");
      send({ type: "adl-deliver", url, referer: location.href }, settle);
    });
    root.appendChild(btn);
    (document.body || document.documentElement).appendChild(host);
  }

  // ── 视频页：播放器是 MSE，`<video>` 上是 blob:，拿不到真地址 ──
  //
  // 用户 m35334：「视频下载可以开始了」。这类站点把音视频切成 dash 分片喂给
  // MSE，`mediaUrl()` 对 blob: 一律返回 null，所以默认逻辑在它上面根本不显示
  // 按钮。判据（认哪个主机、视频号在路径哪里）现在由插件给（见 `pageHit`），
  // 这里不再写死任何站点 —— 站点改版只需更新插件。

  // ── 按钮状态机：点了立刻有反馈，不再"闪一下不知道点没点中" ──

  /** 发一条消息给 background，拿到了再回调（拿不到也回调，避免永远 busy）。 */
  function send(msg, done) {
    let answered = false;
    const finish = (ok) => {
      if (answered) return;
      answered = true;
      done(ok);
    };
    try {
      chrome.runtime.sendMessage(msg, (res) => {
        if (chrome.runtime.lastError) return finish(false);
        finish(Boolean(res && res.ok));
      });
    } catch (_) {
      finish(false);
      return;
    }
    // background 那边可能被 SW 回收而永远不回话，8 秒兜底复位。
    setTimeout(() => finish(false), 8000);
  }

  function setState(s) {
    state = s;
    if (!btn) return;
    // 两种形态的换色方式不一样：控制条里只换图标颜色（底色必须是透明的，
    // 否则会盖住播放器画面），浮动形态是整颗换底色。
    if (inBar) {
      if (label) label.style.display = "none";
      paintBar();
      return;
    }
    if (s === "idle") {
      if (label) label.textContent = "ADL";
      btn.style.background = "#2E7D6B";
      btn.style.cursor = "pointer";
      btn.style.opacity = "1";
    } else if (s === "busy") {
      if (label) label.textContent = "已发送…";
      btn.style.background = "#5E6D6B";
      btn.style.cursor = "default";
      btn.style.opacity = "1";
    } else {
      if (label) label.textContent = "已提交";
      btn.style.background = "#3A9A84";
      btn.style.cursor = "default";
      btn.style.opacity = "1";
    }
  }

  function settle(ok) {
    setState(ok ? "done" : "idle");
    clearTimeout(resetTimer);
    resetTimer = setTimeout(() => {
      state = "idle";
      if (inBar) {
        paintBar();
        return;
      }
      if (label) label.textContent = "ADL";
      btn.style.background = "#2E7D6B";
      // 挂在控制条里的那颗常驻，不跟着收；浮动那颗收起来。
      hide();
    }, ok ? DONE_MS : 1400);
  }

  // ── 从一个元素身上拿到可下载的地址 ──
  function mediaUrl(el) {
    if (!el) return null;
    let u = "";
    if (el.tagName === "IMG") {
      u = el.currentSrc || el.src || "";
    } else if (el.tagName === "VIDEO") {
      u = el.currentSrc || el.src || "";
      if (!u) {
        const s = el.querySelector("source[src]");
        if (s) u = s.src;
      }
    }
    if (!u) return null;
    // blob: 是 MSE 的流，页面一关就没了；data: 是内联的，本来就在页面里。
    if (/^(blob|data):/i.test(u)) return null;
    if (!/^https?:/i.test(u)) return null;
    return u;
  }

  function bigEnough(el) {
    const r = el.getBoundingClientRect();
    return r.width >= MIN_SIDE && r.height >= MIN_SIDE;
  }

  // ── 形态一：插进站点播放器控制条 ──
  //
  // 用户 m36047：「adl下载视频的按钮放在视频中间的这两个按钮那边（多加一个
  // 图标）…把不要放在右下挡住全屏就不行了，放在没有被占的其他位置可以」。
  //
  // 于是按钮插进站点自己的控制条，位置和尺寸都照抄邻居，看起来就是这排里的
  // 一个。**插哪里由插件说**（`bar` 是候选容器、`before` 是候选插入点，
  // 按顺序取第一个存在的）：
  //
  //   · 容器通常写播放器右下那块（画质 / 倍速 / 画中画 / 全屏 所在）
  //   · 插入点写"画中画 / 网页全屏 / 全屏"这些按钮，于是我们永远待在它们
  //     左边 —— 不挡全屏，也不在鼠标移动时闪
  //
  // 🔴 全屏 / 换分 P / 换画质时站点会**整块重建**控制条，插进去的节点会被
  // 丢掉。所以不能缓存节点就完事：每次鼠标划过播放器都补一次
  // （`attachBar` 很便宜，已经在里面就直接返回），另外监听
  // `fullscreenchange` 与站内路由变化兜底。
  function barRoot() {
    const hit = pageHit();
    if (!hit) return null;
    for (const sel of hit.site.bar || []) {
      try {
        const el = document.querySelector(sel);
        if (el) return el;
      } catch (_) {}
    }
    return null;
  }

  function attachBar() {
    const hit = pageHit();
    const bar = barRoot();
    if (!bar || !hit) return false;
    ensureButton();
    if (host.parentNode === bar) {
      inBar = true;
      paintBar();
      return true;
    }
    let before = null;
    for (const sel of hit.site.before || []) {
      try {
        const el = bar.querySelector(sel) || document.querySelector(sel);
        if (el) {
          before = el;
          break;
        }
      } catch (_) {}
    }
    // 控制条右侧那一排是 36×22 的透明页签：图标用 `currentColor` 上色，
    // 颜色是 `rgba(255,255,255,.8)`。我们照抄这套度量，看起来才像这排里的
    // 一个（之前是 56×35 的绿色胶囊，比邻居高一截、还是实心底，用户 m36901
    // 说"没对齐而且跟其他图标不搭"）。
    //
    // 🔴 `display:inline-flex` 不能省：控制条右侧那块在有的皮肤下是
    // `display:block`（不是 flex），此时一个默认 block 的 div 会**撑满
    // 整行 901px**，按钮虽然插进去了却贴在整条的最左边、离全屏按钮隔着
    // 一大片空白。
    host.style.cssText =
      "position:static;display:inline-flex;align-items:center;width:auto;height:22px;" +
      "flex:0 0 auto;pointer-events:auto;";
    btn.style.position = "static";
    btn.style.display = "inline-flex";
    btn.style.alignItems = "center";
    btn.style.justifyContent = "center";
    btn.style.width = "36px";
    btn.style.height = "22px";
    btn.style.padding = "0";
    btn.style.borderRadius = "0";
    btn.style.background = "transparent";
    btn.style.boxShadow = "none";
    btn.style.marginRight = "2px";
    btn.style.opacity = "1";
    btn.style.cursor = "pointer";
    if (label) label.style.display = "none";
    if (svgEl) {
      svgEl.setAttribute("width", "18");
      svgEl.setAttribute("height", "18");
      svgEl.style.marginRight = "0";
    }
    paintBar();
    try {
      if (before && before.parentNode === bar) bar.insertBefore(host, before);
      else bar.appendChild(host);
    } catch (_) {
      return false;
    }
    inBar = true;
    return true;
  }

  /** 控制条形态的配色：跟着站点的白色图标，hover 变纯白。 */
  function paintBar() {
    if (!inBar || !btn) return;
    const c =
      state === "busy"
        ? "rgba(255,255,255,.45)"
        : state === "done"
        ? "#8FD3C1"
        : "rgba(255,255,255,.8)";
    btn.style.color = c;
    btn.style.background = "transparent";
    btn.style.cursor = state === "idle" ? "pointer" : "default";
  }

  /** 离开视频页 / 关掉接管时，把按钮从控制条里摘回浮动形态。 */
  function detachBar() {
    if (!inBar) return;
    inBar = false;
    if (!host) return;
    host.style.cssText =
      "position:fixed;top:0;left:0;width:0;height:0;z-index:2147483647;pointer-events:none;";
    // 回到浮动形态要把 `attachBar` 改过的度量全部还回去（宽高、内边距、圆角、
    // 底色、字色），否则会留下一个 36×22 的透明方块，看不见但能点。
    btn.style.position = "fixed";
    btn.style.width = "auto";
    btn.style.height = "auto";
    btn.style.padding = "5px 9px";
    btn.style.borderRadius = "7px";
    btn.style.background = "#2E7D6B";
    btn.style.color = "#F2F7F6";
    btn.style.font = "600 12px/1.2 system-ui, 'Segoe UI', sans-serif";
    btn.style.boxShadow = "0 3px 10px rgba(0,0,0,.34)";
    btn.style.marginRight = "0";
    btn.style.display = "none";
    btn.style.opacity = "0";
    if (label) label.style.display = "";
    if (svgEl) {
      svgEl.setAttribute("width", "11");
      svgEl.setAttribute("height", "11");
      svgEl.style.marginRight = "3px";
    }
    if (host.parentNode !== document.body) {
      try {
        document.body.appendChild(host);
      } catch (_) {}
    }
  }

  // ── 形态二：浮在媒体上（其它站点） ──
  function place(el) {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return hide();
    // 视频：贴**左下角**内侧。用户 m36047 明确"不要放在右下挡住全屏"——
    // 播放器右下是画中画/网页全屏/全屏那一排，左下角通常是空的。
    // 图片：还是右上角，图片没有控制条，右上最不碍事。
    const isVideo = el.tagName === "VIDEO";
    const top = isVideo
      ? Math.max(4, r.bottom - 6 - (btn.offsetHeight || 26))
      : Math.max(4, r.top + 6);
    const left = isVideo
      ? Math.max(4, Math.min(window.innerWidth - 8 - (btn.offsetWidth || 72), r.left + 6))
      : Math.max(
          4,
          Math.min(
            window.innerWidth - 8 - (btn.offsetWidth || 72),
            r.right - 6 - (btn.offsetWidth || 72)
          )
        );
    btn.style.display = "inline-flex";
    btn.style.top = `${top}px`;
    btn.style.left = `${left}px`;
    btn.style.opacity = "1";
  }

  function hide() {
    // busy / done 期间不许被鼠标移动、滚动、点别处收起来 —— 用户正在等反馈。
    if (state !== "idle") return;
    // 挂在控制条里的那颗是常驻的，跟着控制条自己淡出，不归我们管。
    if (inBar) return;
    target = null;
    if (btn) {
      btn.style.opacity = "0";
      btn.style.display = "none";
    }
  }

  /** 接管关掉：把按钮彻底撤掉（控制条里那颗也在内）。 */
  function teardown() {
    clearTimeout(resetTimer);
    clearTimeout(barTimer);
    state = "idle";
    target = null;
    if (host && host.parentNode) {
      try {
        host.parentNode.removeChild(host);
      } catch (_) {}
    }
    host = null;
    btn = null;
    label = null;
    inBar = false;
  }

  function onOver(e) {
    if (!enabled) return;
    // 🔴 鼠标落在我们自己的按钮上时，事件会被 shadow DOM retarget 到 host，
    // `closest("video, img")` 于是返回 null。要是这里当成"离开媒体"去
    // hide()，就变成：按钮刚出现就把自己赶走 → 鼠标回到图片又冒出来 →
    // 来回闪（用户 m37230 报的"按钮和图片抢聚焦，一直在闪"）。
    // closed shadow 从外部看只到 host，所以判 host 就够。
    if (host && e.composedPath && e.composedPath().includes(host)) return;
    const el = e.target && e.target.closest ? e.target.closest("video, img") : null;
    if (!el) {
      if (target && !inBar) hide();
      return;
    }
    // 视频页：按钮常驻在控制条里，鼠标划过播放器时补插一次即可
    // （全屏 / 换分 P 会把控制条整块重建，节点会丢）。
    if (el.tagName === "VIDEO" && onSiteVideoPage()) {
      target = el;
      ensureButton();
      if (attachBar()) return;
      // 控制条还没渲染出来（播放器初始化中），退回浮动形态，过一会儿再试。
      if (!barTimer) {
        barTimer = setTimeout(() => {
          barTimer = 0;
          if (enabled && target && attachBar()) hide();
        }, 600);
      }
    }
    if (el === target && inBar) return;
    // 这个站点的 <video> 是 MSE 播放器（blob:），`mediaUrl` 必然返回 null，
    // 但这条视频页确实能下 —— 对"视频页里的 video"放宽一档。
    const isPageVideo = el.tagName === "VIDEO" && Boolean(onSiteVideoPage());
    if (!bigEnough(el) || (!isPageVideo && !mediaUrl(el))) {
      if (target && !inBar) hide();
      return;
    }
    target = el;
    ensureButton();
    if (isPageVideo && attachBar()) return;
    detachBar();
    place(el);
    lastReposition = Date.now();
  }

  function onScrollOrResize() {
    if (!target || !btn || inBar) return;
    if (btn.style.display === "none") return;
    const now = Date.now();
    if (now - lastReposition < REPOSITION_MS) return;
    lastReposition = now;
    // 元素滚出视口就收起来。
    const r = target.getBoundingClientRect();
    if (r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth) {
      hide();
      return;
    }
    place(target);
  }

  document.addEventListener("mouseover", onOver, true);
  // Safari 专用：拦"一眼能认定是文件"的链接点击（Chromium 上 safariMode 恒
  // false，这个监听一进来就 return，不影响原有行为）。
  document.addEventListener("click", interceptClick, true);
  window.addEventListener("scroll", onScrollOrResize, { passive: true, capture: true });
  window.addEventListener("resize", onScrollOrResize, { passive: true });
  // 页面滚走了、点到别处了，就把按钮收起来，别留一颗"幽灵按钮"。
  window.addEventListener("blur", hide);
  document.addEventListener("mousedown", (e) => {
    if (inBar) return;
    if (btn && e.composedPath && e.composedPath().includes(btn)) return;
    hide();
  }, true);

  // 进 / 出全屏时站点会重建控制条，补一次。
  document.addEventListener("fullscreenchange", () => {
    if (!enabled) return;
    if (onSiteVideoPage()) setTimeout(() => attachBar(), 60);
    else detachBar();
  });
  // 站内路由（视频站基本都是单页应用）：从一个视频点到另一个不会重新加载
  // 页面，控制条会被整块换掉，得跟着重挂。
  window.addEventListener("popstate", () => {
    if (!enabled) return;
    detachBar();
    if (onSiteVideoPage()) setTimeout(() => attachBar(), 300);
  });

  // background 切开关时通知一声，不用每次鼠标移动都去问。
  try {
    chrome.runtime.onMessage.addListener((msg) => {
      if (msg && msg.type === "adl-enabled") {
        enabled = Boolean(msg.enabled);
        if (!enabled) teardown();
      }
    });
  } catch (_) {}

  refreshEnabled();
})();
