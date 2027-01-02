# 测试体系

`landscape-kit` 按被验证的能力分层。完整业务生命周期不要求真实 systemd；真实
systemd 只承担协议与进程托管的薄集成验证。

| 层次 | 入口 | 环境 | 默认频率 | 主要覆盖 |
| --- | --- | --- | --- | --- |
| Rust 单元与 fixture E2E | `test-rust.yml`、`test-fixture-e2e.yml` | 隔离 runner | 相关 PR、`dev`/`main`、手动 | workflow、fake systemctl、健康检查、失败清理 |
| lkit 安装器 | `scripts/test-install-lkit.sh` | 普通用户、命令替身 | 提交前、正式 tag | 架构选择、校验、原子替换、参数透传 |
| RustFS 发布集成 | `scripts/test-publish-http-repository.sh` | Docker | 相关 PR、`dev`、`main`、手动 | S3 发布、manifest、stable pointer、失败原子性 |
| Docker 功能 E2E | `scripts/test-docker-lifecycle.sh` | 普通 Docker 容器、fake systemctl | 相关 PR、`dev`、`main`、手动 | S1-S4、S6-S10 安装、切换、备份、恢复、回滚、迁移、reconcile 和卸载 |
| Docker 换源 E2E | `scripts/test-docker-mirrors.sh` | Debian/Ubuntu/Fedora/Arch 官方镜像容器 | 仅 push `ci-mirror` | `set-mirror` 切换、备份、恢复与 CD 源兜底 |
| Docker 常用软件 E2E | `scripts/test-docker-software.sh` | Debian/Ubuntu/Fedora/Arch 官方镜像容器 | 相关 PR、`dev`、`main`、手动 | 官方源安装、仓库配置与服务启用契约；公共镜像映射仅离线验证 |
| Alpine apk/OpenRC | `test-qemu-alpine.yml` | Alpine 容器 + x86_64 KVM 虚拟机 | 相关 PR、主分支、手动；镜像模式仅 `ci-mirror` push 复用 | [官方源安装、镜像模式边界与 OpenRC](alpine.md) |
| flare 协议 E2E | `scripts/flare/e2e-*.sh` | 普通 Docker 容器、L2 bridge 网络、`NET_RAW`/`NET_ADMIN` | 相关 PR、`dev`、`main`、手动 | Terrain 隧道握手/传输/丢包/白名单/令牌/错误 psk/teardown/重放/重启、多客户端、限速与锁死、daemon 托管连接 |
| systemd-nspawn 兼容性 smoke | `scripts/test-nspawn-systemd.sh` | root、真实 systemd PID 1 | 低频、手动或 systemd 契约变化时 | unit 注册启停、MainPID、daemon 原生操作、前端断连与崩溃恢复 |
| QEMU 网络接管 | `scripts/test-qemu-network-takeover.sh` | GitHub-hosted x86_64 KVM、单或双 virtio 网卡 | 相关 PR、`dev`/`main`、定时、手动 | 真实宿主网络服务、br_lan SSH 确认、未确认重启回滚 |
| QEMU SysVinit | `scripts/test-qemu-sysvinit.sh` | Debian trixie、真实 SysVinit PID 1、x86_64 KVM | 相关 PR、主分支、定时、手动 | daemon 注册启停、崩溃拉起、启用/禁用后重启、自移除 |
| 真实 ifupdown 兼容 | `cargo test -p lkit-hostnet --test ifupdown_real` | Debian ifupdown 容器 | 相关 PR、`dev`/`main`、手动 | ifup/ifquery 脚本生成、备份恢复、命令失败回滚 |

## Actions 运行时

workflow 使用原生 Node.js 24 的 Actions：`actions/checkout@v7`、
`actions/upload-artifact@v7`、`actions/download-artifact@v8`、`actions/cache@v6`
（含 `restore`）及 `Swatinem/rust-cache@v2`。GitHub-hosted runner 提供所需运行时，
无需设置强制切换 Node.js 版本的兼容环境变量。产物维持默认 ZIP 归档格式，
下载沿用摘要校验，校验失败会阻断任务。

