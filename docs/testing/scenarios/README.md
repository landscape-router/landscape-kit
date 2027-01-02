# 产品测试场景总目录

本文从产品行为出发组织 `landscape-kit` 需要验证的场景。详细场景按领域存放，一个领域
一个文件，稳定场景 ID 作为二级标题；准备步骤和完整断言继续由各专项文档说明。

覆盖状态只表示当前测试是否直接证明该行为，不表示功能是否已经实现：

- `已覆盖`：现有自动化脚本或测试包含直接断言；
- `部分覆盖`：只验证了部分结果、部分环境或较低层逻辑；
- `待补充`：没有能够直接证明该场景的测试；
- `低频 smoke`：只抽样验证外部系统兼容性，不作为普通发布门禁。

## 第一部分：核心功能测试

核心功能测试不依赖真实 systemd，是功能正确性和普通发布的主要判断依据。测试可以使用
fake systemctl 隔离外部 service manager，但资产发布与下载、文件系统变更、事务、
初始化、fixture 进程启停、端口和 API 检查均真实执行。

| 领域 | 场景 ID | 文档 |
| --- | --- | --- |
| 测试执行与故障诊断 | `TST-01` 至 `TST-04` | [test-infrastructure.md](functional/test-infrastructure.md) |
| lkit 自发布与引导安装 | `LKR-01` 至 `LKR-04` | [lkit-release.md](functional/lkit-release.md) |
| musl 跨架构轻量功能测试 | `MUSL-01` 至 `MUSL-05` | [musl.md](functional/musl.md) |
| Release 发布与仓库 | `PUB-01` 至 `PUB-09` | [publish.md](functional/publish.md) |
| Ratatui 管理控制台 | `UI-01` 至 `UI-23` | [console.md](functional/console.md) |
| 命令行本地化 | `I18N-01` 至 `I18N-08` | [i18n.md](functional/i18n.md) |
| 账号管理 | `AUTH-01` | [auth.md](functional/auth.md) |
| 首次安装 | `INS-01` 至 `INS-05`、`INS-07` 至 `INS-22` | [install.md](functional/install.md) |
| 手工部署迁移 | `MIG-01` 至 `MIG-13` | [migrate.md](functional/migrate.md) |
| 版本更新 | `UP-01` 至 `UP-12` | [update.md](functional/update.md) |
| 版本升级与切换 | `SW-01` 至 `SW-16` | [switch.md](functional/switch.md) |
| 自定义验证包与后端合法性 | `CUS-01` 至 `CUS-25` | [custom.md](functional/custom.md) |
| 备份与恢复 | `BKP-01` 至 `BKP-14`、`RST-01` 至 `RST-20` | [backup-and-restore.md](functional/backup-and-restore.md) |
| 卸载 | `UNI-01` 至 `UNI-16` | [uninstall.md](functional/uninstall.md) |
| 重新初始化 | `REI-01` 至 `REI-13` | [reinit.md](functional/reinit.md) |
| 自动备份与回滚 | `RB-01` 至 `RB-08` | [rollback.md](functional/rollback.md) |
| 修复 | `REP-01` 至 `REP-11` | [repair.md](functional/repair.md) |
| Reconcile 与事务 | `REC-01` 至 `REC-05`、`TX-01` 至 `TX-04` | [reconcile-and-transactions.md](functional/reconcile-and-transactions.md) |
| 初始化系统与 Cgroup 准备 | `INIT-01` 至 `INIT-04` | [init.md](functional/init.md) |
| 安全与环境检查 | `SEC-01` 至 `SEC-03`、`ENV-01` 至 `ENV-04` | [security-and-environment.md](functional/security-and-environment.md) |
| 网络接管 | `NET-01` 至 `NET-16` | [network-takeover.md](functional/network-takeover.md) |
| 首次接管失联、超时回滚与重装 | `NET-17` | [initial-timeout.md](functional/initial-timeout.md) |
| Ubuntu Netplan 与 networkd 整机接管 | `NET-18` | [ubuntu-networkd.md](functional/ubuntu-networkd.md) |
| 单网卡 WAN 接管 | `NET-19` | [wan-only.md](functional/wan-only.md) |
| 整机接管与独立恢复实验 | `NET-20`、`NET-21` | [host-probe.md](functional/host-probe.md) |
| 宿主网络适配 | `HNET-01` 至 `HNET-08` | [hostnet.md](functional/hostnet.md) |
| 主机换源 | `MIR-01` 至 `MIR-13` | [mirror.md](functional/mirror.md) |
| 常用软件安装 | `SFT-01` 至 `SFT-07` | [software.md](functional/software.md) |
| 自定义前端 | `FE-01` 至 `FE-14` | [frontend.md](functional/frontend.md) |
| lkit 自身生命周期 | `SS-01` 至 `SS-13` | [self.md](functional/self.md) |
| Alpine / OpenRC 真实虚拟机 | `ALP-01` 至 `ALP-06` | [alpine.md](functional/alpine.md) |
| Debian / SysVinit 真实虚拟机 | `SVI-01` 至 `SVI-06` | [sysvinit.md](functional/sysvinit.md) |
| daemon 自动恢复 | `DAE-01` 至 `DAE-33` | [daemon.md](functional/daemon.md) |
| Landscape Terrain 防失联通道 | `FLR-01` 至 `FLR-44` | [协议与 e2e](../../flare/scenarios.md)、[协议栈调度](functional/flare.md) |

