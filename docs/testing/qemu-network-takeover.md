# QEMU/KVM 网络接管测试

`scripts/test-qemu-network-takeover.sh` 在硬件虚拟化的 x86_64 Linux 主机上构建一个
Debian systemd 根文件系统，无参数连续模式运行三台从同一基线派生的干净虚拟机。虚拟机包含真实
NetworkManager、firewalld、systemd-resolved、OpenSSH 与两个 virtio 网卡；Landscape
由生产 `lkit` 从正式 provider 下载，不使用 fake systemctl 或 fake `ip`。
每台 guest 的 `<scenario>-environment.log` 保存发行版、内核、PID 1 可执行文件、lkit 版本
及 `api.github.com` 解析结果，并断言 PID 1 为 systemd、lkit 检测到 systemd 后端，且
`api.github.com` 不返回回环或未指定地址；宿主机解析器状态与挂载模式记录在
`host-resolver.log`。

统一 CI 在原生程序编译期间用 [mmdebstrap 准备基础系统](../../scripts/qemu/network/build-rootfs.sh)。
除独立构建的 ifupdown 和 Ubuntu Netplan 组外，网络接管和 Flare 救援读取本次运行的基础包，分别解压到空目录。基础包中不包含
候选程序、SSH 主机密钥、测试账户配置和 GitHub 凭据。每个运行机在解包后生成密钥，
注入本次测试配置并建立独立磁盘。手动和定时单独运行网络工作流时直接在本机生成同样的
基础系统。基础系统不跨运行复用，以便验证当前 Debian 仓库中的依赖。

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
CI 使用 `LKIT_QEMU_TIMEOUT_SECS=20`，只在超时场景的来宾中通过临时 systemd 配置
为 `lkit.service` 设置 [20 秒确认窗口](../network/takeover.md#确认窗口)。
到期回滚后清除覆盖。连续执行时，后续重启与断电场景还会验证默认窗口。分组执行时，这些场景使用独立虚拟机。定时任务及未设置该变量的脚本保留
600 秒默认值。主机脚本仅接受 20 或 600，不修改来宾时钟和事务截止时间。
20 秒窗口内只核对待确认事务和应用结果，避免耗时的网络重试占用窗口。来宾独立记录进入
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
| `takeover` | 前两台虚拟机的接管、未确认重启回滚、LAN 确认和 WAN 验证 | 安装、预检、解析器 |
| `recovery` | 完整流程中除自然到期之外的所有场景，保留主动回滚、重启、断电和升级 | 发布下载、服务管理、自升级 |
| `full` | 三台基线虚拟机对应的全部场景，等待配置的确认窗口自然到期 | 恢复、事务、网络核心、测试基础设施及完整回归 |

`--takeover-only` 和 `--skip-restore-timeout` 分别对应前两种模式。PR 选中 `full` 时运行
`recovery`。常规推送和手动完整验收使用四个独立 runner。每组从干净磁盘启动，
[恢复工作流](../../.github/workflows/test-qemu-network-restore.yml) 可手动选择下列恢复分组或全部三组。

| 任务 | 覆盖范围 |
| --- | --- |
| `takeover-upgrade` | 首次安装未确认重启回滚、旧版安装迁移和升级 |
| `restore-normal` | 离线按 ID 恢复、删除本地备份、通过 socket 部署和恢复外部备份 |
| `restore-rollback` | 主动回滚和自然到期。选中 `recovery` 时使用 `restore-explicit`，仅做主动回滚 |
| `restore-recovery` | 重启与断电回滚、再次备份、外部文件恢复确认、重启和移除 daemon 后重启 |

[三个恢复分组](../../scripts/qemu/network/restore-journey.sh)各自完成安装确认、业务数据创建和真实备份。
计划任务的 `full` 与无参数脚本使用 `combined` 连续流程，在同一台恢复虚拟机依次执行三组，
复用前一步提交的状态。定时任务等待 600 秒自然到期。

独立运行常规网络验收时，同时调度按接口接管矩阵和 `custom-bootstrap`。
[网络接管工作流](../../.github/workflows/test-qemu-network-takeover.yml) 的手动选项
`compatibility` 默认为 `standard`，指定批次或 `all` 时只转发到[正式版本兼容性工作流](README.md#正式版本升级与恢复)。
每个场景使用独立的虚拟机和磁盘，保留对应的断言与诊断文件。
工作流只授予 `contents: read` 与 `actions: read`。网络接管单独报告观察结果。
独立工作流通过只读 API 从最近 100 次已完成的运行中选取最近 20 次常规网络验收，
按影响范围选测的 CI 和手动选择的正式版本兼容性场景不计入该窗口。
连续 20 次成功后才由管理员考虑提升为 required check。

## 按接口接管

统一 CI 根据[路径规则](../../scripts/ci/plan.py)独立调度 `interfaces`，与双网卡的
`takeover`、`recovery`、`full` 模式可以同时选中。[工作流](../../.github/workflows/test-qemu-interfaces.yml)
按管理器与场景分组并行执行 18 项[宿主任务](../../scripts/qemu/network/interfaces.sh)。
每台虚拟机初始只启用对应的管理器，禁用并屏蔽其他已安装的管理器。由 NetworkManager 或 ifupdown
管理时，同时禁用并屏蔽 networkd 的 socket。

| 入口参数 | 管理器 | 配置与检查 |
| --- | --- | --- |
| `--interfaces-nm` | NetworkManager | 三个普通 Ethernet profile，按 UUID 核对活动连接，选中设备进入 unmanaged |
| `--interfaces-networkd` | systemd-networkd | 每口独立的 `.network` 文件，按名称匹配，用 `networkctl` 检查管理状态 |
| `--interfaces-ifupdown` | Debian 传统 ifupdown | 单独构建含 `ifupdown` 和 `isc-dhcp-client` 的系统，核对 manual、auto 列表和回滚后的原文件摘要 |

udev 按 MAC 固定三个网口名称。WAN 为 `wan0`，从 user networking 取得 `10.0.2.15/24` 和默认网关。
`lan0` 接宿主 TAP，初始地址为 `192.0.2.1/24`。`spare0` 通过独立的 user networking 获取
`10.0.3.15/24`，不接受默认路由，宿主通过独立的回环端口连接该口 SSH。
双 LAN 虚拟机还有第四口 `lan1`，地址为 `198.51.100.1/24`，连接独立的 QEMU 网络。
普通安装在 WAN SSH 的 PTY 中运行 `lkit install --network-takeover interfaces`，
使用[固定正式版本](../../scripts/qemu/network/landscape-release.json)和默认 LAN 管理地址、地址池。
预检、Netplan 拒绝和选口场景通过 `spare0` 的 PTY 读取安装退出码，避免 WAN 断连掩盖错误。NET-25 指定 `auto`。

[来宾检查](../../scripts/qemu/network/interfaces-guest.sh)比较同一次开机内管理器的 systemd
`InvocationID`，核对第三口的 SSH 和地址、管理器归属、firewalld 和 systemd-resolved 的状态。
networkd 来宾在 60 秒内等待地址和接口管理状态同时就绪。交接前和交还后各物理口应为
`configured`，接管期间所选物理口与网桥应为 `unmanaged`，第三口仍为 `configured`。
每个场景使用独立系统盘和安装盘，按组归档串口、安装记录和断言。同组内依次执行，单项失败后继续其余场景，最终报告失败。
手动运行脚本时第二个参数可指定分组，省略时执行该管理器的 Debian 场景。
两个 Netplan 分组单独构建 Ubuntu 来宾，不能传入共享的 `LKIT_QEMU_ROOTFS`。工作流按管理器选择时会包含对应的 Ubuntu 场景。

| 分组 | 场景 | 判据 |
| --- | --- | --- |
| `core` | NET-17、18、24 | 确认后重启和卸载、显式回滚、用户改动原配置后拒绝卸载 |
| `recovery` | NET-19、20 | 无人确认时等待真实超时，断电时保留两块盘并在原期限内验证开机回滚 |
| `lifecycle` | NET-21 至 23 | 正式版本升级与备份回退、变更管理地址、恢复备份，核对第三口不会被误接管 |
| `preflight` | NET-25 至 27 | NetworkManager 验证自动模式和多管理器冲突，networkd 验证已有桥、VLAN 和 Bond。拒绝前后比较服务、地址、路由及用户配置 |
| `mistake` | NET-28 | 三种管理器分别验证误填地址后未确认，超时恢复已确认的 Landscape 和业务数据 |
| `netplan` | NET-29、NET-31、NET-32 | Ubuntu 24.04 上验证 NetworkManager 运行时连接与持久连接的区别，以及 networkd 实际提供的默认路由字段。两台独立来宾分别使用指定和省略 UUID 的 YAML，各重启两次，验证仅设置归属标记时的自动激活、显式排除两口后的隔离及按原 UUID 恢复，不安装 Landscape |
| `netplan-2604` | NET-29 | Ubuntu 26.04 上要求 networkd 使用 Netplan 生成文件，完成接管、确认、重启和卸载 |
| `ports` | NET-30 | networkd 下只选 WAN 或选择两个 LAN，核对未选口、桥成员和卸载恢复 |

[超时场景](../../scripts/qemu/network/interfaces-timeout.sh)在日常 CI 给来宾 daemon 配置 20 秒，定时验收使用默认 600 秒。
误填管理地址使用同样的窗口，独立执行，避免两个到期计时串行等待。
断电场景保留默认窗口，以区分重启恢复和到期回滚。详细断言见 [NET-17 至 NET-32](scenarios/functional/network-takeover.md#net-17)。

## 验证边界

双网卡整机接管使用 NetworkManager。networkd 整组服务的保存和恢复由
[nspawn smoke](nspawn-systemd.md) 验证。按接口接管对多管理器并存及已有桥、VLAN 和 Bond 验证预检拒绝和原网络保留。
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
首次安装接管的实际超时、所有持久化写入边界，以及 OpenRC／SysVinit 完整网络接管仍需对应验收。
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
