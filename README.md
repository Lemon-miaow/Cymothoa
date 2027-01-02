<p align="center">
  <img src="docs/logo.svg" width="160" alt="Cymothoa">
</p>

<h1 align="center">Cymothoa</h1>

<p align="center">基于真实桌面客户端的 OneBot v11 实现</p>

Cymothoa 在 Linux 上托管一个桌面 IM 客户端（下称「宿主」），通过宿主自身的 N-API 接口收发消息，对外提供 OneBot v11 协议。现有的 OneBot v11 机器人框架修改连接地址即可接入。

## 目录

- [功能](#功能)
- [安装](#安装)：[部署方式](#部署方式) · [桌面版](#桌面版) · [手表版](#手表版) · [从源码构建](#从源码构建)
- [使用](#使用)：[访问控制台](#访问控制台) · [连接机器人框架](#连接机器人框架) · [登录与掉线](#登录与掉线) · [发送本地文件](#发送本地文件)
- [配置](#配置)：[常用配置项](#常用配置项) · [环境变量](#环境变量) · [网络访问](#网络访问)
- [维护](#维护)：[更新](#更新) · [数据目录与迁移](#数据目录与迁移) · [SELinux](#selinux)
- [功能限制](#功能限制)
- [工作方式](#工作方式)
- [相关文档](#相关文档)

## 功能

| 类别 | 内容 |
| :--- | :--- |
| 传输方式 | HTTP API、HTTP POST 上报（HMAC-SHA1 签名）、正向 WebSocket、反向 WebSocket（Universal / API / Event） |
| 消息格式 | array 与 CQ 码，兼容 `auto_escape` |
| 扩展动作 | 群文件、精华消息、群公告、表情回应等，完整列表见[能力矩阵](docs/onebot-matrix.md) |
| 控制台 | 网页界面，提供扫码登录、适配器管理、消息与发送队列、告警、日志、动作调试、远程画面查看与接管 |
| 适配器 | 运行中增删，修改后立即生效 |
| 宿主版本 | 首次启动时下载已验证的版本并校验 SHA-256，每次启动清除待安装的更新；运行其他版本时记录警告 |
| 安全 | 自动生成密码与令牌、来源地址限制、CSRF 与 DNS 重绑定防护、媒体下载 SSRF 防护、上传文件隔离暂存 |

## 安装

### 部署方式

| 方式 | 已实测的系统 | 说明 |
| :--- | :--- | :--- |
| Docker，桌面版 | Debian 13、Ubuntu 24.04 | 推荐，见[桌面版](#桌面版) |
| Docker，手表版 | Debian 13、Ubuntu 24.04 | 实验性，见[手表版](#手表版) |
| 二进制 + systemd，桌面版 | Debian 13 | 见 [`deploy/kvm/README.md`](deploy/kvm/README.md) |

镜像与安装包提供 x86_64 与 arm64 两种架构，以上实测均在 x86_64 上进行，arm64 尚未实测。

### 桌面版

1. 将以下内容保存为 `compose.yaml`：

   ```yaml
   services:
     cymothoa:
       image: ghcr.io/lemon-miaow/cymothoa:latest
       restart: unless-stopped
       shm_size: 1gb
       security_opt:
         - seccomp=unconfined  # 宿主自带的沙箱需要创建用户命名空间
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

2. 启动并查看日志。首次启动会下载宿主安装包。

   ```sh
   docker compose up -d
   docker compose logs -f cymothoa
   ```

3. 在日志中找到 `generated console password`（控制台密码）与 `generated onebot access token`（访问令牌）。
4. 打开 <http://127.0.0.1:3000> 登录控制台，在「会话登录」页扫码。
5. 按[连接机器人框架](#连接机器人框架)接入。

启用 SELinux 的主机需要先调整挂载，见 [SELinux](#selinux)。

### 手表版

手表版把宿主换成同一 IM 的安卓手表客户端，运行在 [redroid](https://github.com/remote-android/redroid-doc) 容器里。

**要求**

- 主机内核带有 `binder_linux` 模块。Debian 13 自带，Ubuntu 需要安装 `linux-modules-extra`。
- Docker Engine 25 或更新版本。
- arm64 主机的 CPU 支持 32 位用户态。
- 数据目录单独存放，不能与桌面版共用。

**步骤**

1. 克隆仓库，之后的命令都在仓库根目录执行，`data/`、`home/`、`android/` 也会建在这里：

   ```sh
   git clone https://github.com/Lemon-miaow/Cymothoa.git
   cd Cymothoa
   ```

2. 仅 Ubuntu 需要，安装内核模块包：

   ```sh
   sudo apt-get install -y linux-modules-extra-$(uname -r)
   ```

3. 加载 binder，并设置为开机自动加载：

   ```sh
   echo 'options binder_linux devices="binder,hwbinder,vndbinder"' | sudo tee /etc/modprobe.d/binder.conf
   echo binder_linux | sudo tee /etc/modules-load.d/binder.conf
   sudo modprobe binder_linux
   ```

4. 准备客户端安装包（可选）。从已安装该客户端的安卓设备用 `adb pull` 导出，保存为 `data/client.apk`。没有放置安装包时，启动过程会自动下载。
5. 拉取镜像并启动：

   ```sh
   docker compose -f compose.watch.yaml pull cymothoa
   docker compose -f compose.watch.yaml up -d --build
   docker compose -f compose.watch.yaml logs -f cymothoa
   ```

6. 在日志中找到控制台密码与访问令牌，打开 <http://127.0.0.1:3000> 登录控制台。
7. 在「会话登录」页点「获取二维码」，用手机客户端扫码确认。二维码过期后自动换新，最多连续 3 次。
8. 按[连接机器人框架](#连接机器人框架)接入。

**注意事项**

- 点击「获取二维码」即表示同意该客户端的隐私政策，协议端会代为完成客户端里的同意步骤。
- 安装包必须带有发行方的原始签名，改动过或重新签名的包会被拒绝。
- 已验证的客户端版本是 versionCode 2564。其他版本可以安装，日志会给出警告，部分功能可能不可用。
- 所有 compose 命令都要带 `-f compose.watch.yaml`，否则会按 `compose.yaml` 把容器重建成桌面版。
- adb 端口只在 compose 内部网络开放，不要映射到主机。

**验证状态**

| 环节 | 状态 |
| :--- | :--- |
| 启动到显示二维码 | 已在 x86_64 上实测 |
| 扫码后的登录、消息收发、群管理 | 待真实账号验证 |
| 图片、语音、视频与文件收发 | 待真实账号验证 |
| arm64 主机 | 未实测 |

### 从源码构建

构建环境：

- Rust 1.94 或更新版本，包含 `x86_64-unknown-linux-musl` 与 `aarch64-unknown-linux-musl` 目标。
- Zig 0.16。
- JDK 17 或更新版本。
- Android SDK，包含 build-tools 中的 `d8` 与任一 `platforms/android-*/android.jar`。SDK 按 `ANDROID_HOME` 查找，也可用 `D8`、`ANDROID_JAR` 直接指定。

构建当前架构的二进制与镜像，arm64 使用 `--arch aarch64`：

```sh
cargo xtask dist --arch x86_64
docker build -f deploy/docker/Dockerfile -t ghcr.io/lemon-miaow/cymothoa:latest .
```

代码检查与贡献规范见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 使用

### 访问控制台

控制台地址为 <http://127.0.0.1:3000>。远程服务器通过 SSH 转发访问：

```sh
ssh -N -L 3000:127.0.0.1:3000 <用户>@<服务器>
```

### 连接机器人框架

| 连接方式 | 地址 | 设置位置 |
| :--- | :--- | :--- |
| HTTP API | `http://127.0.0.1:5700` | 机器人框架，填写访问令牌 |
| 正向 WebSocket | `ws://127.0.0.1:6700` | 机器人框架，填写访问令牌 |
| 反向 WebSocket | 由机器人框架提供 | 控制台「网络适配器」页 |
| HTTP POST 上报 | 由机器人框架提供 | 控制台「网络适配器」页 |

机器人框架与 Docker 在同一台主机上时，反向 WebSocket 与 HTTP POST 地址中的主机名写 `host.docker.internal`。

### 登录与掉线

- **自动登录**：宿主启动后停在登录页时，对保存过的账号自动快捷登录一次。保存了多个账号时，用 `auto_login_uin` 指定要登录的账号。
- **掉线提醒**：账号被强制下线，或离线超过一分钟时，心跳中的 `online` 变为 `false`，同时上报 `bot_offline` 通知并在控制台产生告警。恢复后 `online` 变回 `true`。
- **离线消息**：账号上线前和掉线期间的消息只存入数据库，恢复后不再上报。

### 发送本地文件

按本地路径发送图片、语音、视频或文件前，在 `[media]` 中设置 `upload_dir`。只有该目录里的文件可以发送。

Docker 部署填写容器内的路径，例如 `/var/lib/cymothoa/upload` 对应主机的 `data/upload/`。

## 配置

配置文件为 `data/config.toml`，首次启动时生成。修改后重启生效，手表版的命令加 `-f compose.watch.yaml`：

```sh
docker compose restart
```

### 常用配置项

| 配置项 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `[host]` `auto_login` | `true` | 启动后自动快捷登录 |
| `[host]` `auto_login_uin` | 未设置 | 保存了多个账号时要登录的账号 |
| `[outbox]` `min_interval_ms` | `800` | 同一会话两次发送的最小间隔（毫秒） |
| `[media]` `upload_dir` | 未设置 | 允许发送本地文件的目录 |
| `[storage]` `retain_days` | 未设置 | 消息与媒体缓存的保留天数，未设置时永久保留 |
| `[onebot]` `access_token` | 自动生成 | 访问令牌 |
| `[onebot]` `allowed_ips` | 本机与局域网 | 允许连接 OneBot 的来源地址 |
| `[webui]` `password` | 自动生成 | 控制台密码 |
| `[webui]` `allowed_ips` | 本机与局域网 | 允许访问控制台的来源地址 |
| `[webui]` `trusted_proxies` | 空 | 受信任的反向代理地址 |

密码与令牌在监听非本机地址时自动生成，Docker 部署属于这种情况。全部字段见 [`config.example.toml`](deploy/kvm/config.example.toml)。

### 环境变量

在 compose 文件的 `environment` 中设置。

| 变量 | 适用 | 说明 |
| :--- | :--- | :--- |
| `HOST_PKG_URL` | 桌面版 | 宿主安装包的下载地址，用于换用其他版本 |
| `HOST_PKG_SHA256` | 桌面版 | 上述安装包的 SHA-256，与 `HOST_PKG_URL` 一起设置 |
| `WATCH_APK_URL` | 手表版 | 客户端安装包的下载地址 |

### 网络访问

- **局域网**：端口默认只映射到 `127.0.0.1`，删除映射前的 `127.0.0.1:` 即可从局域网访问。Docker 发布的端口不受 ufw / firewalld 限制。
- **其他来源**：在对应的 `allowed_ips` 中添加地址段。
- **反向代理**：经同机反向代理访问时，连接来源均为代理本身，需在 `trusted_proxies` 中登记代理地址。

## 维护

### 更新

桌面版：

```sh
docker compose pull && docker compose up -d
```

手表版：

```sh
docker compose -f compose.watch.yaml pull cymothoa && docker compose -f compose.watch.yaml up -d --build
```

固定版本时，将镜像标签 `latest` 换成 [Releases](https://github.com/Lemon-miaow/Cymothoa/releases) 中的版本号，去掉开头的 `v`。桌面版容器重建后，首次启动会重新下载宿主安装包。

### 数据目录与迁移

| 目录 | 内容 |
| :--- | :--- |
| `data/` | 配置、消息数据库、媒体缓存、自动生成的密码与令牌 |
| `home/` | 桌面版宿主的登录状态与本地数据 |
| `android/` | 手表版的安卓系统数据与客户端登录状态 |

迁移到其他主机时，先停止容器，再把以上目录一起复制过去。每个账号使用各自的一套目录。

### SELinux

适用于 Fedora、RHEL、Rocky Linux 等启用 SELinux 的主机。

- **挂载目录**：`./data` 与 `./home` 的挂载加 `:Z` 后缀，例如 `./data:/var/lib/cymothoa:Z`，容器才能写入。
- **手表版**：redroid 需要设置 Android 安全上下文并注册 binder 管理者，特权容器所在的 `spc_t` 域默认没有这些权限。在 Fedora + Podman 上实测，需要在 `containers.conf` 的 `[containers]` 中设置 `label = false`，并加载本地策略模块 `(typepermissive spc_t)`。两者会放宽主机上的其他容器，建议改用 Debian 或 Ubuntu 主机。

## 功能限制

表中标为「不支持」的调用返回 `retcode 1501`，错误信息写明原因。

| 功能 | 动作 | 桌面版 | 手表版 |
| :--- | :--- | :---: | :---: |
| 点赞 | `send_like`、`get_profile_like` | 支持 | 不支持 |
| 戳一戳 | `send_poke`、`group_poke`、`friend_poke` | 支持 | 不支持 |
| 发送在线文件夹 | `send_online_folder` | 支持 | 不支持 |
| 修改公司、学校 | `set_qq_profile` | 不支持 | 不支持 |
| 修改邮箱 | `set_qq_profile` | 不支持 | 支持 |

其他差异见[能力矩阵](docs/onebot-matrix.md)的 4.5 与 4.6 节。

## 工作方式

```
OneBot  ──┐
          ├── supervisor ── engine ── 桥 ── 宿主
Browser ──┘        │
                   └── 启动并看护宿主进程
```

| 组件 | 职责 |
| :--- | :--- |
| supervisor | 提供 OneBot 接口与控制台，启动并看护宿主 |
| engine | 协议转换、消息存储与媒体处理，可单独重启，重启期间宿主保持运行 |
| 桥 | 在宿主进程内转发事件与调用，不保存状态 |

supervisor 与 engine 编译为同一个静态二进制。桌面版的桥经 `LD_AUDIT` 载入，手表版的桥经 JVMTI agent 载入。宿主的磁盘文件与代码段保持原样。

## 相关文档

| 文档 | 内容 |
| :--- | :--- |
| [能力矩阵](docs/onebot-matrix.md) | 消息段、事件与动作的支持情况 |
| [二进制 + systemd 部署](deploy/kvm/README.md) | 在 Debian 13 上安装与更新 |
| [配置示例](deploy/kvm/config.example.toml) | 全部配置字段 |
| [贡献指南](CONTRIBUTING.md) | 代码规范、检查与发版流程 |

## 声明

本项目仅供学习与研究。使用第三方客户端可能违反其服务条款，账号风险由使用者自行承担。

## 许可证

[AGPL-3.0](LICENSE)。二进制内含 Skype SILK SDK，其版权声明见 [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES)。
