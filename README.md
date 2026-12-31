# LanDrop — 局域网免登录剪贴板同步与文件快传工具

同局域网多台电脑互传文字、剪贴板、文件，不用 U 盘、不用注册登录、不用装客户端。
运行 `landrop.exe`（或**无黑窗版 `landropw.exe`**）会**自动打开一个 QQ 风格的桌面聊天窗口**（独立应用窗口、无地址栏），其它电脑用浏览器打开 `http://<这台电脑IP>:18080` 即可互传。

- **单文件、零依赖**：`landrop.exe` / `landropw.exe` 均约 670 KB，纯 Rust `std` + Win32 FFI 实现，无需安装运行时、无需联网。
- **两种启动方式**：`landrop.exe` 带控制台窗口（看启动信息、PIN、Ctrl+C 停止）；`landropw.exe` 为无控制台版本，双击直接弹聊天窗口，不再有黑窗。
- **像 QQ 一样聊天**：左侧会话列表（群聊 + 每台设备私聊），右侧气泡消息、文件卡片、上传进度，支持拖拽文件、一键下载/删除、未读角标。
- **三种传输方式**：复制即同步（剪贴板）、发文字（最快）、拖拽传文件（流式 + SHA-256 校验）。
- **去中心化**：每台机器既是服务端也是客户端，没有中心服务器，不经过外网。

### 界面预览

| 群聊（广播 + 文件） | 私聊与文件发送 |
| :---: | :---: |
| ![群聊界面](docs/screenshots/01-群聊界面.png) | ![私聊与文件发送](docs/screenshots/02-私聊与文件发送.png) |
| **上传进度** | **配对 PIN 弹窗** |
| ![上传进度](docs/screenshots/04-上传进度.png) | ![PIN 配对弹窗](docs/screenshots/03-PIN配对弹窗.png) |
| **私聊文件隔离（群聊只显示群文件）** | **私聊只显示私聊消息与私聊文件** |
| ![群聊仅群文件](docs/screenshots/05-群聊仅群文件.png) | ![私聊仅私聊文件](docs/screenshots/06-私聊仅私聊文件.png) |

---

## 1. 快速开始

### 1.1 在一台电脑上启动

```bat
landrop.exe      :: 带控制台窗口（可看 PIN、Ctrl+C 停止）
landropw.exe     :: 无黑窗版本：双击即弹聊天窗口，在窗口里退出
```

两个可执行文件功能完全一致、参数互通，区别只在**是否显示命令窗口**（见 §1.2）。运行后：

1. 控制台（`landrop.exe`）打印本机与局域网访问地址（例如 `http://192.168.1.20:18080`）；
2. 自动弹出一个独立桌面窗口（Edge/Chrome 的 `--app` 应用模式，窗口标题 `LanDrop · 你的设备名`，任务栏有独立图标、没有地址栏）；
3. 首次启动 Windows 防火墙会弹窗，请勾选「专用网络」并允许（UDP 自动发现 + TCP 网页/传输）。

典型输出：

```text
============================================================
  LanDrop v0.1.1 - 局域网免登录快传
============================================================
  设备名称   : OFFICE-PC-01
  设备 ID    : node_1a2b3c...
  本机访问   : http://127.0.0.1:18080
  局域网访问 : http://192.168.1.20:18080
  群组口令   : default
  安全模式   : open（同局域网免登录直连）
  剪贴板同步 : 开启（本机复制后自动推送到在线设备）
  自动发现   : UDP 广播已启用
  接收目录   : downloads
  数据目录   : data
------------------------------------------------------------
  已自动打开桌面聊天窗口（QQ 风格界面）；也可用浏览器打开上面的地址。
  同局域网其它设备无需安装，浏览器打开 http://<本机IP>:端口 即可互传。
  按 Ctrl+C 停止服务；界面左上角「退出」按钮同样可停止并退出程序。
============================================================
```

> 不想自动弹窗（例如在服务器 / 脚本里运行）加 `--no-window`，只用浏览器访问即可。
> 未安装 Edge / Chrome 时自动回退到系统默认浏览器打开；也可用环境变量 `LANDROP_BROWSER` 指定浏览器可执行文件。

### 1.2 关于命令窗口：必须要有吗？

**不是必须的，取决于用哪个可执行文件：**

