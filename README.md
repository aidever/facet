<div align="center">

# Facet

**云端指纹浏览器：浏览器跑在服务器上，用起来像本机浏览器。**

[![Release](https://img.shields.io/github/v/release/aidever/facet?label=%E4%B8%8B%E8%BD%BD)](https://github.com/aidever/facet/releases/latest)
[![License](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)
![Platforms](https://img.shields.io/badge/%E5%AE%A2%E6%88%B7%E7%AB%AF-Windows%20%7C%20macOS%20%7C%20Linux-informational)
![Server](https://img.shields.io/badge/%E6%9C%8D%E5%8A%A1%E7%AB%AF-Linux%20%7C%20Docker-informational)

[下载](https://github.com/aidever/facet/releases/latest) · [快速开始](#快速开始) · [功能](#功能) · [工作原理](docs/ARCHITECTURE.md) · [集成](#集成与二次开发)

<img src="docs/images/client-wiki.png" alt="Facet 客户端：云端浏览器打开的中文维基百科页面" width="900">

</div>

Facet 在 Linux 服务器上运行指纹浏览器，客户端显示的不是视频画面：服务器把浏览器的 **WebRender 绘制指令**传过来，客户端在本地重新绘制。
所以文字和本机浏览器一样锐利，静止页面几乎不占带宽，滚轮滚动由本地预测、不用等网络往返。
网站看到的始终是服务器上的那个浏览器：指纹固定、IP 固定，和你用哪台电脑、在哪里连接无关。

> 本页截图均由 Facet 客户端实际截取（Linux 客户端，1440×900 窗口），服务器为一台美国的云主机。

## 为什么做 Facet

需要长期维护多个账号身份的人（跨境电商、社媒矩阵、广告投放……）通常有两种选择，各有硬伤：

| | 本地指纹浏览器 + 代理 | 云电脑 / 远程桌面 | **Facet** |
|---|---|---|---|
| 指纹与 IP | 在本机模拟，真实硬件、时区、WebRTC 有泄漏风险；代理断了直接暴露 | 固定在云端 | **固定在云端** |
| 文字清晰度 | 本地渲染，清晰 | 视频压缩，发糊 | **本地重绘，清晰** |
| 带宽 | — | 每路持续数 Mbit/s | **静止页面约 1 KB/s，滚动约 60 KB/s** |
| 换电脑 / 多人协作 | 迁移环境和 Cookie 很麻烦 | 可以 | **一条链接即可，可分享只读或可操作权限** |
| 一台服务器 | — | 一个完整桌面 | **同时运行多个浏览器身份** |

## 功能

### 网站看到的是云端那台浏览器

<img src="docs/images/client-fingerprint.png" alt="BrowserScan 检测页：Windows 10 上的 Firefox 159，时区与 IP 所在地一致，未检测到代理和自动化" width="900">

上图是检测网站 BrowserScan 在 Facet 里看到的环境：Windows 10 上的 Firefox，时区、语言、地理位置与服务器 IP 所在地一致，没有检测到代理和自动化（截图中的 IP 已打码）。

- 指纹由浏览器内置的指纹库按真实设备数据分布生成，可选 Windows / macOS / Linux 身份；时区、语言、地理位置可按服务器或代理的出口 IP 自动匹配。
- 浏览器可以走代理（HTTP / HTTPS / SOCKS5），检测代理出口后再生成匹配的指纹。
- 浏览器窗口大小跟随客户端窗口变化，但不超过指纹里的屏幕尺寸，和真实用户在那块屏幕上调整窗口时一样。

### 本地般的使用体验

<img src="docs/images/client-video.png" alt="Facet 客户端中播放的 B 站视频" width="900">

- **文字清晰**：客户端用本机字形光栅化绘制（Windows ClearType、HiDPI / Retina）。
- **视频和声音**：网页视频在服务器上编码成 H.264 传输，网速跟不上时自动降码率；声音以 Opus 传到本机播放。
- **掩盖延迟**：滚轮滚动先在本地移动画面，服务器跟上后无缝衔接；窗口标题实时显示往返延迟。
- **和本机浏览器一样操作**：键盘、鼠标、中文输入法、右键菜单、下拉框；剪贴板双向同步；“选择文件”弹出本机文件对话框；下载完成的文件自动存到本机“下载”文件夹；网页全屏时客户端跟着全屏。
- **断线自动重连**，服务器或浏览器重启后自动恢复画面；会话（标签页、登录状态）保留。

### 管理器：服务器、指纹配置、监控

<img src="docs/images/manager-server.png" alt="Facet 管理器的服务器页：CPU、内存、磁盘、网络、延迟和正在运行的浏览器" width="900">

一台服务器可以**同时运行多个浏览器身份**（默认最多 4 个），每个都有独立的 Cookie、登录状态、声音和下载。
管理器实时显示服务器和每个浏览器的 CPU、内存，以及网络、延迟和最近 10 分钟的曲线；可以逐个打开窗口、停止、重启。

<img src="docs/images/manager-profiles.png" alt="指纹配置列表：按分组和标签管理，显示系统、屏幕、时区、语言、代理和运行状态" width="900">

指纹配置保存在**本机**：每个配置是一套指纹加上代理、启动页、分组、标签和备注，可以搜索、复制、重新生成、导入导出。点“启动”时发送到服务器，服务器为它启动一个浏览器。

浏览器数据（Cookie、登录状态、网站存储、标签页）也会**备份到本机**：管理器定时（默认每 30 分钟）把用过的配置的数据同步回来，也可以随时手动同步、导出成备份文件。服务器挂了或换了新实例，在新服务器上启动配置时会先用本机备份自动恢复，登录状态不丢；也可以手动“恢复到服务器”。（需要 2.1.3 或更新的服务端。）

<table>
<tr>
<td width="42%"><img src="docs/images/manager-new-profile.png" alt="新建指纹配置：选择服务器、系统、语言、代理，按出口 IP 匹配时区"></td>
<td><img src="docs/images/manager-share.png" alt="分享与令牌：生成可操作或只读的分享链接，可撤销，可更换主令牌"></td>
</tr>
<tr>
<td>新建指纹：选系统、语言、代理，时区和地理位置按出口 IP 匹配。</td>
<td>分享：给同事“可操作”链接，给客户“只读”链接；可限定某个浏览器，随时撤销，怀疑泄露时一键更换主令牌。</td>
</tr>
</table>

管理器还会自动检查新版本（安装包经签名校验）。它的全部功能也可以通过 Rust 库或本机 HTTP API 调用，见[集成与二次开发](#集成与二次开发)。

### 安全

- 客户端与服务器之间是 TLS 1.3 连接，客户端**钉扎服务器证书**，不需要域名和 CA，中间人无法冒充服务器。
- 用 144 位随机令牌鉴权。一条 `facet://` 链接就包含全部连接信息：主链接能管理服务器，**等同于服务器的控制权，请勿泄露**；要给别人用，请创建分享链接。

## 快速开始

### 1. 安装服务器

需要一台 Linux x86-64 服务器（Debian 12+ / Ubuntu 22.04+）：至少 2 核 4 GB 内存、5 GB 可用磁盘，开放一个端口（默认 7878）的 TCP，最好同时开放该端口的 UDP。每多运行一个浏览器，大约多占 0.5–1.5 GB 内存。

```sh
# 在服务器上，以 root 身份：
curl -LO https://github.com/aidever/facet/releases/download/v2.1.5/facet-server-2.1.5-linux-x86_64.tar.gz
tar xzf facet-server-2.1.5-linux-x86_64.tar.gz
cd facet-server-2.1.5
./install.sh                      # Windows 身份，时区/语言按服务器 IP
# 或：./install.sh --proxy http://1.2.3.4:8080   # 浏览器走代理，时区/语言按代理 IP
#     ./install.sh --os macos --port 443 --start-url https://example.com
```

安装脚本会安装依赖、把程序装到 `/opt/facet`、生成浏览器指纹、创建并启动 systemd 服务 `facet`，最后打印客户端链接：

```
facet://3f9c…@203.0.113.7:7878?cert=5be1…
```

> 云服务器请在安全组/防火墙中放行该端口的 TCP 和 UDP（已启用的 ufw 会自动放行）。UDP 用来以 QUIC 数据报发送鼠标和键盘事件：丢包时输入不必等重传。UDP 不通时自动只用 TCP。

<details>
<summary>用 Docker 运行</summary>

```sh
docker run -d --name facet --restart unless-stopped --shm-size 2g \
  -p 7878:7878 -p 7878:7878/udp -v facet-data:/var/lib/facet \
  ghcr.io/aidever/facet:latest
docker logs -f facet                       # 首次启动生成指纹，看到 "browser is streaming" 即就绪
docker exec facet facet-entrypoint link    # 客户端链接
```

环境变量（`FACET_OS`、`FACET_PROXY`、`FACET_PUBLIC_HOST`、`FACET_MAX_BROWSERS` 等）和 docker compose 示例见 [`docker/README.md`](docker/README.md)。

</details>

<details>
<summary>服务器常用命令</summary>

```sh
sudo facet-server link                 # 再次显示客户端链接
journalctl -u facet -f                 # 查看日志
sudo facet-fingerprint --geoip --out /etc/facet/fingerprint.json && sudo systemctl restart facet   # 换一个新身份
sudo facet-fingerprint --proxy socks5://1.2.3.4:1080 --geoip --out /etc/facet/fingerprint.json   # 换代理
sudo ./install.sh                      # 用新版本的安装包升级（数据和链接保留）
sudo ./install.sh --uninstall [--purge]   # 卸载（--purge 同时删除数据）
```

更多选项写在 `/etc/facet/facet.env` 的 `FACET_ARGS` 里（见 `facet-server --help`），例如 `--public-host 域名`、`--max-browsers 8`、`--max-log-mb 1024`、`--no-audio`。

</details>

### 2. 安装客户端

从 [Releases](https://github.com/aidever/facet/releases/latest) 下载**管理器**（推荐，自带浏览器窗口程序）：

| 系统 | 文件 |
|---|---|
| Windows 10/11 x64 | `facet-manager-*-windows-x86_64-setup.exe` |
| macOS 11+（Apple 芯片与 Intel） | `facet-manager-*-macos-universal.dmg`（未经 Apple 公证，第一次请**右键 → 打开**） |
| Linux x64 | `facet-manager-*-linux-amd64.deb` 或 `.AppImage` |

打开管理器，点“添加”，粘贴服务器上 `facet-server link` 输出的链接，然后点“打开窗口”。

<details>
<summary>就近中继（跨境、线路差时）</summary>

服务器离你远、或者直连线路差时，可以在离你近（或到服务器线路好）的机器上运行 `facet-relay`，转发 TCP 和 UDP。TLS 仍然是端到端的：链接固定了服务器证书，中继只能看到加密后的字节。

```sh
facet-relay --listen 0.0.0.0:7878 --to 服务器地址:7878
```

然后把链接中的 `@服务器地址:7878` 换成 `@中继地址:7878`。中继只在客户端接得住时才往前转发，不会替服务器囤积画面，所以服务器仍然能按客户端的实际速度只发最新画面。中继机器需要放行该端口的 TCP 和 UDP。

</details>

<details>
<summary>只要一个窗口程序（不含管理功能）</summary>

- **Windows**：`facet-client-windows-x86_64.zip`，解压后运行 `facet-client.exe`（单文件，无需安装）。
- **macOS**：`facet-client-macos-universal.zip`，解压得到 `Facet.app`，拖到“应用程序”；第一次请**右键 → 打开**（或执行 `xattr -dr com.apple.quarantine "/Applications/Facet.app"`）。
- **Linux**：`facet-client-linux-x86_64.tar.gz`。

先复制服务器输出的链接，再启动客户端，它会识别剪贴板中的链接，确认后保存，以后直接连接。
也可以手动写配置文件 `facet-client.ini`（放在程序旁边，或 Windows `%APPDATA%\facet\`、macOS `~/Library/Application Support/facet/`），见 [`docs/client-ini-example.ini`](docs/client-ini-example.ini)：

```ini
link = facet://TOKEN@HOST:7878?cert=...
fullscreen = no
clipboard = yes
audio = yes
hidpi = yes
```

</details>

**快捷键**：F11 全屏；macOS 上 ⌘ 相当于远端的 Ctrl（⌘C / ⌘V / ⌘T / ⌘W…），⌘Q 退出窗口。
**日志**：Windows `%LOCALAPPDATA%\facet\facet-client.log`，macOS `~/Library/Application Support/facet/facet-client.log`。

## 工作原理

```
 本机：Facet 客户端                         云端：facet-server                       云端：浏览器（无界面）
 ┌──────────────────────────┐   TLS 1.3  ┌──────────────────────────┐   FIFO   ┌──────────────────────────┐
 │ WebRender + SWGL 本地重绘 │◀──────────│ 录制日志、图片转 WebP     │◀─────────│ WebRender 事务录制        │
 │ H.264 / Opus 解码         │            │ 视频 H.264、声音 Opus     │◀─────────│ 视频帧、声音              │
 │ 键鼠、输入法、剪贴板、文件 │──────────▶│ 令牌、多浏览器、监控      │─────────▶│ 注入可信输入、文件、下载  │
 └──────────────────────────┘            └──────────────────────────┘          └──────────────────────────┘
```

Firefox 先把页面变成**显示列表**（在哪里画什么文字、图片、阴影……），再由 WebRender 合成为像素。
Facet 在服务器的浏览器里记录送进 WebRender 的每一个事务，客户端内置**同一版本**的 WebRender，用 CPU 软件渲染（SWGL）重放，得到与服务器一致的画面。
网页视频是例外，按 H.264 传输；大图片转成 WebP；字体只传一次并在本机缓存。

细节（视频、后加入的客户端、内存控制、输入注入、声音、协议）见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 集成与二次开发

管理器的全部功能也可以被其他程序使用：

**Rust 库 `facet-sdk`**（不依赖渲染代码，编译很快）：

```toml
[dependencies]
facet-sdk = { git = "https://github.com/aidever/facet", tag = "v2.1.5" }   # features = ["controller"] 含 HTTP API
```

```rust
use facet_sdk::{Control, GenerateOptions, LaunchProfile, Link};

let link = Link::parse("facet://TOKEN@HOST:7878?cert=...").expect("not a facet:// link");
let c = Control::connect(&link)?;
let s = c.stats()?;                                   // CPU、内存、网络、磁盘、浏览器状态
println!("cpu {:.1}% mem {}/{}", s.cpu, s.mem_used, s.mem_total);
let fp = c.generate(&GenerateOptions { os: "macos".into(), geoip: true, ..Default::default() })?;
c.launch(&LaunchProfile { id: "shop-a".into(), name: "店铺 A".into(), fingerprint: fp, proxy: String::new(), url: String::new() })?;
```

`Control` 是一台服务器的控制连接，`Store` 是本地的服务器与指纹配置（与管理器同一格式），`Manager` 把两者合起来并负责打开窗口。示例：[`facet-sdk/examples/facet-ctl.rs`](facet-sdk/examples/facet-ctl.rs)。

**本机 HTTP API**（类似 Clash 的 external-controller）：在管理器“设置”里开启，或不带界面运行：

```sh
facet-client core --controller 127.0.0.1:9095 --secret 至少8位的密钥 [-d 数据目录]

H="Authorization: Bearer 密钥"
curl -H "$H" -X POST localhost:9095/servers -d '{"name":"美国-1","link":"facet://..."}'
curl -H "$H" -X POST localhost:9095/profiles/generate -d '{"name":"店铺 A","os":"windows","proxy":"http://...","geoip":true}'
curl -H "$H" -X POST localhost:9095/profiles/PROFILE_ID/launch -d '{"viewer":true}'
curl -H "$H" localhost:9095/servers/SERVER_ID/stats
```

全部接口见 [`facet-sdk/src/controller.rs`](facet-sdk/src/controller.rs) 开头的表格。也可以直接用控制协议连服务器（TLS + 令牌，每行一个 JSON），见 [`facet-proto/src/lib.rs`](facet-proto/src/lib.rs) 的 `control` 模块。

## 从源码构建

```sh
# 客户端与服务端（Rust 1.80+；Linux 需要 libasound2-dev libgtk-3-dev libfreetype-dev cmake nasm）
cargo build --release -p facet-client -p facet-server
# Windows 客户端（在 Linux 上交叉编译，静态链接）
scripts/build-windows-gnu.sh
# macOS 通用 .app
scripts/bundle-macos.sh <arm64 facet-client> <x86_64 facet-client> out/
# 管理器（Tauri 2；Linux 需要 libwebkit2gtk-4.1-dev）：先把 facet-client 复制为
# facet-manager/binaries/facet-client-<目标三元组>，例如 facet-client-x86_64-unknown-linux-gnu
cd facet-manager && npx @tauri-apps/cli@2 build
```

浏览器只在打服务端发行包时需要（约 1 小时，16 GB 以上内存）：

```sh
git clone https://github.com/daijro/camoufox && cd camoufox/browser && git checkout v159.0-beta.42
# make dir 会在源码目录里建 git 仓库并提交，需要提交者身份（不必改全局配置）
export GIT_AUTHOR_NAME=build GIT_AUTHOR_EMAIL=build@localhost GIT_COMMITTER_NAME=build GIT_COMMITTER_EMAIL=build@localhost
BUILD_TARGET=linux,x86_64 make dir         # 取得 Firefox 源码并打上 Camoufox 补丁（不设目标时默认 macOS arm64）
make bootstrap                             # 每台机器一次
cd camoufox-159.0-beta.*/ && git apply /path/to/facet/gecko/nvr-gecko.patch
./mach build                               # 之后在 camoufox/browser 下 make package-linux arch=x86_64，再用 scripts/package-server.sh 打包
```

打上本补丁后不要再运行 `make dir` 或 `make set-target`：它们会把源码目录重置为只有 Camoufox 补丁的状态。

代码目录说明见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#代码目录)。

## 已知限制

- 视频按画面大小约 2–5 Mbit/s，画质低于本地播放，受服务器 CPU 影响（软件编码）；Canvas、WebGL、动画多的页面比普通浏览更耗带宽。
- 每个浏览器约占 0.5–1.5 GB 内存和一份 CPU；同时运行的数量受 `--max-browsers`（默认 4）限制。
- 剪贴板只同步文本；上传不支持选择文件夹。
- 录制日志达到上限（默认 512 MiB，持续高强度浏览约 2–3 小时）后，新的连接会让服务器重启浏览器：标签页和登录状态保留，但页面会重新加载。内存充足时可调大 `--max-log-mb`。
- HTTP 代理的账号密码由浏览器弹窗询问一次（可保存）；Firefox 不支持带密码的 SOCKS5 代理。
- macOS 应用用固定的自签名证书签名，未经 Apple 公证（打开方法见上文）。

## 赞助

Facet 的开发需要反复编译整个浏览器：在 16 核机器上构建一次约 20 分钟，打包约 40 分钟，普通电脑基本无法胜任。
如果这个项目对你有用，**希望能赞助一台开发用服务器**（16 核 / 32 GB 内存起，200 GB 以上 SSD，Linux x86-64；云服务器额度、独立服务器都可以），请在 [Issues](https://github.com/aidever/facet/issues) 留言。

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

MPL-2.0（见 [`LICENSE`](LICENSE)），与其所修改和链接的 WebRender、Gecko 相同。浏览器基于 [Camoufox](https://github.com/daijro/camoufox)（MPL-2.0）。
视频编解码使用从源码编译进程序的 [OpenH264](https://github.com/cisco/openh264)（BSD-2-Clause）。注意：Cisco 只为其官方发布的二进制库承担 H.264 专利许可费，自行编译的版本不在此列，商业分发前请自行评估专利许可。
