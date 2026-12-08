// ADL 下载桥 —— MV3 service worker
//
// 设计分工（用户 m24075）：
//   浏览器里只保留「接管开/关」这一个开关，其余全部由 ADL 桌面端的
//   「浏览器接管」页下发。所以这里的 getBridge() 是**唯一**的配置来源，
//   storage 里只存两个东西：enabled（本地开关）和 lastPort（上次问到的端口，
//   只是省一次探测，不作数）。
//
// 交互（用户 m24756）：**点图标就直接切换接管开关**，不开弹窗；
// 图标右下角用角标显示 ON / OFF。其余动作（下载当前页、打开 ADL）放右键菜单。
//
// 端口发现：ADL 永远会在 17800 上应一声（配置端口不是 17800 时它会在 17800
// 再绑一个别名监听器），`GET /bridge` 回的是真实端口 + 全部策略。所以
// 扩展不需要用户填端口，改端口也不会失联。

const DISCOVER_PORT = 17800;
const LAUNCH_SCHEME = "adl://open";

const BADGE_ON = "ON";
const BADGE_OFF = "OFF";
const BADGE_ON_COLOR = "#2E7D6B"; // 与 ADL 主色一致
const BADGE_OFF_COLOR = "#8A9A98";

/** 只有接管开关存在本地；其余配置一律问桌面端。 */
async function getEnabled() {
  const { enabled = true } = await chrome.storage.local.get({ enabled: true });
  return enabled !== false;
}

/** 把开关状态画到图标角标上 —— 这是用户唯一能一眼看到的"现在管不管"。 */
async function paintBadge(enabled) {
  try {
    await chrome.action.setBadgeText({ text: enabled ? BADGE_ON : BADGE_OFF });
    await chrome.action.setBadgeBackgroundColor({
      color: enabled ? BADGE_ON_COLOR : BADGE_OFF_COLOR,
    });
    // 角标默认字号偏小，ON/OFF 两个字母还能看清；给个白字提高对比度。
    if (chrome.action.setBadgeTextColor) {
      await chrome.action.setBadgeTextColor({ color: "#FFFFFF" });
    }
    await chrome.action.setTitle({
      title: enabled ? "ADL 下载桥：正在接管（点击关闭）" : "ADL 下载桥：已关闭（点击开启）",
    });
  } catch (e) {
    console.warn("[ADL] 画角标失败", e);
  }
}

async function setEnabled(on) {
  const v = on !== false;
  await chrome.storage.local.set({ enabled: v });
  await paintBadge(v);
  await applyUiOptions(v);
  broadcastEnabled(v);
  return v;
}

// 把开关状态推给所有页面的内容脚本（媒体吸附按钮）。
//
// 内容脚本也会在显示按钮前主动问一次 `adl-state`（比如标签页是刚打开的），
// 这里推的是"开关被切了"的那一刻 —— 不推的话已经开着的页面要等用户
// 再划过一张图才会更新，观感就是"关了还冒出来 / 开了不出来"。
//
// 用 `catch` 吞掉单个标签页的失败：有些页面（edge://、扩展页、PDF 预览）
// 根本注入不了内容脚本，`tabs.sendMessage` 必然 reject，那是正常的。
function broadcastEnabled(enabled) {
  try {
    chrome.tabs.query({}, (tabs) => {
      if (chrome.runtime.lastError) return;
      for (const t of tabs) {
        if (!t.id) continue;
        chrome.tabs.sendMessage(t.id, { type: "adl-enabled", enabled }, () => {
          void chrome.runtime.lastError;
        });
      }
    });
  } catch (_) {}
}

// ── 隐藏浏览器的下载界面（用户 m28671：接管够快了，但"还是会弹出浏览器的下载"）──
//
// 暂停只能让字节停下来，浏览器那条的**界面**（下载气泡 / 下载栏）还是会闪一下
// 出来再消失 —— `downloads.onCreated` 已经是下载界面创建之后才发的通知，早于
// 它的只有请求层（`webRequest`），拿不到 id 也就没法 pause。
//
// IDM 的扩展（`E:\ADL\6.43.18_0\background.js` 的 `zb()`）第一件事就是
// `browser.downloads.setUiOptions({enabled:false})`（老浏览器走
// `setShelfEnabled`）把整个下载界面关掉，所以它接管时用户什么都看不到。
// 我们照做：接管开着就把下载界面隐藏，关掉接管立刻还回去。
//
// `setUiOptions` 需要额外申请 `downloads.ui` 权限（manifest 里已加），
// 老版本 Edge 只有 `setShelfEnabled`（需要 `downloads.shelf`），两个都试。
async function applyUiOptions(enabled) {
  const hide = enabled !== false;
  try {
    if (chrome.downloads.setUiOptions) {
      await chrome.downloads.setUiOptions({ enabled: !hide });
      return;
    }
  } catch (e) {
    console.warn("[ADL] setUiOptions 失败（可能缺 downloads.ui 权限）", e);
  }
  try {
    if (chrome.downloads.setShelfEnabled) {
      chrome.downloads.setShelfEnabled(!hide);
    }
  } catch (e) {
    console.warn("[ADL] setShelfEnabled 失败", e);
  }
}

let bridgeCache = null; // { at, base, cfg }
let tokenCache = null; // { at, token, base }

const BRIDGE_TTL = 30_000; // 30 秒问一次策略就够，改设置不必立刻生效
const TOKEN_TTL = 30 * 60 * 1000;

function nowMs() {
  return Date.now();
}

/** 在给定端口上问一次 /bridge；连不上返回 null。 */
async function probeBridge(port) {
  const base = `http://127.0.0.1:${port}`;
  try {
    const r = await fetch(`${base}/bridge`, {
      method: "GET",
      headers: { "X-ADL-Client": "extension" },
      cache: "no-store",
    });
    if (!r.ok) return null;
    const cfg = await r.json();
    if (!cfg || cfg.ok !== true) return null;
    // 接口版本不兼容就认输：宁可退回浏览器原生下载，也不要瞎投递。
    if (typeof cfg.api === "number" && cfg.api > 1) {
      console.warn("[ADL] 桌面端接口版本过新，停止接管", cfg.api);
      return null;
    }
    return { base: `http://127.0.0.1:${cfg.port || port}`, cfg };
  } catch (_) {
    return null;
  }
}