| 文件 | 子系统 | 双击后的表现 | 停止方式 | 适合谁 |
| :--- | :--- | :--- | :--- | :--- |
| `landrop.exe` | 控制台（Console） | 先出现一个黑色命令窗口，再弹出聊天窗口；黑窗里有设备名、局域网地址、PIN、免输链接等启动信息 | 黑窗里 `Ctrl+C`，或点聊天窗口里的「退出」按钮 | 首次配置、`paired` 模式查 PIN、排障 |
| `landropw.exe` | Windows GUI | **不出现黑窗**，直接弹出聊天窗口；若已有实例在运行会自动复用并重新打开窗口；被其它程序占用端口时才用系统消息框提示 | 聊天窗口左上角**电源图标「退出程序」**（或任务管理器结束进程） | 日常使用、给同事拷贝 |

说明：

- **重复双击不会报错**：如果本机已经有一个 LanDrop 在运行（例如只是关掉了聊天窗口），再次双击 `landrop.exe` / `landropw.exe` 会直接复用已有服务并重新弹出聊天窗口，不再提示「端口被占用」；只有端口被其它程序占用时才会提示失败；
- 聊天窗口本身由系统 Edge / Chrome 的 `--app` 模式承载，与是否使用无黑窗版本无关；
- 退出按钮通过 `POST /api/shutdown` 停止本机服务，**只接受本机回环地址请求**，同网段的其它设备调用会得到 `403`，不会被远程关机；
- 无黑窗版本看不到控制台里的 PIN：在 `paired` 模式下，本机窗口首次打开时输入一次 PIN 即可（之后记住），其它设备照常输入 PIN 或使用免输链接；
- 如果既想无黑窗、又想保留启动日志，目前可先用 `landrop.exe` 启动确认无误后再换 `landropw.exe`。

### 1.3 在其它电脑上启动

把 `landrop.exe` 拷到对方电脑（U 盘拷一次即可），运行并指定名称：

```bat
landrop.exe --name "设计部-小张"
```

同网段内两台机器会通过 UDP 广播（`18081`）在 3 秒内自动互相发现，会话列表里出现对方后：

- **本机 `Ctrl+C`** → 对方剪贴板自动变为同样内容，直接 `Ctrl+V`；
- **在窗口里打字回车** → 对方窗口实时弹出，点气泡即可复制文字；
- **点「文件」或把文件拖进窗口** → 显示进度条，对方立刻收到文件卡片，点「下载」保存到本机接收目录。

### 1.4 不装程序的设备（手机 / 临时电脑）

直接用浏览器打开 `http://<主机IP>:18080`，看到的是同一套工作台：

- 可以发文字、收发文件、切换会话；
- 不能参与「复制即同步」（浏览器无法监听系统剪贴板），但可点左下角「推送」由主机把剪贴板内容发出来。

---

## 2. 桌面聊天窗口怎么用

窗口为 QQ 风格双栏布局，常用操作都在一屏内：

| 区域 | 功能 |
| :--- | :--- |
| 左上角 | 本机头像、设备名、**局域网访问地址**（点击复制给同事）、实时连接状态（`已连接` / `连接中` / `已断开`） |
| 会话列表 | 第一项「局域网群聊」= 广播给所有在线设备；下面是自动发现的每台设备（在线绿点 / 离线灰点、最近一条消息预览、未读数） |
| `+` 按钮 | 手动添加设备：填对方 IP 与端口（广播被防火墙拦截或跨网段时用） |
| 刷新按钮 | 立即重新拉取设备列表 |
| 电源按钮 | 「退出程序」：停止本机服务并退出（仅在本机打开页面时显示；`landropw.exe` 无黑窗版本用它关闭程序） |
| 聊天区 | 气泡消息（自己右侧蓝色、对方左侧白色带头像和名字）、时间分隔条、文件卡片（下载 / 删除） |
| 输入框 | `Enter` 发送、`Shift+Enter` 换行，显示字数；左侧「文件」按钮选文件；也可**直接把文件拖进窗口**，拖入时显示投放遮罩 |
| 左下角开关 | 「自动同步剪贴板」开关（实时生效，可随时关掉）；「推送」= 把本机当前剪贴板文字发到当前会话 |
| 第一次使用 `paired` 模式 | 弹出 PIN 输入框，输对后记住（`localStorage`），刷新免输 |
| 退出后 | 弹出「LanDrop 已退出」提示层，可关闭窗口；再次启动程序即恢复 |

其他细节：

