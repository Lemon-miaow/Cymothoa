<p align="center">
  <img src="docs/logo.svg" width="160" alt="Cymothoa">
</p>

<h1 align="center">Cymothoa</h1>

<p align="center">基于真实桌面客户端的 OneBot v11 实现</p>

Cymothoa 在 Linux 上托管一个桌面 IM 客户端（下称「宿主」），通过宿主自身的 N-API 接口收发消息，对外提供 OneBot v11 协议。现有的 OneBot v11 机器人框架修改连接地址即可接入。

## 功能

- 传输方式：HTTP API、HTTP POST 上报（HMAC-SHA1 签名）、正向 WebSocket、反向 WebSocket（Universal / API / Event）。适配器可在运行中增删与热重载。
- 消息格式：array 与 CQ 码，兼容 `auto_escape`。群文件、精华消息、群公告、表情回应等扩展动作见[能力矩阵](docs/onebot-matrix.md)。
- Web 控制台：扫码登录、适配器管理、消息与发送队列、告警、日志、动作调试、远程画面查看与接管。
- 宿主版本锁定：首次启动时下载已验证版本的宿主并校验 SHA-256。每次启动清除宿主待安装的更新，运行版本不在已验证列表时记录警告。
- 默认安全设置：监听非本机地址时，未设置的控制台密码与访问令牌在首次启动时随机生成。来源地址默认仅允许本机与局域网。控制台带 CSRF 与 DNS 重绑定防护，媒体下载带 SSRF 防护，本地上传文件在私有目录中隔离暂存。

## 架构

```
OneBot 客户端 ─┐
               ├─ supervisor（适配层 + 控制台）── engine ── JS 桥（宿主进程内）
浏览器 ────────┘        │
                        └─ 启动并看护宿主进程
```

supervisor、engine、OneBot 适配层与 Web 控制台编译为同一个 musl 静态二进制。宿主进程内只运行一个无状态 JS 桥，协议转换、持久化与媒体处理均在进程外的 engine 中完成。engine 可单独重启，重启期间宿主进程保持运行。JS 桥由加载器经 `LD_AUDIT` 载入，宿主的磁盘文件与代码段保持原样。

## 系统要求

- x86_64 Linux。
- Docker 部署：Docker Engine 与 Docker Compose v2。
- systemd 部署：以下步骤以 Debian 13 为准。

## Docker 部署

1. 下载 compose 文件并启动：

   ```sh
   mkdir cymothoa && cd cymothoa
   curl -fsSLO https://raw.githubusercontent.com/Lemon-miaow/Cymothoa/main/compose.yaml
   docker compose up -d
   ```

2. 首次启动时，容器会下载并安装宿主，所需时间取决于网络状况。执行以下命令查看启动进度：

   ```sh
   docker compose logs -f cymothoa
   ```

   日志中出现以下两行即表示启动完成，按 Ctrl+C 退出查看：

   ```
   generated console password: <控制台密码>
   generated onebot access token: <访问令牌>
   ```

   凭据保存在数据卷中，每次启动都会输出到日志，之后可执行 `docker compose logs cymothoa | grep generated` 再次查看。

3. 浏览器打开 <http://127.0.0.1:3000>，使用控制台密码登录，在「会话登录」页扫码登录宿主账号。

   部署在远程服务器上时，先在本机建立 SSH 端口转发，再打开上述地址：

   ```sh
   ssh -N -L 3000:127.0.0.1:3000 <用户>@<服务器地址>
   ```

4. 机器人框架连接 `http://127.0.0.1:5700`（HTTP）或 `ws://127.0.0.1:6700`（正向 WebSocket），访问令牌填写第 2 步中的令牌。反向 WebSocket 与 HTTP POST 上报在控制台「网络适配器」页添加。机器人框架运行在 Docker 所在主机上时，反向 WebSocket 地址中的主机名填写 `host.docker.internal`。

### 升级

```sh
docker compose pull
docker compose up -d
```

宿主安装在容器内，数据卷只保存配置、数据与登录状态。重建容器（包括升级）后首次启动会重新下载宿主安装包；`docker compose restart` 保留现有容器，不会重新下载。

### 指定宿主版本

默认安装已验证版本的宿主安装包。换用其他版本时，在 `compose.yaml` 的服务下同时设置两个环境变量：

```yaml
    environment:
      HOST_PKG_URL: https://example.com/host.deb
      HOST_PKG_SHA256: <安装包的 SHA-256>
```

运行版本不在已验证列表时，控制台「运行日志」页显示警告。

## systemd 部署

以下命令均以 root 执行。

1. 安装依赖并创建运行用户：

   ```sh
   apt-get update
   apt-get install -y --no-install-recommends ca-certificates curl dbus-x11 ffmpeg openbox xauth xvfb \
     libasound2t64 libatk-bridge2.0-0 libdrm2 libgbm1 libgtk-3-0 libnss3 libxss1 libxtst6
   useradd -m -s /bin/bash desktop
   ```