/**
 * 把发现端口往上扫一小段，找正在跑的桌面端。
 *
 * 为什么需要（用户 m43876）：托盘「退出并重启」时新进程比旧进程先起来，
 * 那一刻 17800 还被旧进程占着，新进程就顺延到了 17801 —— 而 17800 上的
 * "发现端口"同样绑不上。等旧进程真退出，17800 就空着了，可桌面端不会回头
 * 再去绑它。于是扩展只问 17800 时永远问不到，以为 ADL 没开，去"拉起"一个
 * 已经在跑的实例：主窗口被提到前面，新建下载窗却一个都不出来。
 *
 * 桌面端那边已经补了"后台等 17800 空出来"（`watch_discovery_port`），这里
 * 再扫一段是双保险：哪怕真的落在 17801..17819 上也能找回来。
 *
 * 只扫 20 个、每个都指向 127.0.0.1，连不上是立刻失败（毫秒级），不会拖慢。
 */
async function scanForBridge(count = 20) {
  for (let i = 0; i < count; i++) {
    const p = DISCOVER_PORT + i;
    const hit = await probeBridge(p);
    if (hit) {
      console.log(`[ADL] 在 ${p} 上找到了桌面端`);
      bridgeCache = { at: nowMs(), base: hit.base, cfg: hit.cfg };
      tokenCache = null;
      try {
        await chrome.storage.local.set({ lastPort: hit.cfg.port || p });
      } catch (_) {}
      return bridgeCache;
    }
  }
  return null;
}

/** 拿桌面端能力 + 真实端口。缓存 30 秒。 */
async function getBridge({ force = false } = {}) {
  if (!force && bridgeCache && nowMs() - bridgeCache.at < BRIDGE_TTL) {
    return bridgeCache;
  }
  const { lastPort } = await chrome.storage.local.get({ lastPort: 0 });

  // 先试已知端口，再试发现端口 —— 两者相同时只试一次。
  const ports = [];
  if (lastPort) ports.push(lastPort);
  if (!ports.includes(DISCOVER_PORT)) ports.push(DISCOVER_PORT);

  for (const p of ports) {
    const hit = await probeBridge(p);
    if (hit) {
      bridgeCache = { at: nowMs(), base: hit.base, cfg: hit.cfg };
      tokenCache = null; // 端口可能变了，旧 token 不再可信
      await chrome.storage.local.set({ lastPort: hit.cfg.port || p });
      return bridgeCache;
    }
  }
  // 已知的两个端口都没人应声，再往上扫一段：桌面端可能因为端口竞态落在了
  // 17801 之后的端口上（见 scanForBridge 的注释）。
  const scanned = await scanForBridge();
  if (scanned) return scanned;
  bridgeCache = null;
  return null;
}

/**
 * ADL 没在跑的时候把它拉起来（用户 m24107）。
 *
 * 首选 native messaging：扩展直连本地 exe，**浏览器不弹任何确认框**
 * （用户 m30744：「还有就是没开软件的时候会这样弹，不能直接开软件吗？」）。
 * 走 adl:// 协议时 Chromium 一定会问「此站点正在尝试打开 ADL 下载器」，
 * 而且不提供"记住"，所以那条降级成兜底 —— 只有宿主没注册上时才用。
 *
 * 宿主只负责把自己的主程序拉起来就退出，语言是同一条管道上的
 * `{"cmd":"launch"}`（见 crates/adl-gui/src/native_host.rs）。
 */
const NATIVE_HOST = "com.kralisxc.adl";

/** 通过原生宿主拉起 ADL；失败返回 false（调用方再退到协议）。 */
function launchViaNativeHost() {
  return new Promise((resolve) => {
    let port;
    try {
      port = chrome.runtime.connectNative(NATIVE_HOST);
    } catch (e) {
      console.warn("[ADL] 连不上原生宿主", e);
      resolve(false);
      return;
    }
    let done = false;
    const finish = (ok) => {
      if (done) return;
      done = true;
      try { port.disconnect(); } catch (_) {}
      resolve(ok);
    };
    port.onMessage.addListener((msg) => finish(Boolean(msg && msg.ok)));
    port.onDisconnect.addListener(() => {
      // 宿主没注册/名字写错时浏览器会立刻断开，lastError 里是原因。
      const err = chrome.runtime.lastError;
      if (err) console.warn("[ADL] 原生宿主断开", err.message || err);
      finish(false);
    });
    port.postMessage({ cmd: "launch" });
    // 宿主可能被安全软件拦、或者注册表指向了不存在的文件，给个上限。
    setTimeout(() => finish(false), 3000);
  });
}

/** 拉起 ADL 并等它把本地接口绑好；两条路都不通就返回 null。 */
async function launchAdl() {
  const viaHost = await launchViaNativeHost();
  if (!viaHost) {
    try {
      await chrome.tabs.create({ url: LAUNCH_SCHEME, active: false });
    } catch (e) {
      console.warn("[ADL] 唤起 adl:// 失败", e);
      return null;
    }
  }
  for (let i = 0; i < 24; i++) {
    await new Promise((r) => setTimeout(r, 500));
    const hit = await getBridge({ force: true });
    if (hit) return hit;
  }
  return null;
}

async function fetchToken() {
  const hit = await getBridge();
  if (!hit) return null;
  if (tokenCache && tokenCache.base === hit.base && nowMs() - tokenCache.at < TOKEN_TTL) {
    return tokenCache.token;
  }
  try {
    const r = await fetch(`${hit.base}/auto-token`, {
      headers: { "X-ADL-Client": "extension" },
      cache: "no-store",
    });
    if (!r.ok) return null;
    const j = await r.json();
    if (!j || !j.ok || !j.token) return null;
    tokenCache = { at: nowMs(), token: j.token, base: hit.base };
    return j.token;
  } catch (_) {
    return null;
  }
}

/** 带 token 调一次接口；401 就换新 token 重试一次。 */
async function api(path, { method = "GET", body = null, retry = true } = {}) {
  const hit = await getBridge();
  if (!hit) return { ok: false, offline: true };
  const token = await fetchToken();
  const headers = { "X-ADL-Client": "extension" };
  if (token) headers["x-adl-token"] = token;
  if (body) headers["Content-Type"] = "application/json";
  try {
    const r = await fetch(hit.base + path, {
      method,
      headers,
      body: body ? JSON.stringify(body) : undefined,
      cache: "no-store",
    });
    const text = await r.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    } catch (_) {}
    if (r.status === 401 && retry) {
      tokenCache = null;
      return api(path, { method, body, retry: false });
    }
    return { ok: r.ok, status: r.status, json, text };
  } catch (e) {
    return { ok: false, error: String(e) };
  }
}

