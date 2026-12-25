# 入口槽位抽象与替换流程

Cymothoa 将宿主进程入口隔离在独立的 `loaders/<slot>/` 目录中，上层 `bridge`、`engine`、`onebot`、`webui` 与 `supervisor` 不依赖任何具体入口实现。

## 槽位契约

任意入口槽位只需满足以下五项契约：

1. **产物路径与导出约束**：按架构编译生成 `loaders/build/<arch>/<slot>.so`（`<arch>` 为 `x86_64` 或 `aarch64`），编译参数强制开启 `-Wall -Wextra -Werror -fvisibility=hidden`，仅导出该槽位所需的最小 ABI 符号（如 `audit_register` 仅导出 `la_version`、`la_objopen`、`la_symbind64`），glibc 依赖版本不超过 `2.36`。
2. **环境变量**：读取 `APP_IPC_SOCK` 指定的随机 Unix Socket 路径。
3. **引导握手**：连接 `APP_IPC_SOCK`，写入单字节 `'B'`（`0x42`），读取 4 字节小端长度前缀（上限 256 KiB）与 UTF-8 JS 工厂源码后立即关闭连接。
4. **内联执行**：在宿主主进程通过原生 `napi_run_script` 编译工厂函数并传入 `(realExports, sockPath)`，返回 `Proxy(realExports)`，不落地任何 `.js` 文件，不调用 CommonJS `require()` / `vm.Script` / `vm.compileFunction`。
5. **不改宿主**：只走动态链接器与 N-API 的公开入口，宿主内存与磁盘文件保持原样。

## 现有槽位

| 槽位名称 | 机制 | 状态 | 备注 |
| :--- | :--- | :--- | :--- |
| `audit_register` | `LD_AUDIT` 经 `la_symbind64` 接管宿主原生模块的注册调用，匹配的符号名见 `loader.c` | 默认启用 | 已完成编译与导出表核验 |
| `jvmti_attach` | `am attach-agent` 载入 JVMTI agent | `host.kind = "watch"` 时使用 | 手表宿主专用，契约见下节 |

## 手表宿主槽位

手表宿主（`host.kind = "watch"`）是 redroid 容器里原样运行的安卓手表版客户端，入口槽位 `jvmti_attach` 的契约与桌面槽位一一对应：

1. **产物路径与导出约束**：`cargo xtask watch` 按设备 32 位 zygote 的指令集生成 `loaders/build/watch/<abi>/jvmti_attach.so`（`<abi>` 为 `x86` 或 `armeabi-v7a`），freestanding 编译，只导出 `Agent_OnAttach`，不带任何 `DT_NEEDED`。翻译层设备（x86 redroid + libndk）上客户端虽为 arm，agent 仍取 `x86`，按 `ro.product.cpu.abilist32` 首项选择。
2. **挂载参数**：supervisor 把槽位组装进与设备共享的目录（共享根目录与槽位目录均为 `0711`、`.so` `0644`、socket `0666`；目录、`.so` 与 socket 各用一个独立随机名，看得到目录名也推不出 socket 名），以 `am attach-agent <pid> <so>=<sock>` 挂载，`=` 后为设备侧的 socket 路径。引擎的桥接 socket 路径经环境变量 `APP_BRIDGE_SOCK` 传入，不出现在进程命令行里。
3. **引导握手**：agent 经 `LocalSocket` 写入 `'B'`，读取 4 字节小端长度前缀（上限 256 KiB）与 `bridge.dex`，随即关闭连接。
4. **内存加载**：以应用自身 ClassLoader 为父加载器构造 `InMemoryDexClassLoader`，调用 `ipc.wire.Entry.start(sockPath)`；Java 桥随后连回同一 socket，说与 `bridge.js` 相同的 NDJSON `BridgeFrame` 协议。重复挂载时新一代接管会话，旧一代自行退出。
5. **不改宿主**：APK 与设备磁盘文件保持原样，dex 不落地，不使用 ART hook、类重定义、Frida 或 Xposed。

## 新增与切换槽位步骤

1. 在 `loaders/<new_slot>/loader.c` 实现新槽位，遵循上述 `'B'` 引导帧与 `napi_run_script` 契约。
2. 在 `xtask/src/loaders.rs` 的 `SLOTS` 表中注册 `<new_slot>` 及其最小导出 ABI 符号白名单。
3. 执行 `cargo xtask loaders`（交叉编译锁定 glibc 2.36；Linux 本机直编加 `--target native`，并用 `--arch` 指明本机架构），该命令自动完成编译、生成 `loaders/compile_commands.json` 并核验 ELF 目标架构、动态导出符号表与 glibc 上限。
4. 在 `config.toml` 中修改 `loader.slot = "<new_slot>"`，重启 `cymothoa supervisor`。
5. 核查优雅停机后 `/tmp/rt_*` 残留为 `0`。
