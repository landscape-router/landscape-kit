# 手工部署迁移

从非 lkit 安装格式（手工部署，如 `/root/.landscape-router`）迁移为 lkit 受管安装。
CLI 级 E2E 使用 landscape fixture 作为运行中的旧实例、fake systemctl 接管旧 unit，
见 [`migrate.rs`](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs)。

## MIG-01

**运行中的手工部署迁移（systemd 接管，完整 CLI）**

- 测试层：核心功能（E2E + 单元测试）
- 状态：`已覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、`migrates_manual_deployment_through_full_cli`（lkit-cli/tests/install_fixture_e2e/migrate.rs）
- 说明：fixture 实例运行中 → 迁移创建 `.lkb`（旧版本不升级）→ 停止旧 unit → 重建 release/data/current → 注册并启动新受管实例 → 完整健康检查后提交 complete 状态，旧目录不被修改。内联执行（`--test-runtime` 内联 runtime）。

## MIG-02

**systemd 旧 unit 识别与接管**

- 测试层：核心功能（E2E，fake systemctl）
- 状态：`已覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、`migrates_manual_deployment_through_full_cli`（lkit-cli/tests/install_fixture_e2e/migrate.rs）
- 说明：按 `ExecStart` 的 config 目录参数（`--config-dir` 或短形式 `-c`）匹配发现旧 unit → stop/disable（fake systemctl 按预置 `main.pid` 真实结束旧实例进程）→ 原件位于 `/etc/systemd/system` 时移入事务目录 → 新受管 unit 的 MainPID 指向迁移后的 release 二进制。

## MIG-03

**激活失败自动回滚并恢复旧 unit**

- 测试层：核心功能（E2E，fake systemctl）
- 状态：`已覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、`migrate_rolls_back_and_restores_legacy_unit_on_activation_failure`（lkit-cli/tests/install_fixture_e2e/migrate.rs）
- 说明：新实例启动即退出 → 自动回滚：注销新 unit、旧 unit 文件放回原位、清理新根、事务 `rolled_back`，CLI 退出码 `5`。

## MIG-04

**非交互确认、源目录校验与误选配置副本后重试**

- 测试层：核心功能（单元测试 + fixture E2E）
- 状态：`已覆盖`
- 证据：[迁移单元测试](../../../../lkit-cli/src/workflows/migrate/tests.rs) 的 `migrate_requires_yes_in_non_interactive`、`validates_source_directories`，[迁移 fixture](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs) 的 `migrates_manual_deployment_through_native_daemon`
- 说明：非交互模式要求 `--yes`。源目录必须是含特征文件的真实目录，不能是受管安装的 data。
  `--from` 误指向含 `landscape.toml` 的副本时，CLI 发现监听端口的进程使用其他配置目录，
  报出冲突 PID 并退出 `1`，不提交 daemon 操作、不创建事务或备份。旧实例保持运行，
  旧 unit 仍启用。改选实际配置目录后迁移成功。

## MIG-05

**迁移现场打包遇到 static 符号链接，整理文件后重试**

- 测试层：核心功能（fixture E2E + 单元测试）
- 状态：`已覆盖`
- 证据：[迁移 fixture](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs) 的 `migrate_retries_after_replacing_a_static_symlink_with_a_regular_file`、[打包单元测试](../../../../lkit-cli/src/release/repository/archive.rs) 的 `pack_static_zip_rejects_symlink_entry_and_preserves_target`
- 说明：即使旧目录已有 `static.zip`，迁移也从运行实例的 `static/` 现场打包。遇到
  `static/assets/theme.css` 符号链接时，CLI 指明出错文件并退出 `1`，事务为 `failed`，
  未发布 `.lkb`，未创建受管安装。原进程继续运行，旧 unit 内容和启用状态、配置、
  数据库、原压缩包、符号链接及其目标文件均保持不变。将链接替换为普通文件后，
  在同一目标目录重试成功，保留一份 `.lkb`，受管实例的静态目录与 `static.zip` 均包含该文件的内容。

## MIG-08

**无 config 参数的真实部署（裸二进制 + cgroup 反查）**

- 测试层：核心功能（单元测试 + 真实主机验证）
- 状态：`部分覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、`judges_external_landscape_without_config_args`（lkit-cli/src/service/process.rs）、`extracts_unit_name_from_cgroup`（lkit-cli/src/service/systemd.rs）
- 缺口：cgroup 反查完整链路只在真实 systemd 主机上可触发（单元测试的 fixture
  进程 cgroup 不含 `.service`），需在真实部署上验证；
- 说明：旧实例 cmdline 完全不带 config 参数（如 `ExecStart=/root/landscape-webserver`）
  时，实例识别回退到可执行文件身份（位于源目录内或文件名含
  `landscape-webserver`），导出 API 校验（`--from/landscape_api_token`）为最终防线；
  旧 unit 发现按实例 cgroup 反查所属 unit（已安装才接管），避免误停无关 unit。

