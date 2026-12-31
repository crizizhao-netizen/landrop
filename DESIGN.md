# 局域网免登录剪贴板与文件快传工具（LanDrop）设计方案

## 1. 需求理解与核心结论

针对"同一局域网内多台电脑复制、粘贴、传文件仍依赖 U 盘"的痛点，本方案设计一款**免注册、免登录、开箱即用、支持多端互通**的局域网快传工具。

> [!TIP]
> **关于"发送文字是不是更快速便捷"的结论：**
> **是的。** 实际高频办公/开发场景中，约 80% 的跨机交互是短文本（链接、命令、账号配置、代码片段、报错信息）和截图，剩余 20% 才是大文件。因此本方案采用 **「实时剪贴板同步 + 快捷文字消息 + 流式文件/文件夹传输」三位一体** 的设计：
> - **最轻路径（文字）**：在一台电脑 `Ctrl+C`，另一台电脑直接 `Ctrl+V`（可选自动同步 / 一键推送），零操作延迟。
> - **最稳路径（工作台）**：任意一台设备打开浏览器访问 `http://<主机IP>:18080`，即可发文字、拖文件、看历史记录、复制回剪贴板，**甚至不需要在对方电脑上安装程序**。

---

## 2. 本机环境评估与技术选型

经检查当前开发环境，本机已具备：
- **Rust 工具链**：`rustc 1.101.0` / `cargo 1.101.0`
- **.NET**：`dotnet.exe`
- **Git**：`git 2.53.0`
- 未安装 Node.js / Go；系统 `python.exe` 为占位存根。

### 推荐技术栈：**Rust 单可执行文件 + 内嵌 Web 工作台**
| 维度 | 选型 | 理由 |
| :--- | :--- | :--- |
| 开发语言 | **Rust (`edition = 2021`)** | 本机原生可用；编译为单一 `.exe`，拷到任意 Windows 电脑双击即用，**零运行时依赖** |
| 依赖策略 | **优先零外部依赖（纯 `std` + Win32 FFI）** | 避免离线/受限网络拉取上百个 Crate，编译极快、体积小（~1–2 MB）、安全可控、易于审计 |
| 前端界面 | **内嵌原生 HTML5 / CSS3 / Vanilla JS** | 直接打包进二进制；无 Node/构建链负担；支持拖拽上传、剪贴板 API、暗色/亮色适配、移动端兼容 |
| 实时推送 | **HTTP/1.1 + SSE（Server-Sent Events）** | 相比 WebSocket 在纯 `std` 下实现更简洁、断线自动重连、代理与防火墙兼容性更好 |
| 局域网发现 | **UDP 广播心跳（端口 `18081`）+ 手动 IP 兜底** | 零配置自动发现同网段在线设备，无需 DNS/mDNS 依赖 |
| 剪贴板桥接 | **Windows Win32 API (`user32.dll` / `kernel32.dll`)** | 原生监听与读写系统剪贴板文本（`CF_UNICODETEXT`），后台低开销轮询（`GetClipboardSequenceNumber`） |

> [!NOTE]
> 如果你后续希望打包成带独立托盘图标和原生窗口的桌面软件，可在此核心引擎之上无痛增加一层 Tauri/Win32 托盘壳，核心协议与服务模块完全复用。

---

## 3. 系统总体架构

采用**去中心化对等（P2P / 每节点兼顾 Server + Client）**架构：每台运行程序的电脑既是服务端也是客户端，无中心服务器、无账号体系。

```mermaid
flowchart TB
    subgraph NodeA["电脑 A (LanDrop 节点)"]
        UI_A["内嵌 Web 工作台\n(浏览器访问)"]
        CLIP_A["剪贴板桥接\n(Win32 API)"]
        API_A["HTTP / SSE 服务\n(:18080)"]
        CORE_A["核心调度引擎\n(消息/文件/防回环)"]
        DISC_A["UDP 自动发现\n(:18081)"]
        STORE_A["本地存储\n(历史记录 / 下载目录)"]
    end

    subgraph NodeB["电脑 B (LanDrop 节点)"]
        API_B["HTTP / SSE 服务\n(:18080)"]
        CORE_B["核心调度引擎"]
        DISC_B["UDP 自动发现\n(:18081)"]
        CLIP_B["剪贴板桥接"]
    end

    subgraph BrowserC["手机/其他电脑 C (免安装)"]
        WEB_C["浏览器直接打开\nhttp://IP-A:18080"]
    end

    UI_A <-->|"REST + SSE"| API_A
    WEB_C <-->|"REST + SSE"| API_A
    API_A <--> CORE_A
    CLIP_A <-->|"监听/写入"| CORE_A
    CORE_A <--> STORE_A
    DISC_A <-->|"UDP 广播心跳"| DISC_B
    CORE_A <-->|"HTTP 直传\n(文本/分块文件)"| API_B
    API_B <--> CORE_B
    CORE_B <--> CLIP_B
```

---

## 4. 核心功能与工程规范设计

### 4.1 免登录与安全信任模型（实用且安全）
不搞注册/密码登录，但也不能让同网段陌生人随意往你电脑写文件。设计 **两档模式**（通过配置文件或启动参数切换）：

1. **快速直连模式（`open`，默认家庭/小团队内网）**
   - 启动即生成随机 `device_id`（UUID 风格）与默认设备名（主机名）。
   - 同局域网内节点通过共享 **群组口令（`room_code`，默认 `default`）** 自动互认，无需手动登录。
2. **配对口令模式（`paired`，推荐办公室/公共 Wi-Fi）**
   - 节点启动时要求设置或自动生成 **6 位数字 PIN**，所有写操作 API 与 SSE 连接需携带 `X-LanDrop-Token`（或 URL `?token=` 供浏览器首次进入后写入 `HttpOnly` Cookie）。
   - 令牌比对使用常量时间比较，避免时序侧信道。

### 4.2 自动发现协议（UDP 广播）
- 默认端口：`18081`（可通过配置修改）
- 心跳周期：每 `3s` 发送一次 JSON 报文至 `255.255.255.255:18081`（同时支持各子网定向广播地址）；`12s` 未收到心跳则标记为离线。
- 报文格式（单包控制在 512 字节以内，避免 UDP 分片）：
```json
{
  "proto": "landrop/1",
  "device_id": "a1b2c3d4-...",
  "name": "OFFICE-PC-01",
  "http_port": 18080,
  "room_code": "default",
  "version": "0.1.0",
  "ts": 1798620917
}
```

### 4.3 剪贴板同步与防死循环（核心痛点）
两台或多台电脑互相监听剪贴板极易引发「A 复制 → 推给 B → B 写入触发监听 → 推回 A」的无限循环。本方案采用三重防护：
1. **内容指纹去重**：计算剪贴板文本的 `FNV-1a / SHA-256` 哈希（此处使用纯 Rust 实现的 **SHA-256**），记录 `last_applied_hash`。
2. **来源标识与短窗口抑制**：写入系统剪贴板前先登记该哈希并记录 `suppress_until = now + 800ms`，轮询检测到相同哈希直接丢弃。
3. **开关可控**：支持「自动同步剪贴板 / 仅手动推送」一键切换，且单条剪贴板文本上限默认 `1 MB`（超长文本自动提示改用文件传输）。

### 4.4 文件传输规范
- **流式传输**：采用 `Content-Length` + 流式读写（64 KB 缓冲区），严禁将整个大文件一次性读入内存，支持 GB 级文件低内存传输。
- **完整性校验**：传输完成后对比 **SHA-256** 校验和，校验通过才将 `.part` 临时文件原子重命名为最终文件。
- **安全防护**：
  - **防路径穿越**：对上传文件名执行严格清洗（剥离目录分隔符 `\` `/`、`..`、控制字符、Windows 保留名如 `CON`/`NUL`/`COM1`）。
  - **防覆盖**：目标文件已存在时自动追加序号 `report (1).pdf`。
  - **大小限制**：默认单文件上限 `2 GB`（可配置）。
  - **XSS 防护**：Web 端展示历史文字与文件名时一律使用 `textContent`，禁止拼装 `innerHTML`。

### 4.5 HTTP / SSE API 接口契约
| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `GET` | `/` | 返回内嵌 Web 工作台页面 |
| `GET` | `/api/health` | 健康检查与本机节点信息 |
| `GET` | `/api/peers` | 获取当前局域网发现的在线设备列表 |
| `POST` | `/api/peers/manual` | 手动添加目标 IP:Port（跨网段/广播被拦截时兜底） |
| `GET` | `/api/messages` | 获取最近消息/剪贴板历史（默认保留 200 条） |
| `POST` | `/api/messages` | 发送文字消息（可指定目标节点或广播给全部在线节点） |
| `POST` | `/api/clipboard/push` | 将当前本机剪贴板推送到指定/全部节点 |
| `GET` | `/api/clipboard/current` | 读取当前同步的最新剪贴板内容 |
| `POST` | `/api/clipboard/toggle` | 开启/关闭自动剪贴板同步 |
| `GET` | `/api/files` | 获取已接收与已共享文件列表 |
| `POST` | `/api/files/upload` | 上传文件（支持 Header `X-Filename` / `X-Target-Peer` / Raw Stream） |
| `GET` | `/api/files/{id}/download` | 下载指定文件（带 `Content-Disposition: attachment` 与 `X-Content-Type-Options: nosniff`） |
| `DELETE` | `/api/files/{id}` | 删除文件记录（可选删除磁盘文件） |
| `GET` | `/api/events` | SSE 实时事件流（推送 `peer_update`、`message`、`clipboard`、`file_ready`、`config_change`） |

---

## 5. 项目目录结构（模块化，便于并行开发）

项目根目录：`landrop/`（以下路径均相对该目录）

```text
landrop/
├── Cargo.toml                  # 根配置（纯 std，零外部依赖）
├── README.md                   # 安装、使用、防火墙放行、命令行参数说明
├── config.example.json         # 配置模板
├── src/
│   ├── main.rs                 # 程序入口、CLI 参数解析、模块装配、优雅退出
│   ├── config.rs               # 配置加载/校验/默认值管理
│   ├── protocol.rs             # 公共数据结构、JSON 序列化/反序列化、SHA-256、UUID 工具
│   ├── discovery.rs            # UDP 广播自动发现、心跳、离线剔除、设备表管理
│   ├── clipboard.rs            # Windows 剪贴板 Win32 桥接 + 跨平台 Mock + 防回环逻辑
│   ├── storage.rs              # 消息历史环形缓冲、文件索引、安全文件名清洗、原子落盘
│   ├── transfer.rs             # 节点间 HTTP 客户端（主动推送文字/剪贴板/文件到对端）
│   ├── server.rs               # HTTP/1.1 服务端、路由分发、流式上传下载、SSE 广播总线
│   └── web.rs                  # 内嵌 Web 工作台资源导出（读取 web/index.html 等）
├── web/
│   ├── index.html              # 单页工作台（设备列表、实时文字聊天/快传、文件拖拽、历史记录）
│   ├── styles.css              # 现代简洁响应式样式（支持深浅色自适应）
│   └── app.js                  # 交互逻辑（SSE 订阅、一键复制、拖拽上传、进度条、通知）
└── tests/
    └── integration_tests.rs    # 双节点回环集成测试（发现、文字推送、文件 SHA-256、安全校验）
