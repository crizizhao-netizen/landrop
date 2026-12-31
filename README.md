# LanDrop — 局域网快传工具（v0.3.1：简洁版 + 纯享版 · 仅桌面端 · 主密码 · 设备配对 · 端到端加密 · 传输进度）

> **v0.3.0 起提供两个版本**（共享核心代码、各自独立可执行文件，数据目录与端口完全隔离，可同机同时运行）；**v0.3.1 新增文件传输实时进度（传送中 / 速度 / 已传与总大小）与 `Ctrl+V` 粘贴任意文件 / 截图**：
>
> | | 简洁版 `landrop.exe` / `landropw.exe` | 纯享版 `landrop-pro.exe` / `landropw-pro.exe` |
> | :--- | :--- | :--- |
> | 定位 | 局域网免登录快传，同网段浏览器直接可用 | 仅桌面端、隐私优先，**不提供任何网页服务** |
> | 界面 | 桌面窗口 + 局域网/本机浏览器 `http://IP:18080` | 桌面窗口只连本机 `127.0.0.1` 随机端口（带一次性启动令牌），**局域网浏览器完全无法访问** |
> | 登录 | 免登录（可选 `paired` PIN） | 首次打开设置**本机主密码**（PBKDF2 120,000 次），锁定/闲置自动锁定后必须重新解锁 |
> | 设备信任 | 填 `IP:端口` 即可连接 | 必须用**一次性 6 位配对码**配对互信（ECDH P-256 + ECDSA 设备身份签名），未配对设备一律拒绝 |
> | 传输 | 局域网 HTTP 明文（可选 PIN） | 仅可信设备之间 **AES-256-GCM 端到端加密**（默认端口 18443，不响应任何 HTTP 请求） |
> | 数据目录 | `data/`、`downloads/` | `data-pro/`、`downloads-pro/`（与简洁版互不影响） |
>
> 下文 §1–§6 以**简洁版**为主；纯享版的启动、配对与安全操作见 §1.5、§2.1，参数见 §3.1，安全模型见 §4.1，加密协议见 §6.1。
> 构建：`cargo build --release --offline`（简洁版）与 `cargo build --release --offline --features private --bin landrop-pro --bin landropw-pro`（纯享版，需在 Cargo feature `private` 下编译）；简洁版二进制不含纯享版任何代码。

同局域网多台电脑互传文字、图片、文件（剪贴板仅在手动点击时推送），不用 U 盘、不用注册登录、不用装客户端。
运行 `landrop.exe`（或**无黑窗版 `landropw.exe`**）会**自动打开一个 QQ 风格的桌面聊天窗口**（独立应用窗口、无地址栏），其它电脑用浏览器打开 `http://<这台电脑IP>:18080` 即可互传（仅简洁版；纯享版不提供网页入口）。

- **单文件、零依赖**：`landrop.exe` / `landropw.exe` 约 945 KB，`landrop-pro.exe` / `landropw-pro.exe` 约 1.13 MB（含 CNG/DPAPI 加密实现），纯 Rust `std` + Win32 FFI，无第三方 crate、无需安装运行时、无需联网。
- **两种启动方式**：`landrop.exe` 带控制台窗口（看启动信息、PIN、Ctrl+C 停止）；`landropw.exe` 为无控制台版本，双击直接弹聊天窗口，不再有黑窗。
- **像 QQ 一样聊天**：左侧会话列表（群聊 + 每台设备私聊），右侧气泡消息、**图片缩略图**、文件卡片、**实时传输面板**，支持拖拽文件/图片、**Ctrl+V 粘贴任意文件与截图**、**消息撤回/删除/清空记录**、一键下载/删除、未读角标。
- **四种传输方式**：发文字（最快）、**发图片（选择/拖拽/粘贴截图，点击缩略图看大图）**、拖拽/粘贴传文件（流式 + SHA-256 校验）、手动推送剪贴板（默认关闭自动同步）。
- **文件传输实时进度（v0.3.1）**：发送与接收文件时，聊天区底部传输面板实时显示 **「传送中」**、**已传 / 总大小**、**实时速度**（如 `1.2 MB / 5.0 MB · 3.4 MB/s`）与进度条；完成后短暂显示「已完成 · 总大小 · 平均速度」，失败显示原因；SSE 节流约 8 帧/秒，页面刷新 / 断线重连后可从 `/api/transfers` 恢复进行中的传输。
- **彻底退出 + 在线状态实时刷新**：界面「退出」/ 托盘「退出 LanDrop」/ `Ctrl+C` 会**停止服务、移除托盘图标、关闭本程序打开的桌面聊天窗口**，并通知对方本机离线；后台每 4 秒探测一次已知设备，对方退出后界面上的在线绿点会立即变灰。
- **隐私优先（默认行为）**：**不发送 UDP 广播、不监听自动发现端口、不自动读取也不自动写入剪贴板**；只和你在窗口里手动填写 `IP:端口` 添加的设备通信，不会把消息 / 剪贴板自动"广播"给同网段陌生设备。
- **精简设置（仅本机）**：窗口内点「设置」可查看并修改**保存目录**与**缓存目录**、查看保存/缓存/数据占用与磁盘剩余空间、**一键清理缓存**、打开对应文件夹；保存后立即生效并写入 `<data_dir>/settings.json`，重启沿用；设置接口只允许本机回环访问，局域网其它设备调用返回 `403`。
- **资源占用优化**：上传最多同时 2 个（其余排队自动继续），浏览器窗口关闭后台网络/同步/扩展并限制磁盘缓存 50 MB，页面处于后台标签页时跳过定时刷新，内存消息历史按条数与总字节（8 MiB）双重封顶，缓存只清理浏览器可再生部分，不会动接收文件、设备 ID、日志与设置。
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
landropw.exe     :: 无黑窗版本：双击即弹聊天窗口，托盘图标可随时打开窗口/退出
```

两个可执行文件功能完全一致、参数互通，区别只在**是否显示命令窗口**（见 §1.2）。运行后：

1. 控制台（`landrop.exe`）打印本机与局域网访问地址（例如 `http://192.168.1.20:18080`）；
2. 自动弹出一个独立桌面窗口（Edge/Chrome 的 `--app` 应用模式，窗口标题 `LanDrop · 你的设备名`，任务栏有独立图标、没有地址栏）；
3. 首次启动 Windows 防火墙会弹窗，请勾选「专用网络」并允许（需要放行 **TCP 18080** 才能接收消息/文件；默认不开放也不使用 UDP 18081，只有显式加 `--discover` 才需要放行 UDP）。

典型输出：

```text
============================================================
  LanDrop v0.3.1 - 局域网免登录快传
============================================================
  设备名称   : OFFICE-PC-01
  设备 ID    : node_1a2b3c...
  本机访问   : http://127.0.0.1:18080
  局域网访问 : http://192.168.1.20:18080
  群组口令   : default
  安全模式   : open（同局域网免登录直连）
  剪贴板同步 : 关闭（默认：不读取本机剪贴板、不自动写入剪贴板；可在页面手动点击推送）
  自动发现   : 已关闭（隐私模式：不广播本机信息、不监听；请在窗口右上角 + 手动添加对方 IP:端口）
  接收目录   : downloads
  缓存目录   : data\\cache（窗口配置与上传临时文件，可在界面设置里清理）
  数据目录   : data
------------------------------------------------------------
  已自动打开桌面聊天窗口（QQ 风格界面）；也可用浏览器打开上面的地址。
  同局域网其它设备无需安装，浏览器打开 http://<本机IP>:端口 即可互传。
  按 Ctrl+C、界面「退出」按钮或托盘菜单「退出」均可彻底退出（关闭窗口与托盘图标并通知对方离线）。
============================================================
```

> 不想自动弹窗（例如在服务器 / 脚本里运行）加 `--no-window`，只用浏览器访问即可。
> 未安装 Edge / Chrome 时自动回退到系统默认浏览器打开；也可用环境变量 `LANDROP_BROWSER` 指定浏览器可执行文件。

### 1.2 关于命令窗口：必须要有吗？

**不是必须的，取决于用哪个可执行文件：**

| 文件 | 子系统 | 双击后的表现 | 停止方式 | 适合谁 |
| :--- | :--- | :--- | :--- | :--- |
| `landrop.exe` | 控制台（Console） | 先出现一个黑色命令窗口，再弹出聊天窗口；黑窗里有设备名、局域网地址、PIN、免输链接等启动信息 | 黑窗里 `Ctrl+C`，或点聊天窗口里的「退出」按钮 | 首次配置、`paired` 模式查 PIN、排障 |
| `landropw.exe` | Windows GUI | **不出现黑窗**，直接弹出聊天窗口，并在任务栏通知区域显示 **LanDrop 托盘图标**；若已有实例在运行会自动唤醒它的窗口；被其它程序占用端口时才用系统消息框提示 | 托盘图标右键 →「退出 LanDrop」，或聊天窗口左上角**电源图标「退出程序」** | 日常使用、给同事拷贝 |

说明：

- **单实例 + 托盘图标**：`landropw.exe` 默认在任务栏右下角显示托盘图标（`landrop.exe` 可用 `--tray` 开启、`--no-tray` 关闭）。**左键单击/双击托盘图标** = 重新打开聊天窗口（关掉窗口后程序仍在后台运行，其它设备/剪贴板同步不受影响）；**右键** = 「打开主界面 / 退出 LanDrop」。所以即使聊天窗口被关掉、浏览器异常、页面卡住，也能从托盘退出，不需要进任务管理器；
- **重复双击不会报错**：如果本机已经有一个 LanDrop 在运行，再次双击 `landrop.exe` / `landropw.exe` 会让已有实例重新弹出聊天窗口，新进程立即退出（约 0.1 秒），不再提示「端口被占用」；只有端口被其它程序占用时才会提示失败；
- 聊天窗口本身由系统 Edge / Chrome 的 `--app` 模式承载，与是否使用无黑窗版本无关；如果那台电脑没有 Edge/Chrome 而默认浏览器又过旧，页面会直接提示「当前浏览器版本过低 / 无法连接本机服务」并提供「重试连接」按钮，不会再无声地停在空界面；此时可右键托盘图标退出；
- 启动/运行诊断日志写在 `data/landrop.log`（含每次启动、窗口打开、托盘创建、优雅退出与 panic 记录），GUI 版也可据此排查问题；
- 退出按钮通过 `POST /api/shutdown` 停止本机服务，**只接受本机回环地址请求**，同网段的其它设备调用会得到 `403`，不会被远程关机；
- 无黑窗版本看不到控制台里的 PIN：在 `paired` 模式下，本机窗口首次打开时输入一次 PIN 即可（之后记住），其它设备照常输入 PIN 或使用免输链接；
- 启动过程本身是「先监听 HTTP 端口、再启动服务线程与托盘、最后才拉起聊天窗口」，窗口出现时服务一定已经可用；所有耗时操作（UDP 发现、剪贴板轮询、窗口进程）都在后台线程，窗口线程只做消息分发，不会因为某个设备响应慢而卡住启动界面。