## MIG-09

**旧安装器普通文件 unit 的接管（所有权冲突预清）**

- 测试层：核心功能（E2E）
- 状态：`部分覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、`native_migration_recovers_crashes_without_replaying_the_source_operation`（lkit-cli/tests/install_fixture_e2e/migrate.rs）
- 缺口：CI 覆盖同名普通文件在停服前中断后的恢复，完整接管成功仍需隔离验证。
- 说明：旧安装器把 unit 以普通文件直接写入受管路径 `/etc/systemd/system/landscape-router.service`
  时，systemd 注册的所有权保护会拒绝覆盖；实例识别已确认该 unit 属于旧部署
  （`ExecStart` 匹配源目录）后，切换阶段先 `stop` + `disable` 并把文件移入事务
  目录，再按「未注册」接管，成功后旧文件保留在事务目录、回滚放回原位。符号
  链接接管形态、其他 unit 名、无关文件不预清，仍由所有权保护阻断。

## MIG-10

**观察端断开与 daemon 崩溃恢复**

- 测试层：核心功能（fixture E2E + 隔离单元测试）
- 状态：`已覆盖`
- 证据：[迁移 fixture](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs) 的 `native_migration_recovers_crashes_without_replaying_the_source_operation`、[操作队列测试](../../../../lkit-cli/src/daemon_operations/tests.rs) 的 `migration_is_cancellable_only_while_queued_and_receipts_bind_the_target`
- 说明：领取后的操作拒绝取消；CLI Ctrl+C 退出 130，daemon 继续执行。停止前、激活后、提交状态后和回执前发生崩溃时，重启依据原事务回滚或确认提交，保持原 operation ID，不重跑迁移。

## MIG-06

**导出 API 支持检查（旧部署不支持时明确失败）**

- 测试层：核心功能（单元测试）
- 状态：`已覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、`classifies_missing_export_api_as_unsupported`（lkit-cli/src/backup/export.rs）
- 说明：`GET /api/v1/system/config/export` 返回 `404` 时迁移报 `ExportUnsupported`
  （部署的 Landscape 不提供 config export API，需先升级旧部署），与 `500` 等
  服务端故障（`ExportFailed`）区分；检查发生在创建事务之前，失败不留任何现场。

## MIG-07

**前端确认与 daemon 原生迁移**

- 测试层：核心功能（fixture E2E）
- 状态：`已覆盖`
- 证据：[migrate 命令](../../../commands/migrate.md)、[迁移 fixture](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs) 的 `migrates_manual_deployment_through_native_daemon`
- 说明：CLI 只读识别源实例并确认计划，提交结构化请求。daemon 校验源目录、进程和 unit 身份后创建备份、停止旧服务、重建并提交。回执不包含原始 argv 或环境变量。

## MIG-11

**旧 unit 恢复证据与幂等恢复**

- 测试层：隔离单元测试 + fixture E2E
- 状态：`已覆盖`
- 证据：[恢复测试](../../../../lkit-cli/src/workflows/migrate/rollback.rs) 的 `recovery_tests`、[迁移 fixture](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs) 的 `native_migration_recovers_crashes_without_replaying_the_source_operation`
- 说明：停止旧服务前持久化 active/enabled、原件路径和摘要。原件尚未移动或已经恢复时可重复恢复；内容冲突和损坏备份被拒绝，恢复失败保留可重试事务。

## MIG-12

**旧前台进程退出验证与等待超时**

- 测试层：fixture E2E
- 状态：`已覆盖`
- 证据：[迁移 fixture](../../../../lkit-cli/tests/install_fixture_e2e/migrate.rs) 的 `native_migration_requires_the_unmanaged_source_to_actually_exit`
- 说明：没有 unit 托管的旧进程由用户停止。daemon 等待时不创建 current、不杀死旧进程；进程退出后完成迁移，超时则回滚新根并保留旧实例，回执说明失败原因。

迁移 fixture 的准备等待预算包含前端源身份校验、daemon 复核与完整二进制备份，
与生产源进程停止期限分开。运行在普通 CI 用户下的原生成功场景使用隔离 runtime，
不因缺少 root 跳过；检查点等待失败输出持久化操作记录以区分执行失败与准备超时。

## MIG-13

**迁移提交前尽力官方对照与 `auto_probe` / `--no-probe` 控制**

- 测试层：单元、workflow
- 状态：`待补充`
- 证据：[`lkit migrate`](../../../commands/migrate.md)、[后端合法性与官方对照](../../../deployment/backend-legality.md)
- 说明：收编手工运行实例提交前按 `auto_probe` 尽力对照受信官方源，一致提交为 `official`，不一致提交为 `custom (mismatch)`，离线或 `--no-probe` 提交为 `custom (unverified)`。