Ubuntu x86_64 的虚拟机与 musl 任务通过 [宿主依赖安装脚本](../../scripts/ci/install-runner-tools.sh)
准备工具。无图形界面的虚拟机只安装所需组件，原生 musl 测试无需 QEMU。宿主先用 runner 的
仓库刷新索引并下载软件包，分别限时 45 秒和 90 秒。失败或持续慢速时用临时配置从 Ubuntu
官方仓库再取一次，沿用发行版签名验证。安装阶段只用本地下载，不中断解包，不重试测试。

## 工作流与入口脚本

下表的 workflow 位于 `.github/workflows/`，脚本和构建器目录相对于 `scripts/`。

| 域 | workflow | 入口脚本 | 构建器目录 | 说明 |
| --- | --- | --- | --- | --- |
| rust | `test-rust.yml` | （无，直接 cargo） | （无） | 格式、包级单测、CLI 隔离清单、i18n、Flare 客户端单测和快照 |
| fixture-e2e | `test-fixture-e2e.yml` | （无，直接 cargo） | （无） | Rust fixture E2E 套件，需 `LKIT_E2E=1` |
| docker-lifecycle | `test-docker-lifecycle.yml` | `test-docker-lifecycle.sh` | `docker/lifecycle/` | compose 双容器（rustfs + e2e）功能 E2E |
| docker-software | `test-docker-software.yml` | `test-docker-software.sh` | `docker/software/` | 多发行版常用软件安装 E2E |
| docker-mirrors | `test-docker-mirrors.yml` | `test-docker-mirrors.sh` | `docker/mirrors/` | 多发行版换源 E2E |
| flare | `test-flare.yml` | `flare/e2e-*.sh` | `flare/` | L2 bridge 双容器 Terrain 隧道 E2E |
| flare-rescue-vm | `test-flare-rescue-vm.yml` | `test-qemu-network-takeover.sh` | `qemu/network/` | 真实 Landscape 的救援回滚、停机时 SSH 映射及 SIGKILL 后经 Flare 回滚并重启 |
| musl | `test-musl.yml` | `test-musl.sh` | （无） | 四个目标的架构敏感测试 |
| hostnet-ifupdown | `test-hostnet-ifupdown.yml` | （无，直接 cargo） | （无） | 编辑与回滚流程、真实 ifupdown 兼容性 |
| qemu-alpine | `test-qemu-alpine.yml` | `test-qemu-alpine.sh`、`docker/alpine/run-tests.sh` | `qemu/alpine/` | Alpine apk 容器、真实 bpffs/OpenRC/Docker VM |
| qemu-network-takeover | `test-qemu-network-takeover.yml` | `test-qemu-network-takeover.sh` | `qemu/network/` | 整机接管、回滚、旧版升级、重部署和迁移 |
| qemu-network-restore | `test-qemu-network-restore.yml` | `test-qemu-network-takeover.sh` | `qemu/network/restore-journey.sh` | 离线备份恢复、回滚与重启 |
| qemu-compatibility | `test-qemu-compatibility.yml` | `test-qemu-network-takeover.sh` | `qemu/network/compat-*.sh` | 正式版本兼容性矩阵 |
| qemu-custom | `test-qemu-custom.yml` | `test-qemu-network-takeover.sh` | `qemu/network/custom.sh` | 自定义部署，可手动指定分组 |
| qemu-sysvinit | `test-qemu-sysvinit.yml` | `test-qemu-sysvinit.sh` | `qemu/sysvinit/` | Debian SysVinit daemon 生命周期与真实重启 |
| nspawn-systemd | `test-nspawn-systemd.yml` | `test-nspawn-systemd.sh` | （无） | 真实 systemd PID 1 smoke |
| publish-http-repository | `test-publish-http-repository.yml` | `test-publish-http-repository.sh` | （无） | RustFS 发布集成 |

`scripts/lib/` 是共享库（如 `rustfs-test.sh`，供 `docker/lifecycle` 的 `run-service.sh` 使用）；
`scripts/install-lkit.sh` 与 `scripts/test-install-lkit.sh` 属于 install 域，由 `release-lkit.yml`
在正式 tag 时校验并随产物发布。

fixture 会启动真实进程，只能在 CI 或隔离容器中显式设置 `LKIT_E2E=1` 执行。
本地单测按 `cargo test -p lkit-cli --features test-support --bin lkit <模块路径>` 限定范围。
发布预演和正式 tag 由 `release-lkit.yml` 并行运行 Rust 验证与全部 fixture 分组，
通过后再打包。普通 CI 的选测范围不影响发布门槛。

