# 网络接管场景

## NET-01

**双网口安装选择 LAN 时生成 br_lan route 与 DHCP**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[网络配置测试](../../../../lkit-cli/src/network/config.rs)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：仅当用户至少选择一个 LAN 时创建 `br_lan`；空 LAN 使用 WAN-only 计划。

## NET-09

**多网口 CLI 允许 LAN 为空并按 WAN-only 计划安装**

- 测试层：Rust 单元、CLI 交互
- 状态：`已覆盖`
- 证据：[网络发现](../../../../lkit-cli/src/network/discovery.rs)、[网络配置](../../../../lkit-cli/src/network/config.rs)
- 说明：LAN 选择提示接受空输入；空集合转换为 `WanOnly`，不创建 `br_lan` 或 LAN DHCP。选择一个或多个 LAN 时仍使用 RoutedLan。

## NET-10

**WAN IPv4 配置与所选 LAN 地址清理遵循网络计划**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[网络配置](../../../../lkit-cli/src/network/config.rs)、[网络发现](../../../../lkit-cli/src/network/discovery.rs)、[网络接管](../../../../lkit-cli/src/network/takeover.rs)
- 说明：CLI 发现完整地址/网关时取所选 WAN 的第一个 IPv4 作为静态配置，否则使用 DHCP；
  停止宿主网络服务后只清理所选 LAN 的 IPv4/IPv6 地址。

## NET-02

**单网口保留 SSH IPv4/网关并为 TCP 22、6443 创建 Local 静态映射**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[网络配置测试](../../../../lkit-cli/src/network/config.rs)

## NET-03

