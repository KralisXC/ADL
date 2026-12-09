// 视频站解析 —— 把"这是哪个视频"变成"真正能下的地址"。
//
// 用户 m46604：
//   「解析 bilibili 下载的我觉得可以变成插件扩展（用户自己安装的），就是放到
//    插件中心去，好的话就用，不好的话就不用」
//
// 所以这个文件接管了原先散在浏览器扩展里的那一整段站点知识：问播放接口、挑
// 画质、试 CDN 节点。好处是站点改版只需发一个新版本插件 —— 本体和扩展都不用
// 动；不想用的人不装就是了。
//
// ## 数据流
//
//   扩展认出页面 → 上报 {site, vid, cookies, referer}
//        → 本插件 adl.onAction("resolve-media")
//        → 返回 {ok, url, audio, out, quality}
//        → ADL 拿 url 建任务，拿 audio 交给媒体转换插件合并
//
// ## 能力
//
//   只用 `adl.httpGet`（manifest 的 `net = true`）。它在插件自己的线程里同步
//   阻塞，所以别在这里拉大文件 —— 宿主硬上限 8 MiB，而我们只取接口的几百 KB
//   JSON，探节点也只读 2 字节。

const MAX_TRIES = 10;

// 画质 id 越大越清晰：120=4K、112=1080P+、80=1080P、64=720P、32=480P、16=360P。
// 登录状态决定上限，未登录通常只到 480P/360P —— 拿不到就往下退，绝不报错
// （用户 m36047：「能拿到最高就拿最高，拿不到就降级」）。
const CODEC_RANK = { avc1: 0, hev1: 1, hvc1: 1, av01: 2 };

function codecRank(codecs) {
  const s = String(codecs || "").toLowerCase();
  for (const k in CODEC_RANK) {
    if (s.indexOf(k) === 0) return CODEC_RANK[k];
  }
  return 3;
}

/** 调一个 JSON 接口。带 Referer 和 UA，站点会拒掉裸请求。 */
function api(url, referer, ua, cookies) {
  const headers = {
    Referer: referer,
    "User-Agent": ua,
    Accept: "application/json, text/plain, */*",
  };
  if (cookies) headers.Cookie = cookies;
  const r = adl.httpGet(url, { headers, timeoutMs: 15000, maxBytes: 4 * 1024 * 1024 });
  if (!r || !r.ok) {
    throw new Error("接口没调通：" + ((r && r.error) || "未知错误"));
  }
  if (r.status !== 200) {
    throw new Error("接口返回 HTTP " + r.status);
  }
  let j;
  try {
    j = JSON.parse(r.body);
  } catch (e) {
    throw new Error("接口返回的不是 JSON");
  }
  if (j && j.code !== undefined && j.code !== 0) {
    throw new Error("接口拒绝了：" + (j.message || ("code " + j.code)));
  }
  return j.data || {};
}

/**
 * 从一列分轨里挑最好的一条。
 *
 * 站点把同一画质重复给两三份（不同 codec），所以规则要三层：
 *   ① `id` 降序（画质优先）
 *   ② 同画质按 codec 偏好：H.264 兼容性最好，Windows 自带能播；
 *      AV1 最省带宽但老机器放不动，排最后
 *   ③ 再按带宽降序
 */
function pickTrack(list) {
  if (!Array.isArray(list) || list.length === 0) return null;
  const rows = list
    .map((x) => ({
      url: x.baseUrl || x.base_url || "",
      id: Number(x.id) || 0,
      codecs: x.codecs || "",
      width: Number(x.width) || 0,
      height: Number(x.height) || 0,
      bandwidth: Number(x.bandwidth) || 0,
    }))
    .filter((x) => x.url);
  if (rows.length === 0) return null;
  rows.sort(
    (a, b) =>
      b.id - a.id ||
      codecRank(a.codecs) - codecRank(b.codecs) ||
      b.bandwidth - a.bandwidth
  );
  return rows[0];
}

/** 只问一次"这段能不能给"，返回状态码（0 = 连不上）。 */
function probeAt(url, referer, ua, start) {
  const r = adl.httpGet(url, {
    headers: {
      Referer: referer,
      "User-Agent": ua,
      Range: "bytes=" + start + "-" + (start + 1),
    },
    timeoutMs: 8000,
    maxBytes: 2,
  });
  if (!r || !r.ok) return 0;
  return Number(r.status) || 0;
}

