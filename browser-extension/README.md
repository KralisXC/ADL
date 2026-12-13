# ADL 下载桥（浏览器扩展）

把浏览器里点到的下载交给本机的 ADL 下载器接管。

**浏览器里只有一个开关。** 端口、Cookie 转发、大小阈值、失败提醒这些全在
ADL 桌面端的「浏览器接管」页里调 —— 这是刻意的分工：扩展管"要不要接管"，
ADL 管"怎么接管"。

## 装上试试

1. 打开 `edge://extensions`（Chrome 是 `chrome://extensions`）
2. 打开「开发人员模式」
3. 「加载解压缩的扩展」→ 选这个 `browser-extension` 目录

上架版直接把 zip 传给商店，不需要第 2、3 步。

## 怎么工作的

```
浏览器发起下载
   ↓  chrome.downloads.onCreated
扩展先按住这条       chrome.downloads.pause    ← 第一条异步动作，不等任何网络
   ↓  然后才做判断
扩展问桌面端要配置   GET  http://127.0.0.1:17800/bridge
   ↓  拿到真实端口 + 策略（Cookie/阈值/失败提醒/是否允许拉起）
扩展投递             POST http://127.0.0.1:<真实端口>/add
   ↓  成功后
取消浏览器的下载      chrome.downloads.cancel + erase
```

**为什么第一步必须是 `pause`**：`onCreated` 里但凡先 `await` 一次 storage 读或
一次 `fetch`，小文件就已经在这段时间里下完了 —— 用户看到的是"进度跳了一下，
然后没了，ADL 才弹窗"。先 `pause` 是瞬时的、不依赖任何 IO，字节一个都流不出去；
判断完如果不接管，`resume` 原样放行。

**接管时还会把浏览器的下载界面藏掉**（`downloads.setUiOptions({enabled:false})`）。
光 `pause` 不够：`onCreated` 是下载面板画好之后才发的通知，不关 UI 的话那个框
仍会闪一下。交接管失败时再放出来重下。

端口发现这块值得说一句：**ADL 永远会在 17800 上应一声**。即使你在桌面端把
端口改成了别的（比如 17841），它也会在 17800 上再绑一个别名监听器，`/bridge`
返回的 `port` 是真实端口。所以扩展不需要你告诉它端口，改端口也不会失联。

### ADL 没开的时候

如果你在扩展里开着接管、但 ADL 没运行：

1. 扩展先 `connectNative("com.kralisxc.adl")` 发一条 `{"cmd":"launch"}`
   —— 这是**原生消息宿主**，ADL 的 exe 自己兼任，不需要浏览器弹任何确认框
2. 宿主把主程序拉起来（带 `--from-browser` → 静默缩到托盘、只开本地接口）
3. 扩展每 500ms 轮询一次 `/bridge`，最多 12 秒，通了就投递
4. 宿主连不上（旧版本、未注册）才退回 `chrome.tabs.create({url:"adl://open"})`

## 版本

- **0.5.4** —— 去掉 Safari 相关的降级分支。Safari 版的扩展（`browser-extension-safari`
  目录、单独的清单、页面层拦文件链接）已整体删除 —— 它拿不到 `downloads`，浏览器
  自己发起的下载收不到通知，效果离「点了就接管」差得远。本扩展现在只面向
  Edge / Chrome / Brave / Vivaldi / Arc 这些 Chromium 系。版本号没往上加，因为
  删掉的全是 Safari 才走的分支，Chromium 上行为与 0.5.3 逐字节相同。
- **0.5.3** —— 登录态取不到的问题：以前按 `api` 的主机名去查 Cookie，只能拿到
  子域自己那份，挂在主域上的登录凭证（`SESSDATA` 等）拿不到，于是登录了还是只给
  480P。现在按 URL 查，并把页面本身的地址也查一遍，按名字去重合并。
- **0.5.2** —— 站点知识搬到插件里：扩展不再自己认站点、调接口、挑画质，只按桌面端
  `/bridge` 下发的「站点表」去认页、插按钮，解析交给插件（`com.kralisxc.site-resolver`）。
  站点改版只要更新插件，扩展和本体都不用动。
- **0.5.1** —— 找得到落在别的端口上的桌面端：`getBridge()` 试完记住的端口和 17800 之后，
  再从 17800 往上扫 20 个。桌面端「退出并重启」时可能因为端口还没空出来而顺延，
  以前扩展只问那两个端口就会误判「没开」，转而去"拉起"一个已经在跑的实例。