/** 页面的 Cookie 拼成一条 Cookie 头。 */
async function cookiesFor(url) {
  try {
    const list = await chrome.cookies.getAll({ url });
    if (!list || !list.length) return "";
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch (_) {
    return "";
  }
}

function baseName(p) {
  if (!p) return "";
  const clean = p.split(/[?#]/)[0];
  const seg = clean.split("/").pop() || "";
  try {
    return decodeURIComponent(seg);
  } catch (_) {
    return seg;
  }
}

/** 失败要让用户在 ADL 里看见 —— 扩展控制台的 warn 没人会翻。 */
async function reportFailure(url, why) {
  const hit = await getBridge();
  if (!hit || hit.cfg.notify_fail === false) return;
  await api("/notify", {
    method: "POST",
    body: { message: `接管失败：${why}${url ? `（${baseName(url)}）` : ""}`, error: true },
  });
}

/**
 * 把一条下载交给 ADL。
 * 返回 true = 已成功交给 ADL（调用方应当取消浏览器自己的下载）。
 *
 * `confirm === true` 时 ADL 只是把参数记下来、弹「新建下载」等人点确认，
 * 不会立刻开跑（用户 m24756 要求的"别静默下，让我看得到"）。
 */
async function deliver(url, extra = {}) {
  if (!url || !/^https?:/i.test(url)) return false;
  if (!(await getEnabled())) return false;

  let hit = await getBridge();
  if (!hit) {
    // 桌面端没在跑。只有它允许时才试着拉起来。
    const { lastPort } = await chrome.storage.local.get({ lastPort: 0 });
    const policy = await probeBridge(lastPort || DISCOVER_PORT);
    if (policy && policy.cfg.allow_launch === false) return false;
    hit = await launchAdl();
    if (!hit) return false;
  }

  const cfg = hit.cfg || {};
  // 小文件走浏览器原生更快：不起引擎、不建控制文件。
  if (cfg.min_mb > 0 && typeof extra.size === "number" && extra.size > 0) {
    const mb = extra.size / (1024 * 1024);
    if (mb < cfg.min_mb) return false;
  }

  const payload = { url };
  // 「先弹新建下载确认」由桌面端决定（默认开）。开着的话桌面端只填表不开跑。
  payload.confirm = cfg.confirm_first !== false;
  if (cfg.send_cookies !== false) {
    const ck = await cookiesFor(url);
    if (ck) payload.cookies = ck;
  }
  if (extra.referer) payload.referer = extra.referer;
  if (extra.out) payload.out = extra.out;
  if (extra.headers) payload.headers = extra.headers;
  // 音视频分离的站点：视频和音频是两条独立的流，ADL 只下一个 URL，
  // 所以把音频那条一起带过去，下完由媒体转换插件用 ffmpeg 合成
  // （`-c copy`，不重编码）。其它站点不会有这个字段。
  if (extra.audio) payload.audio = extra.audio;
  try {
    payload.user_agent = navigator.userAgent;
  } catch (_) {}

  const r = await api("/add", { method: "POST", body: payload });
  if (r.ok && r.json && r.json.ok) return true;
  await reportFailure(url, (r.json && r.json.error) || r.text || r.error || "未知错误");
  return false;
}

/**
 * 让 service worker 在长任务期间别被回收。
 *
 * 🔴 MV3 的 SW 空闲 30 秒就会被 Edge 杀掉。`sendResponse()` 一返回，那条消息
 * 就不再算"活跃"，而这个站点的解析要问十来轮接口和 CDN 节点（实测能到 20 秒
 * 以上）—— 一旦被杀，`resolveMedia()` 的 promise 连同后面那句
 * `fillPlaceholder()` 一起消失，占位窗就永远停在"正在解析视频地址"。
 * 调一个极轻的扩展 API 就能把空闲计时器按回去。
 *
 * 返回停止函数；调用方务必在 `finally` 里停掉，不然插件会一直有个定时器。
 */
let aliveTimer = 0;
let aliveUsers = 0;
function keepAlive(ms = 20000) {
  // 🔴 只保留**一个**定时器（引用计数）：早先每点一次下载就多一个 interval，
  // 连点几次之后十来个定时器一起打 `getPlatformInfo`，越点越慢（用户 m38338）。
  aliveUsers += 1;
  if (!aliveTimer) {
    aliveTimer = setInterval(() => {
      try {
        chrome.runtime.getPlatformInfo(() => void chrome.runtime.lastError);
      } catch (_) {}
    }, ms);
  }
  let stopped = false;
  return () => {
    if (stopped) return;
    stopped = true;
    aliveUsers = Math.max(0, aliveUsers - 1);
    if (aliveUsers === 0 && aliveTimer) {
      clearInterval(aliveTimer);
      aliveTimer = 0;
    }
  };
}

/**
 * 先把「新建下载」窗摆出来，地址随后补进去（用户 m38046：「为啥点下载视频
 * 按钮要等这么久才能弹窗出来呢？不能先弹窗再等下载吗？」）。
 *
 * 慢的从来不是投递，是**解析**：这个站点要先问播放接口、再挨个试 CDN 节点，
 * 实测常要 6~10 轮才凑齐能用的视频轨和音频轨，好几秒钟里屏幕上什么都不动，
 * 用户以为点丢了就又点几下。所以先把空窗（`defer`）交出去，解析完再用同
 * 一个 `key` 把真地址填回去 —— 桌面端按 key 认窗，不会开出第二个。
 *
 * 返回 true = 占位窗已经出来了，后面必须调 `fillPlaceholder()` 收尾
 * （成功填地址，失败填一句话），否则窗口会一直转圈。
 */
async function openPlaceholder(key, extra = {}) {
  if (!key) return false;
  let hit = await getBridge();
  if (!hit) {
    const { lastPort } = await chrome.storage.local.get({ lastPort: 0 });
    const policy = await probeBridge(lastPort || DISCOVER_PORT);
    if (policy && policy.cfg.allow_launch === false) return false;
    hit = await launchAdl();
    if (!hit) return false;
  }
  // 没开「先弹确认」就没有窗可占，那种模式本来就该直接下。
  if ((hit.cfg || {}).confirm_first === false) return false;
  const payload = { url: "", key, defer: true, confirm: true };
  if (extra.referer) payload.referer = extra.referer;
  if (extra.out) payload.out = extra.out;
  try {
    payload.user_agent = navigator.userAgent;
  } catch (_) {}
  const r = await api("/add", { method: "POST", body: payload });
  return !!(r.ok && r.json && r.json.ok);
}

/** 占位窗的收尾：`fields.url` 有值 = 解析成功；只有 `note` = 解析失败。 */
async function fillPlaceholder(key, fields = {}) {
  const payload = { key, confirm: true, url: fields.url || "" };
  if (fields.out) payload.out = fields.out;
  if (fields.referer) payload.referer = fields.referer;
  if (fields.audio) payload.audio = fields.audio;
  if (fields.note) payload.note = fields.note;
  try {
    payload.user_agent = navigator.userAgent;
  } catch (_) {}
  return api("/add", { method: "POST", body: payload });
}

// ── 视频页下载（用户 m35334：「视频下载可以开始了」）──
//
// 这类站点的播放器是 MSE：`<video>` 上是 `blob:`，内容脚本拿不到真地址。所以这里
// 走官方接口自己问一个**能直接下载的单文件地址**：
//
//   1. `/x/web-interface/view?bvid=…` 拿 `cid`（一个 BV 号可能有多 P）
//   2. `/x/player/playurl?…&fnval=1` 拿 `durl[0]` —— `fnval=1` 时给的是
//      已经合好的整段 mp4（`fnval=4048` 那种 dash 是分轨的，得我们自己合并，
//      ADL 只会下一个 URL，合不了）。
//
// 🔴 两个接口都不能在内容脚本里调：响应没有 `Access-Control-Allow-Origin`，
// 页面上下文的 fetch 会被 CORS 挡掉。service worker 有 `host_permissions`，
// 不受页面同源限制，这条路才走得通。
//
// 🔴 拿到的是**带签名和过期时间**的 CDN 地址（`deadline=` 参数），所以要马上
// 交给 ADL，不能缓存起来下次再用。
//
// 🔴 那个 CDN 必须带 `Referer: https://www.bilibili.com/`，实测不带直接 403。
// 浏览器 fetch 改不了 Referer（forbidden header），但 ADL 是 reqwest 发的，
// 我们把 referer 塞进 payload 由它加上去 —— 这也是必须走 ADL 的原因之一。
const SITE_REFERER = "https://www.bilibili.com/";

/** 文件名里去掉 Windows 不认的字符，顺带压掉首尾空白。 */
function safeName(s, fallback) {
  const t = String(s || "")
    .replace(/[\\/:*?"<>|\r\n\t]/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 80);
  return t || fallback;
}

/** 调站点接口（带登录 Cookie，登着才能拿到高码率）。 */
async function siteApi(path) {
  const r = await fetch(`https://api.bilibili.com${path}`, {
    credentials: "include",
    headers: { Accept: "application/json" },
  });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  const j = await r.json();
  if (j.code !== 0) throw new Error(j.message || `code ${j.code}`);
  return j.data;
}

/**
 * 这条 CDN 地址现在能不能用（带 Referer 试 2 字节），返回 HTTP 状态码，0 = 连不上。
 *
 * 🔴 **不能只判"通不通"，要看状态码**：这个站点的一部分节点会忽略 `Range` 直接回
 * 200（整包）。ADL 的分片下载硬要求 206，拿到 200 会直接报「服务器忽略了
 * Range 请求」把整个任务判失败（实测：`cn-gddg-ct-01-12.bilivideo.com` 就
 * 是这样）。所以视频轨必须 206；音频轨由 ffmpeg 整段拉，200 也能用。
 */
async function probeTrack(url) {
  try {
    const r = await fetch(url, {
      headers: { Referer: SITE_REFERER, Range: "bytes=0-1" },
      cache: "no-store",
    });
    return r.status;
  } catch (_) {
    return 0;
  }
}

/**
 * 给站点 CDN 的请求补上 Referer。
 *
 * 🔴 `fetch(url, {headers:{Referer}})` 里的 Referer 是**禁止头**，浏览器会
 * 悄悄丢掉、只发扩展自己的来源，站点 CDN 一律回 403 —— 表现就是
 * 「CDN 节点都连不上（已试 10 个）」（用户 m36974 撞上的正是这个）。
 * 扩展要改 Referer 只有 `declarativeNetRequest` 一条路（`referrer` 选项同理
 * 会被换成扩展来源，且它要求与请求 URL 同源）。
 *
 * 只在 `xmlhttprequest` 上改，不碰 `media`：页面自己的播放器本来就带对了
 * Referer，别去搅它。
 */
const CDN_RULE_ID = 1;
/**
 * 规则挂好了没有。挂一次就够：`updateDynamicRules` 是"先删 id=1 再加 id=1"，
 * 并发跑两个就是自己跟自己抢（后到的删掉先到刚加上的，中间那一下请求没有
 * 规则 → CDN 403）。用户连点几次下载时这里会撞得很惨（用户 m38338 实测
 * 越点越慢），所以成功一次就不再重挂。
 */
let refererRuleReady = false;
async function ensureRefererRule() {
  if (refererRuleReady) return;
  try {
    await chrome.declarativeNetRequest.updateDynamicRules({
      removeRuleIds: [CDN_RULE_ID],
      addRules: [
        {
          id: CDN_RULE_ID,
          priority: 1,
          action: {
            type: "modifyHeaders",
            requestHeaders: [
              { header: "referer", operation: "set", value: SITE_REFERER },
              { header: "origin", operation: "set", value: "https://www.bilibili.com" },
            ],
          },
          condition: {
            requestDomains: ["bilivideo.com", "bilivideo.cn", "mountaintoys.cn"],
            resourceTypes: ["xmlhttprequest"],
          },
        },
      ],
    });
    refererRuleReady = true;
  } catch (e) {
    console.warn("[ADL] 注册 Referer 规则失败（缺 declarativeNetRequest 权限？）", e);
  }
}

/**
 * 从 dash 数组里挑最好的一条。
 *
 * 这个站点把 `dash.video` / `dash.audio` 摊成一个**扁平数组**，同一画质会有
 * 2~3 份不同编码（`avc1.*` / `hev1.*` / `av01.*`）。挑法：
 *
 *   1. `id` 降序 —— 这个数字就是画质序号，越大越清晰
 *      （实测 `120`=4K、`112`=1080P+、`80`=1080P、`64`=720P、`32`=480P、`16`=360P）。
 *   2. 同画质优先 H.264（`avc1`）：兼容性最好，Windows 自带能播；
 *      `hev1`/`hvc1` 次之，`av01`（AV1）最后 —— 老机器软解不动。
 *   3. 再按 `bandwidth` 降序。
 *
 * 未登录时 `dash.video` 里只有 480P/360P，登录了才会有 720P 以上 ——
 * 用户 m36047 的「能拿到最高就拿最高，拿不到就降级」就是靠这个自然达成的，
 * 不需要我们猜。
 */
/**
 * 按"画质优先、编码次之"排好序，取前 `limit` 个候选。
 *
 * 以前只取第 1 个（`pickTrack` 的单条版本），它挂了就得等下一轮全新
 * `playurl` 才有新地址 —— 而每一轮都要一次接口往返，这就是"解析很慢"
 * （用户 m41095）的主要来源。一次拿几个候选并发探，命中率立刻不一样。
 */
function rankTracks(list, limit) {
  if (!Array.isArray(list) || list.length === 0) return [];
  const rank = (c) => {
    const s = String(c || "").toLowerCase();
    if (s.indexOf("avc1") === 0) return 0;
    if (s.indexOf("hev1") === 0 || s.indexOf("hvc1") === 0) return 1;
    if (s.indexOf("av01") === 0) return 2;
    return 3;
  };
  const sorted = list.slice().sort((a, b) => {
    if ((b.id | 0) !== (a.id | 0)) return (b.id | 0) - (a.id | 0);
    const d = rank(a.codecs) - rank(b.codecs);
    if (d !== 0) return d;
    return (b.bandwidth | 0) - (a.bandwidth | 0);
  });
  const out = [];
  const seen = new Set();
  for (const x of sorted) {
    // `baseUrl`（新版）与 `base_url`（老版）都出现过，取到哪个用哪个。
    const url = x.baseUrl || x.base_url;
    if (!url || seen.has(url)) continue;
    seen.add(url);
    out.push({
      url,
      id: x.id | 0,
      codecs: x.codecs || "",
      width: x.width | 0,
      height: x.height | 0,
      bandwidth: x.bandwidth | 0,
    });
    if (out.length >= limit) break;
  }
  return out;
}

/**
 * 并发探一批候选，**第一个满足 `ok(状态码)` 的立刻返回**（不等奖最慢的那个）。
 *
 * 视频轨要 206、音频轨 200 也算，所以判据由调用方给。全都不行返回 null。
 * `probeTrack` 自己吞异常返回 0，这里不会 reject。
 */
function firstReachable(cands, ok) {
  if (!cands.length) return Promise.resolve(null);
  return new Promise((resolve) => {
    let left = cands.length;
    let done = false;
    cands.forEach((c) => {
      probeTrack(c.url).then((st) => {
        if (done) return;
        if (ok(st)) {
          done = true;
          resolve(c);
          return;
        }
        left -= 1;
        if (left === 0) {
          done = true;
          resolve(null);
        }
      });
    });
  });
}

/** BV 号 → { url, audio, out, size, quality }。拿不到就抛错，由调用方报告。 */
async function resolveMediaOnce(bvid) {
  // 先把改 Referer 的规则挂上：下面 `probeTrack()` 是 cors 模式的 fetch，
  // 没有这条规则站点 CDN 见不到 Referer，一律 403。
  await ensureRefererRule();
  const view = await siteApi(`/x/web-interface/view?bvid=${encodeURIComponent(bvid)}`);
  const pages = Array.isArray(view.pages) ? view.pages : [];
  const cid = (pages[0] && pages[0].cid) || view.cid;
  if (!cid) throw new Error("这期视频没有可下载的播放流");
  const part = pages.length > 1 && pages[0].part ? ` ${pages[0].part}` : "";
  const title = safeName(`${view.title}${part}`, bvid);

  // 🔴 为什么不再用 `fnval=1`（单文件 mp4）：
  // 那条路这个站点只给到 **720P**（未登录 480P），而且音视频已经压在一起、
  // 想换画质只能重下整条。用户 m36009 要 1080P，只能走 `fnval=4048` 的
  // dash：视频、音频是两条独立流，ADL 下视频、媒体转换插件用 ffmpeg
  // 把音频接上去（`-c copy`，不重编码，几秒钟的事）。
  //
  // 🔴 这个站点的 CDN 是一组会轮换的子域，**其中一部分根本连不上**
  // （用户 m35514 那边实测：`b-baaa*.edge.mountaintoys.cn:4483` 有的直接
  // fetch failed，`cn-gddg-ct-01-10.bilivideo.com` 回 503，而
  // `cn-gddg-ct-01-12` / `svx61w.edge...` 回 206）。
  // 同一个视频每次 `playurl` 都会给一组新地址，所以这里**循环重取**。
  //
  // 🔴 视频和音频要**各自独立地**找第一个能用的节点，不能要求"同一次
  // playurl 里两路都通"。实测（用户 m36009 的机器，12 次尝试）：
  // 视频经常落在 `b-baaa*.edge.mountaintoys.cn` 这组上（时通时不通），
  // 而音频经常落在 `x5zu89j.*` / `svxm5w.*` 上（基本都通）—— 两边可用
  // 集合几乎不重叠，硬要求同一轮两路都通就是永远配不上对。
  // 反正合并是 ffmpeg 自己的事，两条流来自不同 CDN 完全没关系。
  let lastErr = "";
  let bestV = null;
  let bestA = null;
  for (let i = 0; i < 6; i++) {
    if (bestV && bestA) break;
    const play = await siteApi(
      `/x/player/playurl?bvid=${encodeURIComponent(bvid)}&cid=${cid}` +
        `&qn=127&fnval=4048&fourk=1&platform=pc`
    );
    const dash = play.dash || {};
    if (!Array.isArray(dash.video) || dash.video.length === 0) {
      // 付费/大会员专享、地区限制之类，换多少个 CDN 都没用，直接报。
      throw new Error("这条视频没有给出可下载的分轨地址（可能需要大会员或受地区限制）");
    }
    // 一次拿前几个候选（同画质不同编码 / 同画质不同节点），并发探、谁先通
    // 用谁 —— 而不是"只看第 1 条，挂了等下一轮"。视频轨必须 206（ADL 分片
    // 下载要 Range），音频轨交给 ffmpeg 整段拉，200 也行。
    const vCands = bestV ? [] : rankTracks(dash.video, 4);
    const aCands = bestA ? [] : rankTracks(dash.audio, 3);
    const [v, a] = await Promise.all([
      firstReachable(vCands, (st) => st === 206),
      firstReachable(aCands, (st) => st > 0),
    ]);
    if (!bestV && v) bestV = v;
    if (!bestA && a) bestA = a;
    if (bestV && bestA) break;
    lastErr = `CDN 节点都连不上（已试 ${i + 1} 个）`;
  }
  if (!bestV) throw new Error(lastErr || "拿不到能用的视频地址");
  const q = `${bestV.width}x${bestV.height}`;
  console.log(
    `[ADL] 取流：${q} ${bestV.codecs} id=${bestV.id}` +
      (bestA ? ` + 音频 id=${bestA.id}` : "（无音频轨）")
  );
  return {
    url: bestV.url,
    audio: bestA ? bestA.url : "",
    out: `${title}.mp4`,
    // dash 分轨没有单个总字节数，`size` 留 0（小文件阈值那关自然跳过）。
    size: 0,
    quality: q,
  };
}

/**
 * 同一个视频同一时间只解析一趟。
 *
 * 以前每次点击都从头开一轮「问 playurl + 试 CDN 节点」，连点三次就是三趟
 * 各自独立地跑十来轮，共用一个 SW、互相抢 socket 和 DNR 规则 —— 用户看到
 * 的就是越点越慢（用户 m38338）。这里把同一 bvid 的并发请求并到同一个
 * promise 上：第二、三次点击直接等第一趟的结果。
 */
const mediaInflight = new Map();
function resolveMedia(bvid) {
  const key = String(bvid || "");
  const running = mediaInflight.get(key);
  if (running) return running;
  const p = resolveMediaOnce(bvid).finally(() => {
    // 只清自己那一格：晚到的 finally 不能把后来者的 promise 抹掉。
    if (mediaInflight.get(key) === p) mediaInflight.delete(key);
  });
  mediaInflight.set(key, p);
  return p;
}

//
// 🔴 只接管"用户此刻主动发起"的下载。
//
// 早先这里是"凡是 onCreated 就投递"，结果关掉浏览器再打开（或打开下载历史
// 点「重新下载」）时，Chrome 会把上次没下完的任务自动续传，每续一条都触发
// 一次 onCreated —— 一屏老记录被当成新下载全塞进了 ADL（用户 m24756 报的 bug）。
//
// 🔴 判据里**绝对不能**用 `item.exists`
// （用户 m26901 实测钉死）：新建下载在 `onCreated` 触发的那一刻，目标文件
// 已经被浏览器建出来了，`exists` 直接就是 `true`。曾经第一版拿它当"续传"
// 判据，结果把每一条新下载都判成历史条目全部跳过 —— 用户看到的就是
// 「角标 ON，但浏览器自己下了」（m26734）。
//
// 也不能拿 `bytesReceived > 0` 当主判据：本地/局域网服务器太快，事件送到
// service worker 时可能已经在收数据了。它只能作为"明显不是刚创建"的旁证，
// 而且要配合时间戳一起看。
//
// 唯一可靠的信号是 `startTime`：历史/续传条目的开始时刻一定落在过去，
// 而且一定早于本次浏览器会话启动的时刻。
const FRESH_MS = 3000;

// 只靠 `startTime` 也不够稳：Chrome 续传历史下载时，有时候 `startTime` 会被
// 刷成"现在" —— 于是又被当成新下载（用户 m25107 第二次踩到，一屏
// E_downloadxxxxx 涌进来）。
//
// 所以再加一道"本次浏览器 session"闸：service worker 启动时记一个时刻，
// 只有 `startTime` **晚于**这个时刻的才算"这次开机之后新建的"。浏览器重启后
// 自动续传的老条目，`startTime` 一定落在上一个 session 里，直接拦掉。
//
// 用 `chrome.storage.session`（MV3 内存级，关浏览器就没了），不能用本地存储：
// 那个是持久的，读到的会是"三天前那次开机"的时间，等于这道闸永远不生效。
const SESSION_KEY = "adlSessionBootAt";

async function sessionBootAt() {
  try {
    const got = await chrome.storage.session.get({ [SESSION_KEY]: 0 });
    let at = Number(got[SESSION_KEY]) || 0;
    if (!at) {
      at = nowMs();
      await chrome.storage.session.set({ [SESSION_KEY]: at });
    }
    return at;
  } catch (e) {
    // 老版本 Chrome 没有 storage.session：退回 0，等于只靠上面三条判据。
    console.debug("[ADL] storage.session 不可用", e);
    return 0;
  }
}

function looksResumed(item, bootAt) {
  // 注意：这里**不看** `item.exists`（新下载也是 true，见上面的注释）。
  if (!item.startTime) return false;
  const started = Date.parse(item.startTime);
  if (Number.isNaN(started)) return false;

  // 比本次 session 启动还早 → 上一个 session 留下的历史/续传条目。
  // 留 5 秒余量：worker 被唤醒的时刻可能比事件的 startTime 稍晚一点点。
  if (bootAt && started < bootAt - 5000) return true;

  // 早于几秒前（且当前 session 还没建立基线时）→ 历史条目。
  if (!bootAt && nowMs() - started > FRESH_MS) return true;

  return false;
}

chrome.downloads.onCreated.addListener(async (item) => {
  // 自己用 chrome.downloads.download 兜底发的，不要再接管回来，否则死循环。
  if (item.byExtensionId && item.byExtensionId === chrome.runtime.id) return;
  if (item.state && item.state !== "in_progress") return;

  // 🔴 只处理 http(s)。别的协议（blob: / data:）我们根本没法交给 ADL，也就
  // 绝对不能先去动浏览器那条 —— 掐了以后 `downloads.download` 也重发不出来，
  // 用户会真的丢文件。
  if (!/^https?:/i.test(item.url || "")) return;

  // 🔴🔴 第一件事就是把浏览器这条**暂停**，而且必须在任何 `await` 之前发出
  // （用户 m28550：「接管还是不够快，会出现浏览器下载然后看着那个东西然后给
  // 没了」）。
  //
  // 原来这里一路 `await` 下去：`sessionBootAt()`（storage.session 读）→
  // `getEnabled()`（storage.local 读）→ `getBridge()`（首次/过期是一次
  // 网络往返，ADL 没开时还要轮询 12 秒），最后才 `cancel()`。这几个往返加起来
  // 几十到几百毫秒，局域网/小文件在这个窗口里已经流出去了 —— 用户看到的就是
  // 「浏览器那条在动 → 忽然没了 → ADL 才弹窗」。
  //
  // IDM 的扩展（`E:\ADL\6.43.18_0\background.js`，`onCreated` 处理函数里）
  // 也是这个套路：`browser.downloads.pause(id)` 先按死，等它拿到请求上下文、
  // 决定接管了才 `cancel()`，决定不接管就 `resume()`。暂停是瞬时的、不依赖
  // 任何 IO，所以永远不会让用户看到字节在跳。
  let held = true;
  try {
    chrome.downloads.pause(item.id).catch(() => {});
  } catch (_) {
    held = false;
  }

  // 放弃接管（历史条目 / 开关关着 / 规则留给浏览器）就把这条还回去继续下。
  const release = async () => {
    if (!held) return;
    held = false;
    try {
      await chrome.downloads.resume(item.id);
    } catch (e) {
      console.warn("[ADL] 恢复浏览器下载失败", e);
    }
  };

  const bootAt = await sessionBootAt();
  if (looksResumed(item, bootAt)) {
    console.debug("[ADL] 跳过续传/历史条目", item.url, item.id);
    await release();
    return;
  }
  if (!(await getEnabled())) {
    await release();
    return;
  }

  // 规则上就交给浏览器的（小文件低于 min_mb）根本别碰：这里先问一次 bridge
  // 做判断，比在 deliver 里判完再回滚干净 —— 否则会出现"掐了又重下"。
  // `getBridge()` 有 30 秒缓存，正常情况下只是一次内存读。
  try {
    const hit = await getBridge();
    const cfg = (hit && hit.cfg) || {};
    const minMb = Number(cfg.min_mb) || 0;
    if (minMb > 0 && typeof item.fileSize === "number" && item.fileSize > 0) {
      if (item.fileSize / (1024 * 1024) < minMb) {
        console.debug("[ADL] 小于 min_mb，留给浏览器", item.url, item.fileSize);
        await release();
        return;
      }
    }
  } catch (_) {}

  // 到这里决定接管。**先投递，成功了才 cancel**（用户 m35334 报的 bug）。
  //
  // 🔴 早先是"先 cancel 再投递"，投递失败就 `erase` + 重新 `download()` 一次
  // 还回浏览器。这个兜底在开着「每次询问保存位置」的 Edge 上有灾难性后果：
  // 我们 cancel 掉的那条把浏览器的下载弹窗关掉了，紧接着那次重新 download
  // 又弹出 Windows 的「另存为」对话框；ADL 还没起来时用户看到的就是
  // "浏览器弹窗被强关 → Windows 保存框跳出来 → 卡半天软件才出来"。
  //
  // 现在这条下载从头到尾都是 paused（`held === true`），字节一个都没流出去，
  // 所以投递花多久都不影响正确性；投递成功后我们再 cancel，失败就 resume
  // 还回浏览器 —— **resume 不会弹任何对话框**，用户只会看到下载自己继续了。
  const ok = await deliver(item.url, {
    size: item.fileSize,
    referer: item.referrer,
    out: baseName(item.filename) || undefined,
  });

  if (!ok) {
    // 交不出去（ADL 没开、被规则拦下等）→ 原样还回浏览器继续下。
    // 交接管时我们把下载界面藏了（applyUiOptions），这条要还给用户看，
    // 就得先把界面放出来，否则浏览器在后台默默下完、屏幕上什么都没有。
    try {
      await applyUiOptions(false);
    } catch (_) {}
    await release();
    return;
  }

  // 交给 ADL 了，现在掐掉浏览器这条并清掉它的记录。
  try {
    await chrome.downloads.cancel(item.id);
  } catch (e) {
    console.warn("[ADL] 取消浏览器下载失败（ADL 已经开始下了，这条留着也无害）", e);
  }
  held = false;
  try {
    await chrome.downloads.erase({ id: item.id });
  } catch (e) {
    console.warn("[ADL] 清理浏览器下载记录失败", e);
  }
});

// ── 点图标 = 切换接管开关（用户 m24756：不用打开那个页面）──
chrome.action.onClicked.addListener(async () => {
  const next = !(await getEnabled());
  await setEnabled(next);
  // give the user a hint without a popup: the badge flips, plus a title update.
  console.log("[ADL] 接管已" + (next ? "开启" : "关闭"));
});

// ── 右键菜单：链接 / 页面 / 图标本身 ──
const MENU_LINK = "adl-download-link";
const MENU_PAGE = "adl-download-page";
const MENU_ACTION_DL = "adl-action-download-page";
const MENU_ACTION_OPEN = "adl-action-open";

function createMenus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: MENU_LINK,
      title: "用 ADL 下载这个链接",
      contexts: ["link"],
    });
    chrome.contextMenus.create({
      id: MENU_PAGE,
      title: "用 ADL 下载当前页面的地址",
      contexts: ["page", "selection"],
    });
    // 右键扩展图标：原来弹窗里的那两个动作搬到这里。
    chrome.contextMenus.create({
      id: MENU_ACTION_DL,
      title: "用 ADL 下载当前页",
      contexts: ["action"],
    });
    chrome.contextMenus.create({
      id: MENU_ACTION_OPEN,
      title: "打开 ADL",
      contexts: ["action"],
    });
  });
}