```

---

## 6. 多 Subagent 并行开发分工计划

为保证**无文件冲突、接口先锁定、并行高效开发**，按以下 3 个阶段推进：

### 阶段 1：契约锁定（主 Agent 先行建立骨架）
- 初始化 `Cargo.toml` 项目骨架。
- 编写 `src/protocol.rs`、`src/config.rs` 与模块签名桩（Stub），**锁定所有公共类型、JSON 协议字段和 Trait/函数签名**。

### 阶段 2：并行模块开发（5 个 Subagent 同时开工）
| Subagent 角色 | 独占负责文件 | 核心交付物 |
| :--- | :--- | :--- |
| **Core & Crypto 工程师** | `src/protocol.rs`, `src/config.rs`, `src/storage.rs` | 零依赖 JSON 解析/序列化、SHA-256、配置管理、消息环形存储、文件安全清洗与 `.part` 原子写入 |
| **Network Discovery 工程师** | `src/discovery.rs`, `src/transfer.rs` | UDP 广播发现与心跳线程、离线淘汰、向对端节点推送文本/剪贴板/流式文件的 HTTP 客户端 |
| **Clipboard 工程师** | `src/clipboard.rs` | Windows Win32 剪贴板监听与写入（`CF_UNICODETEXT`）、三重防回环机制、Mock 后端供测试使用 |
| **HTTP/SSE Server 工程师** | `src/server.rs`, `src/web.rs` | 多线程 HTTP/1.1 服务端、全部 REST API、SSE 事件总线、鉴权 Token 校验、流式上传下载与安全响应头 |
| **Frontend UI 工程师** | `web/index.html`, `web/styles.css`, `web/app.js` | 简洁易用的局域网快传工作台（在线设备、文字快发与一键复制、拖拽传文件与进度显示、剪贴板自动同步开关、移动端适配） |

### 阶段 3：主 Agent 集成、编译与验证
- 汇总装配 `src/main.rs`、编写 `README.md` 与 `tests/integration_tests.rs`。
- 执行 `cargo test` 验证单元与多节点回环集成测试（模拟 Node A ↔ Node B 自动发现、消息同步、大文件 SHA-256 校验、路径穿越拦截、防回环测试）。
- 执行 `cargo build --release` 产出单文件可执行程序 `landrop.exe`，并给出实际运行验证步骤。

---

## 7. 待你确认的关键选项

确认以下几点后，我立即创建项目并拉起 5 个 Subagent 并行开发：

1. **开发方案**：是否同意采用 **Rust 零外部依赖单文件方案**（无需联网拉包、编译快、可直接打包 `landrop.exe` 分发给局域网其他 Windows 电脑）？
2. **默认安全模式**：默认启用 **快速直连模式（`open`，同组口令互信，免填码）**，还是 **6 位 PIN 配对模式（`paired`，更适合公共/办公 Wi-Fi）**？（两种模式都会实现，仅区别默认值）
3. **默认剪贴板行为**：启动后默认 **开启自动剪贴板同步**，还是默认 **关闭（仅手动点击推送 / 在网页发送）**？
4. **默认监听端口**：HTTP `18080`、UDP 发现 `18081` 是否合适？

---

## 8. 实施状态（落地结果）

> 本节记录方案落地后的实际状态，供后续维护对照。

### 8.1 交付物
| 项目 | 状态 |
| :--- | :--- |
| 模块实现（`src/` 8 个模块 + `lib.rs` + `main.rs`） | 已完成，`cargo check` 零警告 |
| 内嵌 Web 工作台（`web/` 三文件，`include_str!` 打进 exe） | 已完成 |
| 单元测试 | 28 个全部通过 |
| 集成测试（`tests/integration_tests.rs`，双节点真实 HTTP 回环） | 13 个全部通过 |
| 发布产物 | `dist/landrop.exe`（约 600 KB 单文件，release + LTO + strip） |
| 双进程实机联调 | 通过：手动登记节点 → 中文文字消息送达 → 5 MB 文件中继（SHA-256 一致、中文文件名保留）→ 下载头/删除清理正常 |

### 8.2 相对设计稿的落地调整
1. **新增 `src/lib.rs`**：原设计为纯 bin crate，为使集成测试可复用模块，拆出 lib 目标，`main.rs` 通过 `landrop::*` 引用。
2. **新增 `protocol::local_ipv4_addrs()`**：纯 std（UDP connect 取默认出口网卡地址 + 主机名解析回退），用于启动横幅打印局域网地址与 `/api/health` 的 `lan_url` / `lan_urls` 字段。
3. **`/api/health` 增加 `lan_url` / `lan_urls`**：让工作台展示"其它设备应访问的地址"，而非当前浏览器地址栏（可能是 127.0.0.1）。
4. **前后端事件名对齐**：服务端实际发布 `peer_update` / `peers` / `message` / `clipboard` / `file_ready` / `file_deleted` / `config_change`；前端补齐对 `file_ready`、`config_change` 的订阅，并兼容响应 `{ok, message:{...}}` 的包裹结构与 `queued_peers` 提示。
5. **`probe_peer_health` 兼容 `device_name`**：`/api/health` 字段为 `device_name`，探测逻辑原先只读 `name`，已兼容两者，使手动添加节点能显示对端真实名称。
6. **`/api/peers/manual` 端口字段兼容**：同时接受 `http_port` 与 `port`。
7. **Windows 优雅退出**：通过 `SetConsoleCtrlHandler`（kernel32 FFI）响应 Ctrl+C / 关闭控制台，置位后等待 HTTP、发现、剪贴板线程收尾。
8. **UDP 发现降级策略**：绑定失败（端口被占用/被策略禁用）不退出，打印警告并降级为「手动添加节点」模式继续提供 HTTP 服务。
9. **剪贴板推送循环位于 `main.rs`**：250 ms 轮询 `ClipboardBridge::poll_local_change()` → 入历史 + 发 `message`/`clipboard` SSE → 异步推送到全部在线节点（不阻塞轮询）。

### 8.3 未纳入本期（后续可扩展）
- 图片/富文本/文件路径型剪贴板内容同步（当前仅 `CF_UNICODETEXT` 纯文本）；
- 文件夹打包传输、断点续传、传输限速；
- 系统托盘 / 原生窗口 / 开机自启（可在现有核心之上加一层壳，核心模块零改动复用）；
- 节点间 PIN 不同的自动协商（当前 `paired` 模式要求各节点 PIN 一致）。

---

## 9. 桌面聊天界面升级（QQ 风格工作台）

> 目标：把「浏览器里的功能页」升级为「双击即用的桌面聊天软件体验」——独立窗口、像 QQ 一样的会话列表与气泡聊天，可直接发文字、发文件。

### 9.1 方案选型

| 方案 | 结论 | 原因 |
| :--- | :--- | :--- |
| 引入 WebView2 / wry / tao 等原生窗口库 | 不采用 | 破坏「零第三方依赖、单文件、离线可编译」约束，需要新增 crate 与构建链 |
| Electron / Tauri | 不采用 | 体积与依赖过重，且需 Node 工具链 |
| **系统 Edge / Chrome 应用模式（`--app`）** | **采用** | 零依赖、零额外运行时；窗口无地址栏/无标签栏/独立任务栏图标与标题；`--user-data-dir` 指定独立 profile（`data/ui-profile`），不影响用户浏览器且不受扩展干扰；未找到浏览器时回退默认浏览器 |

### 9.2 窗口启动（`main.rs`）

- 新增配置项 `open_window: bool`（配置键 `open_window`，CLI `--window` / `--no-window`，默认 `true`）。
- 启动流程在打印横幅之后调用 `launch_app_window(cfg)`：
  1. 按 `LANDROP_BROWSER` 环境变量 → `ProgramFiles(x86)` / `ProgramFiles` / `LOCALAPPDATA` 下的 `Microsoft\Edge\Application\msedge.exe`、`Google\Chrome\Application\chrome.exe` 顺序查找；
  2. 以 `--app=http://127.0.0.1:<port>/ --user-data-dir=<data_dir>/ui-profile --window-size=1140,760 --no-first-run --no-default-browser-check` 启动，标准流全部 `null`，不阻塞主进程；
  3. 启动失败或未找到浏览器时回退系统默认浏览器打开，并在控制台给出提示。
