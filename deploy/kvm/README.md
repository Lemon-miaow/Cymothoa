# 二进制 + systemd 部署

适用于 Debian 13（x86_64 或 arm64）。以下命令以 root 执行。

## 安装

1. 安装依赖并创建运行用户：

   ```sh
   apt-get update
   apt-get install -y --no-install-recommends ca-certificates curl dbus-x11 ffmpeg fonts-wqy-microhei imagemagick openbox procps xauth xdotool xvfb \
     libasound2t64 libatk-bridge2.0-0 libdrm2 libgbm1 libgtk-3-0 libnss3 libxss1 libxtst6
   useradd -m -s /bin/bash desktop
   ```

2. 安装已验证版本的宿主：

   ```sh
   pkg="linuxqq_3.2.35-54395_$(dpkg --print-architecture).deb"
   curl -fLO "https://qqdl.gtimg.cn/qqfile/QQNT/9.9.37/beta/816b3c79/${pkg}"
   sha256sum -c --ignore-missing <<'EOF'
   7de03862327abbd16da27130413698c9517782b27194afc593bc3abf9b55f9ac  linuxqq_3.2.35-54395_amd64.deb
   5f93ea62347dd772c7be4115413c95d2a60d189f3dd81bc194834bd4d7343cf2  linuxqq_3.2.35-54395_arm64.deb
   EOF
   apt-get install -y "./${pkg}"
   ```

3. 从 [Releases](https://github.com/Lemon-miaow/Cymothoa/releases) 下载对应架构的 `cymothoa-<版本>-x86_64-linux.tar.gz` 或 `cymothoa-<版本>-aarch64-linux.tar.gz` 并解压，在解压出的目录中执行：

   ```sh
   install -m 755 cymothoa /usr/local/bin/cymothoa
   install -D -m 755 loaders/audit_register.so /usr/lib/cymothoa/loaders/audit_register.so
   install -d -o desktop -g desktop -m 700 /etc/cymothoa /var/lib/cymothoa
   install -o desktop -g desktop -m 600 deploy/kvm/config.example.toml /etc/cymothoa/config.toml
   install -m 644 deploy/kvm/*.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now cymothoa-xvfb cymothoa-openbox cymothoa
   ```

## 使用

默认配置只监听本机，控制台与 OneBot 不设密码和令牌。打开 <http://127.0.0.1:3000>，在「会话登录」页扫码；机器人框架连接 `http://127.0.0.1:5700` 或 `ws://127.0.0.1:6700`。远程服务器上的控制台通过 SSH 转发访问。

- 日志：`journalctl -u cymothoa -f`。
- 配置：编辑 `/etc/cymothoa/config.toml` 后执行 `systemctl restart cymothoa`。控制台对适配器的修改也写回此文件，因此该目录归 `desktop` 用户所有。
- 监听非本机地址时，未设置的密码与令牌在启动时自动生成，执行 `journalctl -u cymothoa | grep generated` 查看。

## 更新

下载并解压新版本的发布包，在解压出的目录中执行：

```sh
install -m 755 cymothoa /usr/local/bin/cymothoa
install -m 755 loaders/audit_register.so /usr/lib/cymothoa/loaders/audit_register.so
systemctl restart cymothoa
```
