// 本地媒体转换 —— 下载完就地无损封装，不重编码。
//
// 能力来源（都由 manifest 声明、且只在 trusted 模式下放行）：
//   adl.pluginDir()  插件自己的安装目录，ffmpeg 就放在 <pluginDir>/bin/
//   adl.fs.exists()  查输出文件是否重名
//   adl.exec()       调 ffmpeg
//   adl.notify()     结果回执
//
// 设计取舍：只做 `-c copy`。重编码要几分钟、还会掉画质，用户点一下
// "转 MP4"期望的是"改个容器立刻能用"，不是"等一小时重新编码"。
// 容器不兼容（比如 mkv 里的 opus 塞不进 mp4）时 ffmpeg 会报
// `Could not find tag for codec`，这时候如实告诉用户"得重编码才有救"，
// 而不是偷偷降质。

const FFMPEG = "bin/ffmpeg.exe";
const FFMPEG_UNIX = "bin/ffmpeg";
const FFPROBE = "bin/ffprobe.exe";
const FFPROBE_UNIX = "bin/ffprobe";

// 本次运行里已经转过的 `输入 -> 输出`。
//
// 为什么必须有它（用户 m34152）：一边开着「下载完成后自动转」、一边又在任务
// 上手点「转 MP4」，同一个 m3u8 就会被转两遍，磁盘上多出一个
// `index-1796151658431.mp4`（`pickOutput` 遇到重名就加时间戳，绝不覆盖）。
// 两个 mp4 内容一样、都能播，但用户看到的是"莫名其妙多了一个文件"。
//
// 记在模块级变量里而不是看文件在不在：用户可能就是想重转（上次转坏了），
// 那种情况应该允许；而"同一次运行里同一份输入转两遍"永远没有意义。
// 插件 context 和进程同生命周期，重启 ADL 就清空，正好。
const DONE = {};

function sidecar(name) {
  const dir = adl.pluginDir();
  if (!dir) return "";
  const win = dir + "/" + name;
  if (adl.fs.exists(win)) return win;
  return "";
}

function ffmpegPath() {
  return sidecar(FFMPEG) || sidecar(FFMPEG_UNIX);
}

function ffprobePath() {
  return sidecar(FFPROBE) || sidecar(FFPROBE_UNIX);
}

// 拆出目录、主名、扩展名。路径可能是 `/` 也可能是 `\`。
function splitPath(p) {
  const sep = p.lastIndexOf("/") >= 0 ? "/" : "\\";
  const slash = p.lastIndexOf(sep);
  const dir = slash >= 0 ? p.slice(0, slash) : "";
  const file = slash >= 0 ? p.slice(slash + 1) : p;
  const dot = file.lastIndexOf(".");
  const stem = dot > 0 ? file.slice(0, dot) : file;
  const ext = dot > 0 ? file.slice(dot + 1) : "";
  return { dir, stem, ext, sep };
}

// 重名就加时间戳，绝不覆盖用户已有的文件。
function pickOutput(p, newExt) {
  const s = splitPath(p);
  const base = s.dir ? s.dir + s.sep + s.stem : s.stem;
  let out = base + "." + newExt;
  if (!adl.fs.exists(out)) return out;
  const stamp = Date.now();
  out = base + "-" + stamp + "." + newExt;
  return out;
}

const VIDEO_EXT = ["mp4", "mkv", "mov", "avi", "webm", "flv", "ts", "m4v", "wmv", "mpg", "mpeg"];
const AUDIO_EXT = ["m4a", "mp3", "aac", "flac", "wav", "ogg", "opus", "wma", "mka"];
// HLS 播放列表单独一类：它不是"一个能直接 copy 的文件"，
// 而是一张清单，得让 ffmpeg 自己按清单去把分片拉下来再拼。
const HLS_EXT = ["m3u8"];

function classify(ext) {
  const e = (ext || "").toLowerCase();
  if (HLS_EXT.indexOf(e) >= 0) return "hls";
  if (VIDEO_EXT.indexOf(e) >= 0) return "video";
  if (AUDIO_EXT.indexOf(e) >= 0) return "audio";
  return "unknown";
}

// 把 ffmpeg 的失败翻成人话。原文太长，用户看不懂 `Conversion failed!`。
function describeFailure(res, out) {
  if (res.timedOut) {
    return "ffmpeg 超时被中止（文件可能过大）。";
  }
  const err = (res.stderr || "") + (res.stdout || "");
  if (/Could not find tag for codec/i.test(err)) {
    return "这个文件的音视频编码塞不进目标容器，无损转换不可行；需要重编码才有救。";
  }
  if (/Invalid data found when processing input/i.test(err)) {
    return "ffmpeg 读不出这个文件，可能下载不完整或格式本身有问题。";
  }
  if (/Permission denied|Access is denied/i.test(err)) {
    return "没有权限写目标目录：" + out;
  }
  const lines = err.split(/\r?\n/).filter((l) => l.trim().length > 0);
  const tail = lines.length ? lines[lines.length - 1].trim() : "";
  return "ffmpeg 退出码 " + res.code + (tail ? "：" + tail : "") ;
}