- `paired` 模式下本地窗口 url 仍为 `http://127.0.0.1:<port>/`，由前端弹出 PIN 输入框（或由用户打开控制台打印的免输链接）。

### 9.3 前端信息架构（`web/` 三文件整体重写）

**布局**：左侧 304px 会话栏（本机信息 + 会话列表 + 剪贴板开关），右侧聊天区（头部 + 消息流 + 输入区 + 拖拽遮罩）；另有 PIN 弹窗、轻提示容器。全部图标为内联 SVG，无任何外部资源。

**会话模型**：

| 会话 ID | 含义 | 消息归属规则 | 文件归属规则 |
| :--- | :--- | :--- | :--- |
| `all` | 局域网群聊（广播 + 房间文件） | `to_id === 'all'` 或空 | 全部文件，但排除本机定向私发给某台设备的文件（凭 `fileTargets` 本地映射） |
| `<peer.device_id>` | 与某台设备私聊 | 我发给它（`from_id=我, to_id=对端`）或它发给我（`from_id=对端, to_id∈{我, all}`） | 对端发来的文件（`from_id=对端`），或本机上传时目标为该设备的文件 |

- `fileTargets`（`fileId -> peerId`）保存在 `localStorage`，页面刷新后定向文件仍归入对应私聊。
- 文件是否"我发的"以 `from_id === 本机 device_id` 判定（服务端 `FileMeta.direction` 恒为 `"incoming"`，不作为归属依据）。

**消息流**：时间分隔条（间隔 > 5 分钟 / 跨天显示 今天/昨天/日期）→ 气泡（自己右侧蓝渐变、对方左侧白底带头像+名字、`white-space: pre-wrap` 保留换行、点击复制）→ 剪贴板消息带「剪贴板」标签 → 文件卡片（扩展名色块图标、名称、发送者+大小+时间、下载/删除）→ 上传进度卡片（文件名、百分比、进度条、完成/失败状态）。

**交互能力**：

- 发送：`Enter` 发送 / `Shift+Enter` 换行（避开中文输入法组合键 `isComposing`/`keyCode 229`）；输入框自动增高（24–132 px）；字数统计（>5000 变色提示）；发送后清空并保持焦点。
- 上传：按钮选文件（多选）或整窗拖拽（遮罩提示将发送到的会话）；`XMLHttpRequest` + `upload.onprogress` 驱动进度卡片；群聊带 `X-Target-Peer: all`（服务端 `resolve_target_peers("all")` 解析为全部在线节点并中继），私聊带对端 `device_id`；上传期间若原本在底部则自动跟随滚动。
- 下载：`<a download>` 指向 `/api/files/{id}/download`（`paired` 模式自动附加 `?token=`）；删除前 `confirm` 二次确认，成功后同步移除磁盘文件与卡片。
- 剪贴板：左下角开关 `POST /api/clipboard/toggle`，并订阅 `config_change` 与其他页面/节点保持同步；「推送」按钮 `POST /api/clipboard/push {to_id: 当前会话}`。
- 手动添加设备：`+` 展开表单（IP + 端口，默认取本机端口），`POST /api/peers/manual`，成功后自动切到该设备私聊。
- 未读与预览：会话项显示最近一条消息/文件名预览、时间、红色未读角标；切到该会话、或窗口重新获得焦点/变为可见时清零。
- 鉴权：`paired` 模式弹 PIN 弹窗；校验通过后把 PIN 存入 `localStorage`，`api()` 自动加 `X-Landrop-Token`，`EventSource` 用 `?token=`；支持 `?token=` 免输链接与 `?conv=<device_id>` 直达某个会话。
- SSE：订阅 `message` / `peers` / `peer_update` / `file_ready` / `file_deleted` / `config_change`（不再单独订阅 `clipboard`，避免同一条剪贴板消息渲染两次）；断开后 2.5 s 重连，重连前先探测 token 是否有效（避免无效凭据无限重连），重连成功后全量刷新快照。
- 状态展示：左上角实时通道状态（已连接 / 连接中 / 已断开）与局域网访问地址一键复制（来自 `/api/health` 的 `lan_url`）。
- 兜底：每 20 s 静默刷新 `/api/peers`（SSE 异常时的在线状态兜底），每 30 s 刷新一次会话时间显示。
- 运行时零异常：通过无头 Edge + CDP 跑通全流程并断言 `Runtime.exceptionThrown` 与 `console.error` 均为 0（过程中发现并修复了 `setSSE` 引用了错误的 DOM 缓存字段）。

### 9.4 随 UI 升级修复的问题

1. **手动添加设备时使用对端真实 `device_id`**：原实现固定生成 `manual_<ip>_<port>`，导致 IP 直连场景下私聊消息/文件的 `from_id`、`to_id` 与本机会话 ID 对不上（消息在会话里"消失"）。现在 `DiscoveryService::add_manual_peer_with_id()` 支持传入探测到的真实 ID，`POST /api/peers/manual` 先 `probe_peer_health()` 取 `device_id` 再登记，并清理同 `ip:port` 的旧占位条目；探测不到时才回退占位 ID。
2. **文件归属判定**：改为 `from_id === 本机 ID`，修复自己的上传在界面上被当作"对方发来"的问题（服务端 `direction` 字段保持原样不改，避免破坏既有测试与协议）。
3. **`feed` 滚动跟随**：新消息/新上传卡片在用户位于底部时自动滚到底部；上传进度刷新时保持贴底夹紧（避免进度卡片被输入区遮挡）。
4. **发送响应兼容**：`POST /api/messages` 与 `/api/clipboard/push` 的 `{ok, message, queued_peers}` 包裹结构在发送成功后先本地 `upsert`，SSE 到达时按 `id` 去重，并按 `queued_peers` 给出"推送到 N 台设备"的准确提示。
5. **轻提示位置**：悬浮于聊天头部下方（`top: 66px`），不遮挡会话标题。

### 9.5 验证结果

| 验证项 | 结果 |
| :--- | :--- |
| `cargo test` | 28 单元 + 13 集成全部通过（新增手动节点真实 ID 与私聊往返断言、前端 DOM id 契约断言） |
| `cargo build --release` | `dist/landrop.exe` 688,640 字节 |
| `--window` 实际启动 | 进程命令行确认 Edge 以 `--app=http://127.0.0.1:18096/ --user-data-dir=<data>/ui-profile` 启动 |
| 双节点联调（A/B/C 三个 dist 进程） | 群聊/私聊文字双向送达；群文件与定向文件落盘、SHA-256 校验通过；定向文件仅出现在对应私聊 |
| 无头 Edge + CDP 自动化 | 页面加载、SSE `已连接`、会话列表/气泡/文件渲染、切私聊、输入发送（气泡 +1、输入框清空）、剪贴板推送、手动添加表单、UI 上传（进度卡片可见且在消息流内、B 端文件数 +1、成功提示"已发送 big.zip，推送至 1 台设备"）、群文件广播（A 群聊不含私聊文件）、PIN 弹窗（错误提示 + 正确进入 + 刷新免输）全部通过；运行时异常 0、控制台错误 0 |
| 视觉检查 | 1080×720 截图与 1.4–1.5× 局部放大截图检查布局、气泡、文件卡片、上传卡片、弹窗，无溢出/裁切（实测 `document.scrollHeight === innerHeight === 760`） |

### 9.6 本次未纳入（后续可扩展）

- 私聊文件在接收端也会显示在群聊记录中（需给中继协议增加私聊标记头与 `FileMeta.to_id` 字段）；
- 剪贴板图片 / 富文本同步、文件夹打包传输、断点续传与限速；
- 消息与文件索引持久化（当前重启后历史清空，仅磁盘接收文件保留）；
- 原生壳（WebView2 / 托盘图标 / 开机自启 / 全局快捷键唤起）。

---

## 10. 私聊文件隔离与无控制台启动（第二轮迭代）

> 目标一：解决第 9 章遗留的「私聊文件在接收端也会出现在群聊记录」问题，在文件传输协议上增加私有标记。
> 目标二：回应「启动必须有命令窗口吗」——不是必须的，提供无黑窗版本并在界面内提供优雅退出入口。

### 10.1 私聊文件隔离（协议 / 后端 / 前端）

**协议新增**
- `FileMeta` 新增 `to_id: String`（`src/protocol.rs`），语义：**空字符串 = 群聊广播，非空 = 定向私聊接收方 device_id**；新增 `FileMeta::is_private()`。
  - 发送端记录：目标对端 `device_id`（本机上传时 `X-Target-Peer` 为具体节点）；
  - 接收端记录：经中继头 `X-Private-To` 传入的目标（即接收方自己的 `device_id`）；
  - `to_json()` 输出 `"to_id"` 字段，`/api/files`、`/api/files/upload` 响应、SSE `file_ready` 全部携带。
- `Storage::save_stream()` 新增 `to_id: &str` 参数，入库前经 `normalize_to_id()` 归一（`""`/`"all"` → 空，其余 trim 保留）。
- `transfer::push_file_to_peer()` 新增 `private_to: Option<&str>` 参数；仅当目标非空且非 `all` 时附加 `X-Private-To: <percent_encode(id)>` 头（群聊广播不发送该头，保持报文最小化）。

**服务端（`server.rs` `handle_file_upload`）**
- 本机上传：`X-Target-Peer` 非 `all` 时 `to_id = target`，否则为空；
- 中继接收（`X-LanDrop-Relay: 1`）：`to_id = percent_decode(X-Private-To)`；
- 中继推送时同步透传 `private_to = saved_meta.is_private().then(to_id)`。