## CI 调度与验证范围

[CI](../../.github/workflows/ci.yml) 统一处理 PR、`main` 和 `dev`。`ci-custom-deployment-e2e` 每次推送固定运行[自定义部署三组验收](qemu-network-takeover.md#自定义部署专用分支)，全部成功才能通过 `CI Result`。其他开发分支推送不另开一轮系统验收。每天 UTC 20:17 运行常规回归，周三和手动执行 `CI` 时还会运行完整的正式版本兼容性矩阵。独立手动、发布、私有 Windows 镜像、
nspawn 和 `ci-mirror` 入口保留各自权限和触发边界。普通 CI 的完整矩阵不授权公共换源流量。

[选测规则](../../scripts/ci/plan.py) 合并所有命中文件的影响范围。按 Cargo 包边界和
业务依赖选择 Rust、fixture 分组、Docker、Flare、musl 与虚拟机任务。常规文档只做轻量检查，hostnet 契约文档也触发对应的兼容测试。
问题模板、Git 忽略规则和 CI 策略单测由计划阶段检查。翻译键和语言资源执行 CLI 单测、
国际化检查和控制台 fixture。[JNY-51](scenarios/functional/compat-51.md) 在英文终端中匹配仓库菜单、更新确认和取消提示。
修改 `lkit-cli/` 下的 `locales/en/update.en.toml`、`locales/en/interactive.en.toml`、对应的 `src/keys/` 文件或
`src/i18n.rs` 时也运行该场景。单独修改已审核且整模块列入单测清单的测试文件或控制台预期快照时，
只运行 CLI 的 Rust 检查。测试文件与生产文件一起修改时保留生产文件要求的全部验证。
未知路径、无法确认的差异及全局构建输入变动按完整矩阵处理。删除和重命名
同时考虑旧路径。`CI Result` 汇总选中的必测任务，跳过、取消或失败都不能通过。
QEMU 网络接管独立报告观察结果，不延迟该汇总。只有整个 CI 成功，含观察任务，
才可作为下一轮选测的依据。

PR 首次按整个合并差异选测。基线取自实际检出的合并提交的第一父提交，第二父提交
必须是本次 PR 的源提交。父提交无法核实时运行完整矩阵，不生成可供后续增量选测的记录。

同仓库连续提交以同一 PR、相同实际目标提交上最近成功的源提交为基线。
上一轮失败、取消或尚未结束时，选测包含上次成功以来尚存的全部改动。源提交必须是上次推送的祖先，
上次推送也必须是本次的祖先。事件中的目标分支 SHA 可能滞后，两次检出的实际基线必须一致。
实际基线改变、记录缺失、改写历史或无法核实，均回到整个 PR。首次运行、重新运行和跨仓库 PR 不复用。
Actions 摘要记录比较范围和回退原因。验证记录保留两天。主分支推送从该分支上次通过 CI 的祖先提交计算差异，
覆盖被替换的排队任务。没有可靠祖先时执行完整矩阵。

在仓库根目录运行 `python3 scripts/ci/plan.py --base <旧提交> --head <新提交>` 可以离线查看
两棵 Git 树之间的主分支选测计划。加 `--pull-request` 查看 PR 模式，首轮可以用合并基点作为旧提交。选择证据写入 Actions 摘要。
fixture 构建会校验所有已编译的用例，只执行选中的分组。
发布与手动完整验收不使用增量跳过。Rust 工作流选中 CLI 时，使用 `--features test-support`
按[隔离清单](reliability.md)一次性运行 `lkit` 二进制的定向单元测试，覆盖 Linux 的
HTTP/SSE 接口、状态客户端与[多终端交互](scenarios/functional/daemon.md#dae-27)。
[fixture 选测脚本](../../scripts/ci/run-test-selection.py)按编译后的完整用例名将普通测试和需要 root 的测试分开。
普通分组不执行 root 用例。独立任务复用同一批二进制，在只启用回环网卡的网络命名空间中以 root 运行，
并保存所选用例清单和失败诊断。root 任务使用独立的临时目录，测试步骤结束或超时后收集残留的 fixture 诊断。清单中的名称失效、执行时未设置 `LKIT_E2E=1` 或权限不足都会使检查失败。

| 选中的 fixture 分组 | root 隔离任务 |
| --- | --- |
| `console` 或 `network` | [daemon 就绪诊断和终端重连](scenarios/functional/console.md#ui-14)、网络接管提示页、[双终端接管](scenarios/functional/daemon.md#dae-28)、[语言与代理](scenarios/functional/daemon.md#dae-29)、[Flare](scenarios/functional/daemon.md#dae-30)、[版本来源与核验策略](scenarios/functional/daemon.md#dae-31)、[自定义前端](scenarios/functional/frontend.md#fe-14)、[备份](scenarios/functional/daemon.md#dae-32)和[试跑](scenarios/functional/daemon.md#dae-33) |
| `install` | 配置损坏、显式仓库覆盖和[受管服务定义变更](scenarios/functional/reconcile-and-transactions.md#rec-02)下的 `reconcile` |
| `self` | 真实启动 daemon 的安装、重复安装失败恢复、Flare 初始配置、socket 就绪检查和在线升级 |
| `restore` | [等待恢复确认时取消保护备份删除请求](scenarios/functional/backup-and-restore.md#bkp-12) |
| `daemon` 或全量回归 | 以上所有场景 |

多个分组同时命中时，每个用例只运行一次。

选中的任务按触发时机分配长场景。PR 即使选中整个矩阵也采用下表的 PR 范围。
合到 `main` 或 `dev` 后仍按影响范围选测。每日和手动完整 CI 覆盖常规网络接管的长场景。

| 场景 | 相关 PR | 相关主分支推送、完整验收 |
| --- | --- | --- |
| [Flare](../flare/testing.md#传输完整性) | 当前两端在 2% 丢包下发送后半关闭，保留 v5 互通、并发、断连重连 | 当前与 v5 两条链路分别验证 10% 丢包，另测 20 MiB 限速传输与两种 50 秒保活 |
| [网络接管](qemu-network-takeover.md) | `takeover` 或 `recovery`，恢复场景保留主动回滚、重启和断电 | `full` 验证自然到期，推送和手动任务用 20 秒，定时任务用默认 600 秒 |

Flare 的 8 个 Linux 场景在 PR 上按耗时分为 4 组。Containerlab 需要的静态程序与原生程序
并行构建，两者就绪后单独运行该场景。其余各组只等原生构建，组内顺序运行，复用可执行文件
和 Docker 镜像层。单个场景失败时继续执行同组其余
场景，整组判为失败。完整验收按场景独立调度，手动执行可指定单个场景。

四个网络工作流复用 [KVM 执行入口](../../.github/workflows/run-qemu-network.yml)，同一轮共享生产程序。Debian 任务共享基础镜像，Ubuntu 任务分版本构建。普通推送和手动全量 CI 将双网卡验收分为接管升级、正常恢复、主动及超时回滚、重启及断电恢复、临近截止确认五项。PR 的 `recovery` 只在回滚组跳过自然到期。定时完整验收保留连续执行和默认 600 秒超时。手动触发 CI 可选 `include_custom`，同时运行自定义部署三组。修改共享 KVM 工作流，或 PR、推送无法确定变更范围时，选中所有四个领域。

修改自定义部署工作流、`custom.sh`、`custom_guest.py`、其导入的 `compat_15.py` 或
[离线首装版本](../../scripts/qemu/network/offline-source.json) 时，`custom` 三组均为必测项。
同一差异中即使包含 `Cargo.lock`、`Cargo.toml` 或未知路径，完整矩阵也保留选中的 `custom`。

当 `network` 仅运行 Ubuntu 独立场景，且未选中 `compatibility`、`custom` 或 `rescue` 时，
CI 跳过 Debian 基础镜像构建，`CI Result` 只要求共享的 `production` 构建和其他已选必测任务成功。
任一 Debian 独立场景、接管或恢复流程、上述三个套件及完整网络矩阵都要求 `network-base` 成功。

[独立场景](qemu-network-takeover.md)按 `host_groups` 并行调度。修改卸载或迁移逻辑分别选中 `redeploy` 或 `migrate`。仅修改独立脚本时选中对应场景。Flare 异常退出救援复用 `initial_timeout.py` 和 `compat_15.py` 的宿主网络检查，修改任一文件时也选中 `rescue`。接管相关改动覆盖首次安装自然超时、单网卡、Ubuntu 24.04 和 26.04，恢复与完整回归还覆盖重部署和迁移。首次安装自然超时在 PR、推送和手动运行中等待 20 秒，定时验收等待 600 秒。

网络恢复与版本兼容性矩阵同时入选时，兼容性批次最多并发 12 项，减少网络恢复任务的排队时间。
独立兼容性验收、正式发布和定时连续验收仍可并发 18 项。并发上限只影响调度，所有选中的批次都必须完成。

普通的纯界面、独立发布器或 hostnet 改动无需运行网络虚拟机。hostnet 包的验证包含库单测、
`ifupdown_flow` 流程和 Debian 的 `ifupdown_real`。涉及共享事务和恢复状态时扩大回归范围。
仅改动 [fixture 发布包生成器](fixture.md#release-生成器) 时，运行 fixture 工具的 Rust 检查和
两个原生架构的 Docker 生命周期测试。安装 fixture 分组通过自己的代码构造仓库，不调用该生成器。

## CI 构建缓存

依赖缓存与测试通过记录分开处理。按工具链、平台、编译参数与依赖区分缓存。
生产构建与 `test-support` 测试构建分离，同一轮的测试程序经 artifact 分发；
缺少缓存仍须从当前源码构建。PR 读取默认分支构建缓存，不向默认分支写入。

- Rust 工作区构建、库测试和 CLI 国际化测试使用默认功能。工作区由
  `lkit-test-fixture` 生成 `lkit-test-init` 和 `lkit-test-systemctl`。
  CLI 隔离单测启用 `test-support`，系统 fixture 在单独的运行机上仅针对 CLI 包构建，
  因此同名的 CLI 辅助程序与独立 fixture 工具不会覆盖彼此。
- Rust 按工作区、CLI 测试、Flare、发布器和生产构建区分依赖缓存。Rust 测试、fixture 与发布前
  源码校验共用 [`ci` 构建配置](../../Cargo.toml)。它保留调试断言和溢出检查，关闭调试信息和
  增量编译。压缩与校验依赖 `miniz_oxide`、`crc32fast`、`sha2` 及协议测试的
  `scrypt`、`salsa20` 单独启用优化。四个 musl 目标保留相同的协议测试和派生参数，
  互相独立的协议用例使用测试框架的并发度。CLI 测试仍按模块串行执行。
  CLI 每轮只构建一次测试程序，按清单用完整名称运行。日常开发和正式发布使用各自的配置。
- 系统虚拟机使用当次构建的原生 `lkit`、`lflare`。默认分支和手动触发的分支运行会保存
  VM 的 Cargo 依赖缓存，每轮仍编译当前工作区。Debian 网络接管与 Flare 救援从本轮同一份
  [Debian 基础系统](qemu-network-takeover.md)各自创建磁盘。系统包准备和程序构建并行，
  SysVinit 使用独立的包集合。Alpine 使用 `dist` 配置和独立的 musl 编译依赖缓存。
  四个 musl 目标共享宿主工具和依赖下载。默认分支和手动分支由 x86_64 功能测试写入这份共享缓存。
  musl 功能测试使用 `ci` 配置，按目标三元组和构建配置分别缓存 Cargo 编译依赖和宿主工具，
  仅默认分支写入。精确命中时不再下载共享缓存。每次运行仍编译当前工作区并执行各架构的测试。
  宿主工具的缓存键独立于任务编排。冷构建仅对 `cargo-zigbuild` 自身关闭优化，保持交叉编译参数不变。
- Flare 的 v5 互通参照按固定提交、平台、工具链和 Cargo 构建配置复用，场景调度与测试脚本不影响该缓存。
  Containerlab 的 musl 依赖缓存与原生程序分开，当前提交的程序仍由 Cargo 校验。
- Docker 的 BuildKit 缓存按用途和原生架构分开。默认分支导出包含中间层的 `mode=max` 缓存。
  其他分支手动触发时使用 `mode=min`，仅导出最终镜像所需的层，PR 和标签不写入。每轮都执行容器测试。
  生命周期镜像用一次 Cargo 调用共同构建
  发布器和 fixture 辅助程序，统一公共依赖的功能集合，再复制 CLI 源码。只改 CLI 时，
  跨运行复用前一层依赖 `mode=max` 导出的中间层。两步都使用 `ci` 配置，在同一构建器上共享
  Cargo 的第三方编译依赖。每次执行编译步骤前清理挂载目录中的工作区产物。
  [缓存挂载](https://docs.docker.com/reference/dockerfile/#run---mounttypecache)仅保存在构建器本地，
  GitHub Actions 跨运行复用的是镜像层。软件镜像只向运行阶段复制生产程序。
- 分发前只剥离 webserver 替身的符号，减小每次下载、校验、备份和恢复的文件体积。
  每个 fixture 进程只压缩和计算一次该程序的摘要，各场景持有独立的可变文件。
  保护备份仍使用正常的压缩级别，下载、解包和恢复仍校验实际内容。

## 核心功能测试

Docker 功能 E2E 使用 `test-support` 构建，并显式配置：

```json
{
  "preflight": "skip",
  "execution": "inline"
}
```

首次安装使用 systemd 模式，后续命令保持已提交的 systemd 模式，并通过现有 fake
systemctl 启动真实安装后的 fixture 进程；跳过的是宿主内核、BPF、依赖
和 PID 1 能力审计。Docker 因而无需
`privileged`、cgroup 委托、`/boot` 挂载或 systemd PID 1。

首次安装、版本切换、备份/恢复、修复和回滚是否正确，以 Rust fixture E2E 与 Docker 功能 E2E
执行的真实 CLI、文件系统变更、进程启停和健康检查为主要证据。fake systemctl 在这一层
是隔离外部 service manager 的测试替身，不会把下载、校验、事务、初始化或进程验证
降级为模拟结果。

生产构建不包含 `--test-runtime`，PID 1、`/run/systemd/system`、systemctl 可执行性和
manager 可达性要求没有放宽。

## systemd 兼容性 Smoke

nspawn 层配置 `preflight: skip` 和 `execution: daemon`，只验证真实 systemd
行为。完整宿主预检由 glibc Linux VM 或实际受支持主机的验收负责，不与业务状态机矩阵
重复绑定。

nspawn 不是上述功能矩阵的严格 systemd 重跑，也不是常规 PR 或发布门禁。它只抽样验证
无法由 fake systemctl 证明的 systemd 兼容性契约，例如 unit 能被真实 manager 接受、
MainPID 语义、前端断开后的原生操作完成及 daemon 崩溃恢复。该 smoke test 适合低频手动运行，
或在 unit、daemon 执行协议、systemctl 协议适配发生变化时运行；不要求每个业务场景都在
真实 systemd 下重复执行，避免把宿主环境波动和 rootfs 启动成本变成发布阻塞条件。

QEMU 层分别验证 Debian 和 Ubuntu 的 systemd 网络接管、Alpine/OpenRC 运行环境与 Debian/SysVinit
daemon 生命周期，范围见 [服务管理后端验收矩阵](qemu-service-managers.md)。三个入口要求
`/dev/kvm`，不使用 TCG fallback。Alpine 和 SysVinit 的 daemon 验收不替代完整网络接管；
Debian 使用 SysVinit 也不代表 Devuan 等其他发行版已经验收。

### 正式版本升级与恢复

[兼容性工作流](../../.github/workflows/test-qemu-compatibility.yml) 的手动参数
`compatibility` 默认为 `all`。选择 `14` 至 `31` 或 `34` 至 `51` 中的编号可单独运行
[对应的 JNY 场景](scenarios/README.md#第三部分正式-landscape-用户流程验收)，选择 `all` 并行执行
三十六项独立的 Debian/systemd 虚拟机验收，单个场景失败不会取消其他场景。
JNY-32 和 JNY-33 分别由 `redeploy` 和 `migrate` 独立调度。
选择 `after-restore` 可在同一轮构建后并行运行 JNY-40 至 JNY-45，各场景使用独立的虚拟机磁盘。
选择 `lifecycle` 可并行运行 JNY-46 至 JNY-51。

```sh
gh workflow run test-qemu-compatibility.yml --ref "$(git branch --show-current)" -f compatibility=all
gh workflow run test-qemu-compatibility.yml --ref "$(git branch --show-current)" -f compatibility=after-restore
gh workflow run test-qemu-compatibility.yml --ref "$(git branch --show-current)" -f compatibility=lifecycle
```

JNY-14 至 JNY-16、JNY-20、JNY-21、JNY-25、JNY-26 和 JNY-28 先用正式 lkit v0.6.2
在系统盘安装 Landscape，再原子替换为该分支编译的 lkit 并执行 `self install`，验证接管已有安装。
JNY-26 保留旧网络服务状态，直接检查重新初始化的前置条件。JNY-29 验证旧版拒绝
`v0.7.1-rc4` 后安装保持原样，单独安装公开的 rc2，再由 rc2 执行 `self upgrade` 到 rc4。
未发布的候选 lkit 始终由测试显式部署。
JNY-17 至 JNY-19 和 JNY-22 至 JNY-24 使用独立安装盘，验证连续升级、保护备份恢复、
断电、下载断网、空间不足以及 LAN 客户端获租和主动续租。
JNY-27 验证 0.29.2 的迁移，JNY-28 验证从 0.28.3 恢复到 0.25.0。
JNY-30 验证 LAN 地址改错后的超时恢复，JNY-31 在另一台虚拟机上验证网卡不匹配时拒绝接管。
JNY-34 至 JNY-36 分别验证空机恢复时断电、主动回滚和启动失败。
JNY-37 使用真实 lkit v0.6.2 产生的备份验证空机导入资格，JNY-38 只使用 WAN 网卡，
JNY-39 在 0.29.2 上跨三台虚拟机验证恢复后的配置修改和再次备份。
JNY-40 保留启动失败回滚后的网络现场，不重启直接重试。JNY-41 至 JNY-45 分别验证空机恢复
并确认网络后的版本升级、重新初始化、服务修复、卸载重装及再次还原历史备份。
JNY-46 和 JNY-47 在官方 0.29.2 上分别执行全新安装和重新初始化。JNY-48 验证用升级保护备份回到
0.28.3，JNY-49 验证 0.29.2 原地恢复，JNY-51 验证交互式 `update` 取消后重试。
JNY-50 先验证官方 0.29.2 拒绝不支持的密码重置操作，再验证开发版的实际改密与重启。
该作业优先排入矩阵，独立构建固定的 [Landscape 源码](https://github.com/ThisSeanZhang/landscape/commit/62760d36d23e219d5eb4f7b358e8db86ad29760b)，
其余作业无需等待该构建。

PR 和主分支按[选测规则](../../scripts/ci/plan.py)合并相关编号。修改自升级、重新初始化、
版本切换、下载、备份或恢复时，运行对应的兼容性场景。单个场景文件变动也会选中直接复用
该文件的场景。公共入口和完整回归选择全部编号。选中的兼容性任务纳入 `CI Result`，
与其他虚拟机共用本次 CI 的生产程序和 Debian 系统镜像。独立手动 `all` 和发布前验收也分别
只构建一次这两项产物。兼容性运行不计入常规网络接管的连续成功次数。

QEMU 网络接管 check 初期保持 observational。独立工作流最近 20 次常规已完成运行全部成功后，workflow
会报告达到提升条件，再由仓库管理员将其加入 branch protection required checks。

## 文档

- [产品测试场景总目录](scenarios/README.md)
- [Fake Landscape fixture](fixture.md)
- [Docker 功能 E2E](docker-lifecycle.md)
- [Docker 常用软件安装 E2E](docker-software.md)
- [flare 协议 E2E](../flare/testing.md)
- [systemd-nspawn 兼容性 smoke](nspawn-systemd.md)
- [QEMU/KVM 网络接管](qemu-network-takeover.md)
- [QEMU 服务管理后端验收](qemu-service-managers.md)
- [发布、安装与成功切换](scenarios/lifecycle.md)
- [失败切换与自动回滚](scenarios/rollback.md)
- [扩展 E2E 场景](scenarios/extended.md)

当前 `.lkb` 是 minimal 配置级备份，不包含 `landscape_db.sqlite`。公开的 `lkit backup`
和 `lkit restore` 只覆盖已有安装内的配置级恢复；数据库级备份恢复和空目录灾难重建仍
属于后续阶段。卸载（`lkit uninstall`）已有独立的场景文档
[uninstall.md](scenarios/functional/uninstall.md)，其卸载前保护 `.lkb` 同样不包含
SQLite 数据文件。