// ffmpeg 拉 HLS 需要的协议白名单。
// 少了这一段，ffmpeg 会直接报 `Protocol 'http' not on whitelist 'file,crypto'!`
// 或者 `Error when loading first segment`（本地 playlist 引相对路径的分片时
// 还会因为 `file` 不在白名单里而打不开）。
const HLS_INPUT_ARGS = [
  "-f", "hls",
  "-protocol_whitelist", "file,http,https,tcp,tls,crypto",
];

// 从 URL 里抠出文件名主干，用来给 m3u8 的输出起名。
// `https://a/b/c/index.m3u8?token=1` → `index`
function stemFromUrl(u) {
  if (!u) return "hls";
  let path = String(u).split("?")[0].split("#")[0];
  const slash = path.lastIndexOf("/");
  let file = slash >= 0 ? path.slice(slash + 1) : path;
  try {
    file = decodeURIComponent(file);
  } catch (_) {}
  const dot = file.lastIndexOf(".");
  const stem = dot > 0 ? file.slice(0, dot) : file;
  return stem || "hls";
}

// 问 ffprobe 这段媒体有多长（毫秒）。拿不到就返回 0。
//
// 为什么值得多起一个进程：宿主算进度要用 `out_time_us / 总时长`，ffmpeg 的
// `-progress` 只给"处理到第几微秒"，不给总长。拿不到时长时宿主会退化成
// "已处理 0:12"这种不确定态显示，也不算白跑。
function probeDurationMs(input, cls) {
  const fp = ffprobePath();
  if (!fp) return 0;
  const args = [
    "-v", "error",
    "-show_entries", "format=duration",
    "-of", "default=noprint_wrappers=1:nokey=1",
  ];
  if (cls === "hls") args.push.apply(args, HLS_INPUT_ARGS);
  args.push(input);
  const r = adl.exec({ program: fp, args: args, timeoutMs: 20000 });
  if (!r || !r.ok || r.code !== 0) return 0;
  const v = parseFloat(String(r.stdout || "").trim());
  if (!isFinite(v) || v <= 0) return 0;
  return Math.round(v * 1000);
}

// 给 HLS 的输出起名。
//
// 优先用任务自己的文件名（用户建任务时填的 `out`，payload 里的 `name`），
// 因为 m3u8 的 URL 末段往往就叫 `index.m3u8` —— 一个目录里下两个不同的
// HLS 流时两个都想叫 `index.mp4`（用户 m34428 觉得这名字不对）。
// 任务名也没有（比如直接从 `⋯` 菜单点的）才退回 URL 末段。
function outputStem(input, shownName) {
  if (shownName) {
    const s = splitPath(shownName);
    if (s.stem) return s.stem;
  }
  return stemFromUrl(input) || "hls";
}

// 两个路径是不是同一个文件（大小写、正反斜杠都不敏感）。
function samePath(a, b) {
  const norm = (p) => String(p || "").replace(/\\/g, "/").toLowerCase();
  return norm(a) === norm(b);
}