**前端（`web/app.js`）**
- `fileInConv()` 改为以 `f.to_id` 为第一依据：群聊会话只显示 `to_id` 为空的文件；私聊会话显示「我发且 `to_id === 会话ID`」与「对方发且 `from_id === 会话ID` 且 `to_id` 非空」的文件；旧数据（无 `to_id`）回退到 `localStorage.fileTargets` 兜底，保证升级后刷新不丢归属。
- 顺手收紧 `msgInConv()`：私聊会话只接受 `to_id === 本机ID` 的对端消息（此前群消息也会镜像进私聊），使私聊记录与群聊记录彻底分离；
- `onIncomingFile()`：定向私聊文件只计入对应私聊会话的未读，不再同时给群聊加未读。

### 10.2 无控制台启动（`landropw.exe`）

| 项 | 实现 |
| :--- | :--- |
| 入口拆分 | 原 `main.rs` 全部逻辑迁入库模块 `src/app.rs`（`start_cli` / `start_gui` / `run`）；`src/main.rs` 仅保留 `landrop::app::start_cli()` 薄包装；新增 `src/bin/landropw.rs`，`#![cfg_attr(windows, windows_subsystem = "windows")]`，调用 `landrop::app::start_gui()` |
| 子系统 | `landrop.exe` = PE 子系统 3（Console）；`landropw.exe` = PE 子系统 2（GUI，双击无黑窗） |
| 无控制台安全 | `app.rs` 所有输出去掉 `println!/eprintln!`，改为容错的 `emit()/emit_err()`（写失败静默忽略，避免无控制台时 panic）；GUI 模式下启动失败用 `MessageBoxW` 弹系统消息框 |
| 界面退出 | `POST /api/shutdown`（仅接受**回环地址**请求，非回环返回 `403`）→ `runtime::request_shutdown()` 置位进程级退出标志 → 主循环 `app::run` 轮询后走统一收尾流程；`landrop.exe` 原有 Ctrl+C / 关闭控制台窗口退出方式保留 |
| 前端入口 | 会话栏头部新增电源图标按钮（仅 `127.0.0.1` / `localhost` 页面显示，远程设备页面隐藏），点击二次确认后调用退出接口；退出后显示「LanDrop 已退出」提示层并停止 SSE 重连 |
| 模块 | 新增 `src/runtime.rs`（退出标志 + 测试用复位）；`lib.rs` 导出 `app` / `runtime`；`Cargo.toml` 增加 `[[bin]] landropw` |

### 10.3 验证结果

| 验证项 | 结果 |
| :--- | :--- |
| `cargo check --all-targets` | 零警告 |
| `cargo test` | 29 单元 + 15 集成全部通过（新增：私聊/群聊文件 `to_id` 端到端断言、`to_id` JSON 字段断言、`/api/shutdown` 置位与幂等、前端退出接口与 DOM id 契约） |
| `cargo build --release` | `landrop.exe` 686,080 字节（子系统 3）、`landropw.exe` 687,104 字节（子系统 2） |
| 双节点实机 + 无头 Edge 自动化 | A/B 互发群文件与双向私聊文件：**两端群聊视图只显示群文件，私聊视图只显示私聊消息与私聊文件**；侧栏预览不串会话；运行时异常 0 |
| 退出按钮 | 点击后出现「LanDrop 已退出」遮罩，节点 A 优雅退出（健康检查由 200 变连接失败），同机节点 B 不受影响；`landropw.exe` 通过同一接口退出，退出码 0 |
| 非回环拒绝 | 从局域网地址 `http://192.168.1.20:18092/api/shutdown` 调用返回 `403 shutdown is only allowed from localhost`，服务继续正常响应 |
| 无黑窗启动 | `landropw.exe --window` 实测拉起 `msedge --app=http://127.0.0.1:18096/ --user-data-dir=<data>/ui-profile`，进程 `MainWindowTitle` 为空、无控制台 |

### 10.4 本次未纳入

- 剪贴板图片 / 富文本同步、文件夹打包、断点续传、限速；
- 消息与文件索引持久化（仍为内存态，重启清空）；
- 开机自启（托盘图标与单实例唤起已在 10.6 中实现）；
- 剪贴板图片 / 富文本同步（当前仅同步纯文本）。

### 10.5 v0.1.1 稳定性修复（防卡顿 / 防死机 / 启动体验）

| 问题 | 根因 | 修复 |
| :--- | :--- | :--- |
| 重复双击 `landropw.exe` 弹「LanDrop 启动失败 / os error 10048 / 端口被占用」 | 端口已被先前启动的实例占用，新进程直接报错退出，用户找不到已最小化/关闭的窗口 | `app::run` 在 `TcpListener::bind` 返回 `AddrInUse` 时先探测 `GET /api/health`，响应符合 `"ok":true` + `"proto":"landrop/` 即复用已有实例：输出提示并按配置重新拉起桌面窗口，自身以退出码 0 结束；只有端口被其它程序占用才报错（`existing_landrop_instance` / `is_landrop_health_body`） |
| 错误弹窗按钮为「确定 / 取消」不符合错误提示习惯 | `MessageBoxW` 标志误用 `MB_OKCANCEL`（0x1） | 改为 `MB_OK`（0x0）+ `MB_ICONERROR`（0x10）+ `MB_SETFOREGROUND`（0x10000） |
| 连续复制剪贴板或批量来消息时，界面漏消息 / 漏文件 | SSE 通道容量 64，写满后 `try_send` 静默丢弃事件 | `EventHub` 改用无界 `mpsc::channel`，`publish` 只在订阅者断开时清理，不再丢事件（压测：45 条事件全部送达） |
| 长时间使用后界面越来越卡甚至卡死 | 剪贴板消息每条最大 1MB，200 条全量存内存并由前端整页重绘成 DOM | 服务端 `Storage::add_message` 只保留最近 **30 条**剪贴板记录（文本消息不受影响）；前端对超过 **900 字符**的消息只显示前 900 字并标注总长度，点击气泡仍复制完整内容；`renderFeed` 加 `max-height: 260px` 滚动 |
| 短时间连续事件反复整页重建 DOM | 每个 SSE 事件同步调用 `renderFeed + renderConvList` | 前端 `scheduleLiveRender()` 用 `requestAnimationFrame` 合并同一帧内的多次重绘 |
| 大段文本在输入框输入时卡顿 | `updateComposerState` 每次输入用 `Array.from(text).length` 生成数组 | 改用 `text.length` 计数，去掉每次输入的 O(n) 数组分配 |
| 请求异常时按钮一直转圈 | `fetch` 无超时 | `api()` 使用 `AbortController` 增加 20 秒超时并提示「请求超时，请稍后重试」 |

**版本与验证（v0.1.1）**
- `cargo build --release --offline`：`landrop.exe` 700,416 字节（子系统 3）、`landropw.exe` 701,440 字节（子系统 2），`/api/health` 返回 `version: 0.1.1`；
- `cargo test --offline`：32 单元 + 15 集成全部通过（新增：健康探测识别 LanDrop / 拒绝其它服务、剪贴板历史上限独立于文本上限）；
- 压测（45 × 300KB 剪贴板消息连续 POST）：平均 44ms、最大 71ms，期间 `/api/health` 45ms 响应；存储仅保留 30 条剪贴板消息，SSE 收到 45/45 条事件；
- 重复实例实机验证：同端口启动第二个进程输出「检测到本机已有 LanDrop 实例在运行…已复用该实例」并以退出码 0 结束；被 Python 监听的非 LanDrop 端口占用的进程仍以退出码 1 给出明确错误；
- 隐私脱敏：文档与截图中移除内网 IP 与本机用户目录，替换为 `192.168.1.20` / 相对路径示例；`dist/*.exe` 中无本机路径、用户名或内网地址字符串。

### 10.6 v0.1.2 托盘图标、单实例唤起与「启动界面卡死」修复

**背景**：另一台电脑双击 `landropw.exe` 后界面停在启动页（静态「加载中… / 正在连接…」），点什么都没反应也退不出，只能任务管理器强杀。根因排查与对应修复：

| 可能原因 | 表现 | 修复 |
| :--- | :--- | :--- |
| 该机没有 Edge/Chrome（或不在探测路径），回退到 IE 等旧内核默认浏览器，缺少 `fetch/Promise/URLSearchParams/EventSource`，脚本在 `boot()` 开头抛错 | 页面永远停在静态「加载中…」，按钮无响应，退出按钮也未绑定 | 前端启动先做能力检测，缺失时显示「当前浏览器版本过低」提示层与本机地址；Edge/Chrome 探测继续覆盖 `ProgramFiles` / `ProgramFiles(x86)` / `LOCALAPPDATA` 与 `LANDROP_BROWSER` |
| `/api/health` 无超时（`fetch` 默认无限等待）；服务未就绪/假死时 `boot()` 既不成功也不报错 | 页面停在「正在连接…」，退出按钮点击后要等 20 秒超时才报错 | `boot()` 改用 6 秒超时 + 自动重试 1 次的健康检查；失败显示「无法连接本机 LanDrop 服务」提示层与「重试连接」按钮；`verifyToken` 同样 6 秒超时；启动阶段 `window.onerror` / `unhandledrejection` 直接显示错误层 |
| 页面不可用时没有任何退出通道（关掉聊天窗口后服务仍在后台、又没有托盘） | 「退不出、没办法操作」 | 新增**系统托盘图标**（`src/tray.rs`，纯 Win32 FFI）：左键单击/双击打开窗口，右键菜单「打开主界面 / 退出 LanDrop」，退出走同一 `runtime::request_shutdown()` 优雅路径 |
| 重复启动依赖 `bind` 失败 → 探测 `/api/health` → 再拉起窗口，可能重复弹窗或复用到坏页面 | 第二次双击体验不稳定 | **单实例唤起**：托盘隐藏窗口标题带端口（`LanDropTrayWindow:<port>`），第二个进程 `FindWindowW` 定位后 `PostMessageW(WM_TRAY_SHOW)`，由已有进程打开窗口，新进程直接退出（实测 133 ms）；找不到托盘窗口时退回「健康探测 + 自己拉起窗口」 |
| GUI 进程无控制台，启动失败或 panic 无任何线索 | 远程无法判断发生了什么 | 新增 `<data_dir>/landrop.log` 诊断日志（启动参数、端口绑定结果、托盘创建结果、窗口启动、退出请求、panic；超过 512 KB 轮转；不记录聊天/文件内容）；`landropw.exe` 安装 panic 钩子，panic 时写日志并弹「LanDrop 内部错误」消息框 |

