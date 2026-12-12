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
  // Safari 根本没有 `downloads` 命名空间（苹果明确不支持），整段跳过。
  if (!chrome.downloads) return;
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
    // Safari 版没申请 nativeMessaging（见 packaging/safari/manifest.safari.json）：
    // 那边根本没有 `connectNative`，直接调会抛 TypeError。进程里拉不起 ADL，
    // 只能靠 `adl://` 协议这条兜底，所以这里立刻认输就行。
    if (!chrome.runtime.connectNative) {
      resolve(false);
      return;
    }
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

// ── 视频页下载：站点知识归插件（用户 m46604）──
//
// 这一整段原本是「本扩展自己问接口、自己挑画质、自己试 CDN 节点」。用户
// m46604 把它改了归属：
//
//   > 「解析视频站下载的我觉得可以变成插件扩展（用户自己安装的），
//   > 就是放到插件中心去，好的话就用，不好的话就不用」
//
// 于是这里只做三件事：问桌面端要站点表、把页面上的视频号报上去、把占位窗
// 和一个「找谁解析」的说明交出去。接口怎么调、画质怎么挑、节点怎么试，全在
// 插件里（plugin.toml 的 [[ui.sites]] + onAction("resolve-media")）。
//
// 好处是站点改版只需发一个插件版本。用户 m46506 抱怨的正是「每个插件更新
// 都得等几天」—— 商店审核要几天，而站点改版不等人；不想用那个插件的人
// 不装就是了，本体和本扩展里不再有任何具体站点的痕迹。

/** 桌面端下发的站点表（来自插件的 [[ui.sites]]）。 */
let siteTable = [];

/** 站点表缓存多久：改插件后最迟这么久生效，不值得为它每次问一遍。 */
const SITES_TTL = 60_000;
let sitesAt = 0;

/**
 * 按主机名找认这个页面的站点。
 *
 * 后缀匹配：插件写 example.com 就能命中 www.example.com 和 m.example.com，
 * 不必让插件作者把子域列全。
 */
function findSite(hostname) {
  const host = String(hostname || "").toLowerCase();
  if (!host) return null;
  for (const s of siteTable) {
    const want = String(s.host || "").toLowerCase();
    if (!want) continue;
    if (host === want || host.endsWith("." + want)) return s;
  }
  return null;
}

/**
 * 从页面路径里抠视频号（正则源码由插件给）。
 *
 * 插件把正则写错了是插件的事 —— 这里 try/catch 兜住，当成「这条页面没认出」，
 * 不能让它把整个内容脚本带崩。
 */
function videoIdOf(site, pathname) {
  if (!site) return null;
  const src = String(site.videoPath || "");
  if (!src) return null;
  try {
    const m = String(pathname || "").match(new RegExp(src));
    return m ? m[1] || m[0] : null;
  } catch (_) {
    return null;
  }
}

/**
 * 问桌面端现在的站点表。
 *
 * 插件市场装/卸、插件开关都会改动它。force 给内容脚本用：用户刚装完插件
 * 就想马上用，不能让他等 60 秒缓存过期。
 */
async function refreshSites(force = false) {
  if (!force && siteTable.length && nowMs() - sitesAt < SITES_TTL) return siteTable;
  const hit = await getBridge();
  if (!hit) return siteTable;
  const list = hit.cfg && Array.isArray(hit.cfg.sites) ? hit.cfg.sites : [];
  siteTable = list.filter((s) => s && s.host && s.plugin && s.id);
  sitesAt = nowMs();
  return siteTable;
}

/**
 * 按站点的 api 那个源取 Cookie（画质取决于登录状态）。
 *
 * 递过去的是**这个站点自己的**登录凭证，跟 ADL 无关：插件拿它去调接口，
 * 未登录一般只给到 480P/360P，登录了才有更高画质（用户 m36009 要 1080P）。
 *
 * 🔴 只按 `api` 的 host 查是拿不到登录态的（用户 m47934 实测：登录了还是 480P）：
 * 登录 Cookie（`SESSDATA` 等）挂在**主域**上（`.bilibili.com`），而 api 是子域
 * `api.bilibili.com` —— `chrome.cookies.getAll({domain})` 的语义是"域名等于它
 * 或是它的子域"，反过来（父域的 Cookie）不会被带出来。
 *
 * 所以按 URL 查、并且把 `referer`（主站页面）也查一遍：`{url}` 会带上所有
 * 对该 URL 生效的 Cookie（含父域那条），两个来源按名字去重合并。
 * api / referer 都没写就跳过 —— 不是每个站点的解析都需要登录。
 */
