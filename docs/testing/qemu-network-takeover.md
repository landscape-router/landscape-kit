# QEMU/KVM 网络接管测试

`scripts/test-qemu-network-takeover.sh` 在硬件虚拟化的 x86_64 Linux 主机上构建一个
Debian systemd 根文件系统，无参数连续模式运行三台从同一基线派生的干净虚拟机。基线虚拟机包含真实
NetworkManager、firewalld、systemd-resolved、OpenSSH 与两个 virtio 网卡；Landscape
由生产 `lkit` 从正式 provider 下载，不使用 fake systemctl 或 fake `ip`。
每台 guest 的 `<scenario>-environment.log` 保存发行版、内核、PID 1 可执行文件、lkit 版本
及 `api.github.com` 解析结果，并断言 PID 1 为 systemd、lkit 检测到 systemd 后端，且
`api.github.com` 不返回回环或未指定地址；宿主机解析器状态与挂载模式记录在
`host-resolver.log`。

统一 CI 在原生程序编译期间用 [mmdebstrap 准备基础系统](../../scripts/qemu/network/build-rootfs.sh)。
Debian 网络接管和 Flare 救援读取本次运行的基础包，分别解压到空目录。基础包中不包含
候选程序、SSH 主机密钥、测试账户配置和 GitHub 凭据。每个运行机在解包后生成密钥，
注入本次测试配置并建立独立磁盘。独立工作流也在本轮共享 Debian 基础系统。Ubuntu 两组各自从对应版本的官方软件源
[构建根文件系统](../../scripts/qemu/network/build-ubuntu-rootfs.sh)，使用 Netplan 与 systemd-networkd。

第一台虚拟机完成网络接管后从 `192.168.10.1` 建立 SSH，随后在未确认时重启。测试等待
boot rollback 恢复 WAN SSH 和三个宿主服务，并断言事务为 `rolled_back`、未提交的安装状态
和整个 `data/` 已删除。故障注入期间移走 WAN 配置，要求本次启动的 daemon 至少两次
尝试激活同一个 WAN UUID，失败期间检查回滚事务与待提交状态。重新放回配置时关闭
自动连接，验证由恢复程序激活该连接。

第二台虚拟机从 WAN SSH 发起安装。进入待确认阶段后，[来宾脚本](../../scripts/qemu/network/socket_guest.py)
通过 LAN SSH 记录 daemon 实例、安装任务、事务 ID 和截止时间，再用 pidfd 终止受监管的 daemon 子进程。
新的 LAN SSH 会话验证同一监管进程拉起了新实例，原任务、事务和截止时间均未改变，确认和回滚仍可用。
随后运行 `lkit network confirm --transaction <ID>`，核对原安装和唯一确认操作的独立成功回执、
已提交事务、安装状态及恢复 unit 清理结果。确认前保留 WAN 地址，确认后按事务中的 Static 或 DHCP 计划验证 WAN IPv4 配置。