**实现要点**
- `tray.rs` 在独立 `landrop-tray` 线程运行消息泵：`RegisterClassExW` + `CreateWindowExW` 创建隐藏顶层窗口（标题 `LanDropTrayWindow:<port>`），`Shell_NotifyIconW(NIM_ADD)` 加入通知区域；处理 `WM_LBUTTONUP/WM_LBUTTONDBLCLK`（打开主界面）、`WM_RBUTTONUP/WM_CONTEXTMENU`（`TrackPopupMenu` 菜单）、`TaskbarCreated`（资源管理器重启后自动重建图标）；图标由内存位图 `CreateIconIndirect` 生成（蓝色圆角方块 + 白色箭头，与 favicon 同造型，预乘 Alpha），不依赖外部资源文件；
- 菜单「退出 LanDrop」只置位 `runtime::request_shutdown()`，与 `/api/shutdown` 同一路径：主循环 200 ms 内感知 → `TrayHandle::stop()` 投递 `WM_CLOSE` 并等待托盘线程移除图标 → 依次 join HTTP / 剪贴板 / UDP 发现线程 → 写日志「已停止。」；
- 配置新增 `--tray` / `--no-tray` 与 JSON `"tray": true|false`；未指定时 `landropw.exe` 默认开启、`landrop.exe` 默认关闭；
- 启动顺序保持「先绑定端口 → 再启动 HTTP 线程 → 再创建托盘 → 最后拉起窗口」，窗口出现时服务一定可用。

**版本与验证（v0.1.2）**
- `cargo build --release --offline`：`landrop.exe` 729,600 字节（子系统 3）、`landropw.exe` 730,112 字节（子系统 2），`/api/health` 返回 `version: 0.1.2`；
- `cargo test --offline`：35 单元 + 15 集成全部通过（新增托盘窗口标题、图标像素造型、无托盘窗口时 `signal_existing_show` 返回 false 等用例）；
- 实机：`dist/landropw.exe` 启动日志依次记录「HTTP/SSE 服务已启动，信号与剪贴板线程已就绪」「托盘图标线程已启动（通知区域图标：已显示）」「已启动桌面窗口（…msedge.exe）」；第二次双击在 133 ms 内以退出码 0 结束，日志记录「检测到已有托盘实例，已唤出窗口，本进程退出」，已有进程同时重新拉起窗口；
- 退出：`POST /api/shutdown` 后日志记录「收到退出请求，开始优雅退出」「已停止。」，进程退出且无残留；
- 无头 Edge 验证：新页面正常加载并填好设备信息，「启动失败提示层」（`#boot-overlay`）默认隐藏；`#boot-retry-btn` 与能力检测代码已内嵌。

### 10.7 v0.1.3 隐私默认值（关闭广播 / 关闭自动剪贴板）与「对方收不到」修复

**背景**：用户反馈另一台电脑安装后①搜不到设备；②手动添加后发消息对方收不到；③本机复制内容被自动当成剪贴板消息广播到群聊（连助手回复也被发出去），要求「不要自动复制到剪贴板、不要广播、注意隐私、消息不要乱发」。

**根因**
| 现象 | 根因 |
| :--- | :--- |
| 剪贴板内容被"乱发"到群聊、自动覆盖剪贴板 | `auto_clipboard_sync` 默认开启：250ms 轮询本机剪贴板 → 以 `to_id=all` 写入历史并推送给全部在线节点；接收端 `apply_remote` 在开关开启时直接改写系统剪贴板；页面「点气泡复制」也触发剪贴板变化，形成二次外发 |
| 设备信息在局域网暴露 | 启动即绑定 UDP 18081 并每 3 秒向 `255.255.255.255` 广播设备名 / device_id / 端口，即使双方从未打算连接 |
| 手动添加后对方收不到消息 | 单向添加（仅 A 加 B）时，B 的设备表里没有 A；B 收到 `to_id=B` 的私聊消息后虽入历史，但前端私聊会话只渲染已知节点，消息在界面上不可见；发送端又是异步推送且吞掉错误，界面永远提示「已发送」 |
| 用户名显示「已连接」但发不出去 | `POST /api/peers/manual` 探测 `/api/health` 失败时仍以占位 ID 登记为 `online=true`，制造假在线状态 |

**修复**
- **默认值改为隐私优先**：`AppConfig::default()` 中 `discovery=false`、`auto_clipboard_sync=false`；新增 `--discover/--no-discover` 与 JSON `"discovery"`（默认 `false`）；`app.rs` 仅在 `cfg.discovery` 时启动 UDP 发现（不创建 socket、不广播、不监听），启动横幅与日志明确显示「已关闭（隐私模式）」；`/api/health` 新增 `discovery` 字段供前端展示说明。
- **剪贴板不再自动读写**：默认关闭时 `poll_local_change`/`apply_remote` 全部直接返回；`/api/messages/ingest` 在本机未开启自动同步时忽略非手动剪贴板消息（`X-LanDrop-Clipboard-Manual` 缺失即丢弃，不写历史不写剪贴板）；用户手动「推送」才带该头并作为普通消息展示，仍不改写对方剪贴板。
- **单向连接自动登记**：`transfer` 推送消息时在 JSON 附加 `sender_port`，上传文件附加 `X-LanDrop-Sender-Port`；接收端 `register_inbound_peer` 按 TCP 来源 IP + 自报端口把未知发送方登记为手动节点并发布 `peer_update`（不覆盖已有节点），私聊消息/文件从此可见且可直接回复。
- **真实送达反馈**：私聊 `POST /api/messages` 改为同步投递，响应新增 `delivered` / `delivery_error`；前端按结果显示「已送达」或红色「未送达…（对方可能未启动 / IP 变了 / 防火墙拦截）」，不再静默失败；群聊仍异步推送。
- **拒绝假在线**：`POST /api/peers/manual` 探测失败直接返回 400 与中文原因（对方未启动 / IP 端口不对 / 防火墙拦截），不再登记占位节点。
- **界面文案**：群聊空态、会话空态、手动添加提示、左下角开关 title/foot-hint 全部改为说明「隐私模式：不广播、不自动同步剪贴板、仅手动添加设备」；开关默认未勾选。

**版本与验证（v0.1.3）**
- `cargo test --offline`：35 单元 + 19 集成全部通过（新增：隐私默认值、不可达节点拒绝登记、单向手动添加仍送达且接收端自动登记发送方并拿到真实端口、未开自动同步时忽略对方自动剪贴板且手动推送不改写剪贴板；调整 3 个既有用例以跳过接收端新增的 `peer_update` 事件）。
- `cargo build --release --offline`：`landrop.exe` 739,840 字节（子系统 3）、`landropw.exe` 740,864 字节（子系统 2）；`/api/health` 返回 `version: 0.1.3`、`auto_clipboard_sync:false`、`discovery:false`；`netstat` 确认仅监听 TCP 18080，无 UDP 18081。
- 实机启动日志记录「UDP 自动发现已关闭（隐私模式：不广播、不监听）」，界面空态提示手动添加对方 IP。

### 10.8 v0.1.4 消息撤回/删除、图片发送与预览、彻底退出、在线状态刷新

**背景**：用户提出①能否删除消息；②要能发送图片；③继续优化；追加要求④退出软件就彻底退出；⑤更新在线/离线状态。

**实现**

1. **消息删除 / 撤回 / 清空（本机内存历史）**
   - 存储层新增 `Storage::delete_message(id) -> Option<TextMessage>`（删除最新剪贴板记录时回退 `latest_clipboard` 到上一条）与 `Storage::clear_messages(conv_id, my_id) -> Vec<String>`（群聊 = `to_id` 为空/`all`；私聊 = 我与该设备双向消息）。
   - 服务端路由：
     - `DELETE /api/messages/{id}`：删除本地并推 SSE `message_deleted`；若消息由本机发出，异步通知目标设备撤回（`transfer::push_message_delete` → `POST /api/messages/delete`），响应 `{ok, deleted, recall_targets}`；对方发来的消息只删本机。
     - `POST /api/messages/delete`：对端撤回入口，按 `id` 删除并推 SSE（幂等）。
     - `POST /api/messages/clear` `{to_id}`：仅清本机该会话消息，推 SSE `messages_cleared`（携带被清 `ids`），不影响对方与磁盘文件。
   - 前端：消息气泡下方悬停显示「撤回」（自己）/「删除」（对方），确认后调用接口；聊天区头部新增「清空记录」按钮；订阅 `message_deleted` / `messages_cleared` 同步多页面状态。

2. **图片发送、缩略图与查看层（复用流式文件通道）**
   - 服务端：新增 `GET /api/files/{id}/raw`（`handle_file_download(..., inline=true)`），仅允许 png/jpeg/gif/webp/bmp/ico 位图内联返回：`Content-Disposition: inline` + `X-Content-Type-Options: nosniff` + `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox`；其它类型（含 SVG/HTML）返回 415，避免以同源页面执行脚本。`/download` 仍为附件。
   - 前端：输入区新增「图片」按钮（`accept="image/*"`，支持多选）；拖拽图片直接发送；输入框/页面任意位置 `Ctrl+V` 粘贴截图（`clipboardData.items` 中 `image/*` → 重命名为 `截图-YYYYMMDD-HHMMSS.png` 后走上传）；消息流中图片以 `.img-card` 缩略图显示（`loading="lazy"`），点击打开 `.image-viewer` 大图查看层（Esc/遮罩/×关闭，可下载原图）；图片消息不再显示为普通文件卡片，会话预览显示 `[图片] 文件名`。

