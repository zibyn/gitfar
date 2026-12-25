# 部署 gitfard

对应 spec §6。术语见 `GLOSSARY.md`。

## 1. 获取二进制或镜像

**OCI 镜像**只含 `gitfard`、Debian 发行版的 git（trixie 为 2.47.x；见仓库根目录 `Dockerfile`）和用于健康检查的 curl。推送 `v*` 标签时 CI 构建 linux/amd64 镜像并发布到 ghcr，公开拉取、无需登录：

```sh
docker pull ghcr.io/zibyn/gitfard:v0.1.1    # 标签与 Release 同名，没有 latest
```

也可从源码构建：`docker build -t gitfard .`（下文命令把镜像名换成 `gitfard` 即可）。

**裸二进制**（`gitfard` 服务端、`gitfar` CLI）：推送 `v*` 标签时 CI 把 linux x86_64 版本附到 [GitHub Release](https://github.com/zibyn/gitfar/releases)；也可自行构建：

```sh
cargo build --release -p gitfard -p gitfar   # 产物在 target/release/
```

构建需要 C 编译器和 cmake（`gitfar` 的 TLS 依赖 aws-lc-rs）。运行 `gitfard` 的机器需要 git ≥ 2.33，否则拒绝启动。

## 2. 配置

从 `deploy/gitfard.toml` 起步，完整键说明见 spec §4.1。要点：

- `allowlist`：允许检索的规范 URL 前缀。不在其中的仓库一律 `not_found`。
- `denylist`：在允许列表内排除的规范 URL 前缀，拒绝优先，命中同样返回 `not_found`。例如 `allowlist = ["github.com"]` 配 `denylist = ["github.com/huge-org"]`。
- `cache_dir` **必须挂持久卷**。它可以重建，但要重新克隆所有仓库，很慢。同一缓存目录只能有一个 `gitfard` 进程（文件锁）。
- `admin_listen` 不鉴权，只能放在内网或只让 Prometheus 访问。镜像示例写 `0.0.0.0:9090` 是为了容器端口映射，裸机部署请用 `127.0.0.1:9090`。
- `public_hosts`：MCP 客户端请求的 `Host` 头（走反向代理时是代理转发过来的 Host）。为空时 `/mcp` 只接受 loopback。
- `allowed_origins`：带 scheme 的 Origin，例如 `https://gitfar.example.com`。不带 `Origin` 的请求（CLI、Claude Code）总是放行。
- 私有仓库凭证写在 `[[credentials]]`，值可为字面值、`env:VAR` 或 `file:/path`。配置文件权限由你负责，建议 `0600` 并纳入版本管理（凭证用 `env:`/`file:` 引用，不进仓库）。

### 用 docker 运行

```sh
docker volume create gitfar-cache
docker run -d --name gitfard \
  -v gitfar-cache:/var/lib/gitfar \
  -v "$PWD/gitfard.toml:/etc/gitfar/gitfard.toml:ro" \
  -p 127.0.0.1:8080:8080 -p 127.0.0.1:9090:9090 \
  --stop-timeout 40 \
  ghcr.io/zibyn/gitfard:v0.1.1
curl -fsS http://127.0.0.1:9090/readyz
```

镜像以 uid 10001 运行；绑定宿主目录作缓存时先 `chown 10001` 该目录。`--stop-timeout` 要比 `request_deadline` 长，SIGTERM 后进行中的请求最多再跑一个截止时间。

### 用 docker compose 运行

`deploy/docker-compose.yaml` 与上面的 `docker run` 等价（命名卷 `gitfar-cache`、端口只绑 `127.0.0.1`、`stop_grace_period: 40s`），并带健康检查：每 30 s 用 curl 请求容器内的 `/readyz`。在 `deploy/` 目录下：

```sh
docker compose up -d
docker compose ps                                              # STATUS 应为 healthy
docker compose run --rm gitfard token new --id alice-laptop    # 签发令牌，条目粘进 gitfard.toml
docker compose kill -s HUP gitfard                             # 热加载
docker compose logs -f gitfard
```

健康检查写死了端口 9090；改了 `admin_listen` 的端口要同步改 `healthcheck`。缓存要放宿主目录时，把 `gitfar-cache:/var/lib/gitfar` 换成 `./cache:/var/lib/gitfar`，删掉文件末尾的顶层 `volumes:`，并先 `mkdir -p cache && sudo chown 10001:10001 cache`（目录不存在时 Docker 会以 root 创建，gitfard 写不进去）。

## 3. TLS（反向代理）

`gitfard` 只提供明文 HTTP，TLS 交给反向代理终止。代理要把原始 `Host` 转发过去（与 `public_hosts` 一致），并且不要缓冲响应或设置短于 `request_deadline` 的超时。

Caddy：

```caddyfile
gitfar.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

nginx：

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name gitfar.example.com;
    ssl_certificate     /etc/ssl/gitfar.example.com/fullchain.pem;
    ssl_certificate_key /etc/ssl/gitfar.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_read_timeout 60s;
        proxy_buffering off;
    }
}
```

Kubernetes ingress 同理：TLS 在 ingress 终止，后端指向 8080；管理端口 9090 只暴露给集群内的 Prometheus。

## 4. 热加载（SIGHUP）

```sh
kill -HUP "$(pidof gitfard)"     # 或 docker kill -s HUP gitfard
```

重新加载允许列表、拒绝列表、仓库凭证、预热列表、客户端访问令牌、TTL、限速参数、磁盘预算、维护窗口、截止时间。监听地址、`cache_dir`、`scan_threads`、`blob_lru`、`public_hosts`、`allowed_origins` 需要重启。新配置校验失败时保留旧配置，并记一条错误日志，所以每次 SIGHUP 后看一眼日志。

仓库凭证轮换、移除转为匿名或最长匹配前缀变化后，受影响的仓库在服务新请求前会用新的访问方式重新验证一次，旧访问方式的成功记录不会沿用。凭证被上游拒绝时，已授权的仓库返回 `upstream_unavailable`，直到同一访问方式刷新成功；仅修改无关配置不会触发重新验证。拒绝列表、令牌范围和令牌吊销对热加载后的新请求立即生效，鉴权与配置授权始终先于缓存。

## 5. 客户端访问令牌

**签发**（离线，不改任何文件）：

```sh
gitfard token new --id alice-laptop --scope github.com/acme --expires 2027-01-01T00:00:00Z
# docker：docker run --rm ghcr.io/zibyn/gitfard:v0.1.1 token new --id alice-laptop
```

令牌原文只打印这一次，交给使用者。把同时打印的 `[[client_tokens]]` 条目粘进配置，然后 SIGHUP。没有任何令牌时所有请求都是 401。

**轮换**：新增条目（新 `id`）→ SIGHUP → 客户端换成新令牌 → 删除旧条目 → SIGHUP。并存期间新旧令牌都有效。

**吊销**：删除条目，或把 `expires_at` 改成过去的时间，然后 SIGHUP。热加载成功后每个请求（含续读）立即被拒；进行中的请求最多再跑一个截止时间。日志里按令牌标识（`id`）追查，令牌原文绝不进日志。

## 6. 缓存丢失

不做备份。缓存目录丢失或换新卷后，预热列表中的仓库会在启动时**全部重新克隆**，其余仓库在首次请求时克隆。预热列表很大时会对上游形成一次流量高峰，可能触发上游限速（冷却）。可以先缩小 `warm_list` 启动，再分批加回并 SIGHUP。

持久化的裸克隆只证明过去成功访问过，不能单独证明当前凭证仍可读。进程重启（或凭证变化）后，每个仓库的首次请求或预热会用当前访问方式做一次刷新验证；验证成功前不返回旧提交，并发请求共用这一次刷新，验证成功后 TTL 内不再回源。代价是重启或凭证变化后的首批请求可能多等一次 fetch（受 `fetch_timeout` 限制），以换取每次读取都不必回源校验。已按当前访问方式验证过的仓库，普通网络超时或主机冷却时仍可读取最后一次成功解析的提交；认证失败则立即拒读。

## 7. 监控与告警

管理监听地址提供 `/metrics`（OpenMetrics）、`/status`（JSON）、`/healthz`、`/readyz`。`/readyz` 只检查配置已加载、缓存目录可写、git 可用；上游冷却与 `cache_full` 不影响就绪。

推荐告警规则在 `deploy/alerts.yml`（`promtool check rules deploy/alerts.yml`），覆盖 spec §6.5：`cache_full` 持续、host 冷却超过 30 分钟、预热列表超出磁盘预算、预热仓库连续 fetch 失败、克隆队列积压、空闲磁盘逼近硬下限。阈值按部署调整。

```yaml
# prometheus.yml
rule_files: [alerts.yml]
scrape_configs:
  - job_name: gitfard
    static_configs: [{ targets: ["127.0.0.1:9090"] }]
```

## 8. 接入客户端

CLI：

```sh
export GITFAR_URL=https://gitfar.example.com
export GITFAR_TOKEN=gfr_…
gitfar whoami
gitfar grep https://github.com/acme/repo 'fn main'
```

也可以写进 `~/.config/gitfar/config.toml`（`url`、`token` 两个键）。

Claude Code（MCP）：

```sh
claude mcp add --transport http gitfar https://gitfar.example.com/mcp \
  --header "Authorization: Bearer gfr_…"
```

然后让 Claude 在 `https://github.com/acme/repo` 里 grep 一个符号。首次请求某仓库可能返回 `repo_warming`（正在克隆），稍后重试即可。