- **群聊 vs 私聊**：在群聊里发文字/文件 = 广播给全部在线设备；点某台设备进入私聊 = 只发给它。**私聊消息与私聊文件在发送端和接收端都只出现在对应私聊会话**，不会进入群聊记录（协议层用 `to_id` / `X-Private-To` 标记）。
- **未读角标**：不在当前会话时收到新消息/文件，会话项右上角出现红色数字；切过去或回到窗口即清零。
- **点气泡复制**：鼠标点任意文字气泡即可复制内容到本机剪贴板（方便再粘贴到其它软件）。
- **剪贴板消息**：气泡下方带「剪贴板」小标签，与普通文字区分。
- **断线自愈**：SSE 实时通道断开后会自动重连并全量刷新（重连前会校验 PIN 是否仍有效）；每 20 秒兜底刷新一次设备在线状态。
- **地址直达某个会话**：`http://IP:18080/?conv=<device_id>` 可直接打开对应私聊。

---

## 3. 命令行参数

| 参数 | 说明 | 默认值 |
| :--- | :--- | :--- |
| `--config <path>` | 指定 JSON 配置文件（见 `config.example.json`） | 无 |
| `--name <name>` | 本机显示名称 | 计算机名 |
| `--bind <addr>` | HTTP 监听地址 | `0.0.0.0` |
| `--port <port>` | HTTP 服务端口（窗口、API、传输共用） | `18080` |
| `--discovery-port <port>` | UDP 自动发现端口 | `18081` |
| `--room <code>` | 群组口令，仅同口令节点互认（隔离不同团队/网段） | `default` |
| `--mode <open\|paired>` | 安全模式 | `open` |
| `--pin <pin>` | 启用 `paired` 模式并指定 6 位配对码 | 随机生成 |
| `--clipboard-sync` / `--no-clipboard-sync` | 开启 / 关闭自动剪贴板同步 | 开启 |
| `--window` / `--no-window` | 启动后是否自动打开桌面聊天窗口 | 打开 |
| `--download-dir <path>` | 接收文件保存目录 | `downloads` |
| `--data-dir <path>` | 数据目录（`device_id`、窗口配置 `ui-profile/`） | `data` |
| `-h`, `--help` | 显示帮助 | — |

示例：

```bat
:: 办公区公共 Wi-Fi：开启配对码模式，换端口，换群组
landrop.exe --mode paired --pin 482913 --room design-team --port 18080

:: 只想当后台服务跑，不弹窗口
landrop.exe --no-window --port 18080

:: 两台程序装在同一台机器上做联调
landrop.exe --name A --port 18090 --discovery-port 18091 --download-dir dl_a --data-dir data_a
landrop.exe --name B --port 18092 --discovery-port 18093 --download-dir dl_b --data-dir data_b
```

> 同一台机器上同时跑两个实例时，UDP 发现端口必须不同，此时用窗口里「`+` 手动添加设备」填 `127.0.0.1:18092` 互连。

---

## 4. 安全模式

| 模式 | 适用场景 | 行为 |
| :--- | :--- | :--- |
| `open`（默认） | 家庭、可信内网、临时热点 | 同 `room` 口令的节点互相可见；页面与 API 无需登录，直接可用 |
| `paired` | 办公室、公共 Wi-Fi、宿舍 | 启动时生成/指定 6 位 PIN；除页面静态文件与 `/api/health` 外，全部 API 与 SSE 需携带 PIN |

`paired` 模式的使用方式：

- 控制台会打印 `配对 PIN` 与 `免输链接`（`http://IP:端口/?token=PIN`）；
- 自己电脑自动打开的窗口直接用 `http://127.0.0.1:端口/?token=PIN`，免输进入；
- 其它设备打开 `http://IP:18080` 后弹出 PIN 输入框，输入 6 位配对码即可（前端保存在本机 `localStorage`，所有请求带 `X-Landrop-Token`，SSE 带 `?token=`，下载链接带 `?token=`）；
- 也可用免输链接打开，服务端下发 `HttpOnly` Cookie，之后刷新无需再输；
- 节点间自动推送时携带 `X-LanDrop-Token`，两端 PIN 需一致；不一致时对方返回 401，消息不会送达。

内置防护：