2. 安装已验证版本的宿主：

   ```sh
   curl -fLO https://qqdl.gtimg.cn/qqfile/QQNT/9.9.37/beta/816b3c79/linuxqq_3.2.35-54395_amd64.deb
   echo "7de03862327abbd16da27130413698c9517782b27194afc593bc3abf9b55f9ac  linuxqq_3.2.35-54395_amd64.deb" | sha256sum -c -
   apt-get install -y ./linuxqq_3.2.35-54395_amd64.deb
   ```

3. 从 [Releases](https://github.com/Lemon-miaow/Cymothoa/releases) 下载并校验发布包，`VERSION` 替换为最新版本号：

   ```sh
   VERSION=v0.1.0
   curl -fLO "https://github.com/Lemon-miaow/Cymothoa/releases/download/$VERSION/cymothoa-$VERSION-x86_64-linux.tar.gz"
   curl -fLO "https://github.com/Lemon-miaow/Cymothoa/releases/download/$VERSION/SHA256SUMS"
   sha256sum -c SHA256SUMS
   tar -xzf "cymothoa-$VERSION-x86_64-linux.tar.gz"
   cd "cymothoa-$VERSION-x86_64-linux"
   ```

4. 安装二进制、加载器、配置与 unit，然后启动：

   ```sh
   install -m 755 cymothoa /usr/local/bin/cymothoa
   install -D -m 755 loaders/audit_register.so /usr/lib/cymothoa/loaders/audit_register.so
   install -d -o desktop -g desktop -m 700 /etc/cymothoa /var/lib/cymothoa
   install -o desktop -g desktop -m 600 deploy/kvm/config.example.toml /etc/cymothoa/config.toml
   install -m 644 deploy/kvm/*.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now cymothoa-xvfb cymothoa-openbox cymothoa
   ```

   控制台在「网络适配器」页保存的修改会写回 `/etc/cymothoa/config.toml`，因此该目录归 `desktop` 用户所有。

5. 默认配置只监听本机，控制台与 OneBot 均不设密码和令牌。浏览器打开 <http://127.0.0.1:3000>（远程服务器按 Docker 部署第 3 步建立端口转发），在「会话登录」页扫码登录宿主账号。机器人框架连接 `http://127.0.0.1:5700` 或 `ws://127.0.0.1:6700`。

   运行日志用 `journalctl -u cymothoa -f` 查看。

升级时按第 3 步下载并解压新版本的发布包，执行第 4 步的前两条 `install` 命令替换二进制与加载器，再执行 `systemctl restart cymothoa`。

## 从源码构建

需要 Rust 1.94 或更新版本（含 `x86_64-unknown-linux-musl` 目标）与 Zig 0.16：

```sh
git clone https://github.com/Lemon-miaow/Cymothoa.git && cd Cymothoa
rustup target add x86_64-unknown-linux-musl
cargo xtask dist
```

产物为 `target/x86_64-unknown-linux-musl/release/cymothoa` 与 `loaders/build/audit_register.so`。构建镜像并以 compose 启动：

```sh
docker build -f deploy/docker/Dockerfile -t ghcr.io/lemon-miaow/cymothoa:latest .
docker compose up -d
```

本地构建的镜像与发布镜像使用同一标签，执行 `docker compose pull` 会以发布镜像覆盖本地镜像。

## 配置

全部字段见 [`deploy/kvm/config.example.toml`](deploy/kvm/config.example.toml)。适配器可在控制台中管理，其他字段需要修改配置文件。

- Docker：配置文件位于数据卷中的 `/var/lib/cymothoa/config.toml`，首次启动时由镜像内置的默认配置生成。修改方式：

  ```sh
  docker compose cp cymothoa:/var/lib/cymothoa/config.toml .
  # 编辑 config.toml
  docker compose cp config.toml cymothoa:/var/lib/cymothoa/config.toml
  docker compose restart
  ```

- systemd：编辑 `/etc/cymothoa/config.toml`，然后执行 `systemctl restart cymothoa`。

### 访问控制

- 控制台与 OneBot 默认只接受本机与局域网私有网段（含 `100.64.0.0/10`）的连接。需要放宽时，在 `[webui]` 或 `[onebot]` 下设置 `allowed_ips`，值可以是单个地址、CIDR 或 `"*"`；设为 `"*"` 时启动日志会输出警告。
- `compose.yaml` 将端口映射到 `127.0.0.1`。Docker 发布的端口绕过宿主机的 ufw / firewalld，需要局域网访问时，删除映射前的 `127.0.0.1:`。
- 经同机反向代理访问时，所有连接的来源地址均为代理本身，来源过滤随之失效，访问控制仅依赖密码与令牌。在 `[webui]` 的 `trusted_proxies` 中登记代理后，控制台按 `X-Forwarded-For` 识别真实来源。

## 开发

```sh
cargo xtask check   # fmt、clippy、测试、加载器构建与导出表核验
```

推送 `v*` 标签后，GitHub Actions 构建发布包与镜像并创建 Release。标签须与 `Cargo.toml` 中的版本号一致。代码规范见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 声明

本项目仅供学习与研究。使用第三方客户端可能违反其服务条款，账号风险由使用者自行承担。

## 许可证

[AGPL-3.0](LICENSE)。二进制内含 Skype SILK SDK，其版权声明见 [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES)。
