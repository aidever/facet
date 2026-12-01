# Facet

**把指纹浏览器放到云端，在本地像用本机浏览器一样使用它。**

Facet 在一台 Linux 服务器上运行无界面（headless）的 [Camoufox](https://github.com/daijro/camoufox)
指纹浏览器，并把它“画面”以 **WebRender 绘制指令**（而不是视频）的形式传到 Windows / macOS 客户端，
由客户端在本地重新绘制。文字和界面在客户端是矢量级清晰的，带宽远低于远程桌面，
而网页看到的始终是服务器上那个指纹一致、IP 一致的浏览器。

![facet-replay 从录制的数据流渲染出的维基百科页面](replay-wikipedia.png)

- 客户端：Windows 10/11 x64、macOS 11+（Apple 芯片与 Intel 通用）；Linux x64 也可用
- 服务端：Linux x86-64（Debian 12+ / Ubuntu 22.04+）
- 许可：MPL-2.0

---

## 项目背景

做跨境电商、社媒矩阵、广告投放的人需要长期维护许多“身份”：每个账号要有固定的浏览器指纹
（UA、屏幕、字体、WebGL、时区、语言……）和固定的出口 IP。常见做法有两种，各有硬伤：

| 做法 | 问题 |
|---|---|
| 本地指纹浏览器 + 代理 | 指纹在本机生成，真实硬件、系统字体、时区、WebRTC 容易泄漏；换电脑或多人协作时，环境、Cookie 难以迁移；代理链路不稳定时直接掉线或暴露真实 IP。 |
| 云电脑 / 远程桌面（RDP、VNC、云手机式串流） | 传的是视频画面：文字发糊、滚动卡顿、带宽高（每路几 Mbps）；一台云主机通常只能跑一个完整桌面，成本高。 |

Facet 走第三条路：**浏览器在云端运行，绘制在本地完成。**
浏览器、Cookie、IP、指纹全部固定在服务器上；本地只负责“显示”和“操作”，
因此换电脑、多人轮流使用都不会改变网站看到的环境。

## 作用

- **一台服务器同时运行多个浏览器身份**（默认最多 4 个，`--max-browsers` / `FACET_MAX_BROWSERS`）：每个指纹配置一个浏览器，
  各自独立的数据、声音、下载和窗口；指纹由 Camoufox 的指纹库生成（Windows / macOS / Linux 身份可选），
  时区、语言、地理位置可按服务器或代理的 IP 自动匹配；服务器重启后正在运行的浏览器自动恢复，会话（标签页、登录状态）保留。
- **本地使用体验接近本机浏览器**：
  - 文字清晰（客户端本地光栅化，支持 Windows ClearType、HiDPI/Retina）；
  - 窗口大小自适应：远端浏览器窗口跟随客户端窗口大小（限制在指纹的屏幕尺寸之内），1:1 显示不缩放；
  - 键盘、鼠标、滚轮、中文输入法、右键菜单、下拉框、弹出面板；
  - **剪贴板双向同步**（文本）；
  - **文件上传**：网页的“选择文件”会弹出本机的文件对话框；
  - **文件下载**：浏览器下载完成的文件自动保存到本机“下载”文件夹；
  - **声音**：网页声音（Opus 编码）在本机播放；
  - 鼠标指针形状同步（手形、文本、调整大小……）；
  - 网页全屏（视频）时客户端自动全屏，F11 手动切换全屏；
  - 断线自动重连，服务器或浏览器重启后自动恢复画面；
  - **延迟显示**：窗口标题实时显示“操作 → 画面”的往返延迟，管理器里有到每台服务器的延迟曲线；
  - **掩盖延迟**：滚轮滚动先在本地移动画面（客户端学会滚轮与页面滚动的比例后预测，服务器跟上后无缝衔接，
    到页面底部等不跟随时退回）；网络跟不上时视频自动降低码率，恢复后再升回（设 `FACET_NO_SCROLL_PREDICT=1` 关闭滚动预测）。
- **安全**：客户端与服务端之间是 TLS 加密连接，客户端用“证书指纹钉扎”验证服务器（无需域名和 CA），
  用随机令牌鉴权；一条 `facet://` 链接包含全部连接信息。
- **多客户端与分享**：多个客户端可以同时连接同一个浏览器，后加入者看到相同画面。管理器里可以创建**分享链接**：
  “可操作”或“只读”（只能观看），可限定某一个浏览器，随时撤销（已连接的立即断开）；主令牌怀疑泄露时可一键更换。

## 原理

### 整体结构

```
 本机：facet-client（Windows / macOS）           云端：facet-server（Linux）                 云端：camoufox-bin --headless
 ┌──────────────────────────────┐   TLS 1.3  ┌───────────────────────────────┐   FIFO   ┌──────────────────────────────┐
 │ WebRender + SWGL（CPU 渲染）  │◀──────────│ 录制日志（给后加入的客户端回放）│◀─────────│ WebRender 事务录制器          │
 │ winit 窗口 + softbuffer       │  view 连接 │ 事件 / 声音 / 下载 广播         │          │ (webrender::nvr)             │
 │ 弹出层叠加、光标、全屏        │            │ PulseAudio 虚拟声卡 → Opus      │◀─────────│ 声音 → PulseAudio null sink   │
 │ Opus 解码 → 系统声卡          │            │                               │          │                              │
 │ 剪贴板、文件对话框、下载保存  │──────────▶│ 令牌校验、窗口尺寸限制、上传落盘│─TCP 回环▶│ camoufox.cfg 中的 Facet 脚本：  │
 └──────────────────────────────┘ input 连接 └───────────────────────────────┘          │ 注入输入、剪贴板、文件选择器、│
                                                                                         │ 下载监听、标题/弹出层/光标上报│
                                                                                         └──────────────────────────────┘
```

### 为什么传“绘制指令”而不是视频

Firefox 的渲染分两步：页面布局后生成 **显示列表**（display list：在哪里画什么文字、矩形、图片、阴影……），
再由 **WebRender** 把显示列表合成为像素。WebRender 是独立的 Rust 库，所有输入都通过“事务”（transaction）
经 `RenderApi::send_transaction` 送入。

Facet 在服务器上的 Gecko 里打了一个小补丁（`gecko/nvr-gecko.patch`）：在 `send_transaction` 处把每个事务
（显示列表、字体、图片、预先光栅化的 blob 图块、滚动/动画属性……）序列化后写入一个 FIFO。
facet-server 读取这些记录，用 zstd 压缩后转发给客户端；客户端内置**同版本**的 WebRender，
用纯 CPU 的软件 GL（SWGL）重放这些事务，得到与服务器上完全一致的画面。

好处：

- **清晰**：文字由客户端用本机字形光栅化器绘制（Windows 上为 DirectWrite/ClearType），没有视频压缩的模糊和色块；
- **省带宽**：静止页面几乎不产生数据（实测约 1 KB/s，主要是心跳），滚动只传滚动偏移和新进入视野的内容；
  实测在维基百科长文中持续滚动约 60–70 KB/s（1280×800 窗口）。新客户端连接时要先回放录制日志，
  浏览几分钟后约数 MB（已压缩）；
- **低延迟**：没有视频编码/解码的缓冲。

### 视频

网页里的 `<video>` 是例外：每一帧都是一张新的 YUV 图像，按像素传输带宽太大。
浏览器解码出的视频帧在 WebRender 里是几张“外部图像”（Y、U、V 三个平面，或 Y 和交错的 UV），
每帧更新同一组图像键。录制补丁读取这些平面后，在记录里只留一个占位图，平面本身单独发给 facet-server；
服务器把它们拼成一帧，用 OpenH264 编码成 H.264（4:2:0，8 位，每路视频一个编码器，在独立线程中编码，
编码跟不上时跳过旧帧而不是排队）。客户端用 OpenH264 解码，还原成原来格式的平面，
放进 SWGL 纹理，作为“外部图像”交给同一组图像键，所以视频的缩放、裁剪、圆角、叠加的控件等都仍由 WebRender 按页面绘制
（和 Firefox 软件渲染播放视频的方式相同，走 SWGL 的 YUV 快速路径）。客户端每帧只合成窗口里变化的部分。

- 码率按画面大小自动设定：约 0.08 bit/像素/帧，按 30 fps 计 720p 约 2.2 Mbit/s，1080p 约 5 Mbit/s，最高 8 Mbit/s；
  某个客户端的网络跟不上（发送队列溢出）时码率逐步降到最低 30%，稳定 10 秒后再逐步升回；
  超过 1920×1088 的视频先缩小再编码；
- 视频帧不进入回放日志：新客户端连上或某个客户端跟不上时，服务器强制编码关键帧（暂停的视频也会重发当前画面）；
- 音频不经过视频通道，仍是独立的 Opus 流。

代价：客户端和浏览器必须来自**同一份 WebRender 源码**（记录格式是 WebRender 内部类型的 bincode）。
本仓库的 `wr/` 就是从该 Camoufox 版本中取出的 WebRender，因此三者总是一起发布、一起升级。
版本不一致时会通过魔数和协议版本号明确报错，而不是花屏。

### 后加入与内存控制

新客户端需要浏览器当前的完整状态（显示列表、图片、字体……）。服务器在内存中保留录制日志，
新客户端连上时先回放日志（期间窗口标题显示 “loading…”，不绘制中间画面），再接收实时数据。

- **压缩（compaction）**：日志每增长约 8 MiB，服务器在后台把所有客户端都已收到的部分合并成“当前状态”：
  每个文档一条记录（仍在使用的图片、字体、每个 pipeline 最新的显示列表、滚动位置等），旧的显示列表和已删除的图片被丢弃。
  因此新客户端下载的量取决于当前页面，而不是浏览器运行了多久。
- **图片**：浏览器发出的是解码后的像素。服务器把较大的图片编码为 WebP 再发送（不透明图片有损，质量 88；
  带透明度的图片无损并保留透明像素的颜色），通常只有原来的 1/10–1/20。
- **字体文件**只发送一次：客户端把字体按 SHA-256 缓存在磁盘上（Windows `%LOCALAPPDATA%\facet\fonts`，
  macOS `~/Library/Caches/facet/fonts`，Linux `~/.cache/facet/fonts`，最多 1 GiB），连接时告诉服务器自己已有哪些，
  服务器只发送缺少的（浏览器的中日韩字体约 35 MB）。

实测（B 站首页，Retina 缩放 2）：首次连接约 45 MB（其中字体约 43 MB），之后重连约 2–4 MB。

日志在内存中按 4 MiB 一段压缩存放（zstd），新客户端直接收到这些压缩段。
日志有上限（默认 512 MiB 压缩后大小，`--max-log-mb`；按实测估算，持续高强度浏览约 2–3 小时，日常使用更久）。超过上限后日志被丢弃；之后若有新客户端加入，
服务器会重启浏览器（会话恢复会自动打开原来的标签页、保持登录），所有客户端自动重连并从新的日志开始。

### 输入与浏览器内的脚本

facet-server 在启动浏览器时设置 `MOZ_NVR_INPUT_PORT` 和一次性令牌，`camoufox.cfg` 中的 Facet 脚本
（`gecko/nvr-input.cfg.js`，仅在该变量存在时启用）在 127.0.0.1 上监听，接收服务器转发的 JSON 输入，并：

- 用 Juggler（Playwright 驱动 Firefox 的同一套机制）的方式把鼠标、键盘注入为**可信的**窗口级事件，
  用 `nsITextInputProcessor` 提交输入法文字，网页看到的是普通用户输入；
- 上报窗口标题、弹出层（菜单、下拉框都是独立的 WebRender 文档）的位置，客户端把它们叠加到页面上；
- 用一个替换了 `@mozilla.org/filepicker;1` 的文件选择器把“选择文件”转给客户端，上传完成后把服务器上的路径交给页面；
- 监听下载列表，下载完成时通知服务器把文件推给客户端；
- 同步剪贴板；把新窗口合并为标签页（客户端只显示一个窗口）；
- 光标形状由 Gecko 补丁中的 `HeadlessWidget::SetCursor` 发出通知，脚本转发给客户端。

### 窗口尺寸与指纹一致性

指纹中有固定的屏幕尺寸（如 1920×1080）。客户端窗口变化时，远端浏览器窗口跟随变化（防抖 150 ms），
但不会超过指纹的屏幕尺寸，也不小于 400×300 —— 这与真实用户在 1920×1080 显示器上调整窗口大小时网页看到的情况一致：
`screen.*` 始终是指纹值，`window.outerWidth/innerWidth` 是真实窗口大小。

### 声音

服务器为浏览器启动一个私有的 PulseAudio（只有一个 null sink，即“虚拟声卡”），`parec` 采集其输出，
编码为 48 kHz 立体声 Opus（每包 20 ms，128 kbps，静音时不发送），客户端解码后经 60 ms 抖动缓冲送入系统默认输出设备。

浏览器保留 Firefox 默认的自动播放策略（有声自动播放要等用户操作；改掉会让 `getAutoplayPolicy()` 和真实 Firefox 不一致）。
所以 B 站等网站自动播放时往往是**静音**的：点一下播放器上的喇叭图标即可。客户端日志每 10 秒记录一行
`audio: … packets/s, peak …%`，没有这一行就说明服务器没有发来声音（网页静音或没在播放）。

### 连接与安全

- 每个客户端建立两条 TLS 连接：`view`（服务器 → 客户端：画面、事件、声音、下载）和 `input`（客户端 → 服务器：输入、剪贴板、上传）。
  两条都以一行 JSON 握手开始：`{"v":2,"token":"…","role":"view","profile":"…"}`（`profile` 选择浏览器，默认最后启动的那个）。
- 服务器首次启动时生成自签名证书（`/var/lib/facet/tls`）；链接中的 `cert=` 是证书的 SHA-256，客户端只接受该证书（钉扎），
  中间人无法冒充服务器。重装服务器（证书变化）后需要换新链接。
- 令牌是 144 位随机数，常量时间比较。主令牌（`/var/lib/facet/token`）可以管理服务器，**主链接等同于服务器的控制权，请勿泄露**；
  分享链接的令牌保存在 `/var/lib/facet/tokens.json`，只能观看或操作浏览器，不能管理服务器。
- 双方每 15 秒心跳，45 秒无数据视为断线，客户端以 1–15 秒退避重连。

协议细节见 [`facet-proto/src/lib.rs`](facet-proto/src/lib.rs)。

---

## 安装

### 服务器（Linux x86-64）

至少 2 核 4 GB 内存、5 GB 可用磁盘（浏览器连同三套系统字体约 2.5 GB），开放一个 TCP 端口（默认 7878）。

```sh
# 在服务器上，以 root 身份：
curl -LO https://github.com/aidever/facet/releases/download/v2.1.0/facet-server-2.1.0-linux-x86_64.tar.gz
tar xzf facet-server-2.1.0-linux-x86_64.tar.gz
cd facet-server-2.1.0
./install.sh                      # Windows 身份，时区/语言按服务器 IP
# 或：./install.sh --proxy http://1.2.3.4:8080   # 浏览器走代理，时区/语言按代理 IP
#     ./install.sh --os macos --port 443 --start-url https://example.com
```

安装脚本会：安装依赖（PulseAudio、GTK 等运行库、Python venv）、把程序装到 `/opt/facet`、
生成浏览器指纹 `/etc/facet/fingerprint.json`、创建并启动 systemd 服务 `facet`（以 `facet` 用户运行），
最后打印客户端链接：

```
facet://3f9c…@203.0.113.7:7878?cert=5be1…
```

常用命令：

```sh
sudo facet-server link                 # 再次显示客户端链接
journalctl -u facet -f                 # 查看日志
sudo facet-fingerprint --geoip --out /etc/facet/fingerprint.json && sudo systemctl restart facet   # 换一个新身份
sudo facet-fingerprint --proxy socks5://1.2.3.4:1080 --geoip --out /etc/facet/fingerprint.json   # 换代理
sudo ./install.sh --uninstall [--purge]                       # 卸载（--purge 同时删除数据）
```

更多选项写在 `/etc/facet/facet.env`（`FACET_ARGS`，见 `facet-server --help`），例如 `--public-host 域名`、`--max-log-mb`、`--no-audio`。

> 云服务器请在安全组/防火墙中放行该 TCP 端口。安装脚本会自动在已启用的 ufw 中放行。

### 服务器：Docker

```sh
docker run -d --name facet --restart unless-stopped --shm-size 2g \
  -p 7878:7878 -v facet-data:/var/lib/facet \
  ghcr.io/aidever/facet:latest
docker logs -f facet                     # 首次启动生成指纹，看到 "browser is streaming" 即就绪
docker exec facet facet-entrypoint link    # 客户端链接
```

环境变量（`FACET_OS`、`FACET_PROXY`、`FACET_PUBLIC_HOST` 等）和 docker compose 示例见 [`docker/README.md`](docker/README.md)。

### 客户端

从 [Releases](https://github.com/aidever/facet/releases) 下载。有两种：

**Facet 管理器（推荐）**：服务器管理、指纹配置管理、远端监控，自带浏览器窗口程序。

| 系统 | 文件 |
|---|---|
| Windows | `facet-manager-*-windows-x86_64-setup.exe` |
| macOS | `facet-manager-*-macos-universal.dmg`（没有 Apple 公证：第一次请**右键 → 打开**） |
| Linux | `facet-manager-*-linux-amd64.deb` 或 `.AppImage` |

- **服务器**：粘贴 `facet-server link` 的链接添加；实时显示 CPU、内存、磁盘、网络（整机与浏览器进程）、最近 10 分钟曲线、
  浏览器状态与日志；可重启/停止/启动浏览器、在远端打开网址、管理服务器上各配置的浏览器数据。
- **指纹配置**：指纹保存在**本机**（`%APPDATA%\facet\manager`、`~/Library/Application Support/facet/manager`、
  `~/.config/facet/manager`）。新建时由服务器上的 Camoufox 指纹库生成（可选系统、代理、按出口 IP 匹配时区语言）；
  每个配置可设代理、启动页、分组、标签、备注，可检测代理出口、复制、重新生成、导入/导出（JSON）。
  **启动**时把指纹和代理发送到服务器，服务器为它启动一个浏览器（与其它配置的浏览器同时运行），
  每个配置有独立的浏览器数据（Cookie、登录状态）。服务器详情页列出各浏览器的状态、CPU 和内存，可分别打开窗口、停止、重启、关闭。
- **分享与令牌**：创建“可操作”或“只读”分享链接（可限定一个浏览器）、复制、撤销；更换主令牌。
- **自动更新**：启动时检查新版本（可在设置里关闭），一键下载安装（安装包经签名校验）；更新后提示“已更新到 vX”。
  Linux 的 `.deb` 安装请下载新包更新（AppImage 可自动更新）。
- **外部调用接口**：设置里可开启本机 HTTP API（见下文“集成”）。

**单独的窗口程序**（只连接一台服务器，不含管理功能）：

- **Windows**：`facet-client-windows-x86_64.zip`，解压后运行 `facet-client.exe`（单文件，无需安装）。
- **macOS**：`facet-client-macos-universal.zip`，解压得到 `Facet.app`，拖到“应用程序”。
  该应用没有 Apple 开发者签名，第一次打开时请**右键 → 打开**（或执行 `xattr -dr com.apple.quarantine "/Applications/Facet.app"`）。

首次使用：在服务器上复制 `facet-server link` 输出的整行链接，然后启动客户端，它会识别剪贴板中的链接，确认后保存，以后直接连接。
也可以手动写配置文件 `facet-client.ini`（放在程序旁边（macOS 为 `Facet.app` 旁边），或 Windows `%APPDATA%\facet\`、
macOS `~/Library/Application Support/facet/`），见 [`docs/client-ini-example.ini`](docs/client-ini-example.ini)：

```ini
link = facet://TOKEN@HOST:7878?cert=...
fullscreen = no
clipboard = yes
audio = yes
hidpi = yes
```

快捷键：**F11** 全屏；macOS 上 **⌘** 相当于远端的 Ctrl（⌘C/⌘V/⌘T/⌘W…），**⌘Q** 退出客户端。
日志：Windows `%LOCALAPPDATA%\facet\facet-client.log`，macOS `~/Library/Application Support/facet/facet-client.log`。

---

## 集成与二次开发

管理器的全部功能也可以被其他程序使用，三种方式：

### 1. Rust 库 `facet-sdk`

```toml
[dependencies]
facet-sdk = { git = "https://github.com/aidever/facet", tag = "v2.1.0" }   # features = ["controller"] 含 HTTP API
```

```rust
use facet_sdk::{Control, GenerateOptions, LaunchProfile, Link};

let link = Link::parse("facet://TOKEN@HOST:7878?cert=...").expect("not an facet:// link");
let c = Control::connect(&link)?;
let s = c.stats()?;                                   // CPU、内存、网络、磁盘、浏览器状态
println!("cpu {:.1}% mem {}/{}", s.cpu, s.mem_used, s.mem_total);
let fp = c.generate(&GenerateOptions { os: "macos".into(), geoip: true, ..Default::default() })?;
c.launch(&LaunchProfile { id: "shop-a".into(), name: "店铺 A".into(), fingerprint: fp, proxy: String::new(), url: String::new() })?;
```

- `Control`：一台服务器的控制连接（监控、日志、启动配置、生成指纹、检测代理、打开网址、管理远端数据）。
- `Store`：本地的服务器与指纹配置（与管理器共用同一目录格式）；`Manager`：两者合起来，并负责打开窗口（`facet-client` 进程）。
- `controller`（feature）：把 `Manager` 作为 HTTP API 提供。
- 不依赖 WebRender 等渲染代码，编译很快。示例：[`facet-sdk/examples/facet-ctl.rs`](facet-sdk/examples/facet-ctl.rs)。

### 2. 本机 HTTP API（类似 Clash 的 external-controller）

管理器“设置”里开启，或者不带界面运行窗口程序的 core 模式：

```sh
facet-client core --controller 127.0.0.1:9095 --secret 至少8位的密钥 [-d 数据目录]
```

```sh
H="Authorization: Bearer 密钥"
curl -H "$H" -X POST localhost:9095/servers -d '{"name":"美国-1","link":"facet://..."}'
curl -H "$H" -X POST localhost:9095/profiles/generate -d '{"name":"店铺 A","os":"windows","proxy":"http://...","geoip":true}'
curl -H "$H" -X POST localhost:9095/profiles/PROFILE_ID/launch -d '{"viewer":true}'
curl -H "$H" localhost:9095/servers/SERVER_ID/stats
```

全部接口（服务器、监控、日志、指纹配置增删改查/生成/导入导出/启动、窗口、设置）见
[`facet-sdk/src/controller.rs`](facet-sdk/src/controller.rs) 开头的表格。JSON 进出；错误为 4xx/5xx 加 `{"error","kind"}`。

### 3. 控制协议

直接连服务器（与窗口相同的 TLS 与令牌，角色 `control`），每行一个 JSON 请求/应答，见
[`facet-proto/src/lib.rs`](facet-proto/src/lib.rs) 中的 `control` 模块。需要服务端 2.0.0 及以上。

---

## 从源码构建

```sh
# 客户端与服务端程序（Rust 1.80+）
cargo build --release -p facet-client -p facet-server
# Linux 需要：libasound2-dev libgtk-3-dev cmake
# Windows 客户端（在 Linux 上交叉编译，静态链接）：
scripts/build-windows-gnu.sh
# macOS 通用 .app：
scripts/bundle-macos.sh <arm64 facet-client> <x86_64 facet-client> out/
# 管理器（Tauri 2；Linux 需要 libwebkit2gtk-4.1-dev）：先把 facet-client 复制为
# facet-manager/binaries/facet-client-<目标三元组>，例如 facet-client-x86_64-unknown-linux-gnu
cd facet-manager && npx @tauri-apps/cli@2 build
```

浏览器（只在构建服务端发行包时需要，约 1 小时，需要 16 GB 以上内存）：

```sh
git clone https://github.com/daijro/camoufox && cd camoufox && git checkout v159.0-beta.42
make dir                                   # 取得 Firefox 源码并打上 Camoufox 补丁
cd camoufox-159.0-beta.*/ && git apply /path/to/facet/gecko/nvr-gecko.patch
./mach build && ./mach package             # 之后用 scripts/package-server.sh 打包
```

| 目录 | 内容 |
|---|---|
| `gecko/nvr-gecko.patch` | Gecko 补丁：WebRender 事务录制器（`webrender/src/nvr.rs`）、外部图像读取、无头光标通知。 |
| `gecko/nvr-input.cfg.js` | 浏览器内的 Facet 脚本（输入、剪贴板、文件、下载、弹出层…）。 |
| `wr/` | 与浏览器同版本的 WebRender / SWGL 源码（来自 Firefox，MPL-2.0）。 |
| `facet-proto/` | 协议常量与链接格式。 |
| `facet-server/` | 服务端。 |
| `facet-client/` | 窗口程序（`facet-client`，含 `core` HTTP API 模式）与离线回放工具（`facet-replay`）。 |
| `facet-sdk/` | 给其他程序用的 Rust 库：控制连接、本地存储、HTTP API。 |
| `facet-manager/` | 管理器（Tauri 2）。 |
| `docker/` | Docker 镜像。 |
| `server/` | 安装脚本、指纹生成器。 |
| `scripts/` | 构建、打包、测试脚本。 |

## 已知限制

- 网页视频以 H.264 传输（见上文“视频”），带宽按画面大小约 2–5 Mbit/s；画质低于本地播放，受服务器 CPU 影响（软件编码）。
  Canvas、WebGL 和普通图片以图像传输（较大的为 WebP，见上文），动画多的页面比普通浏览耗带宽。
- 每个浏览器约占 0.5–1.5 GB 内存和一份 CPU；同时运行的数量受 `--max-browsers`（默认 4）限制，请按服务器配置调整。
- 剪贴板只同步文本；上传不支持选择文件夹。
- 录制日志达到上限（默认 512 MiB 压缩后大小，持续高强度浏览约 2–3 小时）后，**新的**连接（包括断线重连、电脑睡眠唤醒）
  会让服务器重启浏览器：标签页和登录状态由会话恢复保留，但页面会重新加载，未提交的表单内容会丢失。
  内存充足时可调大 `--max-log-mb`。
- HTTP 代理的账号密码由浏览器弹窗询问一次（可保存）；Firefox 不支持带密码的 SOCKS5 代理。
- macOS 应用使用固定的自签名证书签名（升级后系统不会重新询问权限），但未经 Apple 公证（见上文的打开方法）。

## 赞助

Facet 的开发需要反复编译整个浏览器（Gecko + 补丁）：在 16 核机器上一次构建约 20 分钟，打包约 40 分钟，
本地电脑基本无法胜任。如果这个项目对你有用，**希望能赞助一台开发用服务器**：

- 配置：**16 核 / 32 GB 内存起**，200 GB 以上 SSD，Linux x86-64
- 形式：云服务器额度、独立服务器、长期可用的实例都可以
- 联系：在 [Issues](https://github.com/aidever/facet/issues) 留言

也可以用微信扫码赞赏，金额随意：

<img src="docs/images/wechat-reward.png" alt="微信赞赏码" width="260">

## 致谢

Facet 建立在这些开源项目之上，感谢它们的作者和贡献者：

- [Camoufox](https://github.com/daijro/camoufox)：服务器上运行的指纹浏览器及其指纹库
- [Firefox / Gecko](https://www.mozilla.org/firefox/) 与 [WebRender](https://github.com/servo/webrender)（Mozilla）：浏览器引擎与绘制，客户端用 WebRender + SWGL 在本地重新绘制
- [OpenH264](https://github.com/cisco/openh264)（Cisco）：视频编解码
- [Tauri](https://tauri.app)：管理器桌面程序
- [rustls](https://github.com/rustls/rustls)、[winit](https://github.com/rust-windowing/winit)、[softbuffer](https://github.com/rust-windowing/softbuffer)、[cpal](https://github.com/RustAudio/cpal)、[opus](https://opus-codec.org) 等 Rust 生态库

## 许可

MPL-2.0（见 `LICENSE`），与其所修改和链接的 WebRender、Gecko 相同。浏览器基于 [Camoufox](https://github.com/daijro/camoufox)（MPL-2.0）。
视频编解码使用从源码编译进程序的 [OpenH264](https://github.com/cisco/openh264)（BSD-2-Clause）。注意：Cisco 只为其官方发布的二进制库承担 H.264 专利许可费，自行编译的版本不在此列，商业分发前请自行评估专利许可。