- **0.5.0** —— 解析提速：以前每一轮只 `pickTrack()` 取第一条地址、探不通就等下一轮
  重新问 `playurl`，每轮至少三次往返。现在 `rankTracks()` 一次拿前几个候选（同画质
  不同编码 / 不同 CDN 子域），`firstReachable()` 并发探、**第一个满足条件的立刻返回**
  （不等奖最慢的那个），视频轨与音频轨的探测也并行了。轮数上限 10 → 6，绝大多数视频
  第一轮就能定下来。
- **0.4.9** —— 只改名字和注释：内部标识符统一改成中性的（`resolveMedia` / `probeTrack` /
  `pageVideoId` / `SITE_REFERER` / 消息类型 `adl-media` / 占位 key 前缀 `page:`），
  文档里也不再点名具体站点。行为和 0.4.8 完全一致。
- **0.4.8** —— 修「一直点下载、取消，越来越慢最后卡死」：① 同一个视频同一时间
  只解析一趟（`mediaInflight`），第二三次点击直接等第一趟的结果；② Referer 规则
  只挂一次（`refererRuleReady`），不再每次 `updateDynamicRules` 先删后加自己跟
  自己抢；③ `keepAlive` 合并成一个定时器（引用计数），不再每点一次多一个
  interval。视频轨探活改成必须 206（200 的节点 ADL 用不了）。
- **0.4.4** —— 图片 / 视频的悬浮按钮不再"点了没反应还一直闪"：鼠标移到自己那颗
  按钮上时，事件会被 shadow DOM retarget 到宿主，`closest("video, img")` 于是拿到
  null，旧代码当成"离开媒体"去 hide，结果是按钮刚出现就把自己赶走、鼠标回到图片
  又冒出来。现在先用 `composedPath().includes(host)` 把自己摘出去。另外按钮改成
  三态（空闲 / 已发送 / 已提交），点一下立刻变色，不再看不出点没点上；控制条里那
  颗图标放大到 18×18 并让箭头画满 viewBox，与原生图标视觉重量一致。
- **0.4.3** —— 视频站改走 dash 分轨（`fnval=4048`）：视频轨交给 ADL 下载，音频地址随
  任务带给 ADL，下完由媒体转换插件用 ffmpeg 合并。为此加了
  `declarativeNetRequest` 权限 —— **扩展里 `fetch` 设不了 `Referer`**（forbidden
  header），只能用 `modifyHeaders` 给 `bilivideo.com` / `bilivideo.cn` /
  `mountaintoys.cn` 的 XHR 请求补上，否则探活全 403、报「CDN 节点都连不上」。
  另外视频轨和音频轨的可用 CDN 集合几乎不重叠，改成各自独立找第一个可达节点。
- **0.4.1** —— 视频站播放器里插进控制条：按钮挪到 `.bpx-player-control-bottom-right`
  里画中画按钮之前，度量照抄原生按钮（36×22、单色 SVG、透明底），不再浮在视频
  右上角盖住画面；宿主必须是 `display:inline-flex`，否则会在 `display:block` 的
  容器里撑满整行 901px。全屏 / SPA 换视频后重新挂载。
- **0.3.9** —— 视频站会把播放接口解出的 CDN 地址先带 Referer 试 2 字节，
  连不上就重新取一次换台节点。这类站点的 CDN 是一组会轮换的子域，其中一部分
  根本连不上（实测有 `fetch failed`、有 503），不换源的话用户拿到的是一个
  403/超时的地址，ADL 那边探测就失败。
- **0.3.8** —— 视频站视频、历史页筛选、拉起时不再弹「另存为」。
- **0.3.6** —— 页面上的媒体悬浮按钮（`content.js`），大图/大视频右上角浮出「↓ ADL」。