chrome.runtime.onInstalled.addListener(async () => {
  createMenus();
  // 先把本次会话的基线时刻记下来，这样"上一个 session 的历史条目"里
  // 的判断从一开始就是准的，而不是等第一条下载事件到了才懒建基线。
  await sessionBootAt();
  const on = await getEnabled();
  await paintBadge(on);
  await applyUiOptions(on);
});
chrome.runtime.onStartup.addListener(async () => {
  createMenus();
  await sessionBootAt();
  const on = await getEnabled();
  await paintBadge(on);
  await applyUiOptions(on);
});

async function activeTabUrl() {
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    return tab || null;
  } catch (_) {
    return null;
  }
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId === MENU_ACTION_OPEN) {
    await getBridge({ force: true }) || (await launchAdl());
    return;
  }
  let url = null;
  if (info.menuItemId === MENU_LINK) url = info.linkUrl;
  else if (info.menuItemId === MENU_PAGE) url = tab && tab.url;
  else if (info.menuItemId === MENU_ACTION_DL) {
    const t = tab || (await activeTabUrl());
    url = t && t.url;
  }
  if (!url) return;
  const ok = await deliver(url, {
    referer: info.pageUrl || (tab && tab.url),
    out: baseName(url) || undefined,
  });
  if (!ok) {
    // 交给 ADL 失败就退回浏览器自己的下载，别让用户点了没反应。
    try {
      await chrome.downloads.download({ url });
    } catch (e) {
      console.warn("[ADL] 兜底下载也失败", e);
    }
  }
});