### 1.3 在其它电脑上启动并建立连接（隐私模式：不广播，手动添加）

把新版 `landrop.exe` 和 `landropw.exe` 拷到对方电脑（U 盘拷一次即可），运行并指定名称：

```bat
landropw.exe --name "设计部-小张"
```

**v0.2.0 默认不广播、不自动发现对方**，所以双方窗口打开后会话列表是空的，这是正常的隐私保护行为。连接步骤：

1. 在 **对方电脑** 窗口左上角看到它的地址（例如 `192.168.1.25:18080`），点一下即可复制；
2. 在 **本机** 会话列表右上角点 **`+`**，填入 `192.168.1.25` 和端口 `18080`，点「连接」（本机会先探测对方 `/api/health`，连不上会直接提示原因，不会登记假在线设备）；
3. 连接成功后对方会出现在左侧会话列表；**如果对方也装了 v0.2.0，你发第一条消息/文件时它会自动把你的设备登记进列表**，双方即可直接互聊（单向添加也能收到并回复）。

连上之后：

- **在窗口里打字回车** → 只在当前私聊（或群聊）里投递，对方窗口实时收到；**发送失败会明确提示「未送达」**（对方未启动、IP/端口变了或被防火墙拦截），不再静默假发送；
- **点「文件」或把文件拖进窗口** → 显示进度条，对方立刻收到文件卡片，点「下载」保存到本机接收目录；
- **剪贴板默认不同步**：只有在本机点左下角 **「推送」** 才会把当前剪贴板文字发到当前会话，且对方只是作为一条带「剪贴板」标签的消息收到，**不会自动写入对方剪贴板**；
- 如需恢复旧版「局域网自动发现 / 自动剪贴板同步」，请显式加 `--discover` / `--clipboard-sync`（详见 §3，注意这会向局域网广播本机信息）。

> 两端都升级到 v0.2.0 体验最好；只升级一端时，旧版本没有「自动登记发送方」逻辑，需要在旧版那一端也手动 `+` 添加你的 IP 才能在列表里看到会话。

### 1.4 不装程序的设备（手机 / 临时电脑）

直接用浏览器打开 `http://<主机IP>:18080`，看到的是同一套工作台：

- 可以发文字、收发文件、切换会话；
- 左下角「推送」由主机把剪贴板内容发出来（默认不会自动同步）。

> 以上仅适用于**简洁版**。纯享版不提供任何网页入口，局域网里的手机/其它电脑即使输入 `http://<IP>:18443` 也拿不到网页。

### 1.5 纯享版快速开始（仅桌面端 · 主密码 · 配对 · 端到端加密）

把 `landrop-pro.exe`（带控制台）或 `landropw-pro.exe`（无黑窗）拷到需要互传的电脑上运行：

```bat
landrop-pro.exe --name "设计部-小张"          :: 带控制台窗口，可看启动横幅与状态
landropw-pro.exe --name "设计部-小张"         :: 无黑窗，双击即弹加密工作台窗口
```

首次启动：

1. 控制台打印纯享版横幅（设备指纹、加密端口 18443、界面访问方式、主密码状态、可信设备数量），并自动打开**桌面窗口**；窗口 URL 携带的一次性启动令牌只对本次进程有效，打开后立即从地址栏移除；
2. 窗口显示**锁屏**：首次使用请设置**主密码**（至少 8 位，建议字母+数字+符号；不存明文，仅保存 PBKDF2-HMAC-SHA256 120,000 次校验值，**忘记无法找回**，只能删除 `data-pro/auth.json` 重新设置）；
3. 解锁后进入工作台：此时还没有任何可信设备。点会话列表右上角 **`+`** 打开「配对可信设备」弹窗；
4. **在 A 机**点「生成配对码」→ 弹窗显示 6 位配对码（5 分钟内有效、仅可使用一次）与本机地址（如 `192.168.1.25:18443`）及设备指纹；
5. **在 B 机**点「配对连接」，填 A 机的地址与这 6 位配对码 → 两台机器用配对码做一次相互身份认证（ECDH 临时密钥 + 设备静态公钥签名），成功后**双方自动互信并出现在彼此的会话列表**；
6. 之后就能像简洁版一样发文字、发图片、拖文件、发剪贴板——但所有内容只在已配对设备之间经 **AES-256-GCM 端到端加密**传输；未配对设备即使知道 IP 和端口也会在握手阶段被直接拒绝；
7. 核对身份：配对弹窗和「设置 → 安全」都会显示每台设备的**设备指纹**（16 位大写十六进制，如 `712B 0021 1F78 5602`），第一次配对时口头/当面对一下指纹即可确认没有中间人。

安全与隐私要点（纯享版）：

- **界面只监听 `127.0.0.1` 的随机端口**（每次启动随机），局域网里的其它电脑连接会被直接拒绝（实测 `curl` 连接失败）；只有桌面程序用一次性启动令牌打开的窗口才能加载界面；
- **界面层访问控制**：除首页（需启动令牌）、`/api/health`、`/api/auth/*` 外的所有接口都要求 `HttpOnly` 主密码会话；简洁版的节点间明文入口（`/api/messages/ingest`、`/api/peers/manual`、`/api/peers/bye`、`/api/messages/delete`）在纯享版全部返回 `404`；
- **局域网只有一个加密端口 18443/tcp**：只接受纯享版加密握手，HTTP 请求会被直接断开、不返回任何网页或 JSON；
- **锁定**：点窗口右上角「锁定」立即回到锁屏；闲置超过 15 分钟（`设置 → 安全 → 闲置自动锁定` 可调 5–240 分钟）自动上锁，SSE 推送同步停止、前端清空内存里的聊天数据；
- **主密码**：连续输错 5 次后递增锁定 30 秒 → 60 秒 → … 最长 300 秒；修改主密码后其它已解锁窗口立即失效；锁屏界面也提供「退出程序」；
- **可信设备管理**：「设置 → 安全 → 端到端加密 · 可信设备」列出已配对设备（名称、指纹、地址、在线状态、配对时间），可随时「移除」，移除后对方无法再建立加密会话，需要重新配对方可通信；
- 纯享版**默认关闭自动剪贴板同步**、**不广播 UDP、不使用 PIN**（`--discover`/`--mode`/`--pin`/`--room` 等简洁版参数对纯享版无效）。

典型启动横幅：

```text
============================================================
  LanDrop 纯享版 v0.3.1 - 仅桌面端 · 端到端加密
============================================================
  设备名称   : OFFICE-PC-01
  设备 ID    : node_...
  设备指纹   : 712B 0021 1F78 5602
  加密端口   : 18443（仅接受纯享版桌面端加密协议，不提供网页服务）
  界面访问   : 仅本机回环 + 一次性启动令牌（局域网浏览器无法访问）
  主密码     : 未设置（首次打开窗口时创建，至少 8 位）
  自动锁定   : 闲置 15 分钟
  可信设备   : 已配对 0 台（填 IP 不能直连，需配对码互信）
  保存目录   : downloads-pro
  缓存目录   : data-pro\cache
  数据目录   : data-pro
------------------------------------------------------------
  已自动打开纯享版桌面窗口（需输入主密码解锁）。
  按 Ctrl+C、界面退出按钮或托盘菜单退出均可彻底退出并通知可信设备离线。
============================================================
```

**常见问题速查**：

| 现象 | 说明 |
| :--- | :--- |
| 浏览器打开 `http://127.0.0.1:<界面端口>/` 显示 `403 纯享版界面仅可通过桌面程序打开` | 设计如此：没有启动令牌 Cookie 的浏览器无法加载界面；请从托盘图标或重新启动程序打开窗口 |
| 局域网其它电脑打开 `http://<本机IP>:18443` 没有网页 | 设计如此：18443 是加密协议端口，不提供网页服务；界面端口只监听 `127.0.0.1` |
| 忘了主密码 | 无法找回。退出程序后删除 `data-pro\auth.json` 再启动，会重新进入「设置主密码」；设备身份（`identity.key`）与已配对的可信设备（`trusted.json`）不受影响 |
| 配对提示失败 / 配对码过期 | 配对码 5 分钟有效且只能使用一次；重新在发起方点「生成配对码」；确认对方地址是 `IP:端口`（默认 18443）、防火墙放行 TCP 18443、双方都是 v0.3.0 纯享版 |
| 对方一直显示离线 | 对方程序未运行，或防火墙拦截 TCP 18443，或对方已把你从可信设备里移除（需重新配对） |
| 想取消某台设备的信任 | 任一方的「设置 → 安全 → 可信设备」点「移除」即可；双方都需要重新配对才能恢复通信 |

---

## 2. 桌面聊天窗口怎么用

窗口为 QQ 风格双栏布局，常用操作都在一屏内：

