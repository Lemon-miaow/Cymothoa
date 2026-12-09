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
| `audit_register` | `LD_AUDIT` 拦截 `napi_module_register` | 默认启用 | 已完成编译与导出表核验 |

## 新增与切换槽位步骤

1. 在 `loaders/<new_slot>/loader.c` 实现新槽位，遵循上述 `'B'` 引导帧与 `napi_run_script` 契约。
2. 在 `xtask/src/loaders.rs` 的 `SLOTS` 表中注册 `<new_slot>` 及其最小导出 ABI 符号白名单。
3. 执行 `cargo xtask loaders`（交叉编锁 glibc 2.36；Linux 本机直编可加 `--target native`），该命令自动完成编译、生成 `loaders/compile_commands.json` 并核验 ELF 动态导出符号表与 glibc 上限。
4. 在 `config.toml` 中修改 `loader.slot = "<new_slot>"`，重启 `cymothoa supervisor`。
5. 核查优雅停机后 `/tmp/rt_*` 残留为 `0`。