- 访问令牌采用常量时间比较，避免时序侧信道；
- 上传文件名清洗：剥离路径分隔符与 `..`、剔除控制字符与 `<>:"|?*`、Windows 保留设备名（`CON`/`NUL`/`COM1`…）自动加前缀 `_`；
- 同名文件不覆盖，自动编号 `报告 (1).pdf`；
- 文件先写 `.part` 临时文件，SHA-256 校验通过才原子重命名，失败/超限自动清理；
- 单文件默认上限 2 GB、单条文字/剪贴板默认 1 MB（`config.example.json` 可调）；
- 下载响应带 `Content-Disposition: attachment` 与 `X-Content-Type-Options: nosniff`；前端所有动态内容均做 HTML 转义渲染，杜绝 XSS；
- 非回环绑定也没有任何外网出站请求，纯局域网工作；页面不引用任何外部 CDN/字体/图标（图标全部内联 SVG）。

---

## 5. 配置文件

复制 `config.example.json` 为 `config.json`，按需修改后用 `--config config.json` 启动（命令行参数优先级更高）：

```json
{
  "device_name": "",
  "http_port": 18080,
  "discovery_port": 18081,
  "bind_addr": "0.0.0.0",
  "room_code": "default",
  "security_mode": "open",
  "pin": "",
  "auto_clipboard_sync": true,
  "max_clipboard_bytes": 1048576,
  "max_file_bytes": 2147483648,
  "max_messages": 200,
  "download_dir": "downloads",
  "data_dir": "data",
  "open_window": true
}
```

---

## 6. 工作原理

```text
┌─────────────── 电脑 A（landrop.exe）───────────────┐        ┌─────────────── 电脑 B ───────────────┐
│  桌面聊天窗口（Edge --app 模式 / 浏览器）           │        │  桌面聊天窗口 / 浏览器               │
│          ▲  HTTP + SSE（实时推送）                 │        │          ▲                           │
│          │                                        │        │          │                           │
│  :18080 服务端（REST API + 内嵌单页工作台）        │  HTTP  │  :18080 服务端 ◄──► 工作台           │
│          ▲                         ▲              │        │          ▲                           │
│  剪贴板轮询线程 ──► 记录+SSE ──► transfer ─────────┼───────►│  /api/messages/ingest 等             │
│  (Win32, 250ms)                   ▲               │        │          │ 远端剪贴板写入(防回环)     │
│  UDP 发现 :18081 ◄──广播心跳 3s───┴───────────────┼────────┼──► UDP 发现 :18081                  │
└────────────────────────────────────────────────────┘        └───────────────────────────────────┘
```

- **剪贴板同步**：250 ms 轮询 `GetClipboardSequenceNumber()`，序列号变化才读取 `CF_UNICODETEXT`；通过「序列号检测 + SHA-256 哈希去重 + 800 ms 抑制窗口」三重防回环，A→B→A 不会死循环。
- **文字消息**：窗口 `POST /api/messages` → 入历史 + SSE 实时推给本机所有页面 → 后台线程推送到目标在线节点（`to_id = all` 广播，否则只发指定节点）。
- **文件**：`POST /api/files/upload` 流式（64 KB 缓冲）落盘并同步计算 SHA-256 → 通过则重命名并广播 `file_ready`；带 `X-Target-Peer`（节点 ID 或 `all`）时由后台线程中继给目标节点（`X-LanDrop-Relay: 1` 防止中继回环）；目标为具体设备时附带 `X-Private-To` 私聊标记，两端 `FileMeta.to_id` 分别记录目标设备 / 接收方自身 ID，前端据此把文件只归入对应私聊。
- **自动发现**：`255.255.255.255:18081` 每 3 秒广播一次 JSON beacon（含 device_id / 名称 / 端口 / room），12 秒无心跳标记离线；只接受同 `room_code` 且非自身的节点。
- **手动添加设备**：`POST /api/peers/manual` 先探测对方 `/api/health`，能拿到真实 `device_id` 与设备名就以真实 ID 登记（保证私聊 `from_id/to_id` 与两端会话 ID 一致），探测不到才退回 `manual_<ip>_<port>` 占位 ID。
- **桌面窗口**：启动后查找 Edge / Chrome，用 `--app=http://127.0.0.1:端口/` 启动独立应用窗口，profile 目录放在 `data/ui-profile`（不污染个人浏览器配置，也不会被浏览器扩展影响）。
- **退出**：界面电源按钮 → `POST /api/shutdown`（仅回环地址可用）置位运行时退出标志 → 主循环优雅收尾 HTTP / 发现 / 剪贴板线程后退出；`landrop.exe` 仍保留 `Ctrl+C` / 关闭控制台窗口的退出方式。