| 区域 | 功能 |
| :--- | :--- |
| 左上角 | 本机头像、设备名、**局域网访问地址**（点击复制给同事）、实时连接状态（`已连接` / `连接中` / `已断开`） |
| 会话列表 | 第一项「局域网群聊」= 发送给所有已连接（手动添加 / 已自动登记）的设备；下面是你手动连接的每台设备（在线绿点 / 离线灰点、最近一条消息预览、未读数） |
| `+` 按钮 | 手动添加设备：填对方窗口左上角显示的 IP 与端口（默认不广播发现，这是主要连接方式） |
| 刷新按钮 | 立即重新拉取设备列表 |
| 设置按钮 | 仅在本机窗口显示：修改**保存目录 / 缓存目录**（立即生效并持久化）、查看保存/缓存/数据占用与磁盘剩余空间、**一键清理缓存**、打开对应文件夹；只清浏览器缓存与过期临时文件，不动接收文件、设备 ID、日志与设置 |
| 电源按钮 | 「退出程序」：停止本机服务、关闭聊天窗口与托盘图标并退出（与设置按钮一样仅在本机打开页面时显示；`landropw.exe` 也可从托盘右键退出） |
| 清空记录 | 聊天区右上角垃圾桶按钮：清空**当前会话**的消息记录（仅本机，不影响对方；文件不会被删除） |
| 聊天区 | 气泡消息（自己右侧蓝色、对方左侧白色带头像和名字）、时间分隔条、**图片卡片（缩略图点击看大图 / 下载 / 删除）**、文件卡片（下载 / 删除）；鼠标移到消息上会出现「撤回 / 删除」 |
| 输入框 | `Enter` 发送、`Shift+Enter` 换行，显示字数；左侧「文件」「图片」按钮分别选文件/图片；也可**直接把文件/图片拖进窗口**，或在输入框里 **Ctrl+V 粘贴任意文件与截图**（资源管理器里复制一个/多个文件后直接粘贴即可发送，纯文字粘贴不受影响） |
| 传输面板 | 聊天区底部（输入框上方）：发送 / 接收文件时实时显示 **传送中**、进度条、**已传 / 总大小**、**速度** 与方向（发送给谁 / 来自谁）；完成或失败后短暂提示再自动收起 |
| 左下角开关 | 「自动同步剪贴板」**默认关闭**（不读取本机剪贴板、也不自动写入剪贴板）；点「推送」才把本机当前剪贴板文字发到当前会话 |
| 第一次使用 `paired` 模式 | 弹出 PIN 输入框，输对后记住（`localStorage`），刷新免输 |
| 退出后 | 服务停止、托盘图标移除，本程序打开的聊天窗口会自动关闭；再次启动程序即恢复。若页面无法连接服务（服务已停、端口异常、浏览器过旧），会显示带「重试连接」按钮的错误提示层，并提示可从托盘退出 |

其他细节：

- **群聊 vs 私聊**：在群聊里发文字/文件 = 发给全部已连接设备（仅限你手动添加/已登记的设备）；点某台设备进入私聊 = 只发给它。**私聊消息与私聊文件在发送端和接收端都只出现在对应私聊会话**，不会进入群聊记录（协议层用 `to_id` / `X-Private-To` 标记）。
- **未读角标**：不在当前会话时收到新消息/文件，会话项右上角出现红色数字；切过去或回到窗口即清零。
- **发送图片**：点「图片」按钮、把图片拖进窗口、或在输入框 `Ctrl+V` 粘贴截图；图片以文件通道流式加密校验传输（SHA-256），聊天气泡里直接显示缩略图，点击可看大图并下载原图。支持 png / jpg / gif / webp / bmp / ico（服务端按扩展名识别类型，非位图格式仍按普通文件卡片显示）。从资源管理器复制的图片文件会保留原文件名；剪贴板截图（`image.png` 等匿名位图）自动命名为 `截图-日期-时间.png`。
- **粘贴任意文件 / 截图**：在聊天窗口任意位置（包括输入框）按 `Ctrl+V`：剪贴板里是文件（资源管理器复制的单个/多个任意类型文件）或截图（Win+Shift+S、QQ/微信截图、网页复制图片等）时直接作为文件发送；纯文字 / 富文本（如 Excel 单元格）仍按默认行为粘贴进输入框。拖拽与粘贴都走同一套流式上传队列（最多同时 2 个）。
- **传输进度与速度**：发送（界面 → 本机服务 → 对端）与接收（对端 → 本机）都会出现在底部传输面板：`传送中 · 已传 / 总大小 · 速度`，并带方向标签（发送 / 接收）与对方名称；完成后显示 `已完成 · 总大小 · 平均速度`，失败显示 `传送失败：原因`。进度由服务端在每读/写一块数据时更新，约每 120 ms 推送一次 SSE `transfer` 事件；页面刷新或重连时通过 `GET /api/transfers` 恢复进行中的条目。
- **删除 / 撤回消息**：鼠标移到任意消息上，右侧出现「**撤回**」（自己发出的）或「**删除**」（对方发来的）。撤回会同时尝试通知对方移除该条记录；对方发送的消息删除只影响本机；离线对方或旧版本可能仍保留。清空记录仅清本机当前会话的消息，不动文件与对方记录。
- **点气泡复制**：鼠标点任意文字气泡即可复制内容到本机剪贴板（这只是本机操作，默认不会触发任何对外发送）。
- **剪贴板消息**：气泡下方带「剪贴板」小标签，与普通文字区分；对方手动「推送」的剪贴板消息只作展示，**不会改写你的系统剪贴板**（除非你主动打开「自动同步剪贴板」开关）。
- **断线自愈**：SSE 实时通道断开后会自动重连并全量刷新（重连前会校验 PIN 是否仍有效）；每 20 秒兜底刷新一次设备列表。
- **在线 / 离线状态**：后台每 4 秒并行探测所有已知设备的 `/api/health`（1.2 秒超时），状态变化即通过 `peer_update` / `peers` 事件推送界面；对方正常退出会主动发 `POST /api/peers/bye`，本机立即把它标为离线；收到对方任何消息/文件也会立刻恢复在线。
- **地址直达某个会话**：`http://IP:18080/?conv=<device_id>` 可直接打开对应私聊。
- **设置与目录**：保存目录默认 `downloads`，缓存目录默认 `<data_dir>/cache`（存放浏览器窗口配置 `ui-profile/` 与上传临时文件 `tmp/`）。在「设置」里改动后服务端会校验（非空、非根目录、不能与数据目录冲突、可创建且可写），通过后**热更新**：新上传文件立即落到新保存目录；上传中的 `.part` 仍写在缓存临时目录，校验通过后移动到保存目录，跨盘时自动退回复制。设置同时写入 `<data_dir>/settings.json`，重启后沿用；旧版放在 `data/ui-profile` 的窗口配置会在启动时自动迁移到缓存目录。
- **占用与清理缓存**：「设置」里显示保存目录 / 缓存目录 / 数据目录（不含缓存）各自的文件数与大小，以及所在磁盘剩余/总空间；「清理缓存」只删除浏览器可再生的缓存目录（`Cache`、`Code Cache`、`GPUCache` 等）以及超过 1 小时的残留 `.part` 临时文件，返回释放的字节数并刷新占用。
- **资源占用**：上传队列最多同时 2 个文件，其余排队自动继续；桌面窗口以 Edge/Chrome `--app` 启动时关闭后台网络、组件更新、同步、扩展等并限制磁盘缓存 50 MB；页面不可见时跳过 20 秒设备刷新和 30 秒会话重绘；服务端消息历史除条数上限（默认 200）外还有 8 MiB 总字节封顶，超出时先淘汰最旧消息（至少保留 1 条）。

### 2.1 纯享版窗口与简洁版的界面差异

纯享版复用同一套 QQ 风格工作台（同样支持文字、图片、拖拽文件、**粘贴任意文件/截图**、**传输面板（传送中/速度/大小，加密发送与接收均显示）**、撤回/删除/清空、图片查看、剪贴板手动推送、设置里的保存目录/缓存目录/占用统计/清理缓存），差异集中在安全相关部分：

| 区域 | 纯享版行为 |
| :--- | :--- |
| 启动时 | 先显示**锁屏**：未设置过主密码 → 「设置主密码」；已设置 → 「解锁 LanDrop 纯享版」；连续输错会提示还需等待多少秒；锁屏右下角显示设备指纹与「退出程序」 |
| 左上角 | 显示「本机配对地址 `IP:端口`」（点击复制，供对方配对时填写）与在线状态；不显示任何网页 URL |
| `+` 按钮 | 打开**配对可信设备**弹窗：左栏生成一次性 6 位配对码（倒计时 5 分钟）并显示本机地址/指纹；右栏填对方地址与配对码发起配对 |
| 会话列表 | 只包含已配对的可信设备（在线绿点/离线灰点）与「群聊」（发给全部在线可信设备）；空列表时提示先完成配对 |
| 聊天头部 | 「发送文件 / 设置 / 清空记录」之外新增**「锁定」**按钮：立即注销当前会话并回到锁屏（`POST /api/auth/logout`） |
| 聊天副标题 | 私聊显示 `在线 · IP:端口 · 端到端加密`；群聊显示在线可信设备数量 |
| 设置弹窗 | 原有保存目录/缓存目录/占用统计/清理缓存之外，底部新增**安全**区：修改主密码（当前密码 + 新密码 ×2）、闲置自动锁定分钟数（5–240）、可信设备列表（指纹/地址/在线状态/配对时间/移除） |
| 锁屏后 | SSE 实时推送自动停止（服务端检测到没有活跃会话即关闭连接），前端清空内存中的消息/文件/设备列表，解锁后重新全量加载 |
| 没有的东西 | 没有 PIN 弹窗、没有手动添加 `IP:端口` 表单（`/api/peers/manual` 已禁用）、没有网页入口；纯享版也不会出现「浏览器打开本地址」的提示 |

---

## 3. 命令行参数

> 下表为**简洁版** `landrop.exe` / `landropw.exe` 的参数；纯享版参数见 §3.1。