/**
 * 这条地址是不是真能分段下载，返回 HTTP 状态码（0 = 连不上）。
 *
 * 为什么不能只从 0 读两字节：有些 CDN 节点对 `bytes=0-1` 老实回 206，对中段
 * 偏移却回 200 整包。探针从 0 读会把它们判成可用，真下起来第二个连接就报
 * 「服务器忽略了 Range 请求（期望从 2097152 开始，返回 200）」—— 实测确实
 * 踩到过（`cn-j-snt-ct-01-07` 这种）。
 *
 * 所以从两个偏移各问一次：1 MiB 和 8 MiB。都不越界的文件（小文件）只问
 * 1 MiB，服务器回 206 就够。视频轨必须两个都是 206；音频交给 ffmpeg 整段
 * 拉，200 也能用，所以调用方对音频放宽成 > 0。
 */
function probeTrack(url, referer, ua) {
  const first = probeAt(url, referer, ua, 1048576);
  if (first !== 206) return first;
  const second = probeAt(url, referer, ua, 8388608);
  // 文件比 8 MiB 小时服务器会回 416（范围越界），那不算失败。
  if (second === 416) return 206;
  return second;
}

/** 文件名里不能出现的字符换掉，别把下载目录弄脏。 */
function safeName(s) {
  return String(s || "")
    .replace(/[\\/:*?"<>|]/g, "_")
    .replace(/[\r\n\t]+/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 120);
}

/**
 * 主流程：视频号 → cid → 分轨 → 可用节点。
 *
 * 为什么是循环：同一个视频连续取播放地址，站点会轮换 CDN 子域，其中相当一部分
 * 根本连不上或者不认 Range。视频轨和音频轨的可用集合还几乎不重叠 —— 硬要求
 * "同一次返回里两路都通"会永远配不上（实测 12 轮全失败），所以两路各自独立地
 * 找第一个能用的节点。
 */
function resolve(p) {
  const vid = String(p.vid || "").trim();
  if (!vid) throw new Error("没拿到视频号");
  const referer = String(p.referer || "https://www.bilibili.com/");
  const ua =
    String(p.userAgent || "") ||
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
  const cookies = String(p.cookies || "");
  const apiBase = "https://api.bilibili.com";

  // ① 先问这个视频有几个分 P、cid 是什么，顺便拿标题当默认文件名。
  const view = api(
    apiBase + "/x/web-interface/view?bvid=" + encodeURIComponent(vid),
    referer,
    ua,
    cookies
  );
  let cid = Number(view.cid) || 0;
  if (!cid && Array.isArray(view.pages) && view.pages.length > 0) {
    cid = Number(view.pages[0].cid) || 0;
  }
  if (!cid) throw new Error("这个视频没有拿到分 P 编号（可能已下架或需要登录）");
  const title = safeName(view.title || vid);

  // ② 反复取播放地址，直到两路都挑出能用的节点。
  let bestVideo = null;
  let bestAudio = null;
  let lastErr = "";
  for (let i = 0; i < MAX_TRIES; i++) {
    if (bestVideo && bestAudio) break;
    const play = api(
      apiBase +
        "/x/player/playurl?bvid=" +
        encodeURIComponent(vid) +
        "&cid=" +
        cid +
        // 4048 = dash（音视频分开）；加了它才会给多画质。
        "&qn=127&fnval=4048&fourk=1&platform=pc",
      referer,
      ua,
      cookies
    );
    const dash = play.dash || {};
    if (!bestVideo && Array.isArray(dash.video) && dash.video.length > 0) {
      const v = pickTrack(dash.video);
      if (v && probeTrack(v.url, referer, ua) === 206) bestVideo = v;
    }
    if (!bestAudio && Array.isArray(dash.audio) && dash.audio.length > 0) {
      const a = pickTrack(dash.audio);
      if (a && probeTrack(a.url, referer, ua) > 0) bestAudio = a;
    }
    if (bestVideo && bestAudio) break;
    // 一条分轨都没有：换 CDN 也没用，是权限/地区/付费的问题。
    if (!Array.isArray(dash.video) || dash.video.length === 0) {
      throw new Error("这个视频没有给出可下载的分轨地址（可能需要登录或受地区限制）");
    }
    lastErr = "CDN 节点都连不上（已试 " + (i + 1) + " 个）";
  }
  if (!bestVideo) throw new Error(lastErr || "拿不到能用的视频地址");

  return {
    ok: true,
    url: bestVideo.url,
    audio: bestAudio ? bestAudio.url : "",
    out: title + ".mp4",
    quality: bestVideo.width + "x" + bestVideo.height,
    referer,
  };
}

adl.onAction((c) => {
  const payload = c.payload || {};
  const action = c.action || "";
  // `point = "onAction"` 是所有动作共用的入口，先认自己接不接这一单。
  if (action && action !== "resolve-media") return { ok: false, message: "不认识这个动作：" + action };
  try {
    return resolve(payload);
  } catch (e) {
    return { ok: false, error: String((e && e.message) || e) };
  }
});
