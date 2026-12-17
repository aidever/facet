# Facet 多工作空间实机验证

实验仅在隔离目录、独立非特权账号、空白 Profile 和回环测试页运行。不要指向生产安装或真实浏览器数据。run.py 会临时改写工作目录下的 browser/camoufox.cfg。它使用相同 Firefox 进程树内三个顶层窗口，未运行 Facet Server、远程客户端或模型。

## 复现

Linux x86_64，Facet 仓库基线 1c14c80。需要可运行服务端浏览器的系统库、Python 3、Pillow、ffmpeg、稳定 Rust 和编译 facet-client 所需开发包。以下命令在远端一次性源码副本的根目录运行。将 RELEASE 设为解压后的 facet-server-2.1.8 目录。实测 Linux 归档 SHA256 为 9c75eec24f7a94bc366fa380a26e68c700e981467234b0fe70a77846b65a6e18。

```bash
set -eu
: "${RELEASE:?set RELEASE to the extracted package directory}"
SRC=$PWD
LAB=$(mktemp -d)
cp -a "$RELEASE/browser" "$LAB/"
cp "$LAB/browser/camoufox.cfg" "$LAB/original.cfg"
cp gecko/nvr-input.cfg.js "$LAB/"
cp tests/workspaces/{run.py,probe.js,verify.py} "$LAB/"
test ! -e facet-client/src/bin/workspace-split.rs
cp tests/workspaces/split.rs facet-client/src/bin/workspace-split.rs
CARGO_PROFILE_DEV_DEBUG=0 cargo build --locked -p facet-client --bin facet-replay --bin workspace-split
cd "$LAB"
for k in A:red B:lime C:blue; do
    ffmpeg -loglevel error -f lavfi -i "color=c=${k#*:}:s=120x60:d=3" -c:v libvpx "clip${k%:*}.webm"
done
python3 run.py --no-stream --stress
mv results.json nostream.json
python3 run.py --stress --dump
mkdir check
cd check
python3 ../verify.py "$SRC/target/debug" ../session.bin ../results.json
```

run.py 启动一个临时站点，A/B/C 分别有红绿蓝背景、不同的本地视频以及相同布局的 Canvas、跨源 iframe、表单和文件交互。读取事件的 owner 来自 Gecko 的消息目标。每个窗口只有一个标签页。测试只向选择器发起请求再取消，下载为本地生成的文本。

- parent_fields 与 mouse 记录已知负对照，故意不要求它们通过。mouse 每项依次为字段内容、按钮计数、页面是否有焦点和 blur 计数。cold 记录前台 C 输入框保持活动时，后台 A/B 首次定位输入、语义命中和滚动。
- stress 每次校验实际目标和累积文本，每 30 次核对三个窗口的字段、前台焦点与 blur 事件。一次只发一条命令。单键使用特权测试输入事务。语义点击直接调用元素 click，不提供通用坐标鼠标的行为保证。
- snapshot 计时覆盖 Python 发请求至收到 PNG 并写入临时文件，含本机回环和编码，不含打开浏览器、模型、互联网和像素断言。视频只验证取样时的像素。
- split.rs 读取 v3 记录，按 DocumentId 分文件，补充跨文档字体引用，复用服务端 Compactor，将最后的平面像素放回图像资源。仅适用于这些恒定尺寸、固定颜色的测试视频。未处理生产中的键复用、帧组同步和资源世代切换。
- verify.py 使用独立 facet-replay 进程验证单条基线。另可用 facet-replay 对照 *-raw.bin、*-late.bin 和 *-resolved.bin，分别对应直接分流、丢弃前 100 条和仅补字体。前两个对照可能触发渲染错误或黑屏，只在独立子进程中执行。
- 颜色是测试真值，不能用来判定真实用户的空间归属。这里没有建立 WebRender 文档与工作空间的可信映射。输入、事件和录制仍使用实验进程内部的共享通道，不能用于生产权限隔离。

evidence 中的结果分别对应禁用录制、开启录制和独立重绘验证。evidence/cjk 是安装 fonts-noto-cjk 后对开启录制组及基线的复测。目录中的原始 PNG 与录制文件仅出现在实验机或单独的证据包中。

## 工作区回放预算回归

在隔离测试机上使用带 workspace-surfaces.patch 的浏览器，将 BROWSER 设为可执行文件路径。需要 Xvfb、Pillow、ffmpeg 和已构建的调试版服务端及客户端。

