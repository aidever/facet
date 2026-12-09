# Docker 镜像

镜像 `ghcr.io/aidever/facet` 由 CI 用每个版本发布的服务端包构建（浏览器、服务端、指纹生成器都在里面），
标签为版本号（如 `2.0.0`）和 `latest`。仅 linux/amd64。

## 运行

```sh
docker run -d --name facet --restart unless-stopped --shm-size 2g \
  -p 7878:7878 -p 7878:7878/udp -v facet-data:/var/lib/facet \
  -e FACET_OS=windows \
  ghcr.io/aidever/facet:latest

# 首次启动要生成指纹（约半分钟），然后取客户端连接链接：
docker logs -f facet          # 看到 "browser is streaming" 即就绪
docker exec facet facet-entrypoint link
```

或使用本目录的 [docker-compose.yml](docker-compose.yml)：`docker compose up -d`，
然后 `docker compose exec facet facet-entrypoint link`。

`--shm-size 2g` 必须加（Docker 默认 64 MB 的 /dev/shm 会让浏览器标签页崩溃）。
所有状态（指纹、令牌、TLS 证书、浏览器配置与会话、客户端下发的指纹配置）在卷 `/var/lib/facet` 里；
保留这个卷，升级镜像后链接和登录状态都不变。

## 环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `FACET_OS` | `windows` | 首次生成的指纹系统：`windows` / `macos` / `linux` |
| `FACET_PROXY` | 空 | 浏览器代理，如 `http://user:pass@1.2.3.4:8080`、`socks5://...` |
| `FACET_GEOIP` | `1` | 时区、语言、地理位置按（代理）出口 IP 匹配 |
| `FACET_LOCALE` | 空 | 指定语言，如 `en-US` |
| `FACET_REGENERATE` | `0` | `1`：每次启动都重新生成指纹 |
| `FACET_PUBLIC_HOST` | 自动 | 写进链接的地址（默认通过 ipinfo.io 探测公网 IP） |
| `FACET_PUBLIC_PORT` | 同 `FACET_PORT` | 写进链接的端口（端口映射不同时设置，如 `-p 443:7878` 则设 `443`） |
| `FACET_PORT` | `7878` | 容器内监听端口 |
| `FACET_AUDIO` | `1` | `0`：不传声音 |
| `FACET_START_URL` | 空 | 浏览器启动页 |
| `FACET_TOKEN` | 随机 | 固定的主令牌（默认首次启动随机生成并保存；设了它就不能在管理器里更换主令牌） |
| `FACET_MAX_BROWSERS` | `4` | 同时运行的浏览器数（每个约 0.5–1.5 GB 内存；`--shm-size` 也要相应调大） |
| `FACET_ARGS` | 空 | 其他 `facet-server` 参数 |

管理器启动的指纹配置各自运行一个浏览器（与默认浏览器并行），容器重启后正在运行的会自动恢复。

## 其他命令

```sh
docker exec facet facet-entrypoint link                  # 打印连接链接
docker exec -u facet facet facet-fingerprint --os macos --out /var/lib/facet/mac.json  # 手动生成一份指纹
docker restart facet                                   # 浏览器先保存会话再退出
```

## 自己构建

```sh
V=2.1.5
gh release download v$V -R aidever/facet -p "facet-server-$V-linux-x86_64.tar.gz" -O docker/facet-server.tar.gz
docker build -t facet docker
```