**接口始终由用户选择，选择结果与 MAC 写入事务供确认复核**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[接口发现](../../../../lkit-cli/src/network/discovery.rs)、[网口编号纠错](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[重配置网段校验](../../../../lkit-cli/tests/install_fixture_e2e/reinit.rs)
- 说明：双网口首装时，WAN 编号越界或在 LAN 列表中沿用 WAN 列表的编号，CLI 提示各自的有效范围并以 `2` 退出。宿主服务保持运行，不创建操作、事务或安装数据。按两份列表分别选对编号后，核对事务中的 WAN、LAN 和 MAC，再确认提交。
- 说明：重配置时，管理地址 `198.51.100.129/25` 所在网段与 WAN 的 `198.51.100.0/24` 重叠，CLI 拒绝计划。原事务、安装状态、初始化配置、进程和备份数量保持不变。改用 `192.168.10.1/24` 后，核对 DHCP 服务地址并确认提交。

## NET-04

**daemon 恢复元数据在停止宿主网络服务前持久化**

- 测试层：CLI fixture E2E
- 状态：`已覆盖`
- 证据：[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)

## NET-05

**整机接管时 NetworkManager 或 Debian ifupdown 的 `networking.service`、firewalld、systemd-resolved 在 systemd 下先统一 mask 再停止，保留启动链接且不卸载软件包**

- 测试层：CLI fixture E2E
- 状态：`已覆盖`
- 证据：[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：覆盖 NetworkManager 缺失且 `networking.service` 处于 active/enabled 状态的接管与回滚。

## NET-06

**任意可达会话均可确认并提交安装，TUI 以待确认阻塞屏提示**

- 测试层：CLI fixture E2E、QEMU/KVM、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[接管确认与纠错重试](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[QEMU 网络接管](../../qemu-network-takeover.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：`lkit network confirm` 不校验 SSH 会话来源，在任意可达会话（含本地控制台）均可
  运行。QEMU 在等待确认时中断 daemon，新 LAN SSH 会话按原事务 ID 确认，并核对安装与确认的独立回执。
  双网口在确认前保留 WAN 地址，确认检查通过后按 Static 或 DHCP 计划验证。网络计划校验失败不提交。
  TUI 若存在待确认网络接管，直接显示阻塞屏。“稍后”退出，“确认执行”向 daemon 提交指定事务的确认。
- 说明：等待确认期间移除或更换 LAN 网卡、移除管理地址或把网口移出网桥，确认均失败。服务进程、待确认事务及截止时间保持不变，恢复现场后可用原事务 ID 提交。

## NET-07

**未确认回滚清理安装并精确恢复宿主网络服务状态**

- 测试层：CLI fixture E2E、QEMU/KVM
- 状态：`部分覆盖`
- 证据：[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)、[QEMU 网络接管](../../qemu-network-takeover.md)
- 说明：覆盖手工 rollback、daemon 超时回滚 和确认前主机重启回滚；三条入口
  都必须恢复宿主网络、删除未提交首次安装的整个 `data/`，并允许随后带新凭据重新执行
  `lkit install`。
- 证据：[网络接管 fixture](../../../../lkit-cli/tests/install_fixture_e2e/network.rs) 在 daemon 使用 20 秒窗口时安装，待确认后改用 3600 秒重启 daemon。核对 CLI 显示及事务中的原期限，等待自然到期，再验证宿主服务恢复和未提交安装清理。
- 说明：QEMU 验证真实主机重启与空机部署超时回滚，原生手工回滚见 NET-13。

## NET-11

**网络接管回滚清理失败时保留现场并保持 rolling_back，不伪造 rolled_back**

- 测试层：CLI fixture E2E、Rust 事务测试
- 状态：`已覆盖`
- 证据：[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)、[事务与中断恢复](../../../deployment/transactions-and-recovery.md#未提交网络接管安装的回滚清理)
- 说明：fixture 通过异常 `current` 链接注入清理失败，断言退出码 `6`、事务为 `rolling_back` 且
  残留 data 未被删除。

## NET-12

**目标 release ≥ 0.25.1 时初始化配置由 `landscape-webserver config --stdout` 生成**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[config 子命令适配层](../../../../lkit-cli/src/network/config_cli.rs)、[fixture 生成器](../../../../crates/lkit-test-fixture/src/config_cli.rs)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[网络重配置·新配置生成](../../../network/reinit.md)
- 说明：lkit 调用目标 release 目录下 `landscape-webserver config --stdout`（内嵌目标
  二进制版本，install 与 reinit 共用）；无网络计划的首装及版本下限另见 [INS-22](install.md#ins-22)。
  低于 `0.25.1` 的已有部署通过 reinit 使用旧格式。fixture 的 `landscape-webserver` 实现了
  同名子命令（版本从 release 目录名推导），e2e 因此走真实子命令路径并断言生成文件结构。
  两条路径服务集一致：WAN 上 firewall、不启用 nat，DHCP 租期 43200 秒。

## NET-08

**SELinux 与不受支持的活动网络管理器在任何网络变更前阻断**

- 测试层：CLI fixture E2E、Rust 单元
- 状态：`已覆盖`
- 证据：[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)、[接口发现](../../../../lkit-cli/src/network/discovery.rs)
- 说明：`networking.service` 是受支持的 Debian ifupdown 宿主服务，不属于本场景的未知
  管理器。已有 `br_lan` 不阻断安装。含 LAN 时，lkit 记录网桥是否已存在，确认时按计划核对管理地址及所选成员。

## NET-13

**原生确认与手工回滚绑定事务，前端断开和 daemon 崩溃不丢失结果**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[操作队列测试](../../../../lkit-cli/src/daemon_operations/tests.rs)、[网络 fixture](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[旧事务 ID 纠错](../../../../lkit-cli/tests/install_fixture_e2e/reinit.rs)、[网络命令](../../../commands/network.md)
- 说明：重配置等待确认时，旧终端重复确认首装事务会返回原成功回执，尝试回滚同一事务会提示决定冲突并显示原操作 ID。误将操作 ID 当作事务 ID 时提示事务已变更或不再等待确认。两种错误均以 `2` 退出。三次请求均不新增操作，待确认事务、截止时间、安装状态、配置和服务保持不变。使用 `network status` 显示的当前 ID 回滚后，原配置逐字节恢复，宿主网络服务继续保持屏蔽。
- 说明：验证网络操作可处理阻挡普通队列的事务、拒绝事务 ID 不匹配、只允许排队取消。
  确认与回滚分别在接受动作后及事务终结但结果尚未写入时强杀 daemon，重启后检查
  原操作 ID 的持久化成功结果。再次启动并等待调度器检查终态队列后，回执内容保持不变。
  回滚恢复宿主服务并清理未提交的数据。
- 缺口：原生操作链路的 OpenRC／SysVinit 故障注入矩阵尚未单独覆盖。

## NET-14

**networkd 服务组自动接管、确认与恢复**

- 测试层：Rust 单元、CLI fixture E2E、真实 systemd
- 状态：`已覆盖`
- 证据：[服务组单元测试](../../../../lkit-cli/src/service/host_systemd.rs)、[网络 fixture](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[真实 systemd 场景](../systemd-smoke.md#sys-07)、[接管规范](../../../network/takeover.md)
- 说明：检查整组先屏蔽后停止、socket 与服务的不同启用状态、原始 mask、缺失单元及带转义名称的 wait-online 实例。回滚只移除指定 mask，保留指向该路径的相对启动链接；外部改动的文件或链接不被覆盖。确认保留屏蔽，回滚恢复原始运行状态；网络确认和回滚的 daemon 崩溃场景包含 networkd。启用链接与网络配置保持原样。

## NET-15

**回滚时 NetworkManager 恢复原 WAN 连接与 IPv4 可达性**

- 测试层：Rust 单元、QEMU/KVM（真实 NetworkManager 与 IPv6 RA）
- 状态：`已覆盖`
- 证据：[连接恢复单元测试](../../../../lkit-cli/src/network/network_manager.rs)、[QEMU 入口](../../../../scripts/test-qemu-network-takeover.sh)、[恢复故障注入](../../../../scripts/qemu/network/recovery-check.sh)
- 说明：NetworkManager 启动前等待 WAN 收到 RA。移走原 DHCP 配置，核对同一 UUID 的两次激活失败和 `rolling_back` 事务。放回配置时禁用自动连接，验证 daemon 激活原 UUID，恢复 IPv4、默认网关和 WAN SSH。单元测试验证接口身份变化、连接删除、IPv6-only、DHCP 尚未完成时不重复激活、旧快照兼容、采集期间连接变化、多连接中单个激活失败不阻塞其他连接恢复。
- 说明：隔离单元按 Alpine 的 `networkmanager` 脚本名称发现活动服务，验证原名与多个
  runlevel 链接的停止/恢复；小写、大写和 systemd 名称均要求 NetworkManager 连接快照。
- 缺口：Alpine/OpenRC 下真实 NetworkManager 网络接管与连接恢复仍需独立 QEMU 场景。

## NET-16

**整机接管时所有 systemd 宿主网络服务先屏蔽再停止，保留原启动链接**

- 测试层：Rust 单元、CLI fixture E2E、QEMU/KVM
- 状态：`已覆盖`
- 证据：[宿主服务组](../../../../lkit-cli/src/service/host_systemd.rs)、[回滚 fixture](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[自定义启动链接](../../../../scripts/qemu/network/setup.sh)
- 说明：在停止第一个服务之前屏蔽整组，不调用 disable/enable；恢复只移除精确 mask，检查运行状态并还原原 mask。验证 NetworkManager 的绝对、相对自定义启动链接在真实回滚后完整保留；外部文件冲突不被覆盖。

## NET-17

**按接口接管保留第三口，确认后整机重启仍由原管理器管理第三口**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[并行矩阵](../../../../.github/workflows/test-qemu-interfaces.yml)、[按接口接管](../../qemu-network-takeover.md#按接口接管)、[来宾断言](../../../../scripts/qemu/network/interfaces-guest.sh)
- 说明：分别在 NetworkManager、systemd-networkd 和传统 ifupdown 环境，从 WAN SSH 安装，只选 WAN 和一个 LAN。核对管理器实例保持运行、选中接口退出原管理、第三口 DHCP 地址和 SSH 可用且不占默认路由，firewalld 与 resolved 均被屏蔽且停止。从新 LAN 确认后重启，复核已提交事务、网桥成员、WAN 地址、原管理器和第三口。重启后从第三口卸载，验证原 WAN 和 LAN 可用、服务状态恢复，且管理器没有重启。ifupdown 环境先模拟用户编辑共享配置文件，断言卸载拒绝且 LAN 仍然可达，恢复文件后再卸载。

## NET-18

**按接口接管显式回滚后从原 WAN SSH 登录**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[回滚入口](../../../../scripts/qemu/network/interfaces.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-guest.sh)
- 说明：三组各使用独立的空机，从第三口执行一次 `lkit network rollback`，从原 WAN SSH 验证同一事务的成功回执、原 WAN 地址和网关、LAN 静态地址、服务状态与安装清理。分别检查原连接 UUID、networkd 的设备状态或 ifupdown 的原文件摘要。

## NET-19

**用户未确认安装，超时自动回滚**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/interfaces-timeout.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-guest.sh)
- 说明：在第三口观察同一安装事务的确认期限和回滚开始时间，核对失败回执、临时状态清理和原 WAN 登录，全程无显式确认或回滚。

## NET-20

**等待确认时断电，重启后在原期限内自动回滚**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/interfaces-powercut.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-powercut-guest.py)
- 说明：记录待确认事务、启动 ID 和期限，直接终止 QEMU，保留系统盘和安装盘重启。通过原 WAN 和第三口检查启动 ID 改变、同一事务在到期前回滚及原网络恢复。

## NET-21

**升级正式版本后使用保护备份回退**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/interfaces-switch.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-guest.sh)
- 说明：从 Landscape 0.28.2 升级到 0.28.3，核实直接降级被拒绝，通过升级前的自动备份恢复 0.28.2 并确认。检查运行二进制、DNS 业务数据和原接口租约，最后卸载。

## NET-22

**重新初始化允许修改管理地址，拒绝更换 LAN 口**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/interfaces-reinit.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-guest.sh)
- 说明：尝试选择 spare0 时在停服前拒绝，服务实例、状态、数据和事务保持不变。保留原角色将管理地址改为 192.168.10.3，从新地址确认后核对原接口租约和卸载恢复。

## NET-23

**恢复真实备份后拒绝包含额外 LAN 口的备份**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/interfaces-restore.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-restore-guest.py)
- 说明：导出备份、修改 DNS 记录并恢复，确认业务和原网口可用。基于该备份构造通过完整性校验、同时包含 spare0 的外部备份，验证在准备阶段被拒绝，服务实例和原数据保持不变。

## NET-24

**接管后原网络配置被修改，卸载拒绝覆盖用户改动**

- 测试层：QEMU/KVM、Debian systemd、正式 Landscape
- 状态：`已覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/interfaces-conflict.sh)、[来宾断言](../../../../scripts/qemu/network/interfaces-conflict-guest.sh)
- 说明：分别删除 NetworkManager 的 LAN 连接、修改 networkd 的 LAN 地址或将 LAN 加回 ifupdown 自动启动列表。核对拒绝原因、用户改动和 LAN 连通性，恢复原配置后重新卸载。

## NET-25

**自动模式遇到所选 LAN 上的 VLAN 时拒绝安装，保留原管理权**

- 测试层：QEMU/KVM、Debian NetworkManager
- 状态：`已覆盖`
- 证据：[自动模式](../../../../scripts/qemu/network/interfaces-auto.sh)、[VLAN 配置检查](../../../../scripts/qemu/network/interfaces-auto-guest.sh)
- 说明：用户在 lan0 上启用 VLAN 25 后仍选中 lan0，要求 `--network-takeover auto` 明确指出接口依赖，不能自行切换为整机接管。核对原连接 UUID、配置摘要、VLAN 地址和管理权。

## NET-26

**第二个网络管理器已运行或可由 socket 激活时拒绝接管**

- 测试层：QEMU/KVM、Debian systemd
- 状态：`已覆盖`
- 证据：[冲突场景](../../../../scripts/qemu/network/interfaces-managers.sh)、[服务状态](../../../../scripts/qemu/network/interfaces-managers-guest.sh)
- 说明：NetworkManager 管理原网络时，分别启用但不启动 systemd-networkd.socket、同时运行两个管理器。检查两种拒绝原因及原服务实例、活动连接和 WAN 登录。

## NET-27

**已有同名网桥、VLAN 子口或 Bond 成员时拒绝接管**

- 测试层：QEMU/KVM、Debian systemd-networkd
- 状态：`已覆盖`
- 证据：[选口和拒绝检查](../../../../scripts/qemu/network/interfaces-topology.sh)、[来宾拓扑](../../../../scripts/qemu/network/interfaces-topology-guest.sh)
- 说明：逐一创建 br_lan、lan0.27 和 bond27，选中 lan0 后检查错误原因，核对虚拟接口索引、地址、成员关系和原配置文件。

## NET-28

**重新初始化时误填管理网段，超时回到已确认的 Landscape**

- 测试层：QEMU/KVM、Debian 三种管理器、正式 Landscape
- 状态：`已覆盖`
- 证据：[LAN 探测](../../../../scripts/qemu/network/interfaces-mistake.sh)、[事务与数据检查](../../../../scripts/qemu/network/interfaces-mistake-guest.py)
- 说明：在已确认的安装中写入业务数据，将管理地址误设为 192.168.30.1/24。验证原 LAN 的 SSH 和 HTTPS 失联，通过 spare0 观察同一事务到期。核对原数据、接口租约、192.168.10.1、DHCP 和业务配置，最后卸载并交还网口。

## NET-29

**Ubuntu Netplan 生成的实际配置符合接管条件时完成交接，否则保留原网络**

- 测试层：QEMU/KVM、Ubuntu 24.04 和 26.04、Netplan、NetworkManager 和 systemd-networkd
- 状态：`已覆盖`
- 证据：[Ubuntu 系统](../../../../scripts/qemu/network/build-ubuntu-rootfs.sh)、[接管流程](../../../../scripts/qemu/network/interfaces-netplan.sh)、[生成文件及事务](../../../../scripts/qemu/network/interfaces-netplan-guest.sh)
- 说明：Ubuntu 24.04 上核对 Netplan 开机生成的配置和活动连接。NetworkManager 的运行时连接不满足持久化要求。另一台来宾将选中口的连接保存到磁盘，仅由 Netplan 生成 spare0 的连接，再验证接管、重启和卸载。networkd 在默认路由 JSON 缺少 TOS 时应拒绝，在 Ubuntu 26.04 必须完成接管、确认、重启和卸载。拒绝必须命中预期错误，原连接、服务实例、配置摘要和管理通道保持可用。

## NET-30

**只选择 WAN 或同时选择两个 LAN**

- 测试层：QEMU/KVM、Debian systemd-networkd、正式 Landscape
- 状态：`已覆盖`
- 证据：[两种选口流程](../../../../scripts/qemu/network/interfaces-ports.sh)、[租约与管理权](../../../../scripts/qemu/network/interfaces-ports-guest.py)、[网口断言](../../../../scripts/qemu/network/interfaces-guest.sh)
- 说明：只选 wan0 时通过 WAN 确认，lan0 保留原地址且不生成 LAN 桥和 DHCP 服务。双 LAN 来宾增加第四口 lan1，确认 br_lan 只含 lan0、lan1。两种场景都检查 spare0 的 SSH、租约选口和卸载后的 networkd 管理权。

## NET-31

**保留 Netplan YAML，真实重启后按原 UUID 恢复 NetworkManager 运行时连接**

- 测试层：QEMU/KVM、Ubuntu 24.04、Netplan、NetworkManager
- 状态：`已覆盖`
- 证据：[重启与双口 SSH](../../../../scripts/qemu/network/interfaces-netplan.sh)、[网口保留与恢复](../../../../scripts/qemu/network/interfaces-regenerate-guest.sh)、[配置摘要与活动连接](../../../../scripts/qemu/network/interfaces-netplan-guest.sh)
- 说明：保留显式指定 UUID 的 YAML，通过 spare0 核对两次真实重启的启动 ID。第一次只设置 `ID_NET_MANAGED_BY`，验证 Netplan 的 `NM_UNMANAGED=0` 使 NetworkManager 重新激活 wan0 和 lan0。第二次在测试来宾中仅对这两口设置 `NM_UNMANAGED=1`，验证两口仍未受管，原连接在 `/run` 重新生成。移除测试规则后按首次重启前的 UUID 激活连接，核对配置摘要、地址、默认路由及 WAN 和 LAN 的 SSH。仅验证系统恢复能力，lkit 对运行时连接的安装拒绝由 NET-29 验证。

## NET-32

**Netplan 未指定 UUID 时，按首次启动的连接身份恢复 WAN 和 LAN**

- 测试层：QEMU/KVM、Ubuntu 24.04、Netplan、NetworkManager
- 状态：`已覆盖`
- 证据：[独立来宾磁盘](../../../../scripts/test-qemu-network-takeover.sh)、[两次真实重启](../../../../scripts/qemu/network/interfaces-netplan.sh)、[首次 UUID 与活动连接](../../../../scripts/qemu/network/interfaces-netplan-guest.sh)、[按 UUID 恢复](../../../../scripts/qemu/network/interfaces-regenerate-guest.sh)
- 说明：三张网卡从首次启动起均不指定 UUID。核对生效配置，从 NetworkManager 记录三个互不相同的活动连接 UUID。按 NET-31 的两次重启流程核对连接身份、运行时文件路径与摘要、未选口的连通性，以及解除隔离后 WAN 和 LAN 的地址、默认路由和 SSH。仅验证系统行为，不安装 Landscape。