3. **彻底退出**
   - `launch_app_window` 记录所启动 Edge/Chrome `--app` 进程 PID（`APP_WINDOW_PIDS`，上限 16 个）。
   - 退出流程顺序调整为：通知所有在线设备本机离线（短超时）→ `taskkill /PID <pid> /T /F` 关闭本程序启动的桌面窗口进程树（不触碰用户其它浏览器窗口）→ 停止托盘线程（`WM_CLOSE` 移除图标）→ join 在线探测 / HTTP / 剪贴板 / 发现线程 → 进程返回退出码。界面确认文案与退出提示层同步说明「窗口会关闭、托盘移除、对方变离线」。
   - 清理了旧版（v0.1.3 及之前）退出后遗留的 9 个 `data/ui-profile` Edge 进程；实测 v0.1.4 退出后 `landropw.exe` 与全部 8 个 profile Edge 进程均归零。

4. **在线 / 离线状态刷新**
   - `DiscoveryService::set_peer_online(id, online) -> bool`：可切换手动/自动节点在线状态并刷新 `last_seen`。
   - 新增后台在线探测线程（`spawn_peer_monitor`，每 4 秒一轮）：对每个已知节点并行调用 `transfer::probe_peer_alive`（1.2 秒连接/读写超时，不解析完整 health），状态变化时记录日志并推送 `peer_update` 与 `peers` SSE。
   - 退出主动通知：`transfer::notify_peer_offline` → 对端 `POST /api/peers/bye {device_id}`（校验来源 IP 与登记 IP 一致或回环），立即标记离线并推送 `peer_update`，响应 `{ok, offline}` 幂等。
   - 恢复在线：`register_inbound_peer` 对已存在节点调用 `set_peer_online(true)`，收到任意消息/文件立即恢复在线并推送 `peer_update`。

**版本与验证（v0.1.4）**
- `cargo test --offline`：38 单元 + 23 集成全部通过。新增：消息删除回退剪贴板、按会话清空、撤回同步对端且对方删除仅本机、清空仅影响目标会话与本地、图片 `/raw` 内联头与 CSP、非图片 415、存活探测真假、bye 离线与入站恢复在线、节点在线状态切换。
- `cargo build --release --offline`：`landrop.exe` 814,592 字节（子系统 3）、`landropw.exe` 815,616 字节（子系统 2）。
- 实机验证：`/api/health` 返回 `version: 0.1.4`；退出后 `taskkill` 日志记录「已关闭桌面窗口进程（1 个）」「已停止。」，`landropw.exe` 与 profile Edge 进程全部消失。
- 前端契约测试同步新事件 `message_deleted` / `messages_cleared` 与新 DOM id（`clear-conv-btn`、`send-image-btn`、`image-input`、`image-viewer`、`viewer-img`、`viewer-close-btn`、`viewer-download`）。
- 隐私边界：删除/清空均为本机内存历史，程序重启后消息本就不保留；撤回仅在对方在线且为 v0.1.4 时同步，离线或旧版本对方可能仍保留；`/raw` 仅位图内联并带 sandbox CSP。

### 10.9 v0.2.0 精简设置（保存/缓存目录、占用统计、清理缓存）与资源占用优化

**背景**：用户提出「更新设置功能，调整当前保存目录、缓存目录……更新优化部分功能，保证效率提高利用率提高占用少」，并在追问后选择「精简版设置（推荐）」：界面只保留保存目录、缓存目录、占用统计与一键清理缓存，不在界面暴露设备名/上限等字段。

**实现**

1. **目录模型与配置优先级（`src/config.rs`）**
   - `AppConfig` 新增 `cache_dir`（默认 `data/cache`），新增 CLI 参数 `--cache-dir <path>`；未显式指定缓存目录时自动跟随 `--data-dir` 为 `<data_dir>/cache`。
   - 配置优先级：内置默认值 < `<data_dir>/settings.json`（界面保存）< `--config` < 命令行参数；`settings.json` 仅覆盖运行时可调项（`device_name`、`download_dir`、`cache_dir`、`max_file_bytes`、`max_messages`、`auto_clipboard_sync`）。
   - 新增 `absolutize_path`：基于 `components().collect()` 规范化并统一为绝对路径与平台分隔符（修正 `C:/a\b` 混合路径问题）。

2. **设置与缓存模块（`src/settings.rs`，新增）**
   - `LiveSettings`：`RwLock<String>` 设备名热更新 + 数据目录位置；服务端/应用层读取设备名统一改为 `state.live.device_name()`。
   - `dir_usage`（深度 ≤ 8、条目 ≤ 50_000、不跟随符号链接）、`disk_space`（Windows `GetDiskFreeSpaceExW`）。
   - `write_settings_file`：先写 `.json.tmp` 再 rename 原子替换 `settings.json`。
   - `migrate_legacy_profile`：启动时把 `<data_dir>/ui-profile` rename 迁移到 `<cache_dir>/ui-profile`。
   - `cleanup_cache` / `remove_stale_parts`：删除浏览器可再生的缓存子目录（`Cache`、`Code Cache`、`GPUCache`、`ShaderCache`、`Crashpad`、`Service Worker/CacheStorage` 等）与超过 1 小时的 `.part`；保留 `Default/` 用户数据、接收文件与日志。
   - `startup_cleanup`：迁移 + 创建目录 + 清理过期临时文件。

3. **存储层热更新与内存封顶（`src/storage.rs`）**
   - `download_dir` / `cache_dir` 改为 `RwLock<PathBuf>`，`max_messages` 改为 `AtomicUsize`，`max_file_bytes` 改为 `AtomicU64`；新增 getter/setter，setter 立即裁剪历史并回退 `latest_clipboard`。
   - 上传先写 `<cache_dir>/tmp/.<id>.part`，校验通过后 `fs::rename` 到保存目录，跨盘失败退回复制并删除临时文件。
   - 历史新增 `MAX_HISTORY_BYTES = 8 MiB` 总字节上限（至少保留 1 条），与条数上限双重封顶。

4. **仅本机设置接口（`src/server.rs`）**
   - `/api/settings`、`/api/settings/*` 非回环来源直接 `403`。
   - `GET /api/settings`：返回 `download_dir`、`cache_dir`、`data_dir`、`settings_file`、`log_file` 以及 `usage{download_bytes, download_files, cache_bytes, cache_files, data_bytes, data_files, log_bytes, free_bytes, total_bytes}`（`data_bytes` 扣除嵌套其中的缓存目录）。
   - `POST /api/settings`：仅接受 `download_dir` / `cache_dir`；`validate_directory` 校验非空、非根目录、不等于数据目录/彼此、可创建且可写探针，缓存目录不得为数据目录祖先（防止清理缓存误删设备 ID 与日志）；写入 `settings.json` 后热更新并推送 `config_change`。
   - `POST /api/settings/clear-cache` → `{ok, removed, freed_bytes, cache_bytes}`；`POST /api/settings/open-folder` → `explorer` 打开 `downloads|cache|data`，未知目标 400。
   - `handle_clipboard_toggle` 切换后同步写入 `settings.json`。

5. **前端精简设置弹窗与上传队列（`web/index.html`、`web/styles.css`、`web/app.js`）**
   - 聊天头部新增 `#settings-btn`（仅本机主机名显示），弹窗含保存目录/缓存目录输入框、打开目录按钮、占用统计、一键清理缓存、保存/取消；Esc 或点击遮罩关闭；收到 `config_change` 且弹窗打开时自动重新加载。
   - 上传队列：`uploadQueue` + `MAX_CONCURRENT_UPLOADS = 2` + `pumpUploadQueue` / `releaseUploadSlot`，各失败路径保证释放槽位。
   - 页面隐藏（`document.hidden`）时跳过 20 秒设备刷新与 30 秒会话重绘。

6. **桌面窗口低占用（`src/app.rs`）**
   - `launch_app_window(port, cache_dir)` 使用 `<cache_dir>/ui-profile`，追加 `--disable-background-networking --disable-component-update --disable-default-apps --disable-sync --disable-extensions --disable-background-mode --disk-cache-size=52428800`。
   - 启动日志记录保存/缓存/数据目录；横幅新增「缓存目录」行。

**版本与验证（v0.2.0）**
- `cargo test --offline`：46 单元 + 27 集成全部通过。新增单元测试：配置优先级与 `--cache-dir` 默认跟随、目录占用递归统计、`settings.json` 往返写入、过期 `.part` 与缓存清理范围、运行时切换目录/上限生效、历史总字节封顶等；新增集成测试：`settings_get_update_persist_and_hot_apply_dirs`、`settings_rejects_invalid_directories_without_side_effects`、`clear_cache_removes_browser_caches_and_keeps_user_files`、`open_folder_rejects_unknown_target`，前端契约新增 13 个设置相关 DOM id 与 4 个设置路由/上传并发断言。
- `cargo build --release --offline`：`landrop.exe` 889,856 字节（子系统 3）、`landropw.exe` 890,368 字节（子系统 2）。
- 实机验证：`/api/health` 返回 `version: 0.2.0`；`/api/settings` 返回目录与占用统计；修改目录后新上传文件落到新保存目录且 `cache/tmp` 无 `.part` 残留；把保存目录设为数据目录返回 400；`clear-cache` 删除 `ui-profile/Cache`、保留 `Default/Prefs`；重启后沿用 `settings.json` 中的新目录；`data/ui-profile` 已自动迁移到 `data/cache/ui-profile`；Edge 应用窗口进程使用新的 `--user-data-dir` 与低占用参数。
- 边界：设置接口仅本机可用；不提供远程修改；清理缓存不会删除接收文件、设备 ID、日志与设置；跨盘移动失败时退回复制。