```bash
python_args=(tests/workspaces/realtime.py "$PWD/target/debug/facet-server" "$BROWSER" "$PWD/target/debug/facet-client")
FACET_WORKSPACE_REPLAY_KIB=4096 FACET_WORKSPACE_CHECKPOINT_KIB=64 python3 "${python_args[@]}"
FACET_TEST_HARD_LIMIT=1 FACET_WORKSPACE_REPLAY_KIB=128 python3 "${python_args[@]}"
```

第一轮保留后台整理。第二轮通过仅在 debug_assertions 下生效的测试开关将后台整理阈值移至预算之外，实际写入仍走相同的超限路径。测试等第二个空间观看人数归零后开始计数，要求新增至少两次重建、另一个空间的动画持续更新，并验证重连后的画面、视频和标题。第二轮额外要求 forced 计数增加。测试端读取 Xvfb 像素仅用于断言。
第二轮还会在重新加入后等待下一次强制重建，再检查动画、视频、页面标题、浏览器启动次数和工作区代次。断线统计以第二个观看端退出前为界。evidence/checkpoint-hard-live.jsonl 记录了 recovery-browser 上的结果。旧客户端在交接关闭输入通道后主动断开画面。修复后工作区仅重建输入，交接测试要求画面保持连接，并通过 libXtst 向真实窗口发送 F8 确认恢复输入。

### 高频图片更新

```bash
FACET_TEST_NOISE=1 FACET_WORKSPACE_REPLAY_KIB=128 FACET_WORKSPACE_CHECKPOINT_KIB=64 python3 "${python_args[@]}"
```

第二个空间每 160 ms 更新 300×300 随机像素画布。测试在主动退出前和重新加入后分别采样随机画布局部区域，要求至少三份不同的高对比度像素数据，并检查原生观看端没有意外断线。另行检查闪烁画布、视频颜色、页面标题和另一个工作区的动画。运行时通过 Xvfb 的 -displayfd 自动选择独立显示器，可并行运行上述三组测试。

## 崩溃、文件、输入和媒体回归

以下命令使用已安装最新配置脚本的隔离测试浏览器。BROWSER 指向测试用 camoufox，Linux 上需要 liblz4.so.1、libzstd.so.1、libopus.so.0 和 PulseAudio。测试通过临时目录运行，不应接入日常 Profile。

```bash
server="$PWD/target/debug/facet-server"
client="$PWD/target/debug/facet-client"
FACET_TEST_CRASH=1 python3 -B tests/workspaces/runtime.py "$server" "$BROWSER"
FACET_TEST_FILES=1 python3 -B tests/workspaces/runtime.py "$server" "$BROWSER"
FACET_TEST_AUDIO=1 python3 -B tests/workspaces/realtime.py "$server" "$BROWSER" "$client"
```

崩溃测试确认隔离 Profile 的 Firefox 恢复文件中已有草稿，再对测试服务启动的唯一匹配浏览器子进程发送 SIGKILL。重启后通过页面按钮核对草稿内容。文件用例覆盖分块顺序、跨工作区误投、页面修订变化、交接后失效和下载字节比对。媒体用例读取经 TLS 和 zstd 传输的实时帧，用 libopus 解码，比较两个空间 440 Hz 与 880 Hz 的幅值。未验证最终扬声器或网页端音频输出。

### 四路并发和短时 CPU 压力测试

在拥有独立临时 Profile 的 Linux 测试机运行。实时测试需要 libXtst.so.6。CPU 用例会启动最多 16 个 nice 19 的工作进程，每个进程最多运行约 20 秒。仅在专用开发机运行该用例。

```bash
FACET_TEST_PARALLEL=100 python3 -B tests/workspaces/runtime.py "$server" "$BROWSER"
FACET_TEST_CPU=1 FACET_TEST_HARD_LIMIT=1 FACET_WORKSPACE_REPLAY_KIB=128 python3 -B tests/workspaces/realtime.py "$server" "$BROWSER" "$client"
```

第一条命令在单一浏览器中创建四个工作区，各自使用独立授权和控制连接。每次提交按顺序执行填写、读取、点击、读取，核对标题，再用相邻工作区的授权测试拒绝访问。slow_stages_ms 按此顺序记录最慢一次各阶段耗时。计时包含控制连接建立，不含浏览器启动和工作区创建。每轮耗时不含模型推理。第二条命令检查视频编码上限进入和退出高负载状态，随后检查接管、离线和在线强制重建。

evidence/parallel-before.jsonl 与 parallel-after.jsonl 对应优化前后的独立运行。parallel-loaded.jsonl 与 parallel-loaded-after.jsonl 分别来自与 CPU 测试同时启动的两次运行，未精确同步各阶段。比较结果只适用于这台机器和本地测试页。

