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

(() => {
  if (window.__adlMediaHover) return;
  window.__adlMediaHover = true;

  // 小于这个尺寸的不算"媒体"：图标、占位图、1×1 追踪像素全在这条线下。
  const MIN_SIDE = 120;
  // 同一个元素上连续滚动时不要每帧都重新量位置。
  const REPOSITION_MS = 60;

  let enabled = false;
  let host = null;
  let btn = null;
  let target = null;
  let lastReposition = 0;

  // ── 问 background：接管开着吗 ──
  function refreshEnabled() {
    try {
      chrome.runtime.sendMessage({ type: "adl-state" }, (res) => {
        if (chrome.runtime.lastError) return;
        enabled = Boolean(res && res.enabled);
        if (!enabled) hide();
      });
    } catch (_) {
      /* 扩展被重载时 context 会失效，静默即可 */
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
    btn.innerHTML =
      '<svg width="11" height="11" viewBox="0 0 12 12" aria-hidden="true" ' +
      'style="vertical-align:-1px;margin-right:3px">' +
      '<path d="M6 1v7M3 5.4 6 8.6 9 5.4" fill="none" stroke="#F2F7F6" ' +
      'stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>' +
      "<span>ADL</span>";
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
      btn.style.background = "#3A9A84";
    });
    btn.addEventListener("mouseleave", () => {
      btn.style.background = "#2E7D6B";
    });
    btn.addEventListener("mousedown", (e) => {
      e.preventDefault();
      e.stopPropagation();
    });
    btn.addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      // B 站走另一条路：不把 blob: 交给 ADL，而是请 background 去问官方接口
      // 要那个合好的单文件 mp4（background 有 host_permissions，能绕开 CORS；
      // 内容脚本直接 fetch api.bilibili.com 会被拦）。
      const bv = biliBvid();
      if (bv) {
        try {
          chrome.runtime.sendMessage(
            { type: "adl-bili", bvid: bv, referer: location.href },
            () => {
              if (chrome.runtime.lastError) return;
            }
          );
        } catch (_) {}
        hide();
        return;
      }
      const url = mediaUrl(target);
      if (url) {
        try {
          chrome.runtime.sendMessage(
            { type: "adl-deliver", url, referer: location.href },
            () => {
              if (chrome.runtime.lastError) return;
            }
          );
        } catch (_) {}
      }
      hide();
    });
    root.appendChild(btn);
    (document.body || document.documentElement).appendChild(host);
  }

  // ── B 站：播放器是 MSE，`<video>` 上是 blob:，拿不到真地址 ──
  //
  // 用户 m35334：「b站的视频下载可以开始了」。B 站把音视频切成 dash 分片喂给
  // MSE，`mediaUrl()` 对 blob: 一律返回 null，所以默认逻辑在 B 站上根本不显示
  // 按钮。这里单独认一次 B 站视频页：只要地址里能抠出 BV 号，就让按钮照常出现，
  // 点下去交给 background 去问官方接口要一个**单文件** mp4 地址
  // （`playurl?fnval=1` 给的是合好的整段，不是 dash，不需要我们再合并音轨）。
  //
  // 注意判据只看 `location`，不看 DOM —— B 站改版很勤，播放器容器的
  // class/id 一直在变，视频页 URL 的形状反而稳。
  function biliBvid() {
    try {
      if (!/(^|\.)bilibili\.com$/i.test(location.hostname)) return null;
      const m = location.pathname.match(/\/video\/(BV[0-9A-Za-z]+)/);
      return m ? m[1] : null;
    } catch (_) {
      return null;
    }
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

  function place(el) {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return hide();
    // 贴在元素右上角内侧一点：不压住内容，也不跑到视口外。
    const top = Math.max(4, r.top + 6);
    const right = Math.min(window.innerWidth - 8, r.right - 6);
    btn.style.display = "inline-flex";
    btn.style.top = `${top}px`;
    btn.style.left = `${Math.max(4, right - btn.offsetWidth)}px`;
    btn.style.opacity = "1";
  }

  function hide() {
    target = null;
    if (btn) {
      btn.style.opacity = "0";
      btn.style.display = "none";
    }
  }

  function onOver(e) {
    if (!enabled) return;
    const el = e.target && e.target.closest
      ? e.target.closest("video, img")
      : null;
    if (!el || el === target) return;
    // B 站的 <video> 是 MSE 播放器（blob:），`mediaUrl` 必然返回 null，
    // 但这条视频页确实能下 —— 所以对 "B 站视频页里的 video" 放宽一档，
    // 尺寸够就出按钮，真正的地址由 background 去接口取。
    const isBiliVideo = el.tagName === "VIDEO" && Boolean(biliBvid());
    if (!bigEnough(el) || (!isBiliVideo && !mediaUrl(el))) {
      if (target) hide();
      return;
    }
    target = el;
    ensureButton();
    place(el);
    lastReposition = Date.now();
  }

  function onScrollOrResize() {
    if (!target || !btn || btn.style.display === "none") return;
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
  window.addEventListener("scroll", onScrollOrResize, { passive: true, capture: true });
  window.addEventListener("resize", onScrollOrResize, { passive: true });
  // 页面滚走了、点到别处了，就把按钮收起来，别留一颗"幽灵按钮"。
  window.addEventListener("blur", hide);
  document.addEventListener("mousedown", (e) => {
    if (btn && e.composedPath && e.composedPath().includes(btn)) return;
    hide();
  }, true);

  // background 切开关时通知一声，不用每次鼠标移动都去问。
  try {
    chrome.runtime.onMessage.addListener((msg) => {
      if (msg && msg.type === "adl-enabled") {
        enabled = Boolean(msg.enabled);
        if (!enabled) hide();
      }
    });
  } catch (_) {}

  refreshEnabled();
})();