### 10.10 v0.3.0 纯享版：仅桌面端 · 主密码 · 设备配对 · 端到端加密

**背景**：用户提出「当前完整版本是简洁版，同时更新设置、其他内容到纯享版，要求登录更加注重隐私安全性；另外当前这个在其它电脑输入 IP 是不是直接就能访问，要更加注重安全性隐私性，按照标准的工程开发、设计模式来设计，就仅仅是桌面版，不能用浏览器访问，包括 UI、结构、功能进行优化，保证效率、提高利用率占用少」。确认的四个选择：① 新增纯享版、保留简洁版；② 本地主密码 + 设备配对码；③ 应用窗口 + 仅本机回环；④ 端到端加密 + 设备鉴权。

**现状回答**：简洁版默认 `open` 模式，同局域网设备在浏览器输入 `http://<IP>:18080` 即可打开完整工作台（仅设置/退出等接口限回环）。纯享版从网络层、界面层、认证层、传输层四处收紧：界面只监听 `127.0.0.1` 随机端口 + 一次性启动令牌；主密码解锁；一次性配对码互信；局域网端口只讲 AES-256-GCM 加密协议。

#### 架构与设计模式

1. **版本分层（Feature 隔离，共享核心）**：`Cargo.toml` 新增 `[features] private = []` 与 `landrop-pro` / `landropw-pro` 两个 bin（`required-features = ["private"]`）；`config.rs` 新增 `Edition{Simple, Private}`、`for_edition`、`load_from_args_for`、`usage_text_for`：简洁版 `data/`/`downloads/`/18080、纯享版 `data-pro/`/`downloads-pro/`/18443，纯享版强制 `discovery=false`、`security_mode=Open`、清空 `pin`。简洁版构建不编入任何 `private` 代码。
2. **策略 + 依赖倒置（`src/server.rs` 扩展点）**：新增 `trait PeerPlane`（`list_peers`/`online_peers`/`deliver_message`/`deliver_clipboard`/`deliver_file`/`deliver_recall`/`probe_all`/`notify_all_offline`）与 `trait Guard`（`authorize(&req, from_loopback)`、`handle_route(&state, &req, &mut reader)`、`any_session_active()`），`AppState` 增加 `plane: Option<Arc<dyn PeerPlane>>` 与 `guard: Option<Arc<dyn Guard>>`；`handle_connection` 在路由前调用 guard，路由/投递/探测统一经 plane；`deliver_message_to_peer` 等四个 `pub(crate)` 函数让 handler 与 `app.rs` 剪贴板轮询复用同一投递路径；SSE 每轮调用 `guard.any_session_active()`。简洁版保持 `None`，行为不变。
3. **模块划分（`src/private/`）**：`crypto.rs`（CNG/DPAPI FFI + HMAC/HKDF/PBKDF2/SHA-256）、`identity.rs`（身份密钥、指纹、`PairingManager`、`TrustStore`）、`auth.rs`（`AuthManager`）、`secure.rs`（配对/握手/加密帧/RPC/探测）、`ui.rs`（`ProGuard` + 纯享版专属路由）、`runner.rs`（装配与启动）、`mod.rs`（`ProContext` + `PeerPlane` 实现）。
4. **CNG 细节**：`BCryptDeriveKey` 的 `RAW_SECRET` 在 ECDH_P256 上返回 `STATUS_NOT_SUPPORTED`，改用 `"TRUNCATE"` 取共享密钥前 32 字节；ECDSA P-256 签名直接对 32 字节 SHA-256 摘要签名（64 字节 `r||s`）；AES-256-GCM 用 `BCRYPT_CHAIN_MODE_GCM` + 12 字节 nonce + 16 字节 tag + AAD；`EccKey` 以 `unsafe impl Send + Sync`（CNG 密钥句柄线程安全）并在 `Drop` 中 `BCryptDestroyKey`。
5. **身份与信任**：`identity.key` 为 DPAPI 加密的 ECDSA 私钥（熵 `landrop-pro-identity-v1`，绑定当前 Windows 用户），文件存在但解不开时报错不重建；指纹 = `SHA-256(static_pub)` 前 8 字节（`XXXX XXXX XXXX XXXX`）；`trusted.json` 仅存 `device_id/name/static_pub/ip/port/paired_at`。
6. **协议**：见 README §6.1（PAIR 以配对码为 PSK 的 HMAC 双向确认；HELLO 用固定公钥验签防冒充；HKDF 派生双向密钥；AES-256-GCM 帧 `[type][seq][len][ct][tag]`，nonce=方向前缀+序号，AAD=帧头，seq 严格递增防重放；每连接一个 RPC 的短连接）。
7. **主密码与会话**：`auth.json` 仅存 16 字节盐、迭代次数 120,000、32 字节校验值、自动锁定分钟数；会话令牌 32 字节随机、内存记录最后活跃时间；连续 5 次失败递增锁定（30s 起、上限 300s）；启动令牌每次进程启动随机 64 hex、常量时间比较；`setup` 自动登录、`change_password` 使旧会话全部失效。
8. **UI 守护层（`ProGuard`）**：非回环 `403`；`GET /` 需启动令牌（`?launch=` 或 `ld_launch` Cookie，成功时下发 `HttpOnly; SameSite=Strict` Cookie）；只读静态资源（GET 非 `/api/`）仅需启动 Cookie；解锁前仅 `/api/health`、`/api/auth/status`、`/api/auth/setup`、`/api/auth/login` 与 `/api/shutdown`（仅回环）；其余需 `ld_session` Cookie 或 `X-Landrop-Session` 头；简洁版明文入口 `ingest/delete/bye/manual` → `404`；`X-Landrop-Relay: 1` 上传 → `403`；`handle_route` 接管认证、`/api/pro/info`、配对与可信设备接口。
9. **前端（`web/` 三文件，按 `health.edition` 分支）**：`IS_PRO` 下 `api()` 不发送 `X-Landrop-Token`、401 时调用 `handleLocked()`（断开 SSE、清空内存数据、显示锁屏）；新增锁屏（`#lock-screen`：未初始化 → 设置主密码，已初始化 → 解锁）、配对弹窗（`#pair-modal`：左栏生成 6 位码 + 倒计时 + 本机地址/指纹，右栏填对方地址与码）、设置内安全区（`#pro-settings-section`：修改主密码、闲置自动锁定、可信设备列表/移除）、聊天头部「锁定」按钮（`#lock-btn`）；简洁版无需改动即保持原来界面。`api()` 内 401 分支、`scheduleReconnect` 探测、`uploadOne`、`fileDownloadUrl/filePreviewUrl`、`connectSSE`、`applyHealth`、`copyLanUrl`、`updateHeader`、`renderConvList`、`exitApp/markExited` 均按 `IS_PRO` 走纯享版文案与凭据策略。
10. **窗口 URL 脱敏**：`launch_app_window_url` 日志只记录 `http://127.0.0.1:<port>?…`，启动令牌不落盘、不进日志；桌面窗口仍用 Edge/Chrome `--app` + 独立 `ui-profile` + 低占用参数。

#### 新增/修改文件

- 新增：`src/bin/landrop_pro.rs`、`src/bin/landropw_pro.rs`、`src/private/{mod,crypto,identity,auth,secure,ui,runner}.rs`、`tests/private_tests.rs`；
- 修改：`Cargo.toml`（0.3.0、feature、bin）、`src/lib.rs`、`src/config.rs`、`src/server.rs`（PeerPlane/Guard/AppState/helper 可见性）、`src/app.rs`（可见性、`launch_app_window_url`、plane 分支、剪贴板改用 `deliver_clipboard_to_peer`、日志脱敏）、`web/{index.html,app.js,styles.css}`、`tests/integration_tests.rs`（`AppState` 增加 `plane: None, guard: None`）、`README.md`、`DESIGN.md`。

#### 验证结果（v0.3.0）