| 参数 | 说明 | 默认值 |
| :--- | :--- | :--- |
| `--config <path>` | 指定 JSON 配置文件（见 `config.example.json`） | 无 |
| `--name <name>` | 本机显示名称 | 计算机名 |
| `--bind <addr>` | HTTP 监听地址 | `0.0.0.0` |
| `--port <port>` | HTTP 服务端口（窗口、API、传输共用） | `18080` |
| `--discovery-port <port>` | UDP 自动发现端口（仅 `--discover` 时生效） | `18081` |
| `--discover` / `--no-discover` | 开启 / 关闭 UDP 广播自动发现（开启后会广播本机名称/ID/端口） | **关闭** |
| `--room <code>` | 群组口令，仅同口令节点互认（`--discover` 时用于隔离不同团队/网段） | `default` |
| `--mode <open\|paired>` | 安全模式 | `open` |
| `--pin <pin>` | 启用 `paired` 模式并指定 6 位配对码 | 随机生成 |
| `--clipboard-sync` / `--no-clipboard-sync` | 开启 / 关闭自动剪贴板同步（开启后本机复制会自动发给已连接设备，并自动写入对方剪贴板） | **关闭** |
| `--window` / `--no-window` | 启动后是否自动打开桌面聊天窗口 | 打开 |
| `--download-dir <path>` | 接收文件保存目录（界面设置可覆盖，CLI 优先级最高） | `downloads` |
| `--cache-dir <path>` | 缓存目录（浏览器窗口配置 `ui-profile/`、上传临时 `.part`）；未显式指定时跟随 `--data-dir` 为 `<data_dir>/cache` | `<data_dir>/cache` |
| `--data-dir <path>` | 数据目录（`device_id`、`landrop.log`、`settings.json`） | `data` |
| `-h`, `--help` | 显示帮助 | — |

示例：

```bat
:: 办公区公共 Wi-Fi：开启配对码模式，换端口，换群组
landrop.exe --mode paired --pin 482913 --room design-team --port 18080

:: 只想当后台服务跑，不弹窗口
landrop.exe --no-window --port 18080

:: 需要旧版「自动发现 + 自动剪贴板同步」时显式开启（会向局域网广播本机信息）
landrop.exe --discover --clipboard-sync

:: 两台程序装在同一台机器上做联调（手动添加 127.0.0.1:18092 互连即可，不必开广播）
landrop.exe --name A --port 18090 --download-dir dl_a --data-dir data_a
landrop.exe --name B --port 18092 --download-dir dl_b --cache-dir cache_b --data-dir data_b
```

> 只有显式加 `--discover` 时才会绑定 UDP 发现端口；同一台机器上同时跑两个带 `--discover` 的实例时需用 `--discovery-port` 错开端口。

### 3.1 纯享版命令行参数（`landrop-pro.exe` / `landropw-pro.exe`）

| 参数 | 说明 | 默认值 |
| :--- | :--- | :--- |
| `--config <path>` | 指定 JSON 配置文件 | 无 |
| `--name <name>` | 本机显示名称 | 计算机名 |
| `--bind <addr>` | **加密传输**监听地址（只讲纯享版加密协议，不提供网页） | `0.0.0.0` |
| `--port <port>` | **加密传输**端口（仅可信桌面端可连接） | `18443` |
| `--clipboard-sync` / `--no-clipboard-sync` | 开启 / 关闭自动剪贴板同步（开启后本机复制会经加密通道发给在线可信设备） | **关闭** |
| `--window` / `--no-window` | 启动后是否自动打开桌面窗口（窗口 URL 带一次性启动令牌） | 打开 |
| `--tray` / `--no-tray` | 是否显示系统托盘图标（`landropw-pro.exe` 默认开启，`landrop-pro.exe` 默认关闭） | 按入口 |
| `--download-dir <path>` | 接收文件保存目录 | `downloads-pro` |
| `--cache-dir <path>` | 缓存目录（窗口 profile、上传临时文件） | `<data-dir>/cache` |
| `--data-dir <path>` | 数据目录（`device_id`、`identity.key`、`auth.json`、`trusted.json`、`landrop.log`） | `data-pro` |
| `-h`, `--help` | 显示帮助 | — |

说明：

- 纯享版**没有** `--discover` / `--discovery-port` / `--room` / `--mode` / `--pin`：不广播 UDP、不使用 PIN，这些参数即使传入也会被忽略（固定隐私模式）；
- **本机界面端口**不需要也不能配置：每次启动自动绑定 `127.0.0.1` 上一个随机空闲端口，仅本机回环可访问，并在日志中记录「本机界面服务：http://127.0.0.1:<端口>/」；
- 同一台机器联调两个纯享版实例（不同数据目录 / 加密端口 / 保存目录）示例：

```bat
landrop-pro.exe --name A --port 19443 --data-dir data-a --download-dir dl-a --no-tray
landrop-pro.exe --name B --port 19444 --data-dir data-b --download-dir dl-b --no-tray
:: 在 A 窗口点 + 生成配对码；在 B 窗口点 + 填 127.0.0.1:19443 与该配对码完成配对
```

> 纯享版窗口的 `data-pro/identity.key`（设备身份私钥，DPAPI 加密）、`auth.json`（主密码校验值）、`trusted.json`（可信设备公钥）都是关键安全文件：拷贝到新电脑时建议连同 `data-pro` 整个目录一起迁移（`identity.key` 由 Windows DPAPI 绑定当前用户，换用户/换机后需要重新配对）。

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

### 4.1 纯享版安全模型（仅桌面端 · 主密码 · 设备配对 · 端到端加密）

纯享版在简洁版基础上把「谁能打开界面」和「谁能和我通信」分别收紧到最小：

| 层次 | 措施 |
| :--- | :--- |
| 网络暴露面 | 界面服务只监听 `127.0.0.1` **随机端口**（非回环连接直接拒绝）；对局域网只开一个加密端口（默认 `18443/tcp`），只接受纯享版握手，HTTP 明文请求立即断开 |
| 界面打开 | 桌面窗口 URL 带**一次性启动令牌**（每次进程启动随机 64 位十六进制）；`GET /?launch=` 校验通过后下发 `HttpOnly; SameSite=Strict` 的 `ld_launch` Cookie 并立刻从地址栏移除；其余静态资源与全部 API 都要求该 Cookie，否则 `403 纯享版界面仅可通过桌面程序打开` |
| 登录 | 首次设置**本机主密码**（8–128 位），PBKDF2-HMAC-SHA256 120,000 次 + 16 字节随机盐，`auth.json` 只存盐与校验值；登录成功下发内存态 `ld_session`（32 字节随机，`HttpOnly`）；连续失败 5 次后递增锁定 30s→60s→…→300s；修改主密码使所有旧会话失效 |
| 自动锁定 | 闲置超过设定分钟数（默认 15，范围 5–240）会话失效：任意 API 返回 `401 locked`，SSE 下一轮检查到无活跃会话立即断开；前端清空内存中的消息/文件/设备数据并回到锁屏 |
| 禁用明文入口 | 简洁版的节点间明文 HTTP 接口（`/api/messages/ingest`、`/api/messages/delete`、`/api/peers/bye`、`/api/peers/manual`）在纯享版返回 `404`；带 `X-Landrop-Relay: 1` 的 `/api/files/upload` 返回 `403`，不存在任何服务端明文转发 |
| 设备身份 | 首次启动生成 ECDSA P-256 长期密钥，私钥以 `DPAPI`（`CryptProtectData`，附加熵 `landrop-pro-identity-v1`）加密存入 `identity.key`，绑定当前 Windows 用户；公钥 SHA-256 前 8 字节生成 16 位**设备指纹**供人工核对 |
| 设备互信 | 只能通过**一次性 6 位配对码**（5 分钟有效、一次消费、错误尝试上限）完成配对：临时 ECDH P-256 + 配对码派生的 HMAC 双向确认后，双方把对方静态公钥写入 `trusted.json`；之后每次连接都要求对方用该固定公钥对握手内容签名，**未配对设备、被移除的设备、冒充者一律在握手阶段被拒绝** |
| 端到端加密 | 会话密钥由临时 ECDH 共享密钥 + 握手摘要经 HKDF-SHA256 派生，双向独立密钥（`c2s`/`s2c`）；数据用 **AES-256-GCM** 加密，nonce 由方向前缀 + 严格递增序号组成（防重放/乱序），AAD 绑定帧头；文件按 64 KiB 加密块流式传输并在落盘前校验 SHA-256 |
| 落盘数据 | `data-pro/` 只保存：设备 ID、DPAPI 加密的身份私钥、主密码盐与校验值、可信设备公钥列表、日志（启动令牌已脱敏，不记录聊天内容/文件内容/口令） |

> 纯享版**不防**：本机已被完全控制（同用户权限的恶意程序可读 DPAPI、内存与接收文件）、对方设备本身被攻破、以及物理接触/屏幕偷看。它防的是：局域网内其它设备访问界面、未配对设备发消息/投文件、明文抓包、以及他人趁你离开电脑直接操作已解锁的窗口（自动锁定 + 手动锁定）。

---

## 5. 配置文件

复制 `config.example.json` 为 `config.json`，按需修改后用 `--config config.json` 启动。

配置优先级：**内置默认值 < 界面保存的 `<data_dir>/settings.json` < `--config` 配置文件 < 命令行参数**。
`config.json` 还可选填 `"cache_dir"`（省略时默认跟随 `data_dir` 为 `<data_dir>/cache`）：

```json
{
  "device_name": "",
  "http_port": 18080,
  "discovery_port": 18081,
  "bind_addr": "0.0.0.0",
  "room_code": "default",
  "security_mode": "open",
  "pin": "",
  "auto_clipboard_sync": false,
  "discovery": false,
  "max_clipboard_bytes": 1048576,
  "max_file_bytes": 2147483648,
  "max_messages": 200,
  "download_dir": "downloads",
  "data_dir": "data",
  "open_window": true,
  "tray": true
}
```

界面「设置」保存的 `<data_dir>/settings.json` 只包含可运行时热更新的字段，下次启动时在配置文件与命令行之前应用：

```json
{
  "device_name": "OFFICE-PC-01",
  "download_dir": "D:/LanDrop/downloads",
  "cache_dir": "D:/LanDrop/cache",
  "max_file_bytes": 2147483648,
  "max_messages": 200,
  "auto_clipboard_sync": false
}
```

> 设备名、上传大小上限、消息历史上限、自动剪贴板同步等仍可通过 `config.json` 或命令行调整，界面只保留最常用的保存目录、缓存目录与缓存清理；`settings.json` 损坏或不存在时会回退到默认值/配置文件。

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

