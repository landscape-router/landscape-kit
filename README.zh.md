# Landscape Kit

Landscape Kit 提供用于安装和运维 [Landscape](https://github.com/ThisSeanZhang/landscape) 实例的 `lkit` 终端控制台和命令行工具，覆盖首次部署、手工部署迁移、更新、版本切换、修复、备份、网络接管和服务生命周期管理。

本 workspace 还包含独立的 `lflare` 客户端，用于 Landscape Terrain L2 防失联通道。在路由器的常规 IP 路径不可用时，可以通过它建立应急管理连接。

## 快速开始

`lkit` 仅支持 Linux：Landscape 依赖 Linux 内核独有的 eBPF 能力，因此不支持 macOS、FreeBSD 或 Windows 等其他操作系统。Linux 发布统一使用 musl 全静态二进制，支持 `x86_64`、`aarch64`、`riscv64` 和 `loongarch64`，文件名为 `lkit-<arch>`，不带 libc 后缀。二进制可在 glibc 和 musl 主机运行；Landscape 服务及可选软件仍有各自的平台要求。安装器需要主机提供 `curl` 或 `wget`，并具备 `sudo` 权限：

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/landscape-router/landscape-kit/releases/latest/download/install.sh | sudo sh
```

也可以使用：

```sh
wget -qO- https://github.com/landscape-router/landscape-kit/releases/latest/download/install.sh | sudo sh
```

在终端启动交互式管理控制台：

```sh
sudo lkit
```

裸 `lkit` 命令进入 Ratatui 控制台。自动化场景应使用明确的子命令和 `--non-interactive`，例如：

```sh
sudo lkit --non-interactive check
sudo lkit --non-interactive self install
sudo lkit --non-interactive install --password-file /root/lkit-password
```

安装 Landscape 前必须先部署 daemon。控制台提供部署入口；CLI 用户先执行
`self install`。Flare 默认公开。使用 `self install --flare-psk-file PATH` 可从首次启动起要求共享密钥。管理员密码文件必须归 root 所有，权限为 `0400` 或 `0600`。

部署 daemon 后，指定 Landscape 仓库安装：

```sh
sudo lkit install --repository https://l1s3.whileaway.dev/landscape/
```

界面跟随系统 locale，支持英文和简体中文。可使用 `--lang en`、`--lang zh` 或 `LKIT_LANG` 覆盖语言选择。

安装器会根据 Release 的 `SHA256SUMS` 校验下载内容，并将 `lkit` 原子安装到 `/usr/local/bin/lkit`。支持的平台、升级行为和安全细节见 [`lkit` 发布与安装规范](docs/release/lkit.md)。

## 常用命令

完整参数、确认规则和失败恢复方式请查看对应的命令文档。

| 领域 | 命令 |
| --- | --- |
| 检查与安装 | [`check`](docs/check.md)、[`install`](docs/commands/install.md)、[`migrate`](docs/commands/migrate.md) |
| 账号管理 | [`auth reset-password`](docs/commands/auth.md) |
| 版本与修复 | [`update`](docs/commands/update.md)、[`switch`](docs/commands/switch.md)、[`repair`](docs/commands/repair.md)、[`reinit`](docs/commands/reinit.md) |
| 备份与状态 | [`backup`](docs/commands/backup.md)、[`restore`](docs/commands/restore.md)、[`reconcile`](docs/commands/reconcile.md) |
| 网络与主机设置 | [`network`](docs/commands/network.md)、[`set-mirror`](docs/commands/mirror.md)、[`software`](docs/commands/software.md) |
| 卸载与 lkit 服务 | [`uninstall`](docs/commands/uninstall.md)、[`self`](docs/commands/self.md) |

`lkit self install` 会通过 systemd、OpenRC 或 SysVinit 注册并启动 lkit daemon。`lkit self upgrade` 更新 lkit 二进制并重新加载已注册且运行的 daemon；`lkit self remove` 只注销该 daemon，不删除 lkit CLI 或 Landscape 数据。

## Terrain 防失联通道

Terrain 是主机与 Landscape 路由器之间的加密二层应急通道。`lkit` daemon 可以托管服务端，使用 `lkit flare setup` 查看设备指纹与发现设置。

`lflare` 会列出当前网卡发现的设备。选择目标并核对设备指纹后即可映射端口。公开模式允许监听网卡所在二层网络的设备访问白名单端口。在共享网络中请指定可信网卡或配置 PSK。SSH 和 Web 各自负责登录。

```sh
lflare discover --dev eth0 --json
lflare cli --target "$FINGERPRINT" --dev eth0 --forward 2222:22
```

Linux 客户端使用上述四种架构的 musl 全静态产物；Windows 客户端需要安装 Npcap。协议细节、配置方式和端到端场景见 [Terrain 文档](docs/flare/README.md)。

## Workspace

| Crate | 职责 |
| --- | --- |
| `lkit-cli` | `lkit` 二进制：控制台、命令、workflow 与 daemon |
| `landscape-flare` | `lflare` Terrain 防失联客户端 |
| `landscape-terrain-proto` | Terrain L2 协议与传输库 |
| `crates/lkit-hostnet` | 主机网络适配与回滚库 |
| `crates/lkit-publish` | `lkit-publish`，发布仓库的发布器 |
| `crates/lkit-repository` | CLI 与发布器共享的仓库协议类型 |
| `crates/lkit-test-fixture` | 测试使用的隔离 fixture 二进制，不是运行时依赖 |

## 构建与测试

安装了 `just` 后，运行 `just build` 即可用 Cargo 的 release 配置编译宿主平台的 `lkit` 和 `lflare`，默认输出到 `target/release/`。运行 `just` 可查看全部命令。

运行 `just push root@192.0.2.10` 可将已编译的 release 版 `lkit` 安装到测试机的 `/usr/local/bin/lkit`。SSH 用户需有该目录的写权限。

构建 Linux 分发二进制（默认按宿主架构选择 musl 目标，全静态链接）：

```sh
python3 -m pip install --user ziglang==0.16.0
cargo install --locked cargo-zigbuild --version 0.23.4
bash scripts/build-musl-static.sh
```

产物为 `dist/lkit-<arch>`、`dist/lflare-linux-<arch>` 及 `dist/SHA256SUMS`。
交叉编译目标见[发布指南](docs/release/lkit.md)。
仅用于开发的 `cargo build --locked --workspace` 仍使用宿主工具链。

本地聚焦检查时，对改动模块运行格式化、Clippy 和单元测试：

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test -p lkit-cli --features test-support --bin lkit <module-filter>
```

测试体系按层划分。Docker、systemd、QEMU、发布和 Terrain 场景都有专用环境及 CI workflow；在本地运行前请先阅读[测试指南](docs/testing/README.md)。

## 文档与贡献

- [文档索引](docs/README.md)
- [`lkit` 发布与安装](docs/release/lkit.md)
- [测试指南](docs/testing/README.md)
- [贡献指南](CONTRIBUTING.zh.md) · [English contributing guide](CONTRIBUTING.md)

Issue 不是必需的。提交代码变更时，请遵循贡献指南中的工作流和测试要求。
