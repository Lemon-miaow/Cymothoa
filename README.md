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
- 掉线提醒：账号被强制下线，或离线超过一分钟时，心跳中的 `online` 变为 `false`，同时向机器人框架上报 `bot_offline` 通知，并在控制台产生告警。恢复后 `online` 自动变回 `true`。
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

## 快速开始

镜像支持 Linux x86_64 与 arm64。将以下内容保存为 `compose.yaml`：

```yaml
services:
  cymothoa:
    image: ghcr.io/lemon-miaow/cymothoa:latest
    restart: unless-stopped
    shm_size: 1gb
    ports:
      - "127.0.0.1:3000:3000"  # 控制台
      - "127.0.0.1:5700:5700"  # OneBot HTTP
      - "127.0.0.1:6700:6700"  # OneBot 正向 WebSocket
    extra_hosts:
      - "host.docker.internal:host-gateway"
    volumes:
      - ./data:/var/lib/cymothoa
      - ./home:/home/desktop
```

启用 SELinux 的主机（Fedora、RHEL、Rocky Linux 等）上，两个挂载需加 `:Z` 后缀，如 `./data:/var/lib/cymothoa:Z`，容器才能写入挂载目录。

启动并查看日志：

```sh
docker compose up -d
docker compose logs -f cymothoa
```

首次启动会下载宿主安装包。日志输出 `generated console password`（控制台密码）与 `generated onebot access token`（访问令牌）后，打开 <http://127.0.0.1:3000> 登录控制台，在「会话登录」页扫码。机器人框架连接 `http://127.0.0.1:5700` 或 `ws://127.0.0.1:6700`，并填写访问令牌。

远程服务器上的控制台通过 SSH 转发访问：`ssh -N -L 3000:127.0.0.1:3000 <用户>@<服务器>`。

## 配置与更新