- **剪贴板同步（默认关闭）**：关闭时不读取、不写入系统剪贴板。显式 `--clipboard-sync` 或页面开关打开后才会 250 ms 轮询 `GetClipboardSequenceNumber()`，序列号变化才读取 `CF_UNICODETEXT`；通过「序列号检测 + SHA-256 哈希去重 + 800 ms 抑制窗口」三重防回环，A→B→A 不会死循环。页面「推送」为手动单向发送，对方未开自动同步时只作为消息展示，不写入对方剪贴板；对方自动广播来的剪贴板在本机未开启自动同步时会被直接忽略。
- **文字消息**：窗口 `POST /api/messages` → 入历史 + SSE 实时推给本机所有页面 → 推送到目标设备（`to_id = all` 为全部已连接设备，否则只发指定节点）。**私聊同步投递并返回 `delivered` / `delivery_error`**，前端据此明确提示「已送达」或「未送达」，不再静默失败。
- **文件**：`POST /api/files/upload` 流式（64 KB 缓冲）先写入缓存目录 `tmp/.<id>.part` 并同步计算 SHA-256 → 通过则移动到保存目录（跨盘失败退回复制，删除临时文件）并广播 `file_ready`；带 `X-Target-Peer`（节点 ID 或 `all`）时由后台线程中继给目标节点（`X-LanDrop-Relay: 1` 防止中继回环）；目标为具体设备时附带 `X-Private-To` 私聊标记，两端 `FileMeta.to_id` 分别记录目标设备 / 接收方自身 ID，前端据此把文件只归入对应私聊。发送（中继）与接收（其它设备经中继/局域网发来）都通过 `TransferTracker`（`src/transfers.rs`）按块计数，节流推送 SSE `transfer` 事件（含方向、文件名、总量、已传、速度、状态、对方名称），`GET /api/transfers` 提供快照；本机界面直接上传由前端 XHR 进度显示，不重复计入接收进度。
- **自动发现（默认关闭）**：只有 `--discover` / 配置 `"discovery": true` 时才绑定 UDP `18081`，每 3 秒向 `255.255.255.255:18081` 广播 JSON beacon（含 device_id / 名称 / 端口 / room），12 秒无心跳标记离线；只接受同 `room_code` 且非自身的节点。默认不创建该 socket，不向外发送任何广播包。
- **手动添加设备**：`POST /api/peers/manual` 先探测对方 `/api/health`，能拿到真实 `device_id` 与设备名就以真实 ID 登记（保证私聊 `from_id/to_id` 与两端会话 ID 一致）；**探测失败直接返回 400 与原因**，不会再登记一个假在线节点。
- **单向连接自动登记**：收到未知设备发来的消息 / 文件时，接收端按 TCP 来源 IP 与对方自报端口（`sender_port` / `X-LanDrop-Sender-Port`）自动把发送方登记为手动节点并推送 `peer_update`，因此只在一端手动添加也能正常看到消息并直接回复（旧版本不发送端口字段时退回本机端口）。
- **桌面窗口**：启动后查找 Edge / Chrome，用 `--app=http://127.0.0.1:端口/` 启动独立应用窗口，profile 目录放在 `<cache_dir>/ui-profile`（默认 `data/cache/ui-profile`，不污染个人浏览器配置，也不会被浏览器扩展影响），并附加 `--disable-background-networking`、`--disable-component-update`、`--disable-default-apps`、`--disable-sync`、`--disable-extensions`、`--disable-background-mode`、`--disk-cache-size=52428800` 以降低后台占用；进程会记录窗口 PID，退出时按 PID 树结束，**不会影响用户其它浏览器窗口**。
- **彻底退出**：界面电源按钮 → `POST /api/shutdown`（仅回环地址可用）置位退出标志 → 主循环依次通知在线设备本机离线（`POST /api/peers/bye`，1.2 秒短超时）、关闭本程序启动的桌面窗口进程、移除托盘图标、等待 HTTP / 在线探测 / 发现问题线程收尾后进程退出；`landropw.exe` 托盘右键「退出 LanDrop」与 `landrop.exe` 的 `Ctrl+C` / 关闭控制台窗口走同一流程。
- **在线状态**：后台在线探测线程每 4 秒并行请求各已知节点 `/api/health`，变化时更新设备表并推送 SSE；对端正常退出会主动 bye，立即离线；任意入站消息/文件也会把发送方恢复为在线。
- **精简设置与缓存**：`/api/settings` 系列接口只接受本机回环来源。`GET /api/settings` 返回保存/缓存/数据目录、`settings_file`、`log_file` 与占用统计（`usage`：各目录字节数与文件数、磁盘剩余/总量，`data_bytes` 会扣除嵌套其中的缓存目录）；`POST /api/settings` 只接受 `download_dir` / `cache_dir`，校验后先写 `<data_dir>/settings.json.tmp` 再原子重命名为 `settings.json`，随后热更新 `Storage` 目录（`RwLock<PathBuf>`）并推送 `config_change`，已打开的设置弹窗自动重新加载；`POST /api/settings/clear-cache` 调用 `cleanup_cache` 清理浏览器缓存子目录与超过 1 小时的 `.part`；`POST /api/settings/open-folder` 用资源管理器打开对应目录。启动时 `startup_cleanup` 把旧的 `<data_dir>/ui-profile` 迁移到缓存目录并清理过期 `.part`，设备名通过 `LiveSettings` 热更新。
- **消息历史上限**：条数上限默认 200 之外，内容总字节封顶 8 MiB，超出时从最旧消息开始淘汰（至少保留 1 条），并同步回退 `latest_clipboard`。

### 6.1 纯享版加密与配对协议（`src/private/secure.rs`）

纯享版局域网端口（默认 18443/tcp）只讲一种协议：长度前缀握手 JSON + 加密帧；**不响应任何 HTTP 请求**（实测 `curl http://<IP>:18443/` 被直接 reset、0 字节响应）。密码学原语全部由 Windows CNG（`bcrypt.dll`：ECDH P-256 / ECDSA P-256 / AES-256-GCM / 随机数）与 DPAPI（`crypt32.dll`）提供，HMAC / HKDF / PBKDF2 / SHA-256 为纯 Rust 实现（零第三方依赖，单元测试含 RFC 4231 / 5869 / 6070 向量）。

```text
握手消息 = [u32 大端长度][UTF-8 JSON]（单条 ≤ 16 KiB）
加密帧   = [type u8][seq u64 BE][ct_len u32 BE][ciphertext][GCM tag 16]
           nonce = 方向前缀(4) || seq(8 BE)，AAD = 13 字节帧头，seq 从 0 严格递增
           type: 1=JSON RPC  2=文件块(64 KiB)  3=FINISHED   （单帧密文 ≤ 4 MiB）
```

**① 配对（PAIR）**：`pair_req{t:"pair_req", proto, device_id, name, listen_port, static_pub, eph_pub, nonce}` → 服务端先校验自己是否有活动配对码且未超尝试上限，生成临时 ECDH 密钥，回 `pair_resp{...auth}`；双方计算

```text
pair_key = HKDF-SHA256(ECDH(a_eph, b_eph), salt = a_nonce || b_nonce,
                       info = "landrop-pro-pair-key-v1|" + 6位配对码, len = 32)
auth_b   = HMAC-SHA256(pair_key, "landrop-pro-pair-v1|a_static|b_static|a_eph|b_eph|a_nonce|b_nonce|server")
auth_a   = HMAC-SHA256(pair_key, "…|client")
```

客户端校验 `auth_b` 后回 `pair_confirm{auth_a}`；服务端校验通过才 `consume()` 配对码，把对方 `device_id / name / static_pub / ip / port / fingerprint` 写入 `trusted.json`，回 `pair_ok`。任何一步失败都会记录尝试（错误 5 次或收到 10 次请求即作废配对码）。

**② 会话握手（HELLO）**：`hello{t:"hello", proto, device_id, name, listen_port, eph_pub, nonce, sig}`，其中 `sig` 是用本机静态 ECDSA 私钥对 `"landrop-pro-hello-v1|role|device_id|listen_port|hex(eph_pub)|hex(nonce)"` 的签名。服务端先在 `trusted.json` 里查到该 `device_id` 的固定公钥并验签——**未登记设备直接 `{"t":"error","error":"untrusted device"}`，签名不符 `authentication failed`**；通过后回自己的 `hello`（同样带签名），双方互验后导出会话密钥：

```text
transcript = SHA-256("landrop-pro-session-v1|client_id|server_id|c_eph|s_eph|c_nonce|s_nonce")
KM         = HKDF-SHA256(ECDH(c_eph, s_eph), salt = transcript,
                         info = "landrop-pro-session-keys-v1", len = 64)
c2s_key = KM[0..32]   s2c_key = KM[32..64]
nonce 前缀 = SHA-256("c2s|" 或 "s2c|" + hex(transcript))[0..4]
```

密钥派生完成后双方各发一个 `TYPE_FINISHED` 帧（内容 `finished`）确认，握手完成。

**③ RPC（每个连接只处理一个请求，短连接）**：

| op | 请求 | 服务端行为 |
| :--- | :--- | :--- |
| `ping` | `{op:"ping"}` | 返回 `device_id / device_name / listen_port`（在线探测用，1.2 秒超时并 0.3 秒间隔轮询） |
| `message` | `{op:"message", manual, message:{id, from_id, from_name, to_id, content, kind, sha256, ts}}` | 校验内容非空、大小 ≤ `max_clipboard_bytes`、`sha256` 一致、按 `id` 去重；写入消息历史并推 SSE（剪贴板消息受自动同步开关约束：未开启且非手动 → `ignored`） |
| `recall` | `{op:"recall", id}` | 删除对应消息并推 `message_deleted` |
| `file` | `{op:"file", name, from_id, from_name, sha256, size, private_to}` + 若干 `TYPE_FILE_CHUNK` 帧 | 校验大小 ≤ `max_file_bytes`；`FrameReader` 边解密边交给 `Storage::save_stream` 写 `.part` 并同步 SHA-256，校验通过后原子落盘、推 `file_ready`；`private_to` 非空时 `to_id` 记为接收方自身 ID（私聊文件隔离） |
| `bye` | `{op:"bye"}` | 把对端标为离线并推 `peer_update` |
| 其它 | — | `{ok:false, error:"unknown op: …"}` |

