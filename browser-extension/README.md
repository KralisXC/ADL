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

原生宿主注册在 `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.kralisxc.adl`，
清单文件在程序目录的 `data\native-host\` 下，ADL 每次启动自己写一遍。
如果桌面端把「允许浏览器拉起」关掉，扩展不会试这几步。

### 页面上悬停媒体就能下载

`content.js` 会在鼠标停到足够大的 `<img>` / `<video>` 上时，在元素右上角内侧
浮出一个「ADL」按钮，点一下就把它交给 ADL（走和下载接管一样的确认流程）。

- 只在接管开着时出现
- 小于 120px 的元素不吸附（图标、占位图、追踪像素太多了）
- 按钮装在 `attachShadow({mode:"closed"})` 里，不带任何页面样式进去，也不会被页面样式污染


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