第二台虚拟机执行正式业务备份与离线恢复。按 ID 恢复并确认，删除目录内原备份后，
使用外部文件逐一验证主动回滚、自然超时、未确认整机重启及强杀 QEMU 后冷启动的恢复结果。
每次恢复和主动回滚都在来宾内记录 CLI 退出码。LAN 断开时可重连等待同一命令的回执，
不重复提交。非零或损坏的回执立即失败。默认窗口内核对成功回执、事务与操作记录及独立 LAN 验证。
等待回滚时只重试仍在进行的阶段和 SSH 连接中断，事务身份、截止时间或终态错误直接报告。
超时用例核对待确认事务的截止时间和原始回执，并等待自然回滚。手动和推送触发的
CI 使用 `LKIT_QEMU_TIMEOUT_SECS=20`，在超时场景的来宾中通过临时 systemd 配置
为 `lkit.service` 设置 [20 秒确认窗口](../network/takeover.md#确认窗口)。
到期回滚后清除覆盖。连续执行时，后续重启与断电场景还会验证默认窗口。分组执行时，这些场景使用独立虚拟机。定时任务及未设置该变量的脚本保留
600 秒默认值。主机脚本仅接受 20 或 600，不修改来宾时钟和事务截止时间。
已有安装恢复的 20 秒窗口内，核对待确认事务和回执后，从 LAN 直接查询备份中的 DNS 记录，
在 6 秒内验证答案从 `198.51.100.99` 恢复为 `198.51.100.41`。600 秒窗口内核对 WAN 断开状态，
并从 LAN 验证登录、前端、配置导出、DNS 与 DHCP 配置及两条 DNS 记录。来宾独立记录进入
`rolling_back` 的时间，须在原截止时间至其后 30 秒之间。已有安装回滚后仍从独立 LAN
客户端检查登录、前端、DNS 与导出的 DHCP／网络配置。空机部署回滚后核对原 WAN 和宿主服务。
启动恢复时复用原两块磁盘，guest CPU 运行前通过 QMP 保持 WAN 断开。最终再次确认恢复并
重启，随后移除 daemon 再重启，确认已提交业务仍可自动启动。

第三台虚拟机由真实公开的 `v0.7.1-rc2` 安装，停服迁至独立安装盘后通过 `self upgrade` 到公开的
`v0.7.1-rc4`；未发布候选以明确区分的原子替换步骤部署。候选修复旧服务定义时保持运行状态，
再验证整机重启及业务配置。固定版本、详细断言与剩余边界见
[真实安装与恢复场景 JNY-01 至 JNY-05](scenarios/functional/real-install-recovery.md)。

测试要求 `/dev/kvm` 可读写并明确拒绝 TCG fallback。本地执行：

```sh
cargo build --locked --release -p lkit-cli --bin lkit
sudo env LKIT_QEMU_PREBUILT="$PWD/target/release/lkit" \
  scripts/test-qemu-network-takeover.sh
```

[CI 选测](README.md#ci-调度与验证范围)对所有变更取覆盖最广的模式，复用当次生产构建。

| 模式 | 执行范围 | 典型输入 |
| --- | --- | --- |
| `host` | 仅运行选中的独立场景 | 迁移、卸载、单个场景脚本 |
| `takeover` | 基线接管、未确认重启回滚、LAN 确认、WAN 验证及 NET-17 至 NET-19 | 安装、预检、解析器 |
| `recovery` | 完整流程中除 restore 自然到期之外的所有场景，保留主动回滚、重启、断电和升级 | 发布下载、服务管理、自升级 |
| `full` | 全部基线和独立场景，等待配置的确认窗口自然到期 | 恢复、事务、网络核心、测试基础设施及完整回归 |

`--takeover-only` 和 `--skip-restore-timeout` 分别对应 takeover 和 recovery 的基线流程。PR 选中 `full` 时运行
`recovery`。常规推送和手动完整验收在五个基线任务之外并行调度六个独立任务。每组从干净磁盘启动，
[恢复工作流](../../.github/workflows/test-qemu-network-restore.yml) 的 `all` 包含四个常规恢复分组。

| 任务 | 覆盖范围 |
| --- | --- |
| `takeover-upgrade` | 首次安装未确认重启回滚、旧版安装迁移和升级 |
| `restore-normal` | 离线按 ID 恢复、删除本地备份、通过 socket 部署和恢复外部备份 |
| `restore-rollback` | 主动回滚和自然到期。选中 `recovery` 时使用 `restore-explicit`，仅做主动回滚 |
| `restore-timing-5` | 剩约 5 秒时确认，完整稳定性观察跨过期限后仍须成功提交 |
| `restore-recovery` | 重启与断电回滚、再次备份、外部文件恢复确认、重启和移除 daemon 后重启 |
| `initial-timeout` | [首次接管失联与自然超时](scenarios/functional/initial-timeout.md)，同次启动恢复后重装 |
| `ubuntu-2404`、`ubuntu-2604` | [Ubuntu 整机接管](scenarios/functional/ubuntu-networkd.md)，确认及未确认两条重启路径 |
| `wan-only` | [单网卡](scenarios/functional/wan-only.md) 通过 WAN SSH 确认，重启后检查 HTTPS 登录 |
| `redeploy` | [卸载保留数据](scenarios/functional/redeploy.md)，保护备份与换目录恢复 |
| `migrate` | [手工部署迁移](scenarios/functional/migrate-real.md)，安装盘只读、旧服务恢复及重试 |

[三个恢复分组](../../scripts/qemu/network/restore-journey.sh)各自完成安装确认、业务数据创建和真实备份。
计划任务的 `full` 与无参数脚本使用 `combined` 连续流程，在同一台恢复虚拟机依次执行三组，
复用前一步提交的状态。定时任务等待 600 秒自然到期。

手动选择 `probe=true` 时只运行[整机接管与独立恢复实验](scenarios/functional/host-probe.md)。
该选项优先于 `compatibility`。实验不纳入常规验收的连续成功次数。

独立运行常规网络验收时，同时调度 `custom-bootstrap`。
[网络接管工作流](../../.github/workflows/test-qemu-network-takeover.yml) 的手动选项
`compatibility` 默认为 `standard`，指定版本批次或 `all` 时只转发到[正式版本兼容性工作流](README.md#正式版本升级与恢复)。
每个场景使用独立的虚拟机和磁盘，保留对应的断言与诊断文件。
工作流只授予 `contents: read` 与 `actions: read`。网络接管单独报告观察结果。
独立工作流通过只读 API 从最近 100 次已完成的运行中选取最近 20 次常规网络验收，
按影响范围选测的 CI、手动选择的正式版本兼容性场景和确认时机实验不计入该窗口。
连续 20 次成功后才由管理员考虑提升为 required check。

## 手动测量已有安装的恢复确认时机

在 GitHub Actions 的 **QEMU network takeover** 选择待验证分支，保持 `probe=false`，
将 `compatibility` 设为 `restore-timing`。若默认分支的表单尚未列出此选项，可用 GitHub CLI
指定分支调度同一个工作流。将 `BRANCH` 和 `RUN_ID` 分别替换为分支名和运行编号。

```sh
gh workflow run test-qemu-network-takeover.yml --ref BRANCH -f compatibility=restore-timing
gh run list --workflow test-qemu-network-takeover.yml --branch BRANCH --event workflow_dispatch
gh run view RUN_ID --log | grep RESTORE_TIMING
```

运行标题为 **Restore confirmation timing**。[JNY-06](scenarios/functional/real-install-recovery.md#jny-06)
单独调用恢复工作流，三个独立 KVM 任务 `restore-timing-15`、`restore-timing-10`、`restore-timing-5`
各用一个已完成安装的 Debian 来宾。常规 `all` 和 `restore-no-timeout` 也运行 5 秒档，连续流程保持原确认窗口。
在 **Run selected network acceptance scenarios** 步骤搜索 `RESTORE_TIMING`，或下载每个任务的
`qemu-network-diagnostics-<RUN_ID>-restore-timing-<秒数>`，查看 `journey-assertions.log`。

来宾仅为恢复阶段的 `lkit.service` 设置 20 秒确认窗口。日志的 `remaining_s` 表示相应时刻距原始
截止时间的实测秒数，负值表示已经过期。`enqueue_remaining_s` 以 daemon 创建确认回执的 UUIDv7
时间戳计算，与目标相差超过 2 秒时报告采样失败。对照 CLI 启动、daemon 的 `confirm_event`、CLI 返回和
`terminal_at`，可分别观察排队、校验和事务收尾。三档都要求确认与恢复两份回执成功、事务为 `committed`，
并通过 LAN 业务断言。5 秒档还要求事务完成时间晚于原截止时间。

## 验证边界

Debian 使用 NetworkManager，Ubuntu 24.04 和 26.04 使用 Netplan 与 networkd。
[nspawn smoke](nspawn-systemd.md) 补充验证 networkd 服务组的保存和恢复。
常规验收在 restore 待确认阶段验证实际超时与突然终止。手动选择
[JNY-19](scenarios/functional/compat-19.md) 可验证 switch 在新版本启动期间突然终止后的恢复。
[JNY-22](scenarios/functional/compat-22.md) 和 [JNY-23](scenarios/functional/compat-23.md)
分别验证下载期间断网与安装盘空间不足后的重试。[JNY-24](scenarios/functional/compat-24.md)
在专用 TAP 上检查真实 DHCPv4 获租和主动续租。
[JNY-30](scenarios/functional/compat-30.md) 将 LAN 地址改到另一个网段，确认原地址的 SSH 和
HTTPS 均失联，通过串口观察 daemon 超时回滚，并从原网段重新登录、查询 DNS 和获取租约。
该场景在手动和按改动选测时使用 20 秒确认窗口，定时验收保留 600 秒。
[JNY-31](scenarios/functional/compat-31.md) 使用两套独立系统盘，验证目标机接口同名但 LAN MAC
不同的备份导入会被拒绝，并冷启动原机复核服务。
空机恢复还覆盖[确认前断电](scenarios/functional/compat-34.md)、
[主动回滚后重试](scenarios/functional/compat-35.md)和[启动失败](scenarios/functional/compat-36.md)。
[旧版备份](scenarios/functional/compat-37.md)使用正式 lkit v0.6.2 创建的归档，
[单网卡恢复](scenarios/functional/compat-38.md)通过 WAN 转发验证管理入口，
[连续恢复](scenarios/functional/compat-39.md)验证第二台设备修改业务后生成的备份能在第三台设备使用。
[原机直接重试](scenarios/functional/compat-40.md)在同一次开机内完成启动故障、自动回滚和再次恢复，
保留回滚后的网桥及地址现场。选取 `after-restore` 还会并行验证空机恢复确认后的
[升级](scenarios/functional/compat-41.md)、[重新初始化](scenarios/functional/compat-42.md)、
[服务修复](scenarios/functional/compat-43.md)、[卸载重装](scenarios/functional/compat-44.md)
和[还原历史备份](scenarios/functional/compat-45.md)。

`lifecycle` 组覆盖 [0.29.2 全新安装](scenarios/functional/compat-46.md)、
[重新初始化](scenarios/functional/compat-47.md)、[恢复升级保护备份](scenarios/functional/compat-48.md)、
[同版本原地恢复](scenarios/functional/compat-49.md)、[密码重置](scenarios/functional/compat-50.md)
和[交互更新](scenarios/functional/compat-51.md)。只有密码重置使用单独编译的上游开发版验证成功路径。
尚未逐一覆盖持久化写入边界，OpenRC／SysVinit 完整网络接管仍需对应验收。
强杀 QEMU 模拟 guest 丢失内核内存，宿主缓存及物理磁盘仍正常，不等同于存储设备断电。
Alpine QEMU 覆盖 OpenRC 的 daemon 拉起、崩溃恢复和启动顺序，Debian/SysVinit QEMU
覆盖 daemon 生命周期与启用/禁用后的重启，均不替代网络接管验收。
完整范围见 [QEMU 服务管理后端验收](qemu-service-managers.md)。

NetworkManager 重启恢复使用确定性的故障注入：在 daemon 拉起 WAN 后等待 IPv6 RA，
再启动 NetworkManager；原 WAN profile 暂时移走，断言事务保持 `rolling_back` 且待提交
状态未提前清理。放回 profile 后只 reload 配置，由 daemon 自动激活原 UUID，恢复 IPv4、
默认网关与 WAN SSH。绝对和相对自定义启动链接保持原样。对应 [NET-15/16](scenarios/functional/network-takeover.md#net-15)。

本地实测应在专用测试主机或独立网络命名空间内运行：脚本会创建 TAP 并配置
`192.168.10.2/24`。使用容器时，仓库和预编译二进制只读挂载，日志目录单独可写；
不共享宿主网络、PID 命名空间或 Docker socket。通过 `LKIT_QEMU_ARTIFACT_DIR`
指定持久日志目录，默认临时目录会在退出时删除。

在宿主机 `/etc/resolv.conf` 指向本地回环代理（如 GitHub Actions runner 的 `127.0.0.100`
将 `api.github.com` 解析为 `127.0.0.2`）的环境中，可设置 `LKIT_QEMU_USE_HOST_RESOLVED=1`
（两个 QEMU GitHub workflow 默认开启，本地默认关闭 `0`）。开启后，若宿主机 `/etc/resolv.conf`
与 `/run/systemd/resolve/stub-resolv.conf` 不同，脚本只在独立私有 mount 命名空间中将后者只读
bind-mount 到 `/etc/resolv.conf` 再执行 `qemu-system-x86_64`，使 SLIRP 转发至宿主机
`systemd-resolved` 而不修改宿主机自身的 `/etc/resolv.conf`。

## 自定义部署专用分支

向 `ci-custom-deployment-e2e` 推送时，[CI](../../.github/workflows/ci.yml) 跳过增量选测，
复用生产版程序和 Debian 系统镜像，在三台独立 runner 并行执行 [CUS-15 至 CUS-25](scenarios/functional/custom.md#cus-15)。
[自定义部署工作流](../../.github/workflows/test-qemu-custom.yml) 支持单组或全部运行。三组均为该分支的必测项。普通分支的网络验收保持独立观察。

- `custom-faults` 使用同版本、摘要不同的 ELF 与静态页。试跑超时、断电、daemon 崩溃后，
  按本次事务 ID 检查回滚，核验原构建、静态归档及页面、LAN 登录、DNS 和 DHCP。
  试跑中通过 LAN 修改、删除和新增 DNS 规则并缩短 DHCP 租期。失联期间由来宾独立检查
  进入 `rolling_back` 的时间，允许在截止后 30 秒内开始。异常包覆盖启动即退出和实际版本不符。
  崩溃分别注入到候选发布和回滚已发放原服务启动许可的阶段。
  崩溃注入使用 `lkit.pid` 和 `custom-v1.pid` 核实 daemon 子进程并用 pidfd 发送信号，监管进程须保持运行。
- `custom-bootstrap` 在全新磁盘和相同网卡身份上恢复已验证的外部备份。显式确认后重启
  使用默认窗口，另一套磁盘按本轮超时配置验证放弃确认后自动回滚。
  备份仅在临时目录中传递，不进入诊断产物。
- `custom-offline` 按 [首装版本](../../scripts/qemu/network/offline-source.json) 与
  [目标版本](../../scripts/qemu/network/landscape-release.json) 预取程序包。
  来宾通过独立静态 LAN 管理，断开虚拟 WAN 并停用来宾中的冲突服务后执行无接管安装、升级，
  恢复联网后执行官方后端修复及前端切换。维护版本时须保证首装版本低于目标版本。