**④ 本机界面与守护层（`src/private/ui.rs`）**：界面服务绑定 `127.0.0.1:0`（随机端口），`ProGuard::authorize` 在 `server.rs` 路由之前执行：非回环 → `403`；`GET /` 需启动令牌（`?launch=` 或 `ld_launch` Cookie）否则 `403`；静态资源与全部 API 需 `ld_launch` Cookie；解锁前仅放行 `/api/health`、`/api/auth/status`、`/api/auth/setup`、`/api/auth/login` 与 `/api/shutdown`（仅回环）；其余需有效 `ld_session`（Cookie 或 `X-Landrop-Session` 头）否则 `401 {"ok":false,"error":"locked"}`。`ProGuard::handle_route` 接管 `/api/auth/*`、`/api/pro/info`、`/api/pro/pair/*`、`DELETE /api/pro/trusted/{id}`，其余请求交回 `server.rs` 原路由（`/api/messages`、`/api/files`、`/api/events`、`/api/settings*` 等直接可用）。`server.rs` 通过 `Guard` / `PeerPlane` 两个 trait（依赖倒置）与纯享版解耦：纯享版把「已配对/在线设备列表、消息/剪贴板/文件/撤回投递、在线探测、离线通知」全部改为走加密通道，简洁版则保持原有 HTTP 实现不变。

**⑤ 自动锁定与 SSE**：`handle_sse` 每轮循环检查 `guard.any_session_active()`，会话全部失效后立即退出循环关闭连接；前端在 `api()` 收到 `401 locked` 或 SSE 重连探测收到 `401` 时调用 `handleLocked()`：断开 SSE、清空内存数据、显示锁屏。

### 目录结构

```text
landrop/
├── Cargo.toml                 # 零外部依赖，release 开 LTO + strip；feature `private` = 纯享版
├── config.example.json        # 配置模板
├── DESIGN.md                  # 完整设计方案（架构 / 协议 / 分工 / 实施状态）
├── README.md
├── src/
│   ├── main.rs                # 简洁版控制台入口 landrop.exe（薄包装）
│   ├── bin/landropw.rs        # 简洁版无黑窗入口 landropw.exe（Windows GUI 子系统）
│   ├── bin/landrop_pro.rs     # 纯享版控制台入口 landrop-pro.exe（需 --features private）
│   ├── bin/landropw_pro.rs    # 纯享版无黑窗入口 landropw-pro.exe（需 --features private）
│   ├── app.rs                 # 应用装配：参数解析、线程装配、剪贴板推送循环、托盘接入、诊断日志、桌面窗口启动、消息框、优雅退出
│   ├── tray.rs                # 系统托盘图标（Win32 FFI：菜单、图标绘制、TaskbarCreated 重建、单实例窗口唤醒）
│   ├── runtime.rs             # 进程级退出标志（供 /api/shutdown 置位）
│   ├── lib.rs                 # 库入口（供四个二进制与集成测试复用）
│   ├── config.rs              # 配置加载与 CLI 解析（Edition 版本分层：Simple / Private）
│   ├── settings.rs            # 精简设置与缓存：设备名热更新、目录占用/磁盘空间、settings.json 原子写入、过期 .part 与浏览器缓存清理、旧 profile 迁移
│   ├── protocol.rs            # 数据结构、零依赖 JSON、SHA-256、ID、本机 IP 探测
│   ├── discovery.rs           # UDP 广播发现 / 心跳 / 离线淘汰 / 手动节点
│   ├── clipboard.rs           # Win32 剪贴板 + 三重防回环 + MockClipboard
│   ├── storage.rs             # 消息环形缓冲（条数 + 8 MiB 字节双上限）、按会话删除/清空消息、文件索引（含 to_id 定向标记）、文件名清洗、缓存 tmp 落盘后移入保存目录
│   ├── transfer.rs            # 简洁版节点间 HTTP 客户端（文字 / 撤回 / 剪贴板 / 流式文件 / 健康与存活探测 / 离线通知）
│   ├── server.rs              # HTTP/1.1 + SSE 服务端、路由、鉴权、上传下载；PeerPlane / Guard 扩展点（纯享版在此注入）
│   ├── web.rs                 # 内嵌静态资源（include_str!）
│   └── private/               # 纯享版（仅 feature `private` 编译，简洁版二进制不含）
│       ├── mod.rs             # ProContext 运行时上下文 + PeerPlane 实现（加密通道投递）+ 装配 state
│       ├── crypto.rs          # Windows CNG FFI（ECDH/ECDSA/AES-256-GCM/随机数）+ DPAPI + HMAC/HKDF/PBKDF2/SHA-256
│       ├── identity.rs        # 设备身份密钥（DPAPI）、指纹、配对码管理器（5 分钟/一次性/尝试上限）、可信设备存储
│       ├── auth.rs            # 本机主密码（PBKDF2 120,000）、失败锁定、内存会话、启动令牌、自动锁定
│       ├── secure.rs          # 配对、双向认证握手、会话密钥派生、AES-256-GCM 加密帧、RPC、在线探测、离线通知
│       ├── ui.rs              # ProGuard 守护层（回环 + 启动令牌 + 会话）与纯享版专属接口（认证/配对/可信设备/信息）
│       └── runner.rs          # 纯享版装配与启动：加密监听 + 127.0.0.1 随机端口 UI + 托盘 + 窗口 + 优雅退出
├── web/                       # QQ 风格聊天工作台（内嵌进 exe，无外网依赖；简洁版与纯享版共用，按 edition 分支）
│   ├── index.html             # 双栏结构：会话列表 + 聊天区 + 精简设置弹窗 + PIN 弹窗 + 纯享版锁屏 / 配对弹窗 / 安全设置区
│   ├── styles.css             # 全部视觉样式（CSS 变量、圆角卡片、气泡、响应式、锁屏/配对/可信设备样式）
│   └── app.js                 # 会话/消息/文件/上传队列（最多并发 2）/SSE/鉴权/设置弹窗/纯享版锁屏·配对·安全设置（原生 JS，IIFE）
├── tests/
│   ├── integration_tests.rs   # 简洁版双节点回环集成测试（27 个用例）
│   └── private_tests.rs       # 纯享版集成测试（4 个用例，仅 --features private 编译）
└── dist/
    ├── landrop.exe            # 简洁版：带控制台窗口
    ├── landropw.exe           # 简洁版：无黑窗（GUI 子系统）
    ├── landrop-pro.exe        # 纯享版：带控制台窗口
    └── landropw-pro.exe       # 纯享版：无黑窗（GUI 子系统）
```

---

## 7. HTTP API 一览

| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `GET` | `/` `/styles.css` `/app.js` | 内嵌聊天工作台 |
| `GET` | `/api/health` | 节点信息（`device_id`、端口、`auth_required`、`auto_clipboard_sync`、`discovery`、`lan_urls` 等），公开路由 |
| `GET` | `/api/peers` | 已知节点列表（含在线状态、真实 `device_id`） |
| `POST` | `/api/peers/manual` | 手动登记节点 `{ip, http_port}`，先探测 `/api/health` 拿真实 `device_id` 与名称；连不上返回 400 |
| `POST` | `/api/peers/bye` | 对端退出通知 `{device_id}`：立即标记该节点离线并推送 `peer_update`（仅接受该节点登记 IP 或回环来源） |
| `GET` | `/api/messages` | 最近 200 条文字/剪贴板历史 |
| `POST` | `/api/messages` | 发送文字 `{content, to_id, kind}`，`to_id` 为 `all` 或节点 ID；返回 `{ok, message, queued_peers, delivered, delivery_error}`（私聊同步确认送达） |
| `POST` | `/api/messages/ingest` | 节点间投递入口（按消息 ID 去重）；发送方可带 `sender_port` 供接收端登记会话；未开自动剪贴板同步时忽略非手动的剪贴板消息 |
| `DELETE` | `/api/messages/{id}` | 删除一条消息；自己发出的同时异步通知对端撤回，返回 `{ok, deleted, recall_targets}` |
| `POST` | `/api/messages/delete` | 节点间撤回入口 `{id}`：对端删除对应消息并推送 `message_deleted` |
| `POST` | `/api/messages/clear` | 清空会话消息 `{to_id}`（`all` = 群聊，其它为对端 ID）；仅本机，返回 `{ok, to_id, cleared}` |
| `POST` | `/api/clipboard/push` | 手动推送本机剪贴板 `{to_id}`（带 `X-LanDrop-Clipboard-Manual: 1`，对方一定作为消息展示） |
| `GET` | `/api/clipboard/current` | 最近一次剪贴板同步记录 |
| `POST` | `/api/clipboard/toggle` | 开关自动同步 `{enabled}` |
| `GET` | `/api/files` | 文件列表（每项含 `to_id`：空 = 群聊广播，非空 = 定向私聊接收方） |
| `GET` | `/api/transfers` | 文件传输进度快照（进行中与刚结束的发送 / 接收：`id`、`direction`、`name`、`total`、`done`、`speed`、`status`、`peer_name` 等） |
| `POST` | `/api/files/upload` | 流式上传，Header：`X-Filename`（百分号编码）、`X-Sha256`（可选）、`X-Target-Peer`（节点 ID 或 `all`）、`X-From-Id/Name`、`X-Private-To`（中继私聊标记）、`X-LanDrop-Relay`、`X-LanDrop-Sender-Port` |
| `GET` | `/api/files/{id}/download` | 下载（附件形式，`paired` 模式需带 `?token=`） |
| `GET` | `/api/files/{id}/raw` | 图片内联预览（仅 png/jpg/gif/webp/bmp/ico，`Content-Disposition: inline` + sandbox CSP；其它类型返回 415） |
| `DELETE` | `/api/files/{id}` | 删除索引与磁盘文件 |
| `GET` | `/api/events` | SSE：`peer_update` / `peers` / `message` / `message_deleted` / `messages_cleared` / `clipboard` / `file_ready` / `file_deleted` / `config_change` / `transfer`（文件传输进度） |
| `GET` | `/api/settings` | **仅本机**：保存/缓存/数据目录、`settings_file`、`log_file` 与占用统计 `usage`（各目录大小/文件数、磁盘剩余与总量） |
| `POST` | `/api/settings` | **仅本机**：修改 `{download_dir?, cache_dir?}`，校验后原子写入 `settings.json`，热更新目录并推送 `config_change`；非法目录返回 400 且无副作用 |
| `POST` | `/api/settings/clear-cache` | **仅本机**：清理浏览器缓存与超过 1 小时的 `.part`，返回 `{ok, removed, freed_bytes, cache_bytes}` |
| `POST` | `/api/settings/open-folder` | **仅本机**：`{which: "downloads" / "cache" / "data"}` 打开对应目录，未知目标返回 400 |
| `POST` | `/api/shutdown` | 停止本机服务、关闭本程序启动的聊天窗口与托盘图标并退出程序；**仅接受本机回环地址**，其它地址返回 `403` |