## 第二部分：systemd 兼容性 Smoke

systemd smoke 只验证 fake systemctl 无法证明的真实 manager 契约，不为每个业务场景
建立真实 systemd 副本，也不参与核心功能覆盖率。

三个后端的发行版范围、执行入口与验收边界见
[QEMU 服务管理后端验收](../qemu-service-managers.md)。Alpine/OpenRC 与 Debian/SysVinit
的 daemon 生命周期测试不代表完整网络接管已经验收。

| 领域 | 场景 ID | 文档 |
| --- | --- | --- |
| 真实 manager 与网络兼容性 | `SYS-01` 至 `SYS-08` | [systemd-smoke.md](systemd-smoke.md) |

## 第三部分：正式 Landscape 用户流程验收

真实业务验收在 QEMU 中安装固定摘要的官方 Landscape，通过正式 API 创建配置，
从独立 LAN 客户端验证业务结果，并执行离线备份恢复和整机重启。它覆盖配置实体的
真实导出与数据库重建；fixture API、替身数据库文件或服务管理器生命周期通过不能
替代这些断言。当前实现针对 Debian/systemd，其他后端的业务链保留明确缺口。

| 领域 | 场景 ID | 文档 |
| --- | --- | --- |
| 真实安装、业务配置与离线恢复 | `JNY-01` 至 `JNY-05` | [real-install-recovery.md](functional/real-install-recovery.md) |
| 从 lkit v0.6.2 直接升级 | `JNY-14` | [compat-14.md](functional/compat-14.md) |
| 旧版 Landscape 0.25.0 重新初始化 | `JNY-15` | [compat-15.md](functional/compat-15.md) |
| 跨越 0.25.1 配置生成分界 | `JNY-16` | [compat-16.md](functional/compat-16.md) |
| Landscape 连续两次升级 | `JNY-17` | [compat-17.md](functional/compat-17.md) |
| 拒绝直接降级与保护备份恢复 | `JNY-18` | [compat-18.md](functional/compat-18.md) |
| 升级断电、自动回滚与重试 | `JNY-19` | [compat-19.md](functional/compat-19.md) |
| 用候选版还原 lkit v0.6.2 旧备份 | `JNY-20` | [compat-20.md](functional/compat-20.md) |
| 直升 0.25.1 后用新版配置重新初始化 | `JNY-21` | [compat-21.md](functional/compat-21.md) |
| 升级下载期间断网与重试 | `JNY-22` | [compat-22.md](functional/compat-22.md) |
| 安装盘空间不足与重试 | `JNY-23` | [compat-23.md](functional/compat-23.md) |
| 升级和恢复期间 DHCPv4 获租与续租 | `JNY-24` | [compat-24.md](functional/compat-24.md) |
| 0.25.0 直接升级至 0.28.3 | `JNY-25` | [compat-25.md](functional/compat-25.md) |
| v0.6.2 原样接管后直接重新初始化 | `JNY-26` | [compat-26.md](functional/compat-26.md) |
| 0.28.3 升级至 0.29.2 的业务迁移 | `JNY-27` | [compat-27.md](functional/compat-27.md) |
| 跨版本升级后从保护备份还原 0.25.0 | `JNY-28` | [compat-28.md](functional/compat-28.md) |
| v0.6.2 拒绝不兼容的标签与公开版本间自升级 | `JNY-29` | [compat-29.md](functional/compat-29.md) |
| 重新初始化时改错 LAN 网段，失联后自动回滚 | `JNY-30` | [compat-30.md](functional/compat-30.md) |
| 空机克隆遇到同名网卡 MAC 不匹配 | `JNY-31` | [compat-31.md](functional/compat-31.md) |
| 保留数据卸载与异目录恢复 | `JNY-32` | [redeploy.md](functional/redeploy.md) |
| 手工安装迁移失败与重试 | `JNY-33` | [migrate-real.md](functional/migrate-real.md) |
| 空机恢复确认前断电与开机回滚 | `JNY-34` | [compat-34.md](functional/compat-34.md) |
| 空机恢复主动回滚后同机重试 | `JNY-35` | [compat-35.md](functional/compat-35.md) |
| 空机恢复启动失败与宿主网络恢复 | `JNY-36` | [compat-36.md](functional/compat-36.md) |
| 将 lkit v0.6.2 的外部备份导入空机 | `JNY-37` | [compat-37.md](functional/compat-37.md) |
| 单网卡 WAN 备份与空机恢复 | `JNY-38` | [compat-38.md](functional/compat-38.md) |
| 0.29.2 空机恢复后再次备份并恢复到第三台设备 | `JNY-39` | [compat-39.md](functional/compat-39.md) |
| 启动失败自动回滚后不重启直接重试 | `JNY-40` | [compat-40.md](functional/compat-40.md) |
| 空机恢复后升级 Landscape | `JNY-41` | [compat-41.md](functional/compat-41.md) |
| 空机恢复后重新初始化 | `JNY-42` | [compat-42.md](functional/compat-42.md) |
| 空机恢复后修复服务 | `JNY-43` | [compat-43.md](functional/compat-43.md) |
| 空机恢复后卸载并全新安装 | `JNY-44` | [compat-44.md](functional/compat-44.md) |
| 空机恢复后还原另一份历史备份 | `JNY-45` | [compat-45.md](functional/compat-45.md) |
| 0.29.2 全新安装与重启 | `JNY-46` | [compat-46.md](functional/compat-46.md) |
| 0.29.2 重新初始化与 DHCP 校验 | `JNY-47` | [compat-47.md](functional/compat-47.md) |
| 从升级保护备份恢复 0.28.3 | `JNY-48` | [compat-48.md](functional/compat-48.md) |
| 0.29.2 原地还原业务配置 | `JNY-49` | [compat-49.md](functional/compat-49.md) |
| 正式版密码重置能力检查与开发版改密 | `JNY-50` | [compat-50.md](functional/compat-50.md) |
| 交互式更新取消与重试 | `JNY-51` | [compat-51.md](functional/compat-51.md) |