- 配置文件为 `data/config.toml`，首次启动时生成，字段说明见 [`config.example.toml`](deploy/kvm/config.example.toml)。修改后执行 `docker compose restart`。
- 宿主启动后停在登录页时，会对保存过的账号自动快捷登录一次。保存了多个账号时在 `[host]` 的 `auto_login_uin` 填写要登录的账号，关闭此功能设置 `auto_login = false`。
- 按本地路径发送图片、语音、视频或文件，需要先在 `[media]` 里设置 `upload_dir`，只有这个目录里的文件可以发送。Docker 部署填容器内的路径，例如 `/var/lib/cymothoa/upload` 对应主机的 `data/upload/`。
- 反向 WebSocket 与 HTTP POST 上报在控制台「网络适配器」页添加，保存后立即生效。机器人框架与 Docker 在同一台主机上时，地址中的主机名写 `host.docker.internal`。
- 端口只映射到 `127.0.0.1`。局域网访问时删除映射前的 `127.0.0.1:`，Docker 发布的端口不受 ufw / firewalld 限制。连接来源默认只放行本机与局域网，放宽时设置 `allowed_ips`。
- 经同机反向代理访问时，连接来源均为代理本身，需在 `[webui]` 的 `trusted_proxies` 中登记代理。
- 更新执行 `docker compose pull && docker compose up -d`。固定版本时将 `latest` 换成 [Releases](https://github.com/Lemon-miaow/Cymothoa/releases) 中的版本号（去掉开头的 `v`）。容器重建后首次启动会重新下载宿主安装包。
- 迁移到其他主机时，先停止容器，再把 `data/` 与 `home/` 一起复制过去。每个账号使用各自的一套目录。
- 默认安装已验证版本的宿主。换用其他版本时设置环境变量 `HOST_PKG_URL` 与 `HOST_PKG_SHA256`。

## 手表版宿主（实验性）

宿主也可以换成同一 IM 的安卓手表版客户端。客户端原样运行在 [redroid](https://github.com/remote-android/redroid-doc) 容器里，supervisor 经 adb 安装并拉起它，再用 `am attach-agent` 载入一个 JVMTI agent；agent 从 engine 取回内存中的 dex 桥，之后的协议与桌面宿主一致。APK 与设备上的文件保持原样。手表版只提供容器部署，数据目录不能与桌面版共用。

[`compose.watch.yaml`](compose.watch.yaml) 启动两个容器：`redroid` 运行安卓 11 与手表版客户端，`cymothoa` 是协议端（与桌面版同一镜像，`CYMOTHOA_HOST=watch`）。已在 x86_64 Linux 上实测；arm64 主机的 CPU 需支持 32 位用户态，尚未实测。在仓库根目录执行以下步骤，`data/`、`home/`、`android/` 会建在这里：

1. 加载 binder：`sudo modprobe binder_linux devices="binder,hwbinder,vndbinder"`。
2. 准备客户端安装包，放在 `data/` 下，文件名见 [`deploy/docker/config.watch.toml`](deploy/docker/config.watch.toml) 的 `apk_path`。supervisor 安装前核对签名，只接受发行方原始签名的包，改动过或重新签名的包会被拒绝。可以从已安装该客户端的安卓设备用 `adb pull` 导出；什么都不放时，入口脚本启动时自动下载，同样核对签名后才保存，之后不再重复下载，可用 `WATCH_APK_URL` 换成其他地址。

   已验证的版本是 versionCode 2564。其他版本同样能安装，日志会给出未验证警告，部分功能可能不可用。
3. 拉取镜像并启动。手表支持从 v0.2.0 起包含在镜像里，先 `pull` 可避免沿用本机旧的 `latest`；本地构建 redroid 镜像需要 Docker Engine 25 或更新版本：

   ```sh
   docker compose -f compose.watch.yaml pull cymothoa
   docker compose -f compose.watch.yaml up -d --build
   docker compose -f compose.watch.yaml logs -f cymothoa
   ```

   需要自动下载安装包时，协议端等下载完成才启动。日志输出 `generated console password`（控制台密码）与 `generated onebot access token`（访问令牌）后进行下一步。
4. 打开 <http://127.0.0.1:3000> 登录控制台，在「会话登录」页点「获取二维码」，用手机客户端扫码确认即可登录。点击获取即表示同意该客户端的隐私政策，协议端会代为完成客户端里的同意步骤；二维码过期后会自动换新，最多连续 3 次。
5. 机器人框架的连接方式与桌面版相同：`http://127.0.0.1:5700` 或 `ws://127.0.0.1:6700`，并填写访问令牌。

手表版的 compose 命令都要带 `-f compose.watch.yaml`，更新执行 `docker compose -f compose.watch.yaml pull cymothoa && docker compose -f compose.watch.yaml up -d --build`。「配置与更新」里不带 `-f` 的命令读取桌面版 `compose.yaml`，会把手表版容器重建成桌面版。

redroid 镜像在本地构建，构建时按固定提交下载 libndk_translation 并校验 SHA-256。容器内的 adb 端口只在 compose 内部网络开放，不要映射到主机。

启用 SELinux 的主机上，redroid 的 init 要设置 Android 安全上下文并注册 binder 管理者，特权容器所在的 `spc_t` 域默认没有这些权限。实测（Fedora + Podman）需要加载本地策略模块 `(typepermissive spc_t)`，它会放宽主机上所有特权容器，按自身安全要求权衡。cymothoa 服务的 `./data`、`./home` 挂载同样要加 `:Z`。

状态：扫码前的整条链路已实测；扫码确认后的登录、登录后的消息收发与群管理尚待真实账号验证。图片、语音、视频与文件的收发经桥连接分块中转（宿主侧暂存在应用缓存目录，超过一小时的暂存在下次上传时清理），同样待真实账号验证。

手表版不支持点赞（`send_like`、`get_profile_like`）、戳一戳（`send_poke`、`group_poke`、`friend_poke`）、发送在线文件夹（`send_online_folder`），也不能用 `set_qq_profile` 修改公司和学校；桌面版的 `set_qq_profile` 不能修改公司、学校和邮箱。这些调用返回 `retcode 1501`，错误信息写明原因。两端的其他差异见[能力矩阵](docs/onebot-matrix.md) 4.6 节。

## 其他部署方式

- 二进制 + systemd：[Releases](https://github.com/Lemon-miaow/Cymothoa/releases) 提供 `x86_64-linux` 与 `aarch64-linux` 发布包，安装步骤见 [`deploy/kvm/README.md`](deploy/kvm/README.md)。
- 从源码构建：见下方「开发」。

## 开发

需要 Rust 1.94 或更新版本（含 `x86_64-unknown-linux-musl` 与 `aarch64-unknown-linux-musl` 目标）、Zig 0.16、JDK 17 或更新版本与 Android SDK（build-tools 中的 `d8` 与任一 `platforms/android-*/android.jar`）。SDK 按 `ANDROID_HOME` 查找，也可用 `D8`、`ANDROID_JAR` 直接指定。

```sh
cargo xtask check                # fmt、clippy、测试、两种架构的加载器与手表端产物构建及核验
cargo xtask dist --arch x86_64   # 构建 musl 二进制、加载器与手表端产物，arm64 用 --arch aarch64
docker build -f deploy/docker/Dockerfile -t ghcr.io/lemon-miaow/cymothoa:latest .
```

`docker build` 打包构建机所在架构的镜像，构建前需完成该架构的 `dist`。

代码规范与发版流程见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 声明

本项目仅供学习与研究。使用第三方客户端可能违反其服务条款，账号风险由使用者自行承担。

## 许可证

[AGPL-3.0](LICENSE)。二进制内含 Skype SILK SDK，其版权声明见 [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES)。