`paired` 模式下通过 `X-Landrop-Token` 请求头、`landrop_token` Cookie 或 `?token=` 查询参数携带 PIN。
> 前端只订阅 `message`（不再单独订阅 `clipboard`），因为两者携带同一条消息体，重复订阅会导致剪贴板消息渲染两次。

### 7.1 纯享版专属接口与访问控制

纯享版本机界面（`127.0.0.1` 随机端口）在 `server.rs` 原有路由之前加了守护层，并在其上提供以下专属接口（完整表仅列纯享版新增部分；`/api/peers`、`/api/messages`、`/api/files*`、`/api/transfers`、`/api/events`、`/api/clipboard/*`、`/api/settings*`、`/api/shutdown` 与简洁版路径一致，但设备列表与投递全部改走加密通道）：

| 方法 | 路径 | 认证要求 | 说明 |
| :--- | :--- | :--- | :--- |
| `GET` | `/` | 启动令牌（`?launch=` 或 `ld_launch` Cookie） | 返回纯享版界面；带正确 `?launch=` 时同时下发 `Set-Cookie: ld_launch=<token>; HttpOnly; SameSite=Strict; Path=/`；无令牌 `403 纯享版界面仅可通过桌面程序打开` |
| `GET` | `/styles.css` `/app.js` | `ld_launch` Cookie | 界面静态资源（解锁前即可加载） |
| `GET` | `/api/health` | `ld_launch` Cookie | `{ok, proto, version, edition:"pro", secure:true, device_id, device_name, http_port:<加密端口>, discovery_port:0, auth_required:true, auto_clipboard_sync, discovery:false, lan_url:null, lan_urls:[]}` |
| `GET` | `/api/auth/status` | `ld_launch` Cookie | `{ok, edition:"pro", initialized, authenticated, auto_lock_minutes, device_name}` |
| `POST` | `/api/auth/setup` | `ld_launch` Cookie | 首次设置主密码 `{password}`（已初始化返回 `409`）；成功下发 `ld_session` Cookie |
| `POST` | `/api/auth/login` | `ld_launch` Cookie | `{password}`；错误 `401`，锁定中 `429`（提示还需等待秒数）；成功下发新的 `ld_session` Cookie |
| `POST` | `/api/auth/logout` | 启动 Cookie + 会话 | 注销当前会话并清除 `ld_session` Cookie（`Max-Age=0`） |
| `POST` | `/api/auth/change-password` | 启动 Cookie + 会话 | `{current, new_password}`；成功换发新会话 Cookie，其它旧会话全部失效 |
| `POST` | `/api/auth/auto-lock` | 启动 Cookie + 会话 | `{minutes}`（5–240 整数）→ `{ok, auto_lock_minutes}` |
| `GET` | `/api/pro/info` | 启动 Cookie + 会话 | `{ok, edition, device_id, device_name, fingerprint, lan_port, lan_ips, pairing:{active, code?, expires_in?}, trusted:[…], auto_lock_minutes}` |
| `POST` | `/api/pro/pair/start` | 启动 Cookie + 会话 | 生成一次性 6 位配对码 → `{ok, code, expires_in, lan_port, lan_ips}`（5 分钟有效） |
| `POST` | `/api/pro/pair/cancel` | 启动 Cookie + 会话 | 取消当前配对码 → `{ok:true}` |
| `POST` | `/api/pro/pair/connect` | 启动 Cookie + 会话 | `{address:"IP:端口" 或 "IP", port?, code}` → 与对方加密握手并配对 → `{ok:true, peer:{…}}`；码错误/过期/不可达返回 `400` 及原因 |
| `DELETE` | `/api/pro/trusted/{device_id}` | 启动 Cookie + 会话 + 回环 | 移除可信设备 → `{ok, removed}` 并推送最新 `peers` |
| `POST` | `/api/shutdown` | 启动 Cookie（无需解锁） | 锁屏状态下也可从桌面窗口退出程序；仍只接受回环地址 |

纯享版**禁用**（返回 `404`）：`POST /api/messages/ingest`、`POST /api/messages/delete`、`POST /api/peers/bye`、`POST /api/peers/manual`；`POST /api/files/upload` 携带 `X-Landrop-Relay: 1` 返回 `403`。未解锁时调用其它接口一律 `401 {"ok":false,"error":"locked"}`。

---

## 8. 构建与测试

要求：Rust 1.75+（开发环境 `rustc 1.101.0`），无任何第三方 crate，离线可编译。

```bat
cd landrop
cargo test --offline                                            :: 简洁版：49 单元测试 + 28 集成测试
cargo build --release --offline                                 :: 简洁版：landrop.exe / landropw.exe（约 945 KB）

cargo test --offline --features private                         :: 纯享版：63 单元（含 14 个 private 单测）+ 28 集成 + 4 纯享版集成
cargo build --release --offline --features private ^
  --bin landrop-pro --bin landropw-pro                          :: 纯享版：landrop-pro.exe / landropw-pro.exe（约 1.13 MB）
```

集成测试在单进程内启动两个真实 HTTP 节点，覆盖：文字广播与 SSE、投递幂等去重、剪贴板推送与防回环、剪贴板开关、**隐私默认值（关闭广播与自动剪贴板）**、**未开自动同步时忽略对方自动剪贴板**、**单向手动添加仍送达且接收端自动登记发送方**、**不可达节点拒绝登记**、流式文件校验/清洗/超限/同名编号、**传输进度（接收方向 `transfer` 事件 transferring→done、总量/已传/速度、`/api/transfers` 快照、本机上传不重复计入接收进度）**、路径穿越、文件中继、**私聊文件隔离（X-Private-To 标记、两端 to_id、群/私聊互不串）**、**图片内联预览（inline + CSP，非图片 415）**、**消息删除/撤回同步到对端、对方删除仅本机**、**按会话清空消息**、**在线状态（bye 立即离线、入站消息恢复在线、存活探测）**、下载与删除、paired 鉴权（Header/Cookie/Query）、手动节点探测与私聊往返、内嵌前端契约（事件名 + 关键 DOM id + 设置接口 + 上传并发上限 + 退出接口 + 传输面板 / 粘贴任意文件）、**精简设置（查询 / 修改目录热生效并持久化 / 非法目录拒绝且无副作用 / 清理缓存只删浏览器缓存与过期 `.part` / 打开目录拒绝未知目标）**、SSE 实时流、本机退出接口、非法请求处理；单元测试另覆盖单实例健康探测、剪贴板历史上限、消息删除与按会话清空、节点在线状态切换、托盘图标像素与窗口标题、启动失败提示层契约、隐私模式启动横幅、目录占用递归统计、`settings.json` 读写往返、过期 `.part` 与缓存清理范围、配置优先级（`settings.json` < `--config` < 命令行）、`--cache-dir` 默认跟随 `--data-dir`、运行时切换目录/上限立即生效、消息历史总字节封顶、**传输跟踪器（开始 / 推进 / 完成 / 失败、节流事件、快照、`ProgressReader` 计数）**等。

**纯享版测试（`cargo test --offline --features private`）**：

- 单元测试 14 个（`src/private/`）：HMAC-SHA256（RFC 4231）、HKDF-SHA256（RFC 5869）、PBKDF2-HMAC-SHA256（RFC 6070 风格向量）、十六进制与常量时间比较、CNG 随机数/ECDH 共享一致/ECDSA 验签与篡改失败/AES-256-GCM 往返与篡改失败、DPAPI 往返、设备身份持久化与签名验证、可信设备存储往返与在线状态、配对码过期/尝试上限/错误次数、主密码设置/登录/登出/改密/失败递增锁定/自动锁定持久化、启动令牌绑定进程、纯享版启动横幅内容；
- 集成测试 4 个（`tests/private_tests.rs`，真实拉起纯享版节点：`127.0.0.1` 随机端口 UI + 加密监听端口）：
  1. `private_edition_defaults_are_isolated_from_simple_edition`：两个版本的默认端口/数据目录/下载目录/设备 ID 完全隔离；
  2. `pro_ui_only_opens_from_desktop_launch_token_and_requires_password`：无令牌/错令牌 403 → 正确令牌 200 + `HttpOnly; SameSite=Strict` 启动 Cookie → 静态资源 200 → `health` 为 `edition:"pro"`、`secure:true`、`lan_url:null` → 未初始化时其它接口 401 `locked` → 首次设置主密码下发会话 → 已认证可访问 `/api/peers`、`/api/pro/info` → 重复 setup 409 → 简洁版明文入口全部 404、`X-Landrop-Relay` 上传 403 → 配对码生成/取消 → 登出后 401 → 错密码 401 / 正确密码 200 重新下发会话；
  3. `pro_pairing_and_end_to_end_encrypted_transfer`：无配对码/错配对码拒绝 → 正确配对码配对（双向记录静态公钥/指纹/端口，配对码一次性消费不可复用）→ 加密端口对 HTTP 明文不返回网页 → 加密消息 B→A（内容/SHA-256/去重）→ `ping` 与并行在线探测 → 加密文件 B→A（200 KiB 跨多个 64 KiB 加密块，落盘 SHA-256 一致；发送方与接收方均记录到 send / receive 的 `done` 传输进度与总大小；定向私聊文件 `to_id` 正确；篡改内容被拒绝不落盘）→ 撤回同步删除 → 未知 op 报错 → 移除信任后对方握手被拒绝；
  4. `pro_sse_requires_session_and_closes_when_locked`：仅启动 Cookie 时 SSE 401；带会话建立 `text/event-stream` 并收到事件；会话失效（等同锁定）后 SSE 自动断开。

---

## 9. 防火墙与常见问题

**放行端口**（以管理员身份运行一次即可，端口改成自己的）：