## 当前优先缺口

优先补充能够改变发布判断的场景：

1. [`SS-07`](functional/self.md#ss-07)：`lkit self upgrade` 的目标文件 rename 失败
   分支仍只有单元覆盖，尚未接入完整 fixture 场景；SS-05、SS-06、SS-08 已有本地
   Release fixture 的 e2e 覆盖；
2. [`TX-03`](functional/reconcile-and-transactions.md#tx-03) 的 migrate/repair 恢复档、
   [`SEC-03`](functional/security-and-environment.md#sec-03) 的通用退出码 `6`、
   [`ENV-02`](functional/security-and-environment.md#env-02) 的命令级阻断级别。

**原生操作与真实 systemd 兼容性**由 systemd-nspawn smoke 覆盖提交及回执、
前端断开、拒绝运行中取消、daemon 崩溃后的前向恢复、daemon 不可用、可执行文件路径
删除及操作语言（[SYS-03](systemd-smoke.md#sys-03)，仅 CI/手动运行）。
`migrate` 的前端确认与 daemon 原生执行由 fixture E2E 覆盖
（[MIG-07](functional/migrate.md#mig-07)）；观察端断开、运行中拒绝取消和
四个事务崩溃窗口的恢复见 [MIG-10](functional/migrate.md#mig-10)。

发布流程性 smoke（`PUB-08` 生产 RustFS 真实发布后安装、
`LKR-01`/`LKR-04` 首次真实 Release 与公开安装）依赖发布环境，维持低频标注。

恢复类失败路径（RB-06、REP-04、REP-05、RST-03/05/08~12）已由 Rust workflow 故障注入与
Docker E2E 直接覆盖；`RB-07`（回滚后下次调用按事务 phase 幂等恢复的完整 CLI 故障现场）
已由 Docker E2E S8/S12 覆盖。

### 文档状态维护说明

各场景文件的 `状态` 取值只有四档：`已覆盖`/`部分覆盖`/`待补充`/`低频 smoke`。
新增或改名测试后必须同步更新对应场景的 `状态` 与 `证据` 行，避免文档滞后产生
虚假缺口。

现有 [发布、安装与成功切换](lifecycle.md)、[失败切换与自动回滚](rollback.md)和
[扩展 Docker 功能 E2E](extended.md)继续保存已落地场景的详细执行步骤。数据库级完整恢复
和空目录灾难重建不属于本版 backup/restore 范围；卸载见
[uninstall.md](functional/uninstall.md)。