### 目录结构

```text
landrop/
├── Cargo.toml                 # 零外部依赖，release 开 LTO + strip
├── config.example.json        # 配置模板
├── DESIGN.md                  # 完整设计方案（架构 / 协议 / 分工 / 实施状态）
├── README.md
├── src/
│   ├── main.rs                # 控制台入口 landrop.exe（薄包装）
│   ├── bin/landropw.rs        # 无黑窗入口 landropw.exe（Windows GUI 子系统）
│   ├── app.rs                 # 应用装配：参数解析、线程装配、剪贴板推送循环、桌面窗口启动、消息框、优雅退出
│   ├── runtime.rs             # 进程级退出标志（供 /api/shutdown 置位）
│   ├── lib.rs                 # 库入口（供两个二进制与集成测试复用）
│   ├── config.rs              # 配置加载与 CLI 解析
│   ├── protocol.rs            # 数据结构、零依赖 JSON、SHA-256、ID、本机 IP 探测
│   ├── discovery.rs           # UDP 广播发现 / 心跳 / 离线淘汰 / 手动节点
│   ├── clipboard.rs           # Win32 剪贴板 + 三重防回环 + MockClipboard
│   ├── storage.rs             # 消息环形缓冲、文件索引（含 to_id 定向标记）、文件名清洗、.part 原子落盘
│   ├── transfer.rs            # 节点间 HTTP 客户端（文字 / 剪贴板 / 流式文件 / 健康探测）
│   ├── server.rs              # HTTP/1.1 + SSE 服务端、路由、鉴权、上传下载
│   └── web.rs                 # 内嵌静态资源（include_str!）
├── web/                       # QQ 风格聊天工作台（内嵌进 exe，无外网依赖）
│   ├── index.html             # 双栏结构：会话列表 + 聊天区 + PIN 弹窗 + 拖拽遮罩
│   ├── styles.css             # 全部视觉样式（CSS 变量、圆角卡片、气泡、响应式）
│   └── app.js                 # 会话/消息/文件/上传/SSE/鉴权等全部前端逻辑（原生 JS，IIFE）
├── tests/integration_tests.rs # 双节点回环集成测试（15 个用例）
└── dist/
    ├── landrop.exe            # 发布产物：带控制台窗口
    └── landropw.exe           # 发布产物：无黑窗（GUI 子系统）
```

---

## 7. HTTP API 一览

| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `GET` | `/` `/styles.css` `/app.js` | 内嵌聊天工作台 |
| `GET` | `/api/health` | 节点信息（`device_id`、端口、`auth_required`、`lan_urls` 等），公开路由 |
| `GET` | `/api/peers` | 已知节点列表（含在线状态、真实 `device_id`） |
| `POST` | `/api/peers/manual` | 手动登记节点 `{ip, http_port}`，先探测 `/api/health` 拿真实 `device_id` 与名称 |
| `GET` | `/api/messages` | 最近 200 条文字/剪贴板历史 |
| `POST` | `/api/messages` | 发送文字 `{content, to_id, kind}`，`to_id` 为 `all` 或节点 ID；返回 `{ok, message, queued_peers}` |
| `POST` | `/api/messages/ingest` | 节点间投递入口（按消息 ID 去重） |
| `POST` | `/api/clipboard/push` | 推送本机剪贴板 `{to_id}` |
| `GET` | `/api/clipboard/current` | 最近一次剪贴板同步记录 |
| `POST` | `/api/clipboard/toggle` | 开关自动同步 `{enabled}` |
| `GET` | `/api/files` | 文件列表（每项含 `to_id`：空 = 群聊广播，非空 = 定向私聊接收方） |
| `POST` | `/api/files/upload` | 流式上传，Header：`X-Filename`（百分号编码）、`X-Sha256`（可选）、`X-Target-Peer`（节点 ID 或 `all`）、`X-From-Id/Name`、`X-Private-To`（中继私聊标记）、`X-LanDrop-Relay` |
| `GET` | `/api/files/{id}/download` | 下载（附件形式，`paired` 模式需带 `?token=`） |
| `DELETE` | `/api/files/{id}` | 删除索引与磁盘文件 |
| `GET` | `/api/events` | SSE：`peer_update` / `peers` / `message` / `clipboard` / `file_ready` / `file_deleted` / `config_change` |
| `POST` | `/api/shutdown` | 停止本机服务并退出程序；**仅接受本机回环地址**，其它地址返回 `403` |