// ── 其它页面/诊断来的消息 ──
chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    if (!msg || !msg.type) {
      sendResponse({ ok: false });
      return;
    }
    if (msg.type === "state") {
      const enabled = await getEnabled();
      const hit = await getBridge({ force: true });
      sendResponse({
        ok: true,
        enabled,
        online: !!hit,
        port: hit ? hit.cfg.port : 0,
        api: hit ? hit.cfg.api : 0,
      });
      return;
    }
    if (msg.type === "setEnabled") {
      const v = await setEnabled(msg.enabled);
      sendResponse({ ok: true, enabled: v });
      return;
    }
    // 内容脚本（媒体吸附）问"现在接管开着吗"。
    //
    // 用户 m30744 的媒体吸附是页面内浮动按钮，它不能自己读
    // `chrome.storage.local`（content script 没有 storage 权限），所以每次
    // 要显示按钮前都问这里一句。只回 enabled，不碰网络 —— 这个问答必须够快，
    // 慢一点鼠标划过图片就会闪。
    if (msg.type === "adl-state") {
      sendResponse({ ok: true, enabled: await getEnabled() });
      return;
    }
    // 内容脚本点了「↓ ADL」：把这张图 / 这段视频交给 ADL。
    //
    // `confirm` 沿用桌面端的策略（由 deliver 内部读 cfg 决定），所以这条路
    // 和浏览器原生下载接管完全一致：会弹「新建下载」预填，不会静默开跑。
    if (msg.type === "adl-deliver") {
      const ok = await deliver(msg.url, { referer: msg.referer, out: baseName(msg.url) });
      sendResponse({ ok });
      return;
    }
    // 内容脚本在视频页点了「↓ ADL」。
    //
    // 内容脚本只能看到 `blob:`，真地址得这边去问官方接口（见 resolveMedia 上面
    // 那段注释：接口没有 CORS 头，只有 SW 能调；CDN 又必须带 Referer，浏览器
    // fetch 改不了，所以 Referer 塞给 ADL 由它加上去）。
    if (msg.type === "adl-media") {
      // 先把空窗摆出来，再去解析（用户 m38046：「不能先弹窗再等下载吗？」、
      // m38118：「把全部都改成先弹窗、后解析」）。
      //
      // key 用 bvid：同一期视频连点几下只会落到同一个窗里。
      //
      // 🔴 这里必须 `await openPlaceholder()` 之后再 `sendResponse()`：占位窗
      // 是一次本机 `/add`（几十毫秒），而解析要问十来轮接口和 CDN 节点。把
      // 回话放在占位之后，按钮的「已提交」和窗口出现几乎同时；放在解析之后
      // 就退回到用户抱怨的那个"点了半天没动静"。
      const key = `page:${msg.vid}`;
      const held = await openPlaceholder(key, { referer: SITE_REFERER });
      sendResponse({ ok: true, pending: held });
      const stopAlive = keepAlive();
      try {
        const res = await resolveMedia(msg.vid);
        // 占位窗已开 → 填地址；没开（比如本来就不是 confirm 模式）→ 走普通投递。
        const filled = await fillPlaceholder(key, {
          url: res.url,
          out: res.out,
          referer: SITE_REFERER,
          audio: res.audio,
        });
        if (filled.ok && filled.json && filled.json.ok) return;
        const ok = await deliver(res.url, {
          referer: SITE_REFERER,
          out: res.out,
          size: res.size,
          headers: { Referer: SITE_REFERER },
          audio: res.audio,
        });
        if (!ok) await reportFailure(SITE_REFERER, "没能把视频交给 ADL");
      } catch (e) {
        // 解析失败：占位窗要说清楚为什么没下文，别让它一直转圈。
        const why = e && e.message ? e.message : String(e);
        await fillPlaceholder(key, { note: `没解析出可下载的地址：${why}` });
        await reportFailure(SITE_REFERER, `视频解析：${why}`);
      } finally {
        stopAlive();
      }
      return;
    }
    if (msg.type === "downloadCurrent") {
      const ok = await deliver(msg.url, { referer: msg.referer, out: baseName(msg.url) });
      sendResponse({ ok });
      return;
    }
    if (msg.type === "openAdl") {
      const hit = (await getBridge({ force: true })) || (await launchAdl());
      sendResponse({ ok: !!hit, port: hit ? hit.cfg.port : 0 });
      return;
    }
    sendResponse({ ok: false, error: "unknown type" });
  })();
  return true; // 异步响应
});

// service worker 每次醒来都对一次角标（浏览器重启后角标状态可能丢），
// 顺便把本次会话的基线时刻补上（第一次装好时 onInstalled 才会跑）。
// 下载界面是否隐藏也跟着开关走 —— 否则浏览器重启后 SW 醒来那一刻
// 下载栏又冒出来了。
(async () => {
  const on = await getEnabled();
  paintBadge(on);
  await applyUiOptions(on);
  // 改 Referer 的规则是动态规则，浏览器重启后还在；但扩展重新加载/首次安装
  // 会清掉，所以每次 SW 醒来都补一次（幂等，先删同 id 再添加）。
  await ensureRefererRule();
})();
sessionBootAt();
