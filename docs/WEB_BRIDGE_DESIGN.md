# `facet-web-bridge` 设计方案（Linux `facet-client` + Selkies 网页桥接）

> **定位**：独立、无状态的轻量本地守护服务，将任意 `facet://` 链接按需转换为浏览器可访问的 WebRTC/WebSocket 交互画面（含音频与剪贴板），同时完全保留原生 `facet-client` 直连能力。
>
> **复用场景**：
> - **场景 1（DevBan + LookLook 托管）**：运行在宿主机，由 DevBan `/b/api/v1/web-session` 按需调用并反代给容器内 LookLook；
> - **场景 2（LookLook 独立管理 Facet）**：运行在 LookLook 同机，由 LookLook 本地 Facet 插件按需调用并同源反代给前端。

---

## 一、核心架构与进程拓扑

每个活跃的 Web 查看会话（按 `profile_key` 去重复用）对应一个**完全隔离的进程组**，只监听 `127.0.0.1` 内部端口：

```text
Caller (DevBan / LookLook)
   │  HTTP 控制 API (127.0.0.1:7879 或 Unix Socket)
   ▼
facet-web-bridge (Rust 轻量守护进程)
   │  按 session_key 按需拉起 / 闲置回收
   ▼
┌─────────────── 单会话隔离进程组 (PGID 隔离) ───────────────┐
│ 1. Xvfb :N -screen 0 WxHx24 +extension RANDR               │
│ 2. pulseaudio (私有实例，unix socket 隔离，仅 1 个 null sink)│
│ 3. 极简窗口管理 / 无边框最大化 (openbox 或 wmctrl/fullscreen)│
│ 4. facet-client (Linux SWGL)                               │
│    DISPLAY=:N, PULSE_SERVER=unix:..., XDG_CACHE_HOME=共享字体│
│    连 127.0.0.1:7878 (或指定 facet:// 链接)                 │
│ 5. selkies (WebRTC/WS 推流 + 键鼠/剪贴板/音频回传)          │
│    监听 127.0.0.1:<local_port>，采集 :N 与 output.monitor   │
└────────────────────────────────────────────────────────────┘
```

### 为什么这么拆？
1. **底层浏览器会话零感知**：销毁 `facet-web-bridge` 会话只停掉“观看端桥接”，`facet-server` 里的 Camoufox 标签页、Cookie 和原生 `facet-client` 连接不受任何影响。
2. **资源零常驻浪费**：平时用户用原生 `facet-client` 或没看画面时，`facet-web-bridge` 只有几 MB 内存占用；点开网页才拉起，关闭网页后自动回收。
3. **字体缓存共享**：所有会话共用同一个只读/共享字体缓存目录（`~/.cache/facet/fonts`），首次连接拉起 `facet-client` 时秒级就绪，不用每次重传 40MB CJK 字体。

---

## 二、单会话资源隔离规范

宿主机可能同时运行多个 Profile 的 Web 桥接，必须做好 5 项隔离，避免串画面、串声音、串剪贴板：

| 资源 | 隔离方案 | 说明 |
|---|---|---|
| **X11 Display** | 动态分配未占用的 `:100` ~ `:199`（检测 `/tmp/.X11-unix/XN`） | 每个会话独立 Xvfb，支持 `RANDR` 动态改分辨率 |
| **音频（PulseAudio）** | 每会话独立 `RUNTIME_DIR=/run/facet-web-bridge/<sid>`，拉起私有 `pulseaudio` 实例并加载单一 `module-null-sink sink_name=output` | `facet-client`（`cpal` → ALSA pulse 插件）通过 `PULSE_SERVER=unix:<dir>/pulse/native` 输出到专属 sink，Selkies 采集 `output.monitor`，彻底杜绝多 Profile 串音 |
| **剪贴板** | 绑定各自 `DISPLAY=:N` | `facet-client` 的 `arboard` 与 Selkies 剪贴板仅在同一 Xvfb 内同步，跨 Profile 完全隔离 |
| **端口与监听** | Selkies 仅绑定 `127.0.0.1:<ephemeral_port>` | 外部无法直连，必须经 DevBan / LookLook 鉴权反代 |
| **进程回收** | 所有子进程加入同一进程组（Linux `PR_SET_PDEATHSIG` + 独立 PGID） | 回收或主进程异常退出时 `kill(-pgid, SIGKILL)`，杜绝僵尸 `Xvfb` / `pulseaudio` / `facet-client` |

---

## 三、启动参数与 `facet-client` 配合细节

利用 `facet-client` 现有命令行能力（见 `facet-client/src/bin/facet-client/main.rs` 与 `config.rs`）：