function convert(kind, input, outDir, shownName, ownPath) {
  const ff = ffmpegPath();
  if (!ff) {
    return {
      ok: false,
      message: "插件目录里找不到 ffmpeg。请把 ffmpeg 放到插件目录下的 bin/ 里。",
    };
  }

  const s = splitPath(input);
  const cls = classify(s.ext);
  let args;
  let newExt;
  let out;

  if (kind === "to-mp4") {
    if (cls === "audio") {
      // 纯音频塞 mp4 没意义，改用 m4a 封装。
      newExt = "m4a";
      args = ["-y", "-i", input, "-vn", "-c:a", "copy", "-movflags", "+faststart"];
    } else if (cls === "hls") {
      // HLS 没有"一个输入文件"可 copy —— 让 ffmpeg 直接去拉清单，
      // 它会把分片按顺序拼成一条流再封装，全程仍是 `-c copy`（不重编码）。
      newExt = "mp4";
      args = ["-y"]
        .concat(HLS_INPUT_ARGS)
        .concat(["-i", input, "-c", "copy", "-bsf:a", "aac_adtstoasc", "-movflags", "+faststart"]);
    } else {
      newExt = "mp4";
      args = ["-y", "-i", input, "-c", "copy", "-movflags", "+faststart"];
    }
  } else if (kind === "extract-audio") {
    if (cls === "unknown" || cls === "hls") {
      return { ok: false, message: "认不出这个文件的类型，不敢乱猜音轨在哪。" };
    }
    newExt = "m4a";
    args = ["-y", "-i", input, "-vn", "-c:a", "copy"];
  } else {
    return { ok: false, message: "未知动作：" + kind };
  }

  if (cls === "hls") {
    // m3u8 本身不是本地文件，输出只能落在下载目录里，用任务名/URL 起名。
    const dir = outDir || s.dir || ".";
    const sep = dir.indexOf("\\") >= 0 ? "\\" : "/";
    const base = dir + sep + outputStem(input, shownName);
    const plain = base + "." + newExt;
    // 已经转出过同名文件、而且就是同一次运行里转的 → 直接告诉他好了，
    // 别再加个时间戳造第二份（用户 m34152 看到的两份 mp4 就是这么来的）。
    if (DONE[input + " -> " + plain] && adl.fs.exists(plain)) {
      return { ok: true, message: "已经转好了，没有重复转换：" + plain };
    }
    out = plain;
    if (adl.fs.exists(out)) {
      // 文件在、而且**就是这个任务自己下下来的那份清单**（用户把 m3u8 的
      // 文件名起成了 `.mp4` 这种）→ 覆盖它是安全的，它本来就是几行文本
      // （用户 m34428 抱怨的"3 个文件"就是这么来的）。
      const own = ownPath || "";
      if (own && samePath(own, out)) {
        // 覆盖，名字保持干净
      } else {
        // 别人的东西（之前转过 / 手动放了个同名的）：加时间戳，绝不覆盖。
        out = base + "-" + Date.now() + "." + newExt;
      }
    }
  } else {
    out = pickOutput(input, newExt);
  }

  // 进度输出：`-progress pipe:1` 让 ffmpeg 按行把 `out_time_us=` 写到
  // stdout，宿主据此换算百分比；`-nostats` 关掉它默认往 stderr 打的
  // 同一份统计（两份都开会互相拖慢），`-loglevel error` 压掉常规日志 ——
  // 不压的话 stdout 被日志淹没，进度行反而读不及时。
  args = args.concat(["-progress", "pipe:1", "-nostats", "-loglevel", "error"]);
  args.push(out);

  // 总时长只用来算进度，拿不到照转（ffmpeg 自己会读）。
  const totalMs = probeDurationMs(input, cls);
  const verb0 = kind === "to-mp4" ? "转封装" : "提取音轨";
  const res = adl.exec({
    program: ff,
    args: args,
    timeoutMs: 1800000,
    progress: { title: verb0 + "：" + (outputStem(input, shownName) || input), totalMs: totalMs },
  });
  if (!res || !res.ok) {
    return { ok: false, message: "ffmpeg 起不来：" + ((res && res.error) || "未知错误") };
  }
  if (res.code !== 0) {
    return { ok: false, message: describeFailure(res, out) };
  }
  if (!adl.fs.exists(out)) {
    return { ok: false, message: "ffmpeg 报成功，但没找到输出文件。" };
  }
  DONE[input + " -> " + out] = true;

  const verb = kind === "to-mp4" ? "转封装完成" : "音轨已抽出";
  // 不再自己 `adl.notify` —— 宿主拿到 `onAction` 的结果后会统一发一条
  // 「插件名 · 任务名 / 结果」，两条并列就是重复（用户 m34590 说的）。
  return { ok: true, message: verb + "：" + out };
}

adl.onAction((c) => {
  const payload = c.payload || {};
  const action = c.action || "";
  const input = payload.path || "";
  const url = payload.url || "";
  const outDir = payload.dir || "";
  // 任务自己的文件名（用户建任务时填的 `out`，没填时是 URL 末段）。
  // HLS 的输出优先用它，否则两个 m3u8 流会同时想叫 `index.mp4`。
  const shownName = payload.name || "";
  // 任务落盘的那份文件（`.m3u8` 的本地副本）。HLS 输出的目标名正好撞上它时，
  // 说明用户把任务名起成了 `.mp4` —— 那份只是几行文本，可以直接覆盖，
  // 不必加时间戳造出第三个文件（用户 m34428）。
  const ownPath = payload.path || "";

  // m3u8 走单独一条路：ADL 下到的只是一个几百字节的文本清单，
  // 真正的分片在服务器上。让 ffmpeg 拿着 URL 自己去拉，
  // 输出落在任务自己的下载目录里。
  if (/\.m3u8(\?|#|$)/i.test(url)) {
    return convert(action, url, outDir, shownName, ownPath);
  }

  if (!input) {
    return { ok: false, message: "这个任务还没有落盘文件。" };
  }
  if (!adl.fs.exists(input)) {
    return { ok: false, message: "文件已经不在原来的位置了：" + input };
  }
  return convert(action, input, outDir, shownName, ownPath);
});
