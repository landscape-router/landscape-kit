# 卸载场景

`lkit uninstall` 只卸载 landscape 安装根;lkit 地盘(`/root/.lkit/`)与 lkit 常驻
daemon 不属于卸载范围(见 [`lkit self`](self.md))。

## UNI-01

**systemd 模式卸载：停止、禁用、注销服务并清理受管文件**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[`lkit uninstall`](../../../commands/uninstall.md)、[生命周期 9. 卸载](../../../workflows/lifecycle.md#9-卸载)、
  `systemd_mode_unregisters_the_unit_but_not_lkit_daemon`（lkit-cli/src/workflows/uninstall/cleanup.rs）、
  `uninstalls_an_existing_installation_through_full_cli`（lkit-cli/tests/install_fixture_e2e/uninstall.rs）
- 说明：验证 stop → disable → 注销注册链接 → daemon-reload → 删除 landscape 根受管
  内容 → 事务 `committed`；保护 `.lkb` 落盘在 lkit 地盘 `backups/`，卸载成功后输出
  备份 ID 与保留物清单。

## UNI-02

**systemd 模式卸载：停止、disable 并注销受管服务后删除受管内容**

- 测试层：Rust workflow、CLI E2E
- 状态：`已覆盖`
- 证据：[`lkit uninstall`](../../../commands/uninstall.md#执行与提交)、
  `systemd_mode_unregisters_the_unit_but_not_lkit_daemon`（lkit-cli/src/workflows/uninstall/cleanup.rs）、
  `uninstalls_an_existing_installation_through_full_cli`（lkit-cli/tests/install_fixture_e2e/uninstall.rs）

## UNI-03

**非交互模式缺少 `--yes` 时返回参数错误 `2`，不创建事务、不写文件**

- 测试层：CLI、CI fixture E2E
- 状态：`已覆盖`
- 证据：[终端确认](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)、[`lkit uninstall`](../../../commands/uninstall.md)、[输出与退出码](../../../commands/output-and-exit-codes.md)、
  `requires_yes_in_non_interactive_mode`（lkit-cli/src/workflows/uninstall/mod.rs）
- 说明：`--yes` 覆盖卸载计划、数据处理方式与网络接管警告确认。

## UNI-04

**保护 `.lkb` 创建失败时阻断卸载，服务与现场保持不变**

- 测试层：Rust workflow、CI fixture E2E
- 状态：`已覆盖`
- 证据：[移走 API token 后卸载失败，放回后重试成功](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)、[`lkit uninstall`](../../../commands/uninstall.md#卸载前检查)、
  `blocks_without_allow_no_backup_when_protection_fails`（lkit-cli/src/workflows/uninstall/mod.rs）
- 说明：事务未创建或标记 `failed`，已提交安装不被破坏。

## UNI-05

**`--allow-no-backup` 跳过保护备份并记录 `no_backup: true`**

- 测试层：Rust workflow、Docker E2E
- 状态：`部分覆盖`
- 证据：[事务与中断恢复](../../../deployment/transactions-and-recovery.md)、
  `continues_with_allow_no_backup_when_protection_fails`（lkit-cli/src/workflows/uninstall/mod.rs）
- 说明：Rust 层已覆盖保护备份失败后 `--allow-no-backup` 继续并记录 `no_backup: true`；
  Docker E2E 无卸载 `--allow-no-backup` 场景，卸载事务的 `no_backup` 标志无 CLI 层断言。

## UNI-06

**默认卸载删除 landscape 根受管内容，lkit 地盘保留 `config.toml`、`backups/` 与目录结构**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[卸载语义](../../../deployment/layout-and-state.md#卸载语义)、
  `uninstalls_none_mode_and_keeps_the_lkit_territory`（lkit-cli/src/workflows/uninstall/cleanup.rs）、
  `uninstalls_an_existing_installation_through_full_cli`（lkit-cli/tests/install_fixture_e2e/uninstall.rs）
- 说明：删除 landscape 根的 `releases/`、`data/`、`service/` 与 `current`；lkit 地盘
  `config.toml` 内容逐字节不变，保护 `.lkb` 保留在 `backups/`；本安装的事务与日志在
  卸载完成后清理（`transactions/`、`logs/` 目录本身保留），见[卸载语义](../../../deployment/layout-and-state.md#卸载语义)。

## UNI-07

**`--keep-data` 保留 landscape 根 `data/`，排队的重复卸载不得删除保留数据**

- 测试层：Rust workflow、CI fixture E2E
- 状态：`已覆盖`
- 证据：[`lkit uninstall`](../../../commands/uninstall.md#清理选项)、
  `keep_data_preserves_data_and_removes_the_rest`（lkit-cli/src/workflows/uninstall/cleanup.rs）、
  [双终端卸载](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)
- 说明：`install-state.json` 被删除；再次 `lkit install` 视为全新首次安装。
- 说明：终端 A 用 `--keep-data` 交互卸载，英文提示保留整个 `data/`（含数据库和 API token），
  不出现永久删除警告。停服前终端 B 确认默认卸载的永久删除警告。B 排队期间服务 PID、
  安装状态和用户数据保持不变。A 提交后 B 提示找不到安装，以 1 退出且没有关联事务。
  核对两个任务各自的回执、唯一的提交事务和保留数据，再通过原 daemon 按 ID 校验 A 的保护备份。

## UNI-08

**网络接管特征（宿主网络服务被 stop/disable/mask）警告后仍可继续卸载**

- 测试层：Rust workflow、CLI fixture E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[`lkit uninstall`](../../../commands/uninstall.md#卸载前检查)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)
- 说明：检测接管特征（交互模式以确认提示呈现，确认后继续）不阻断；卸载后宿主网络
  服务保持现状，由用户自行恢复。

## UNI-09

**卸载中断后下次命令前向完成，不自动回滚**

- 测试层：Rust workflow
- 状态：`已覆盖`
- 证据：[中断恢复](../../../deployment/transactions-and-recovery.md)、
  `recovers_interrupted_uninstall_by_forward_completion`（lkit-cli/src/deployment/transaction/recovery.rs）
- 说明：在 `stopping` 或 `activating` 阶段中断（恢复共用同一前向完成分支），daemon 重启后
  继续完成注销、删除与提交；`preparing` 阶段中断标记 `failed` 并保留现场。
- 缺口：恢复再次失败（保留未完成事务并重试）的分支无专门用例。

## UNI-10

**卸载成功后同一 landscape 根可再次执行全新首次安装**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[`lkit uninstall`](../../../commands/uninstall.md#执行与提交)、
  Docker E2E S7/S2（scripts/docker/lifecycle/run-scenarios.sh：卸载后安装 latest 根与 export 根）
- 说明：`install-state.json` 不存在后 `lkit install` 按 FirstInstall 处理并成功；卸载
  完成路径清理历史事务与日志，保留本次卸载的提交依据。

## UNI-11

**未安装或状态损坏时拒绝卸载**

- 测试层：Rust workflow、CLI
- 状态：`已覆盖`
- 证据：[`lkit uninstall`](../../../commands/uninstall.md)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)
- 说明：发起卸载时缺少安装状态，CLI 返回参数错误 `2`，不提交任务。状态损坏时以非零
  退出码拒绝卸载，保留配置与安装现场。若安装在任务排队期间被移除，执行时返回 `1`，
  见 [UNI-07](#uni-07)。

## UNI-12

**卸载不影响 lkit 常驻 daemon；lkit 地盘与 daemon 生命周期分离**

- 测试层：Rust workflow、CLI E2E
- 状态：`部分覆盖`
- 证据：[`lkit self`](self.md)、[安装布局与状态](../../../deployment/layout-and-state.md)、[双终端卸载](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)、
  `systemd_mode_unregisters_the_unit_but_not_lkit_daemon`（lkit-cli/src/workflows/uninstall/cleanup.rs）
- 说明：daemon 已注册运行时卸载 landscape：`lkit.service` 保持注册与运行，pidfile 存活；
  daemon 恢复循环在无未完成事务时无动作。移除 daemon 使用 `lkit self remove`。
- 说明：双终端卸载后检查原 daemon PID 并通过本机接口校验保护备份。
- 缺口：双终端场景直接启动 daemon，未验证服务管理器中的 daemon 注册及后续 `self remove`。

## UNI-13

**控制台 Uninstall 面板确认、委托与结果展示（暂隐藏，代码保留）**

- 测试层：控制台集成测试
- 状态：`部分覆盖`
- 证据：[Ratatui 管理控制台](../../../interaction/console.md)
- 说明：面板当前从侧栏隐藏（`Menu::ALL` 中 `Self::Uninstall` 注释保留），只经 CLI
  `lkit uninstall` 使用；面板渲染、确认层与委托的 Rust 单测保留并通过，重新启用后
  需补充 TUI 端到端场景。确认层展示版本、数据损失范围、保留物（lkit 地盘）与网络
  接管警告；确认上下文绑定根目录、版本、state 摘要和卸载选项，提交前重新校验；
  daemon 原生执行，前端观察持久化回执并显示备份 ID 与保留物。裸确认标志不能绕过校验。

## UNI-14

**daemon 原生卸载与 keep-data 中断恢复**

- 测试层：隔离单元、CI fixture E2E
- 状态：`部分覆盖`
- 证据：[uninstall fixture](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)、[操作回执校验](../../../../lkit-cli/src/daemon_operations/tests.rs)
- 说明：停止阶段、安装 state 删除后和结果写回前注入 daemon 崩溃。恢复保持 data 内容、原操作 ID 和原事务 ID；committed 回执保留并可查询，领取后的取消被拒绝。
- 缺口：三种服务后端的恢复失败重试矩阵。

## UNI-15

**卸载中途反悔或确认期间另一终端已升级**

- 测试层：CI fixture E2E
- 状态：`已覆盖`
- 证据：[逐步拒绝确认](../../../../lkit-cli/tests/install_fixture_e2e/uninstall.rs)、[升级后提交过期确认](../../../../lkit-cli/tests/install_fixture_e2e/switch.rs)
- 说明：默认卸载时逐步拒绝卸载计划、数据删除或宿主网络警告。`--keep-data` 下拒绝英文保留提示，或确认中文保留提示后拒绝宿主网络警告。中文提示明确保留整个 `data/`（含数据库和 API token），不出现永久删除警告。
- 说明：拒绝任一步都不入队、不创建事务或备份，保留运行实例、用户数据与接管状态。另一终端完成版本切换后，旧确认提交到 daemon 时失败，不创建卸载事务或停止新服务。

## UNI-16

**卸载后在旧终端继续切换、修复或备份**

- 测试层：Docker E2E
- 状态：`已覆盖`
- 证据：[Docker S7](../../../../scripts/docker/lifecycle/run-scenarios.sh)
- 说明：命令返回 2 并提示缺少安装，保护备份不变，不创建新事务或重建安装状态，随后可正常安装。