async function cookiesForSite(site) {
  const api = String((site && site.api) || "").trim();
  const referer = String((site && site.referer) || "").trim();
  const urls = [];
  if (api) urls.push(api);
  if (referer) urls.push(referer);
  if (!urls.length) return "";

  const byName = new Map();
  for (const u of urls) {
    try {
      const list = await chrome.cookies.getAll({ url: u });
      for (const c of list || []) {
        // 同一个名字以先查到的为准（api 优先），后面的只是补漏。
        if (!byName.has(c.name)) byName.set(c.name, c.value);
      }
    } catch (_) {
      /* 这个源查不到就跳过，另一个源还可能有用 */
    }
  }
  if (!byName.size) return "";
  return [...byName].map(([k, v]) => `${k}=${v}`).join("; ");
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

// 🔴 Safari 没有 `downloads` 命名空间（苹果明确表示不支持），整段监听必须包
// 起来 —— 否则 `chrome.downloads.onCreated` 在 Safari 里直接抛 TypeError，
// 把整个后台脚本带崩，连"手动发送"都跟着不能用了。Safari 版只保留下面那些
// 主动投递的路（内容脚本按钮、右键菜单、点图标），不做自动拦截。
if (chrome.downloads) chrome.downloads.onCreated.addListener(async (item) => {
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
    // Safari 没有 `downloads` 命名空间：退不了，只能记一条失败（用户会
    // 在 ADL 的消息中心看到原因，而不是以为按钮坏了）。
    if (!chrome.downloads) {
      await reportFailure(url, "没能交给 ADL，而这个浏览器又不允许扩展自己下载");
      return;
    }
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
      // `safari` 用来告诉内容脚本「这个浏览器没有 downloads 命名空间」——
      // 那边据此决定要不要去拦链接点击（Safari 拦不到浏览器自己的下载，只能
      // 在页面层拦）。Chromium 上为 false，内容脚本就完全不碰点击。
      sendResponse({
        ok: true,
        enabled: await getEnabled(),
        safari: !chrome.downloads,
      });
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
    // 内容脚本问「这个页面有没有插件认」。
    //
    // 站点表在桌面端手里（插件声明的 `[[ui.sites]]`），内容脚本不能直接
    // 跨扩展端口去拿，所以由这里转一手。`force` 用在「用户刚装了插件」那种
    // 场合 —— 他自己点的，值得重新问一次。
    if (msg.type === "adl-sites") {
      const list = await refreshSites(Boolean(msg.force));
      sendResponse({ ok: true, sites: list });
      return;
    }
    // 内容脚本在视频页点了「↓ ADL」。
    //
    // 内容脚本只能看到 `blob:`（MSE 播放器），真地址得有人去问。现在这个
    // 「有人」是**插件**（用户 m46604）：本扩展只把"哪个站点、哪个视频号"
    // 报上去，桌面端去找声明了该站点的插件解析。
    //
    // 🔴 仍然先把空窗摆出来再交出去：解析要调接口、试 CDN 节点，几秒到十几秒
    // （用户 m38046：「不能先弹窗再等下载吗？」、m38118：「把全部都改成先
    // 弹窗、后解析」）。桌面端收到 `resolve` 那包就会先建占位窗，解析完由
    // 它自己用同一个 key 填地址 —— 不经过本扩展，所以 SW 被回收也不影响
    // 收尾（早先那版就在这里断过：`fillPlaceholder` 那句永远没跑）。
    if (msg.type === "adl-media") {
      const site = findSite(msg.host) || (msg.site ? { id: msg.site, host: msg.host } : null);
      if (!site || !msg.vid) {
        sendResponse({ ok: false, error: "没有插件认这个页面" });
        return;
      }
      // `confirm_first` 关掉时没有窗可占，这时候直接说"不支持"更诚实 ——
      // 解析结果只有插件知道，扩展自己下不了这条视频。
      const cfgs = await getBridge();
      if (!cfgs) {
        sendResponse({ ok: false, error: "ADL 没连上" });
        return;
      }
      if ((cfgs.cfg || {}).confirm_first === false) {
        sendResponse({ ok: false, error: "关掉「先弹确认」后，视频页解析用不了（解析结果要经新建下载窗）" });
        return;
      }
      const cookies = await cookiesForSite(site);
      const payload = {
        url: "",
        key: msg.key,
        defer: true,
        confirm: true,
        user_agent: msg.ua || "",
        referer: site.referer || "",
        cookies,
        resolve: {
          plugin: site.plugin || "",
          site: site.id,
          vid: msg.vid,
          cookies,
          referer: site.referer || "",
        },
      };
      const r = await api("/add", { method: "POST", body: payload });
      const ok = !!(r.ok && r.json && r.json.ok);
      if (!ok) {
        const why = (r.json && r.json.error) || `HTTP ${r.status || "?"}`;
        await reportFailure(site.referer || "", `视频页接管：${why}`);
      }
      sendResponse({ ok, pending: ok });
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
  // 站点表趁醒着先拿一份：内容脚本一上来就问，那时候再问要多等一个往返。
  // 拿不到（ADL 没开）不算事，下次内容脚本问的时候再试。
  refreshSites(true).catch(() => {});
})();
sessionBootAt();