原生宿主注册在 `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.kralisxc.adl`，
清单文件在程序目录的 `data\native-host\` 下，ADL 每次启动自己写一遍。
如果桌面端把「允许浏览器拉起」关掉，扩展不会试这几步。

### 页面上悬停媒体就能下载

`content.js` 会在鼠标停到足够大的 `<img>` / `<video>` 上时，在元素右上角内侧
浮出一个「ADL」按钮，点一下就把它交给 ADL（走和下载接管一样的确认流程）。

- 只在接管开着时出现
- 小于 120px 的元素不吸附（图标、占位图、追踪像素太多了）
- 按钮装在 `attachShadow({mode:"closed"})` 里，不带任何页面样式进去，也不会被页面样式污染

### 视频站（MSE 播放器）

这类站点的播放器是 MSE，`<video src>` 是 `blob:` 地址 —— 页面上根本拿不到真链接，
所以悬停吸附那套对它没用。这里走站点自己的播放接口：

1. `content.js` 从 `location.pathname` 认出视频页并取视频号
   （只看 URL，不看播放器容器 —— 这类站点改版勤，容器 id/class 一直在变，
   URL 形状最稳）
2. 点「ADL」按钮时发一条 `adl-media` 给 background
3. background 调站点接口：先拿 `cid`，再用
   `/x/player/playurl?qn=127&fnval=4048&fourk=1&platform=pc` 拿到 **dash 分轨**
   （视频一条、音频一条，画质取当前账号允许的最高档）
4. 先弹窗、后解析：点按钮时立刻让 ADL 开一个空窗（`defer` 占位包），
   解析完再用 `key`（`page:<vid>`）把地址填进去，用户不用干等十几秒
5. 把视频轨 `url` + 音频轨 `audio` + `Referer` 交给 ADL：视频轨由 ADL 分片下载，
   音频轨由「媒体转换」插件用 ffmpeg 直接拉下来，最后 `-c copy` 合并成 mp4

四个必须知道的点：

- **接口必须在 background 里调**，不能在 `content.js` 里。这类站点的接口
  不返回 CORS 头，内容脚本的 `fetch` 会被页面拦掉；background 有
  `host_permissions`，不受这条限制
- **CDN 必须带 `Referer`**（就是站点的根地址），不带直接 403。
  浏览器 `fetch` 改不了 `Referer`（forbidden header），所以走
  `declarativeNetRequest` 动态规则给对应的 CDN 域名的 `xmlhttprequest` 补上
  （具体域名见 `background.js` 的 `ensureRefererRule`）
- **视频轨必须支持 Range（206）**。CDN 有的节点忽略 `Range` 直接回 200，
  那种节点下到 4 MiB 就会报「服务器忽略了 Range 请求」，所以探测时视频轨
  只认 206（音频轨 ffmpeg 整段拉，200 也行）
- **地址带 `deadline=` 签名会过期**，拿到就得立刻交给 ADL，不能缓存；
  CDN 子域还会轮换，所以最多换 10 轮节点，视频/音频各自取第一个可用的

画质取决于账号：未登录一般到 480P/360P，登录后才给 1080P/1080P+。


## 权限说明（上架要写）

| 权限 | 为什么需要 |
|---|---|
| `downloads` | 拦截浏览器下载（`pause` 按住、`cancel` 取消、失败时 `download` 还回去）、确认交给 ADL 后取消它 |
| `downloads.ui` | 接管开着时把浏览器自己的下载面板/气泡藏掉，别让它闪一下再消失 |
| `cookies` | 有些站点（网盘、论坛附件）必须带登录态才能下。可以在桌面端关掉 |
| `storage` | 只存两样东西：接管开关、上次问到的端口 |
| `contextMenus` | 右键「用 ADL 下载这个链接」 |
| `tabs` | `adl://` 拉起 ADL、读当前页地址 |
| `nativeMessaging` | ADL 没开时直接把它拉起来（不用弹「此站点正在尝试打开…」确认框） |
| `declarativeNetRequest` | 站点 CDN 要求 `Referer`，而 `fetch` 改不了这个禁止头，只能靠动态规则补 |

`host_permissions` 里 `<all_urls>` 是为了在新标签页/任何站点上都能右键投递；
真正会发出去的请求只有两个：`127.0.0.1` 上的 `/bridge` 和 `/add`。
扩展**不保存、不上传**任何页面内容 —— Cookie 只在投递给本机 ADL 时拼一次。

## 安全

- 本地接口只绑 `127.0.0.1`，不监听外部地址
- 改状态的接口要 token（`GET /auto-token` 拿，30 分钟缓存）
- 服务端只认空 Origin 或 `chrome-extension://` / `moz-extension://`
- 只读的 `/ping` `/bridge` 不要 token —— 扩展刚启动、ADL 刚被拉起时
  还不知道 token，那时候正需要这两个接口问地址和配置

## 出问题了看哪儿

接管失败会在 ADL 的「消息中心」里留一条（桌面端「浏览器接管」页可以关掉这个提醒）。
扩展自己的控制台（`edge://extensions` → 该扩展 → 检查视图 → Service Worker）
里有更细的日志。