```bat
:: 必需：接收消息 / 文件（不开放则别人连不上你，表现为「无法连接」或「未送达」）
netsh advfirewall firewall add rule name="LanDrop TCP" dir=in action=allow protocol=TCP localport=18080
:: 可选：只有显式加 --discover 才需要
netsh advfirewall firewall add rule name="LanDrop UDP" dir=in action=allow protocol=UDP localport=18081

:: 纯享版：只需放行加密端口（默认 18443）；界面端口只监听 127.0.0.1，不需要也不能在防火墙上放行
netsh advfirewall firewall add rule name="LanDrop Pro TCP" dir=in action=allow protocol=TCP localport=18443
```

| 现象 | 排查 |
| :--- | :--- |
| 启动后没有弹出聊天窗口 | 是否加了 `--no-window`；机器上是否装了 Edge / Chrome（都没有时会用默认浏览器打开带地址栏的页面）；也可手动打开控制台打印的地址 |
| 不想看到黑色命令窗口 | 改用 `landropw.exe`（无控制台版本）；停止程序用聊天窗口左上角电源图标「退出」 |
| 双击 `landropw.exe` 没有反应 | 多半是 18080 端口被其它程序占用（会弹出系统消息框说明原因），或首次启动时被安全软件拦截；先看 `data/landrop.log` 最后几行，或改用 `landrop.exe` 看控制台输出 |
| 窗口停在「加载中… / 正在连接…」，按钮点不动、也退不出 | 新版本会在页面弹出可见的错误说明（无法连接服务 / 浏览器版本过低）并带「重试连接」按钮；**无论如何都可以右键任务栏通知区域的 LanDrop 托盘图标 →「退出 LanDrop」**。若没有托盘图标（例如用旧版 `landrop.exe` 启动），按 `Ctrl+Shift+Esc` 结束 `landrop.exe` / `landropw.exe` 后升级到 v0.2.0。常见诱因：① 那台电脑没有 Edge/Chrome，默认浏览器是 IE 等旧内核；② 端口 18080 被其它程序占用导致服务未启动；③ 残留的极旧版本实例。排查请看 `data/landrop.log` |
| 关掉聊天窗口后程序还在运行 | 这是设计行为：服务与托盘在后台继续；需要**彻底退出**请右键托盘图标 →「退出 LanDrop」，或托盘左键重新打开窗口后点电源「退出程序」（会同时关闭窗口、移除托盘并通知对方离线） |
| 退出后窗口还留着 / 进程还在 / 对方一直显示在线 | v0.2.0 起退出会自动关闭本程序打开的聊天窗口（按记录的 PID 树结束）并通知在线设备本机离线；若仍看到旧窗口，多为旧版本残留，先结束旧进程并用新版启动一次 |
| 想删除聊天记录 / 删错了消息 | 鼠标移到消息上点「删除/撤回」：自己发出的点「撤回」会通知对方同步移除，对方发来的删除只清本机；聊天区右上角垃圾桶可清空当前会话全部消息（仅本机，不动文件） |
| 发送图片后对方看不到缩略图 | 图片走文件通道，对方需为 v0.2.0（或至少支持 `/api/files/{id}/raw`）；png/jpg/gif/webp/bmp/ico 会显示缩略图，其它格式（含 svg）按普通文件卡片显示 |
| 窗口没有地址栏以为打不开其它页面 | 这是应用模式的正常表现；需要浏览器窗口时用浏览器打开地址即可 |
| 另外一台电脑安装了，但**搜不到对方** | v0.2.0 **默认关闭 UDP 广播发现（隐私模式）**，双方列表为空是正常的：在对方窗口左上角点一下复制地址（如 `192.168.x.x:18080`），在本机点会话列表右上角 `+`，填 IP 与端口连接。若想自动发现，两端都加 `--discover` 启动（会向局域网广播本机名称/ID） |
| 填了 IP 点「连接」提示无法连接 | 对方程序没启动、IP 或端口填错、不在同一网段、或对方防火墙未放行 TCP 18080；给对方加一条入站规则（见上方命令）后重试 |
| **发送消息对方收不到 / 提示未送达** | ① 看发送后提示：v0.2.0 会明确显示「已送达」或「未送达」；② 对方必须已启动 LanDrop 且放行 TCP 18080；③ 两端都升级到 v0.2.0（新版接收端会自动登记发送方并显示会话；旧版需要对方也手动 `+` 添加你的 IP 才能看到私聊）；④ IP 变化后需重新添加；⑤ `paired` 模式两端 PIN 需一致；⑥ 若提示「未送达」，看对方 `data/landrop.log` 是否有请求记录 |
| 对方列表为空 | 看左上角状态是否「已连接」；默认隐私模式不广播，点 `+` 手动填对方 IP:端口（仅想自动发现才需加 `--discover`） |
| 剪贴板不同步 / 不想被自动同步 | v0.2.0 **默认关闭**自动同步；需要时点左下角开关或加 `--clipboard-sync`，或直接点「推送」手动发送当前剪贴板。开启自动同步后两端都要开启，内容限纯文本且不超过 1 MB。对方手动推送的剪贴板消息默认只显示、不会改写你的剪贴板 |
| 启动报端口被占用 | 已有实例在跑或端口冲突，用 `--port` 换端口 |
| `paired` 模式一直弹 PIN | PIN 输错，看控制台打印的 `配对 PIN`；两台机器互推要求两端 PIN 相同 |
| 大文件传一半失败 | 检查 `max_file_bytes`、磁盘空间与网络；失败会清理 `.part`，重试即可 |
| 想改接收文件的保存位置 / 清理缓存 | 在本机窗口点「设置」修改保存目录或缓存目录并保存（立即生效、重启沿用），或在「设置」里查看占用后点「清理缓存」；也可用 `--download-dir` / `--cache-dir` 指定。设置按钮与设置接口仅本机可用 |
| 缓存目录占用太大 / 可以删吗 | 缓存目录只放浏览器窗口配置与上传临时文件，点「设置 → 清理缓存」即可安全释放（只删浏览器可再生的缓存目录与超过 1 小时的 `.part`，不会影响接收文件、设备 ID、日志与设置）；不要手工删除 `ui-profile/Default`，也不要把缓存目录设为数据目录的上级（服务端会拒绝） |
| 想调整窗口为独立浏览器 profile | 窗口数据在 `<cache_dir>/ui-profile`（默认 `data/cache/ui-profile`），删除它可重置窗口尺寸与页面本地记录（含记住的 PIN 和文件目标记录）；旧版的 `data/ui-profile` 会在启动时自动迁移过来 |
| 纯享版：浏览器打开界面地址提示 `403 纯享版界面仅可通过桌面程序打开` | 设计如此：纯享版界面只允许桌面程序用一次性启动令牌打开的窗口访问；请从托盘图标或重新启动程序打开窗口（启动令牌不落日志，无法手工拼 URL） |
| 纯享版：其它电脑浏览器打开 `http://<本机IP>:18443` 没有网页 / 连接被重置 | 设计如此：18443 是端到端加密协议端口，只接受已配对设备的加密握手，不响应 HTTP；界面端口只监听 `127.0.0.1`，局域网无法访问 |
| 纯享版：配对失败 / 配对码无效 | 配对码 5 分钟有效且仅可使用一次，需在发起方重新「生成配对码」；对方地址填 `IP:端口`（默认 18443）；双方都要是 v0.3.0 纯享版且放行 TCP 18443 |
| 纯享版：配对成功但对方显示离线 / 消息提示未送达 | 对方程序未启动、被防火墙拦截、IP 变化或对方在「设置 → 安全」里移除了你的可信设备；重新配对即可 |
| 纯享版：忘记主密码 | 无法找回。退出程序后删除 `data-pro\auth.json` 再启动，会重新进入「设置主密码」；`identity.key` 与 `trusted.json` 不受影响（已配对设备仍可信） |
| 纯享版：换电脑 / 重装系统后对方不认我了 | `identity.key` 由 Windows DPAPI 绑定当前用户，换机或换用户后身份会重新生成，需要和对方重新配对 |
| 纯享版：能否和简洁版同时装在一台电脑 | 可以：可执行文件、默认端口（18080 vs 18443）、数据目录（`data` vs `data-pro`）、保存目录（`downloads` vs `downloads-pro`）全部隔离，互不影响 |

**已知边界**：

- 剪贴板只处理纯文本 `CF_UNICODETEXT`（不传图片/富文本/复制的文件路径），且**默认关闭自动同步 / 自动写入**，仅在手动点击「推送」或显式开启自动同步时使用；界面内 `Ctrl+V` 粘贴文件/截图走的是浏览器剪贴板，不受此限制；
- 文件按单文件流式传输（可多选，文件夹请先打包）；不做断点续传、限速；传输面板速度在传输中为滑动平均、完成后为全程平均（很快完成的小文件可能只显示平均速度）；
- 私聊消息与私聊文件在两端都只出现在对应私聊会话，群聊记录不混入（两端均以 `to_id` 判定，见 §6）；
- 消息与文件索引保存在内存中（重启后历史清空，已落盘的接收文件仍保留在接收目录）；历史除条数上限外还有 8 MiB 总字节封顶；
- 界面设置只暴露保存目录、缓存目录与缓存清理（设备名、上传上限、历史上限等仍用配置文件/命令行调整）；设置接口只允许本机回环地址，其它设备无法远程修改；
- `landropw.exe` 默认最小化到**系统托盘**（单实例 + 托盘图标 + 右键退出）；开机自启仍可用「启动」文件夹快捷方式实现；
- 诊断日志只保留最近约 512 KB（`<data_dir>/landrop.log`），不记录聊天内容与文件内容；纯享版日志同样不记录启动令牌、主密码与会话令牌；
- 纯享版：消息与文件只在已配对设备之间经加密通道传输，**不做离线消息队列**（对方离线时消息只留在本机，不会在对方上线后补发，与简洁版一致）；文件仍为单文件流式、不做断点续传；跨 NAT / 跨网段（非同一局域网）无法直连；主密码只保护本机界面解锁与会话，忘记无法找回；不提供手机端或网页端。

---

## 作者

- [@crizizhao-netizen](https://github.com/crizizhao-netizen)