```sh
DISPLAY=:101 \
PULSE_SERVER="unix:/run/facet-web-bridge/ws_9f8a7b/pulse/native" \
XDG_CACHE_HOME="/var/cache/facet-web-bridge" \
facet-client "<facet_link>" \
  --width 1280 --height 800 \
  --set fullscreen=yes \
  --set hidpi=no \
  --set latency=no \
  --set clipboard=yes \
  --set audio=yes
```

**关键参数说明**：
- `fullscreen=yes`：铺满 Xvfb 画面，无需桌面标题栏与任务栏；
- `hidpi=no`：固定 1x 像素比，避免软件渲染翻倍消耗 CPU，由 Selkies 按实际分辨率清晰编码；
- `latency=no`：无需更新窗口标题栏延迟文本；
- 若调用方传入 `readonly=true`，DevBan/LookLook 优先签发或传入 `view` 只读权限的 `facet://` 链接，同时关闭 Selkies 输入注入。

---

## 四、生命周期：按需拉起、健康探测与闲置回收

1. **按需拉起与幂等复用**：
   - 收到 `POST /sessions`（带 `session_key` 如 `profile_id`）时：若已有健康会话则直接复用并刷新活跃时间戳；否则按序拉起 `Xvfb` → 私有 `pulseaudio` → `facet-client` → `selkies`。
   - **就绪探测**：轮询 `127.0.0.1:<selkies_port>` HTTP 200（超时 15 秒），就绪后返回 `status: "ready"`。
2. **闲置自动回收（Idle Reaper）**：
   - 追踪每个会话的活跃 WebSocket 连接数与最后断开时间 `last_active_at`（通过代理层心跳或 Selkies 连接数指标）。
   - 默认 `idle_timeout_sec = 300`（5 分钟无任何 Web 观看连接即自动销毁整个进程组）。
   - 支持调用方在用户点击“关闭网页视图”时主动调用 `DELETE /sessions/{key}` 立即释放。
3. **崩溃自愈**：
   - 守护进程监听子进程退出事件：若 `facet-client` 或 `selkies` 意外退出，自动清理该会话残余进程并标记状态为 `stopped`，下次前端重连时自动重新拉起。

---

## 五、内部控制 API（`facet-web-bridge` 仅监听本机）

默认监听 Unix Socket `/run/facet-web-bridge/control.sock`（或 `127.0.0.1:7879` + 内部 Bearer Token）：

| 方法与路径 | 请求体 | 响应 | 说明 |
|---|---|---|---|
| `GET /health` | 无 | `{ "ok": true, "sessions": 1, "max_sessions": 4 }` | 检查 `Xvfb`/`pulseaudio`/`facet-client`/`selkies` 依赖是否齐全 |
| `POST /sessions` | `{ "key": "p_abc123", "facet_link": "facet://...", "width": 1280, "height": 800, "readonly": false, "idle_timeout_sec": 300 }` | `{ "session_id": "ws_9f8a7b", "key": "p_abc123", "status": "ready", "upstream": "http://127.0.0.1:41234", "resolution": { "width": 1280, "height": 800 } }` | 拉起或复用会话 |
| `GET /sessions/{key}` | 无 | `{ "active": true, "session_id": "...", "upstream": "http://127.0.0.1:41234", "last_active_at": 1733570000 }` | 查询当前会话与反代目标 |
| `DELETE /sessions/{key}` | 无 | `{ "ok": true }` | 立即终止并清理该会话进程组 |

---

## 六、已知体验问题与分期解法

1. **多端分辨率冲突（桌面原生端 + 手机网页端同时在线）**
   - **一期**：Web 桥接默认使用固定桌面尺寸（如 `1280×800`，不超过指纹屏幕尺寸），手机端靠前端缩放 + 单指拖视角操作，避免把远端桌面浏览器挤成窄竖屏。
   - **二期**：检测 `facet-server` 的 `viewers` 状态，当原生 `facet-client` 连入同一 Profile 时，Web 端提示“桌面端已接管”，支持一键切只读或断开省资源。
2. **文件上传 / 下载（避开 Xvfb 里的 GTK 弹窗）**
   - **一期**：沿用 Selkies 自带文件上传/下载目录桥接（将 `facet-client` 下载目录指向该会话的临时中转目录）。
   - **二期**：给 `facet-client` 增加 `--file-bridge <ipc>` 无弹窗模式，把 `Pick` / `Downloaded` 事件直接转给 `facet-web-bridge` → LookLook 前端，弹出用户本机浏览器原生的文件选择器与下载条。
3. **CPU 编码开销优化（远期）**
   - **一期**：`Xvfb + facet-client + Selkies` 零侵入改动 `facet-client`，最快跑通闭环。
   - **二期**：`facet-client` 内部已通过 `softbuffer` 产出 RGBA `Frame`，后续可直接增加无头帧输出管道跳过 Xvfb 合成，进一步压低 CPU 占用。