### 重连后的视频播放验证

使用上面的 128 KiB 强制重建与随机画布用例，记录分别在 evidence/hard-motion.jsonl 和 evidence/noise-motion.jsonl。WebM 左半部分保持工作区颜色，右侧每半秒切换一次黑色和工作区颜色。重连后，测试要求左侧仍属于 B，右侧至少发生两次状态切换，独立 Canvas 也必须出现两种颜色。强制重建用例在重连后再次触发重建才开始采样。测试只读取原生客户端所在的虚拟显示器，不影响观看协议。这项检查不能测量连续播放的帧率或最长停顿。

### 共享预算实机验证

在内存压力为普通、使用默认单空间阈值的开发机运行。不要同时设置强制重建开关。

```bash
FACET_TEST_POOL=1 FACET_WORKSPACE_POOL_KIB=1088 python3 -B tests/workspaces/realtime.py "$server" "$BROWSER" "$client"
```

检查 AI 与人工控制、双人工控制、第二空间无人观看和重连后的目标值。每次最多等待约六秒，允许跨过采样周期。结果见 evidence/pool.jsonl。

### 页面生命周期、双 Profile 与长时间回收

在独立开发机使用配套配置（含 workspace-power.js）和 debug 服务端运行。以下使用前文的 server、BROWSER 和 client 绝对路径。

```bash
FACET_TEST_POWER=1 FACET_TEST_IDLE_SEC=2 python3 -B tests/workspaces/runtime.py "$server" "$BROWSER"
FACET_TEST_PROFILES=1 FACET_WORKSPACE_POOL_KIB=1216 python3 -B tests/workspaces/runtime.py "$server" "$BROWSER"
python3 -B tests/workspaces/soak.py "$server" "$BROWSER" "$client" --seconds 28800 --period 12 --sample 10
```

内存压力用例在支持 cgroup v2 的 systemd 主机执行。用已存在的普通测试用户替换 facetlab。脚本先检查 cgroup 名和限制才分配测试内存。

```bash
systemd-run --quiet --wait --pipe --collect --unit="facet-pressure-$$" --uid=facetlab \
  -p MemoryHigh=1400M -p MemoryMax=2G -p CPUQuota=300% -p RuntimeMaxSec=120 \
  -p "WorkingDirectory=$PWD" --setenv=FACET_SERVER="$server" --setenv=FACET_BROWSER="$BROWSER" \
  /bin/bash tests/workspaces/pressure.sh
```

power.jsonl、profiles.jsonl、memory-pressure.jsonl 分别保留实机输出。长测每轮新建 B，原生观看蓝色 B 并检查动态标记，退出并关闭 B，再观看红色 A，记录服务进程树 PSS、句柄、线程和路由数量。只有末行带 ok=true 且 elapsed_s 达到要求才能认定全程通过。

### 回收曲线复核

```bash
python3 -B tests/workspaces/soak_report.py tests/workspaces/evidence/soak-8h.jsonl
```

按实际耗时等分八段，输出各段采样中位数。检查末行、时长、轮次顺序、单次浏览器启动、接入次数、各采样点的活动路由与关闭后的回收情况。缺少整段采样会报错。通过这些检查仍需单独分析内存增长。旧版 soak-8h.jsonl 无进程分组与回放大小。新版按 Linux comm 分组统计进程树，记录采样期间未能读取的进程数、测试使用的重定向日志长度及常驻空间的回放信息。测试日志与回放缓冲分别计量。采样在观看进程退出后进行，不覆盖观看峰值。

hard-next.jsonl 使用 next-browser 和 128 KiB 强制重建参数，两次离线重建及一次在线重建均保留原代次。此用例的完整压缩基线可放入预算。

### 完整基线超过基础预算

在开发机上用 debug 服务端和 next-browser 运行。下列用例强制同步重建，禁用后台整理。

```bash
FACET_TEST_HARD_LIMIT=1 FACET_TEST_NOISE=1 FACET_TEST_OVERSIZE=1 \
  FACET_WORKSPACE_REPLAY_KIB=128 FACET_WORKSPACE_RESERVE_KIB=1024 \
  python3 -B tests/workspaces/realtime.py "$server" "$BROWSER" "$client"
```

evidence/oversize-release.jsonl 记录了 650×360 随机画布、离线重建、重新加入及原生 F8 移除画布的结果。要求连接和离线时的基线均超过 128 KiB，借用不超过 512 KiB。画布移除后检查实际背景颜色、键盘事件、借用归零、代次不变及无意外重连。
