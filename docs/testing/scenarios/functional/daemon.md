# daemon 自动恢复场景

## DAE-01

**CLI 中断后 daemon 自动恢复遗留事务（激活中途消失 → 失败清理）**

- 测试层：Fixture E2E（`install_fixture_e2e::daemon`）
- 状态：`已覆盖`
- 证据：[事务与中断恢复](../../../deployment/transactions-and-recovery.md#daemon-自动恢复)
- 说明：构造 `activating` 阶段的 install 事务现场，启动 daemon 后断言事务标记
  `failed`、目标 release/current/初始化文件被清理；恢复后 daemon 继续运行，
  SIGTERM 时清理 pidfile 干净退出。

## DAE-02

**daemon 尊重安装锁：CLI 持有锁期间不触碰事务，释放后恢复**

- 测试层：Fixture E2E（`install_fixture_e2e::daemon`）
- 状态：`已覆盖`
- 说明：测试进程持锁，等待 daemon 实际尝试获取安装锁并返回冲突，再断言事务保持原阶段。
  释放锁后 daemon 下一周期完成恢复。

## DAE-03

**daemon 对网络接管待确认阶段不代替用户确认**

- 测试层：CLI fixture E2E
- 状态：`已覆盖`
- 证据：[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/daemon.rs)
- 说明：使用接管安装产生的真实待确认事务。连续两次观测到 daemon 对它作出等待决定后，
  校验事务原文、安装现场和进程。将同一事务的确认期限移至过去，验证同一 daemon
  自动回滚并恢复宿主服务。另一个场景只替换启动标识，验证未到期重启时回滚。

## DAE-04

**daemon 恢复切换激活与提交阶段的崩溃**

- 测试层：CI Fixture E2E
- 状态：`已覆盖`
- 证据：[切换场景](../../../../lkit-cli/tests/install_fixture_e2e/switch.rs)，`daemon_switch_recovers_activation_and_commit_crashes_with_or_without_backup`
- 说明：覆盖有／无保护备份的激活中断、state 写入后和结果保存前崩溃；重启按原事务回滚或补齐成功回执，保持原操作身份，不重新执行切换。

## DAE-05

**daemon 启动时尽力拉起所有物理以太网卡，保证 flare L2 防失联通道可用**

- 测试层：Rust 单元测试（`network::ifup`，临时 sysfs 目录 + 假 `ip` 命令）
- 状态：`部分覆盖`
- 证据：[flare 协议](../../../flare/protocol.md#配置入口)、`lkit-cli/src/network/ifup.rs`
- 缺口：真实网卡上的行为（对 DOWN 的物理网卡执行 `ip link set dev <name> up`）
  未纳入 fixture E2E
- 说明：网卡 DOWN 时 flare 服务端即使运行也无法收发帧，恢复通道失效。daemon
  启动、托管 flare 之前枚举 `/sys/class/net`，对处于 DOWN 状态的物理以太网卡
  执行 `ip link set dev <name> up`；跳过 loopback、无线与虚拟设备，无 MAC
  （`address` 缺失或为空）的网卡也跳过；已 UP 的网卡不发命令；任何失败只
  记录日志，不阻断 daemon 启动。

## DAE-06

**daemon 尽力准备 bpffs，失败保留 flare，Landscape 仅声明弱启动依赖**

- 测试层：Rust 单元测试、Docker flare e2e、QEMU Alpine/OpenRC（CI）
- 状态：`已覆盖`
- 证据：[bpffs 策略与失败继续](../../../../lkit-cli/src/deployment/bpffs.rs)、
  [检查状态](../../../../lkit-cli/src/check/kernel.rs)
  （`bpffs_ready_passes_and_all_failures_are_advisory`）、
  [fixture 隔离](../../../../lkit-cli/src/deployment/runtime.rs)
  （`fixture_runtime_never_prepares_host_bpffs`）、
  [systemd](../../../../lkit-cli/src/service/systemd.rs)、
  [OpenRC](../../../../lkit-cli/src/service/openrc.rs)、
  [SysVinit](../../../../lkit-cli/src/service/sysvinit.rs) 的服务定义渲染测试、
  [daemon flare e2e](../../../../scripts/flare/e2e-daemon.sh)、
  [Alpine 真实虚拟机 ALP-01 至 ALP-05](alpine.md)。
- 说明：策略单测注入状态与挂载动作，不调用真实挂载；Docker 使用只读 tmpfs 占用
  `/sys/fs/bpf`，验证错误日志之后 lflare 仍能建立会话。检查异常均为 warning，
  不增加安装阻断；服务定义不包含对 daemon 的硬依赖或 readiness 等待。



## DAE-07

**daemon 按确认期限与主机启动标识执行网络回滚**

- 测试层：Rust 单元、Fixture E2E（CI）
- 状态：`已覆盖`
- 证据：[恢复决策](../../../../lkit-cli/src/network/recovery.rs)、[daemon fixture](../../../../lkit-cli/tests/install_fixture_e2e/daemon.rs)、[恢复契约](../../../network/daemon-recovery.md)
- 说明：覆盖首次安装与 reinit 的截止时刻、同次启动继续等待、主机重启提前回滚、提交中续做和回滚重试决策。fixture 在等待期间强制结束 daemon，验证同次启动的替代进程保留原事务和截止时间，到期后自动回滚。模拟主机启动标识改变时立即回滚。

## DAE-08

**各 init 后端保存宿主服务启动状态并提供 Landscape 启动检查**

- 测试层：Rust 单元、服务定义渲染、systemd-nspawn、Debian/systemd QEMU
- 状态：`部分覆盖`
- 证据：[宿主服务快照](../../../../lkit-cli/src/service/host_network.rs)、[恢复契约](../../../network/daemon-recovery.md)、
  [真实 systemd 及网络场景 SYS-06/07](../systemd-smoke.md#sys-06)、
  [跨后端验收边界](../../qemu-service-managers.md#完整网络接管的验收边界)
- 缺口：OpenRC/SysVinit 的待确认重启、宿主网络恢复、恢复失败重试及已确认安装重启，
  仍需真实网络接管验收；分别核对 OpenRC 多个 runlevel、SysVinit S/K 链接及顺序。
  systemd 首次安装接管的实际确认超时及 networkd 管理真实网卡仍缺完整验收；
  已确认恢复后的重启与 restore 实际超时由 [JNY-03/04](real-install-recovery.md#jny-03) 验证。
  fixture 模拟 boot ID 和 daemon 生命周期 VM 不能替代网络接管的真实重启。
- 说明：临时目录验证 OpenRC 多 runlevel 与 SysVinit S/K 链接顺序、拒绝越界快照、注销服务清理启动链接和拒绝删除外部链接；注入服务动作验证恢复后的状态检查与失败重试。SysVinit 单测验证 `update-rc.d` 参数顺序、首次启用创建默认链接及真实 `rc?.d` 目录布局的启用检测。服务定义调用统一启动检查。
  systemd QEMU 验证 NetworkManager 未确认重启回滚及恢复失败重试；nspawn 验证真实
  networkd 的 enable/mask 和启动链接恢复，网络发现与 Landscape 使用 fixture。

## DAE-09

**旧部署服务定义迁移与 reinit 准入**

- 测试层：隔离单元、CLI Fixture E2E（CI）
- 状态：`部分覆盖`
- 证据：[修复实现及测试](../../../../lkit-cli/src/workflows/repair_service.rs)、[CLI 迁移](../../../../lkit-cli/tests/install_fixture_e2e/repair_service.rs)
- 说明：覆盖三个后端运行／停止与启用／禁用组合、重复执行、定义漂移拒绝、加载失败、
  回滚失败重试及提交阶段前后的中断恢复；Fake 管理器禁止修改运行状态。
  CLI 迁移用例由 Fixture E2E 的 `repair-service` 分组执行，过滤器为 `repair_service::`。
- 缺口：三个后端真实迁移到 reinit 的完整链路与故障注入仍需 CI 验收。

## DAE-10

**reinit 回滚保留原服务运行状态**

- 测试层：隔离单元、CLI Fixture E2E
- 状态：`部分覆盖`
- 证据：[停止状态回归测试](../../../../lkit-cli/src/workflows/repair_service.rs)、[reinit fixture](../../../../lkit-cli/tests/install_fixture_e2e/reinit.rs)
- 说明：三个后端覆盖运行／停止 × 启用／禁用组合，原本停止时不启动、不做在线健康检查；
  原本运行时启动并检查健康；连续回滚两次保留原数据。
- 缺口：真实后端运行状态恢复的完整故障注入矩阵。

## DAE-11

**确认健康检查跨越截止时刻**

- 测试层：注入时间的单元测试
- 状态：`部分覆盖`
- 证据：[确认入口](../../../../lkit-cli/src/network/takeover.rs)、[期限测试](../../../../lkit-cli/src/network/recovery.rs)
- 说明：确认前后均校验时间与启动标识；覆盖截止前／截止时刻／截止后、启动标识改变或读取失败。
- 缺口：健康检查期间推进时间与确认／回滚锁竞争的完整 CLI 集成验证。

## DAE-12

**启动检查拒绝同次开机已超时事务和不可解析的恢复依据**

- 测试层：临时目录与注入时间的单元测试
- 状态：`部分覆盖`
- 证据：[启动检查](../../../../lkit-cli/src/network/recovery.rs)
- 说明：覆盖同次开机截止边界、跨开机与回滚阶段；启动检查只读，不等待安装锁。
- 缺口：三个后端真实启动屏障及损坏恢复凭据的完整验证。

## DAE-13

**daemon 恢复能力及持续退避重启**

- 测试层：隔离单元、CLI Fixture E2E、systemd-nspawn、Alpine/OpenRC 与 Debian/SysVinit QEMU（CI）
- 状态：`部分覆盖`
- 证据：`capability_requires_the_live_daemon_pid_and_matching_marker`、[能力标识](../../../../lkit-cli/src/daemon.rs)、[退避策略](../../../../lkit-cli/src/daemon_supervisor.rs)、[进程 fixture](../../../../lkit-cli/tests/install_fixture_e2e/daemon.rs)、[systemd smoke](../../../../scripts/test-nspawn-systemd.sh)、[OpenRC 虚拟机](../../../../scripts/qemu/alpine/guest-tests.sh)、[SysVinit 虚拟机](sysvinit.md#svi-02)
- 说明：单元覆盖能力缺失／PID 不符、1s→3s→5s→10s 封顶、无限重试及 5 分钟稳定重置；
  fixture 覆盖实际子进程崩溃、重复封顶拉起、主动停止与退避等待中停止；
  `daemon_handles_stop_after_pid_publication_before_startup_finishes` 在 PID 已发布、
  启动准备尚未结束时发送 SIGTERM，验证干净退出与 PID／能力标记清理。
  三个真实后端场景检查监管进程保持不变而 daemon 子进程重新启动。SysVinit 还在主动
  stop 后连续观察 12 秒不再拉起，并验证启用与禁用后的真实重启。
- 缺口：三个真实后端尚未逐一验证整个退避时间序列与 5 分钟稳定重置；本地正常开发
  不运行系统级测试，CI 执行结果按提交单独判定。


## DAE-14

**持久化操作队列、串行领取与取消边界**

- 测试层：隔离单元测试
- 状态：`covered`
- 证据：`queue_skips_corrupt_and_unreadable_records_and_runs_valid_work`、[操作契约](../../../service/daemon.md)、[队列测试](../../../../lkit-cli/src/daemon_operations/tests.rs)
- 说明：按 ID 排队，终态不重放，排队可取消，执行中拒绝取消，持有安装锁时仍能查询。

## DAE-15

**操作记录与事务之间的崩溃窗口**

- 测试层：隔离单元测试
- 状态：`covered`
- 证据：[操作状态恢复](../../../../lkit-cli/src/daemon_operations.rs)、[崩溃窗口测试](../../../../lkit-cli/src/daemon_operations/tests.rs)
- 说明：关联先于事务创建；提交后未保存结果恢复为成功；回滚恢复为失败；无事务证据标记中断；损坏或身份不符保持恢复中。不以重新执行工作流猜测结果。

## DAE-16

**daemon 直接修复服务，前端断开与执行中强杀**

- 测试层：CI fixture e2e
- 状态：`covered`
- 证据：[真实进程场景](../../../../lkit-cli/tests/install_fixture_e2e/repair_service.rs)、[CI 分片](../../../../.github/workflows/test-fixture-e2e.yml)
- 说明：在安装锁下排队并关闭 CLI；释放锁后由 daemon 完成操作。fake systemctl 的父 PID 必须为 daemon PID；暂停 refresh 后强杀 daemon，重启完成回滚。终态重启后保持不变。

## DAE-17

**生命周期操作原生执行，前端只提交与观察**

- 测试层：隔离单元、CI Fixture E2E、systemd-nspawn
- 状态：`已覆盖`
- 证据：[CLI 参数约束](../../../../lkit-cli/src/cli.rs)、[队列测试](../../../../lkit-cli/src/daemon_operations/tests.rs)、[终端隔离](../../../../lkit-cli/src/interaction/interactive.rs)、[业务 fixture](../../../../lkit-cli/tests/install_fixture_e2e/)、[真实 systemd 场景](../systemd-smoke.md#sys-03)
- 说明：所有生命周期请求使用结构化参数，拒绝内部 worker 参数、迁移 resume 和网络计划文件传输参数。daemon 禁止读取终端；fixture 覆盖安装、重初始化、迁移、切换、修复、恢复、卸载及网络确认／回滚的持久化操作。真实 systemd 场景验证前端退出、daemon 崩溃恢复和运行中可执行路径被删除后继续执行。

## DAE-18

**恢复终态说明与事务结果一致**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[操作队列测试](../../../../lkit-cli/src/daemon_operations/tests.rs)、[daemon 规范](../../../service/daemon.md)
- 说明：网络确认或回滚完成后，原操作说明与最终状态一致；恢复重试期间保留错误说明，恢复完成后替换过期错误。终态摘要使用操作绑定的语言。

## DAE-19

**实例锁与残留 PID 的一致性**

- 测试层：Rust 单元测试（临时目录、进程内文件锁）、CI fixture E2E
- 状态：`已覆盖`
- 证据：[daemon 测试](../../../../lkit-cli/src/daemon.rs)、[残留 PID 与重复启动时的事务恢复](../../../../lkit-cli/tests/install_fixture_e2e/daemon.rs)
- 说明：无实例锁时，残留 PID 即使对应存活进程也不表示 daemon 可用；取得实例锁后覆盖残留 PID；重复实例被锁拒绝；零值与溢出 PID 被拒绝。能力标识随锁释放失效。
- 说明：首个 daemon 发布 PID 后暂停启动，另一终端重复启动时收到实例锁冲突并以 1 退出。
  原 PID、恢复能力标记、待恢复事务和当前版本链接保持不变。解除暂停后由原进程完成清理，
  正常停止后可以再次启动 daemon。

## DAE-20

**恢复通道故障重试采用最新配置，配置并发修改保持完整**

- 测试层：Rust 隔离单元、Docker Flare E2E（CI）
- 状态：`已覆盖`
- 证据：[任务重载测试](../../../../lkit-cli/src/daemon.rs)、[配置并发测试](../../../../lkit-cli/src/deployment/config.rs)、[真实连接脚本](../../../../scripts/flare/e2e-daemon.sh)
- 说明：单元验证首次配置写入失败后重试、已退出任务采用修正后的网卡配置、配置损坏保留现役任务；多线程修改语言、恢复码、监听接口和前端来源后各字段均保留，读者只能观察到完整配置。CI 配置不存在的网卡触发任务失败，再由 CLI 修正，daemon PID 不变且真实客户端建立连接。

## DAE-21

**本机管理协议、任务持久化与升级计划校验**

- 测试层：Rust 单元测试（内存双工流、临时地盘、回环导出服务）
- 状态：`已覆盖`
- 证据：[协议规格](../../../service/socks/README.md)、[请求与备份测试](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[升级计划测试](../../../../lkit-cli/src/daemon_operations/socket/protocol.rs)
- 说明：检查HTTP 路由、JSON 大小限制、超时、参数拒绝、回执脱敏和中断不重放。模拟服务管理器验证重启保护，回环仓库覆盖升级检查、资源变化、繁忙及停机取消。校验备份分页、操作语言、漂移确认、恢复入队及网络确认窗口。验证源文件丢失、替换和安装状态损坏在入队前返回明确错误。

## DAE-22

**本机管理 socket 生命周期**

- 测试层：Docker daemon E2E（CI，隔离网络）
- 状态：`已覆盖`
- 证据：[容器入口](../../../../scripts/flare/e2e-daemon.sh)、[真实 socket 测试](../../../../scripts/flare/daemon_socket.py)
- 说明：使用固定路径验证属主权限、16 条 SSE 和两条慢下载并存时查询状态、订阅及下载满额返回 503、未安装时拒绝重启、崩溃残留清理、正常退出清理、对端 UID 校验、活跃 socket 和异常目录保护、退出时保留被替换的路径。

## DAE-23

**本机备份流式下载、并发隔离与中断**

- 测试层：Rust 单元测试（临时地盘与内存双工流）、Docker daemon E2E（CI，隔离网络）
- 状态：`已覆盖`
- 证据：[备份下载协议](../../../service/socks/README.md#备份下载)、[下载测试](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[真实 socket 测试](../../../../scripts/flare/daemon_socket.py)
- 说明：验证能力发现、请求拆分、权限和元数据检查、逐字节传输、删除与替换、增长与截断、停机和断线。下载配额耗尽时通过 socket 查询状态并提交恢复确认，核对入队的事务 ID。虚拟时钟验证有进展时重置计时，停读 29 秒仍连接、31 秒内超时。
- 说明：列出后删除备份或将目录换成符号链接时重新检查旧 ID。归档正文损坏时可以下载原始字节，完整校验和恢复预检拒绝该备份。

## DAE-24

**本机程序包和外部备份上传、预览及确认入队**

- 测试层：Rust 单元测试（临时地盘、Unix socket 对与内存双工流）、Docker daemon E2E（CI，隔离网络）
- 状态：`已覆盖`
- 证据：[上传协议](../../../service/socks/upload.md)、[上传与确认测试](../../../../lkit-cli/src/daemon_operations/socket/tests/uploads.rs)、[容器接口测试](../../../../scripts/flare/daemon_socket.py)
- 说明：验证正文类型、缺少长度、断线清理、申请过期、传输超时、长度与配额、归档校验、同名备份隔离、显式授权、同版本替换、拒绝降级和漂移确认。检查预览失效、并发重试、重启后回执、取消及过期清理。容器验证能力发现、无安装时拒绝上传及重启清理。
- 说明：归档声明与主机架构相同时，分别以非 ELF、截断程序和异架构程序验证上传与本地恢复均不入队。模拟删除失败，检查错误响应、原 ID 重试、过期后自动清理，以及清理时保留进行中的上传和有效预览。
- 证据：[恢复副本校验](../../../../lkit-cli/src/workflows/restore/native.rs)验证原文件和事务副本的元数据被改写时，复制或解包阶段会拒绝与已确认摘要不符的内容。

## DAE-25

**通过本机 socket 部署程序包与恢复外部备份**

- 测试层：Debian/systemd QEMU、正式 lkit daemon、Landscape 与外部 LAN 客户端
- 状态：`已覆盖`
- 证据：[socket 客户端与断言](../../../../scripts/qemu/network/socket_guest.py)、[虚拟机编排](../../../../scripts/test-qemu-network-takeover.sh)、[恢复回滚](../../../../scripts/qemu/network/restore-faults.sh)
- 说明：通过 `/run/lkit/daemon.sock` 上传两种归档，核对预览和 SHA-256，缺少授权时不得产生任务。
  部署无法启动的同版本程序包，核对验证与回滚顺序、旧进程对应的程序摘要、原页面和安装记录。
  正常程序包确认后暂时持有安装锁，另开连接只发送备份的前 4096 字节并保持上传未完成。
  等待预分配的 `.part` 文件前缀与发送内容逐字节一致，核对上传状态为 `busy` 后强制终止 daemon 子进程。
  监管进程拉起新 daemon 后，未完成的上传被清理，原任务和输入保留，重试确认得到同一任务 ID。
  释放锁后核对事务、运行程序摘要、API 版本、HTTPS 页面和业务配置。
- 说明：删除原本地备份后上传外部文件，用独立 LAN 客户端验证恢复结果，调用 `POST /v1/operations/{id}/confirm` 提交。
  完整回归让另一份恢复任务等待[确认窗口](../../qemu-network-takeover.md)自然到期，核对原任务、事务、退出码及回滚后的业务数据。
  PR 快速回归跳过生产超时等待。详见 [JNY-02](real-install-recovery.md#jny-02) 和 [JNY-04](real-install-recovery.md#jny-04)。

## DAE-26

**备份任务的 HTTP 提交和 SSE 订阅**

- 测试层：Rust 单元测试（Linux、临时地盘和 Unix socket 对）
- 状态：`部分覆盖`
- 证据：[HTTP 与 SSE 接口](../../../service/socks/events.md)、[订阅测试](../../../../lkit-cli/src/daemon_operations/socket/events/tests.rs)
- 说明：检查无效请求、正文超时、取消推送、多个客户端观察同一任务、断线后的最新进度、敏感字段过滤、终态关闭与中断恢复。启用 `test-support` 时使用回环导出服务验证单任务事件与任务详情返回相同的备份 ID。
- 缺口：真实进程重启和内存开销需在隔离环境单独验证。

## DAE-27

**多终端观察任务、满载降级与绑定事务的确认**

- 测试层：Rust 单元测试、Linux 终端 fixture、Debian/systemd QEMU
- 状态：`部分覆盖`
- 证据：[全局状态](../../../service/socks/events.md#全局状态)、[订阅与限流](../../../../lkit-cli/src/daemon_operations/socket/events/tests.rs)、[客户端重连](../../../../lkit-cli/src/daemon_client/mod.rs)、[终端操作](../../../../lkit-cli/src/console/tests/tasks.rs)、[事务核对](../../../../lkit-cli/src/network/takeover.rs)
- 说明：验证订阅配额与短请求隔离、慢连接写超时、进度合并、重启后接收首帧、原任务与决定的独立回执、保留编辑草稿、断线和过期提示禁止确认。验证同一 daemon 快速重连和实例切换时，即使跳过离线帧也会撤销待提交的决定。
- 说明：[终端测试](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)在同一 TUI 会话中模拟不兼容的接口，再切回真实 daemon。[KVM 网络接管](../../qemu-network-takeover.md)在独立 SSH 会话中验证进程替换和原事务确认。
- 缺口：协议不兼容由模拟端点提供，未使用两个不同发布版本的 TUI 和 daemon。

## DAE-28

**双终端确认、取消与回滚**

- 测试层：Linux fixture E2E，真实 daemon、两个独立 PTY、模拟服务管理器与网络设备
- 状态：`已覆盖`
- 证据：[双终端场景](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[工作流](../../../../.github/workflows/test-fixture-e2e.yml)、[操作协议](../../../service/socks/events.md#任务操作)
- 说明：网络待确认期间，独立终端的 `lkit status --watch` 在没有新操作时持续显示递减的剩余时间，Ctrl+C 退出码为 `130`，队列保持为空。
  安装锁暂时阻止领取。A 终端提交确认后断开，B 终端的旧回滚提示失效。相反请求收到已有操作 ID。
  daemon 崩溃后，B 终端撤销旧操作，再次连接时选中原操作 ID。释放安装锁后验证提交结果和重试回执。
  另一路径在 socket 不可达时检查 CLI 不会直接修改队列，再由 B 终端取消排队的确认、提交回滚并核对最终事务与安装状态。
  两个独立 CLI 并发确认和回滚时，检查仅一条回执入队、冲突方拿到同一 ID，最终事务与获准的决定一致。
- 证据：[队列单测](../../../../lkit-cli/src/daemon_operations/tests.rs)验证自动回滚先于领取完成以及领取后关联前中断的回执，[接口单测](../../../../lkit-cli/src/daemon_operations/socket/events/tests.rs)验证回滚中允许继续回滚并拒绝确认。

## DAE-29

**多终端语言预设与下载代理编辑**

- 测试层：Rust 单元测试、Linux 双 PTY fixture E2E、隔离容器内真实 socket
- 状态：`已覆盖`
- 证据：[配置协议](../../../service/socks/config.md)、[HTTP 测试](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[代理面板](../../../../lkit-cli/src/console/tests/proxy.rs)、[双终端](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、[真实 socket](../../../../scripts/flare/daemon_socket.py)
- 说明：一个终端切换语言后，新命令使用预设，已有终端保留原语言和代理草稿。两个终端使用相同版本保存代理时只有一个成功，另一方保留草稿。验证代理凭据脱敏、未修改字段保留、显式清空、重启后旧版本失效及托管服务不可达时禁止本地覆盖。

## DAE-30

**Flare 配置并发、凭据隔离与监听热更新**

- 测试层：Rust 单元测试、Linux 双 PTY fixture E2E、隔离容器内真实 daemon
- 状态：`已覆盖`
- 证据：[配置协议](../../../service/socks/config.md#flare-恢复通道)、[HTTP 路由测试](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[监听状态](../../../../lkit-cli/src/flare/status.rs)、[双终端](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、[daemon socket](../../../../scripts/flare/daemon_socket.py)、[网卡热插拔](../../../../scripts/flare/e2e-daemon.sh)
- 说明：两个终端并发编辑端口和启停时，拒绝过期保存并保留草稿。核对常规查询脱敏、显式查看和清除密钥、无效配置拒写、启停及失败重试。网卡缺失时报告部分监听，网卡上线后重新绑定。控制 socket 缺失时验证 CLI 只显示脱敏配置，拒绝写入。

## DAE-31

**默认仓库与自动核验策略的多终端编辑和单次覆盖**

- 测试层：Rust 单元测试、Linux 双 PTY fixture E2E、回环仓库
- 状态：`已覆盖`
- 证据：[配置协议](../../../service/socks/config.md#版本来源)、[HTTP 路由测试](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[版本来源面板](../../../../lkit-cli/src/console/tests/sources.rs)、[双终端与下载](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：验证不同段的编辑可以合并、同段冲突保留草稿、联合提交失败时不部分写入。首次安装从保存的仓库下载，更新使用另一仓库与 `--no-probe`，操作前后配置文件内容一致。

## DAE-32

**本机任务提交、跨终端跟踪和断线恢复**

- 测试层：Rust 单元测试、Linux 双 PTY fixture E2E
- 状态：`已覆盖`
- 证据：[提交与凭据](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[订阅与回执](../../../../lkit-cli/src/daemon_client/operations.rs)、[双终端备份与卸载后重新部署](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、[恢复确认与按 ID 重新部署](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：终端 A 发起备份并退出，终端 B 按相同任务 ID 观察成功，核对仅一份归档。按 ID 导出时中断下载，再用新的 CLI 重试，核对副本内容、备份列表和任务记录。验证另一终端中备份列表的自动刷新、删除不存在的文件、额外副本与托管备份的字节一致性。卸载 Landscape 后，本地备份列表、按 ID 查看、校验、导出与 `bootstrap` 预检继续经 daemon 工作，而公共管理接口仍返回 `not_installed`；CLI 与控制台均可通过保留备份 ID 重新部署并完成网络确认。残留 socket 无法连接时，托管列表、按 ID 查看和校验均失败，外部副本仍可独立查看及校验。验证服务状态、重启、无效令牌和后端变化后的显式批准。断线或订阅满额时只查询原任务，未取得可靠回执时不自动重发。验证断线时能从同一任务的终态记录找回备份 ID 或失败原因，拒绝未完成或类型不符的回执。恢复待确认时拒绝手工创建备份。

## DAE-33

**跨终端确认和回滚自定义试跑**

- 测试层：Rust 单元测试、Linux daemon 与 PTY fixture E2E
- 状态：`已覆盖`
- 证据：[试跑接管](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、[后台核验共享和过期](../../../../lkit-cli/src/daemon_operations/socket/events/state.rs)、[决定去重与恢复](../../../../lkit-cli/src/daemon_operations/tests.rs)、[任务面板](../../../../lkit-cli/src/console/tests/tasks.rs)
- 说明：CLI 发起同版本试跑，新终端在试跑主屏回滚，或通过 F4 保留版本。F4 打开确认提示后改写页面，提示撤销，直接提交确认也被拒绝。恢复页面后可再次确认。候选程序缺失时，服务状态仍按实际运行情况报告。停止服务后重新进入控制台，主屏、F4、`lkit status` 和 JSON 动作列表均只提供回滚。单元测试覆盖本地核验失败、无新快照时提示到期、离线、决定排队、自动回滚先于任务领取和回滚失败的脱敏回执。
- 说明：`custom confirm` 和 `custom rollback` 对格式错误的 `--transaction` 给出中英文参数提示，对格式正确但与试跑不符的 ID 提示事务已变更或不再等待确认。两类错误均返回 `2`，操作记录和待确认试跑保持不变。待确认时拒绝 reconcile。按原 ID 重复提交同一决定只返回原任务，冲突决定被拒绝。
