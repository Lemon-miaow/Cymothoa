<p align="center">
  <img src="docs/logo.svg" width="160" alt="Cymothoa">
</p>

<h1 align="center">Cymothoa</h1>

<p align="center">基于真实桌面客户端的 OneBot v11 实现</p>

Cymothoa 在 Linux 上托管一个桌面 IM 客户端（下称「宿主」），经宿主自身的 N-API 接口收发消息，对外提供标准 OneBot v11 协议。现有 OneBot v11 机器人框架修改连接地址即可接入。

## 特点

- **单文件部署**：supervisor、engine、OneBot 适配层与 Web 控制台编译为同一个 musl 静态二进制。
- **宿主侧极薄**：宿主进程内只运行一个无状态 JS 桥；协议转换、持久化与媒体处理全部在进程外的 Rust 引擎完成。engine 可单独重启，宿主进程持续运行。
- **不改宿主**：入口经 `LD_AUDIT` 槽位加载，只走动态链接器与 N-API 的公开入口，宿主磁盘文件与代码段保持原样。
- **宿主版本锁定**：首次启动拉取已验证版本的宿主并校验 SHA-256；每次启动清除宿主待装的更新，并核对实际运行版本，不在已验证列表时在日志中告警。
- **完整传输层**：HTTP API、HTTP POST 上报（HMAC-SHA1 签名）、正向 WebSocket、反向 WebSocket（Universal / API / Event）。多个适配器可在运行中增删与热重载。
- **双消息格式**：array 与 CQ 码，兼容 `auto_escape`。群文件、精华消息、群公告、表情回应等扩展动作见[能力矩阵](docs/onebot-matrix.md)。
- **Web 控制台**：扫码登录、适配器管理、消息与发送队列、告警、日志、动作调试、远程画面查看与接管。
- **开箱即安全**：对外监听时，留空的控制台密码与访问令牌在首次启动随机生成并保存；来源地址默认只放行本机与局域网。另有 CSRF 与 DNS 重绑定防护，媒体下载带 SSRF 防护，本地上传在私有目录隔离暂存。

## 架构

```
OneBot 客户端 ─┐
               ├─ supervisor（适配层 + 控制台）── engine ── JS 桥（宿主进程内）
浏览器 ────────┘        │
                        └─ 拉起并看护宿主进程
```

## 快速开始

### Docker Compose

镜像为 x86_64，发布在 `ghcr.io/lemon-miaow/cymothoa`。在仓库根目录执行：

```sh
docker compose up -d
docker compose logs cymothoa | grep generated
```

首次启动要先下载宿主安装包，稍等片刻后，最后一条命令会显示生成的控制台密码与 OneBot 访问令牌。接着：

1. 浏览器打开 <http://127.0.0.1:3000>，用生成的密码登录控制台。
2. 在「会话登录」页扫码登录宿主账号。
3. 在「网络适配器」页复制访问令牌，机器人框架连接 `http://127.0.0.1:5700` 或 `ws://127.0.0.1:6700`。机器人框架跑在宿主机上、使用反向 WebSocket 时，地址写 `ws://host.docker.internal:<端口>/...`。

默认下载的是已验证版本的宿主安装包，并校验 SHA-256。换用其他版本时同时设置 `HOST_PKG_URL` 与 `HOST_PKG_SHA256` 环境变量；运行版本不在已验证列表时，控制台「运行日志」页会给出警告。

升级执行 `docker compose pull && docker compose up -d`。从源码构建镜像需要 stable Rust（edition 2024）、Zig 与 Docker：

```sh
cargo xtask dist
docker compose up -d --build
```

### systemd

[Releases](https://github.com/Lemon-miaow/Cymothoa/releases) 提供 `cymothoa-<版本>-x86_64-linux.tar.gz`，内含静态二进制、入口 `loaders/audit_register.so` 与 `deploy/kvm/`。二进制放到 `/usr/local/bin/cymothoa`，入口放到 `/usr/lib/cymothoa/loaders/`。

`deploy/kvm/` 提供 Xvfb、openbox、cymothoa 三个 unit，以及 cloud-init 模板与示例配置。二进制部署默认只监听本机。

SILK 语音编解码已内置。发送 MP3、WAV、OGG 等格式的语音，`get_record` 输出 MP3/WAV/OGG，以及读取视频时长与封面，需要系统装有 `ffmpeg`；Docker 镜像与 cloud-init 模板已包含。

## 配置

容器的配置文件是数据卷里的 `/var/lib/cymothoa/config.toml`，首次启动时由镜像内置的默认配置生成，控制台里对适配器的修改也写回这里。修改后执行 `docker compose restart` 生效。全部字段见 [`deploy/kvm/config.example.toml`](deploy/kvm/config.example.toml)。

### 访问控制

- 控制台与 OneBot 默认只接受本机和局域网私有网段（含 `100.64.0.0/10`）的连接。需要更大范围时在 `[webui]` 或 `[onebot]` 下设置 `allowed_ips`，可写单个地址、CIDR 或 `"*"`；写 `"*"` 时启动日志会给出警告。
- compose 把端口映射在 `127.0.0.1` 上。Docker 发布的端口会绕过宿主机的 ufw / firewalld，确需局域网访问时再去掉映射前的 `127.0.0.1:`。
- 经同机反向代理访问时，来源地址都是代理自己，来源过滤随之失效，此时只靠密码与令牌把关。控制台可在 `trusted_proxies` 中登记代理，按 `X-Forwarded-For` 识别真实来源。

## 开发

```sh
cargo xtask check   # fmt、clippy、测试、入口构建与导出表核验
```

代码规范见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 声明

本项目仅供学习与研究。使用第三方客户端可能违反其服务条款，账号风险由使用者自行承担。

## 许可证

[AGPL-3.0](LICENSE)。二进制内含 Skype SILK SDK，其版权声明见 [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES)。