- `cargo check --offline --features private --all-targets` 与 `cargo check --offline`：0 错误、0 警告。
- `cargo test --offline`：简洁版 46 单元 + 27 集成全部通过（无回归）。
- `cargo test --offline --features private`：60 单元（其中 `private::` 14 个）+ 27 集成 + 4 纯享版集成全部通过（见 README §8）。
- `node --check web/app.js`：通过。
- release 构建：`landrop.exe` 929,280 B（CUI=3）、`landropw.exe` 929,280 B（GUI=2）、`landrop-pro.exe` 1,152,000 B（CUI=3）、`landropw-pro.exe` 1,153,024 B（GUI=2）；`target/release` 与 `dist/` 的 md5 一致。
- 实机验证（同机两实例：`landrop-pro.exe --name 验证A --port 19443`、`--name 验证B --port 19444`，各自独立数据/下载/缓存目录，窗口模式）：
  - `netstat -ano`：`0.0.0.0:19443/19444 LISTENING`（加密端口）与 `127.0.0.1:<随机端口> LISTENING`（界面端口，两实例分别为 54570 / 51354）；
  - 无启动令牌 `GET /` → `403`；错误令牌 → `403`；正确令牌 → `200` + `Set-Cookie: ld_launch=…; HttpOnly; SameSite=Strict; Path=/`；`/app.js` 带启动 Cookie → `200`；`/api/health` → `edition:"pro", secure:true, auth_required:true, discovery:false, lan_url:null`；仅启动 Cookie 调 `/api/peers`、`/api/pro/info`、`/api/pro/pair/start` → `401 {"ok":false,"error":"locked"}`；
  - 首次设置主密码 → `{"ok":true}`；`/api/pro/info` 返回指纹 `712B 0021 1F78 5602`（A）/`4BCB 0A68 0195 6C75`（B）、`lan_port`、`lan_ips:["10.33.18.23"]`、`trusted:[]`、`auto_lock_minutes:15`；
  - A `POST /api/pro/pair/start` → `{"ok":true,"code":"303902","expires_in":300,...}`；B `POST /api/pro/pair/connect {"address":"127.0.0.1:19443","code":"303902"}` → `{"ok":true,"peer":{…}}`；随后 A `/api/peers` 含 B、B `/api/peers` 含 A（`online:true`），A `/api/pro/info` 的 `trusted` 含 B 的指纹与 `static_pub`，`pairing` 回到 `{"active":false}`；
  - B `POST /api/messages`（群聊）→ `queued_peers:1`，A `GET /api/messages` 收到同内容消息；B 私聊 `to_id=A` → `delivered:1`；B `DELETE /api/messages/{id}` → `recall_targets:1`，A 侧该消息被移除；
  - B `POST /api/files/upload` 300,000 字节随机文件 → A 保存目录出现 `verify.bin`，两端 SHA-256 一致（`c590745c…`）；
  - 局域网隔离：`curl --noproxy '*' http://10.33.18.23:<界面端口>/` → 连接被拒绝（exit 7）；`http://10.33.18.23:19443/`、`/api/health` 与 `http://127.0.0.1:19443/` → 连接被重置、0 字节（exit 56），无任何 HTML/JSON；
  - 手动锁定 `POST /api/auth/logout` → `/api/peers` 返回 `401`，`/` 仍 `200`（启动 Cookie 有效、需重新登录）；
  - `POST /api/shutdown`：B 日志「已通知 1/1 台可信设备本机离线 / 已关闭桌面窗口进程（1 个）/ 已停止」、A 同样优雅退出，无残留 `landrop-pro.exe` 进程；
  - 落盘检查：`auth.json` 仅 `salt/iterations/verifier/auto_lock_minutes`；`identity.key` 为 DPAPI blob（头 `01 00 00 00 d0 8c 9d df …`）；`trusted.json` 仅公钥/指纹/地址；日志中启动令牌出现次数 0；数据目录检索主密码明文出现 0 次。

#### 边界与后续可扩展

- 纯享版不提供离线消息队列、断点续传、跨网段/中继、手机端与网页端（与简洁版一致）；主密码忘记只能删除 `auth.json` 重置；`identity.key` 绑定当前 Windows 用户（换机/换用户需重新配对）。
- 自动锁定超时目前由 `AuthManager` 的会话最后活跃时间与 5–240 分钟配置控制（单测覆盖配置持久化与改密失效；超时路径由集成测试用 `logout` 等价验证 SSE 断开）。
- 未做：多设备间可信设备列表同步、配对二维码、硬件密钥/生物识别解锁、按会话的端到端加密密钥轮换。

### 10.11 v0.3.1 文件传输实时进度（传送中 / 速度 / 大小）与粘贴任意文件 / 截图

#### 背景

v0.3.0 及之前，界面只在「浏览器 → 本机服务」上传阶段显示百分比进度；文件落盘后真正耗时的是「本机 → 对端」的局域网发送 / 端到端加密发送，以及接收端的落盘过程，界面上却直接出现文件卡片、没有任何「传送中 / 速度 / 大小」反馈。同时 `Ctrl+V` 只接受图片，资源管理器里复制的任意文件无法粘贴发送。

#### 设计

1. **传输跟踪器（`src/transfers.rs`）**：`TransferTracker` 持有 `Arc<EventHub>` + `Mutex<HashMap<id, Entry>>`，每条传输记录 `direction(send|receive)`、`name`、`total`、`done`、`speed`、`status(transferring|done|failed)`、`peer_id/peer_name`、`error`；`begin / advance / finish / fail` 四个操作，`advance` 每 60 ms 采样一次瞬时速度并做 0.65/0.35 指数平滑，SSE `transfer` 事件按 120 ms 节流推送（约 8 帧/秒），完成/失败条目保留 3 s / 8 s 后由下一次操作清理，内存有界；`snapshot()` 供 `GET /api/transfers` 恢复页面刷新 / 断线重连后的进行中条目。
2. **接收端进度复用 `ProgressReader`**：包装任意 `Read`，每读到一块数据推进 `done` 并调用 `tracker.advance`；简洁版 `handle_file_upload` 包住 `Take<&mut BufReader<TcpStream>>`（仅当 `X-From-Id != 本机 device_id` 时启用，避免本机界面上传出现重复两行），纯享版 `handle_rpc_file` 包住 `FrameReader`（加密帧明文计数）。
3. **发送端进度钩子**：简洁版 `push_file_to_peer_with_progress` 在每写入 64 KB 后回调已发送字节数，`deliver_file_to_peer` 用其驱动 tracker（每台目标设备一条传输）；纯享版 `send_file_to_peer` 拆为外层（`begin` + 结果匹配 `finish/fail`）与 `send_file_to_peer_inner`（每写一帧 `advance`）。
4. **AppState / ProContext 共享同一 tracker**：简洁版在 `app.rs` 创建；纯享版在 `ProContext::new` 创建并注入 `build_app_state`，UI SSE 与加密传输共用同一 `EventHub` 与 `TransferTracker`，因此锁屏后自动锁定会随 SSE 断开而停止推送。
5. **前端统一传输面板**：`index.html` 在聊天流与输入框之间新增 `#transfer-panel`；`app.js` 把本机 XHR 上传（`state.uploads`，计算上传速度与平均速度）与服务端 `state.transfers` 合并渲染为统一卡片：方向标签（发送/接收）、文件名、百分比、进度条、`传送中 · 已传 / 总大小 · 速度`、`发送给 X / 来自 X`；完成后短暂显示 `已完成 · 总大小 · 平均速度`（1.4 s）再自动移除，失败显示原因（6 s）；`requestAnimationFrame` 合并刷新，不重绘聊天流。
6. **粘贴任意文件与截图**：`handlePasteFiles` 读取 `clipboardData.items` 中所有 `kind === 'file'` 项（回退 `clipboardData.files`），不再限制图片 MIME；`normalizePastedFile` 仅对匿名位图（`image.png` / `blob` / 无名字）重命名为 `截图-时间.png`，资源管理器复制的真实文件保留原名（无名字时生成 `粘贴文件-时间.ext`）；纯文字/富文本仍走浏览器默认粘贴。未解锁 / 未启动 / 已退出时不接受粘贴与拖拽上传。
7. **未改动隐私与安全边界**：全局剪贴板自动同步仍只处理纯文本且默认关闭；粘贴走浏览器剪贴板事件，不新增系统剪贴板读取；纯享版 `GET /api/transfers` 仍受 `ProGuard` 的启动 Cookie + 会话校验保护，未解锁返回 401。

#### 新增 / 修改文件

- 新增 `src/transfers.rs`（含 3 个单元测试：状态流转与事件、`ProgressReader` 计数、未跟踪透传）；
- `src/lib.rs` 导出 `transfers`；`src/server.rs` 增加 `AppState.transfers`、`GET /api/transfers`、`deliver_file_to_peer` 与 `handle_file_upload` 进度钩子；`src/transfer.rs` 新增 `push_file_to_peer_with_progress`；
- `src/app.rs`、`src/private/mod.rs`、`src/private/secure.rs` 接入 tracker；`tests/integration_tests.rs` 新增 `file_transfer_progress_events_and_snapshot_api` 并扩展内嵌前端契约断言；`tests/private_tests.rs` 在加密文件传输后断言两端 `done` 进度记录；
- `web/index.html`、`web/app.js`、`web/styles.css`：传输面板、SSE `transfer`、统一上传/发送/接收进度、粘贴任意文件与截图；
- `Cargo.toml` 版本 0.3.1；`.gitignore` 忽略 `/dist/data-pro/`、`/dist/downloads-pro/`。

#### 验证结果（v0.3.1）

- `cargo check --offline --all-targets` 与 `cargo check --offline --features private --all-targets`：0 错误、0 警告；`node --check web/app.js` 通过。
- `cargo test --offline`：简洁版 49 单元 + 28 集成全部通过；`cargo test --offline --features private`：63 单元（含 14 个 `private::`）+ 28 集成 + 4 纯享版集成全部通过。
- release 构建并覆盖 `dist/`：`landrop.exe` / `landropw.exe` 967,168 B，`landrop-pro.exe` / `landropw-pro.exe` 1,189,888 B，`target/release` 与 `dist/` md5 一致。
- 实机冒烟（`dist/landrop.exe --no-window --port 18096`，版本 0.3.1）：以 `curl --limit-rate 80k` 模拟对端上传 2 MiB 文件，`GET /api/transfers` 返回 `[{"direction":"receive","name":"demo-2mb.zip","total":2097152,"done":491520,"speed":80073,"status":"transferring","peer_name":"测试电脑",…}]`，上传结束后返回 `[]`（完成条目按保留期清理），说明接收进度、总量与速度计算正确。

#### 边界

- 传输面板只在文件实际开始收发后出现；目标设备离线时只有上传阶段的短暂进度（完成后文件卡片仍在，供对方上线后手动查看/重试）。
- 速度在传输中为滑动平均（约 60 ms 采样），完成时显示全程平均速度；小文件可能因耗时过短只显示平均速度。
- 粘贴依赖浏览器 `clipboardData`：Chrome/Edge 支持资源管理器复制文件与截图；文件夹粘贴会按浏览器提供的文件列表处理（可能只包含文件不含目录结构），复杂目录仍建议打包压缩；全局自动剪贴板同步仍不支持图片/文件（见 §10.7 隐私约定）。