`paired` 模式下通过 `X-Landrop-Token` 请求头、`landrop_token` Cookie 或 `?token=` 查询参数携带 PIN。
> 前端只订阅 `message`（不再单独订阅 `clipboard`），因为两者携带同一条消息体，重复订阅会导致剪贴板消息渲染两次。

---

## 8. 构建与测试

要求：Rust 1.75+（开发环境 `rustc 1.101.0`），无任何第三方 crate，离线可编译。

```bat
cd landrop
cargo test                          :: 32 单元测试 + 15 集成测试
cargo build --release               :: 产物 target/release/landrop.exe 与 landropw.exe（各约 670 KB）
```

集成测试在单进程内启动两个真实 HTTP 节点，覆盖：文字广播与 SSE、投递幂等去重、剪贴板推送与防回环、剪贴板开关、流式文件校验/清洗/超限/同名编号、路径穿越、文件中继、**私聊文件隔离（X-Private-To 标记、两端 to_id、群/私聊互不串）**、下载与删除、paired 鉴权（Header/Cookie/Query）、手动节点探测与私聊往返、内嵌前端契约（事件名 + 关键 DOM id + 退出接口）、SSE 实时流、本机退出接口、非法请求处理；单元测试另覆盖单实例健康探测、剪贴板历史上限等。

---

## 9. 防火墙与常见问题

**放行端口**（以管理员身份运行一次即可，端口改成自己的）：

```bat
netsh advfirewall firewall add rule name="LanDrop TCP" dir=in action=allow protocol=TCP localport=18080
netsh advfirewall firewall add rule name="LanDrop UDP" dir=in action=allow protocol=UDP localport=18081
```

| 现象 | 排查 |
| :--- | :--- |
| 启动后没有弹出聊天窗口 | 是否加了 `--no-window`；机器上是否装了 Edge / Chrome（都没有时会用默认浏览器打开带地址栏的页面）；也可手动打开控制台打印的地址 |
| 不想看到黑色命令窗口 | 改用 `landropw.exe`（无控制台版本）；停止程序用聊天窗口左上角电源图标「退出」 |
| 双击 `landropw.exe` 没有反应 | 多半是 18080 端口被占用（已有实例在运行）或防火墙拦截，此时会弹出系统消息框说明原因；先结束已有实例或改用 `landrop.exe` 看控制台输出 |
| 窗口没有地址栏以为打不开其它页面 | 这是应用模式的正常表现；需要浏览器窗口时用浏览器打开地址即可 |
| 页面能开，但看不到对方 | 对方是否启动；`--room` 是否一致；是否被防火墙拦；公司 Wi-Fi 是否开了 AP 隔离（此时改用手机热点或手动添加 IP） |
| 对方列表为空 | 看左上角状态是否「已连接」；UDP 18081 被禁用时点 `+` 手动填 IP:端口 |
| 剪贴板不同步 | 两端是否都开着程序且未加 `--no-clipboard-sync`、左下角开关是否打开；内容是否超过 1 MB；是否复制了图片/文件（仅同步纯文本，图片请用文件传输） |
| 启动报端口被占用 | 已有实例在跑或端口冲突，用 `--port` 换端口 |
| `paired` 模式一直弹 PIN | PIN 输错，看控制台打印的 `配对 PIN`；两台机器互推要求两端 PIN 相同 |
| 大文件传一半失败 | 检查 `max_file_bytes`、磁盘空间与网络；失败会清理 `.part`，重试即可 |
| 想调整窗口为独立浏览器 profile | 窗口数据在 `data/ui-profile`，删除它可重置窗口尺寸与页面本地记录（含记住的 PIN 和文件目标记录） |

**已知边界**：

- 剪贴板只同步纯文本 `CF_UNICODETEXT`（不传图片/富文本/复制的文件路径）；
- 文件按单文件流式传输（可多选，文件夹请先打包）；不做断点续传、限速；
- 私聊消息与私聊文件在两端都只出现在对应私聊会话，群聊记录不混入（两端均以 `to_id` 判定，见 §6）；
- 消息与文件索引保存在内存中（重启后历史清空，已落盘的接收文件仍保留在接收目录）；
- 进程关闭即服务停止，不驻留系统托盘（可把快捷方式放到「启动」目录实现开机自启）。
