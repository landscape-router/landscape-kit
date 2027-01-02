# 备份与恢复

## BKP-01

**运行中的 systemd 实例创建手工 minimal 备份**

- 测试层：CLI fixture E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[backup 命令](../../../commands/backup.md)、[`.lkb` 规格](../../../backup/lkb-and-rollback.md)、[S10 手工备份与恢复](../../../../scripts/docker/lifecycle/run-scenarios.sh)
- 说明：通过导出 API 创建 `auto: false` 备份，断言版本、架构、remark、归档内容（含 `static.zip`）和 `0600` 权限。

## BKP-02

**受管实例创建备份，导出失败时不留下最终文件**

- 测试层：CLI fixture E2E、Rust 命令层
- 状态：`已覆盖`
- 证据：[backup create](../../../commands/backup.md#backup-create)、`create_writes_manual_backup_without_any_service_manager`、`create_export_failure_leaves_no_final_file`（lkit-cli/src/commands/backup/）、`read_api_token` 单测（lkit-cli/src/backup/export.rs）
- 说明：命令层覆盖导出 API、token、归档自校验和导出内容。HTTP 500、空或非法 TOML、配置或 API 版本不匹配时不发布 `.lkb`。工作流测试使用 `rejects_invalid_exports_without_publishing_a_manual_snapshot` 验证配置错误不会输出凭据。
- 证据：[`unfinished_transactions_block_without_recovery_or_service_calls`](../../../../lkit-cli/src/commands/backup/create.rs) 验证 restore、uninstall 与等待确认的 reinit 事务阻断创建，服务管理器方法禁止调用，事务字节、state、current 和恢复现场保持不变，daemon 不在线也不代为恢复。

## BKP-03

**列出、查看和验证内部或外部 `.lkb`**

- 测试层：CLI fixture E2E、Rust 单元、Docker E2E
- 状态：`已覆盖`
- 证据：[backup list、show 与 verify](../../../commands/backup.md#backup-list)、[容器格式](../../../backup/lkb-and-rollback.md#容器格式-v1)、`list_marks_symlinks_and_unsafe_permissions_invalid`、`list_marks_content_incomplete_backups_invalid`（lkit-cli/src/commands/backup/）、`offline_only_accepts_external_copies`、`missing_daemon_rejects_managed_backup_catalog`、Docker E2E S10
- 说明：CLI `backup list` 保持完整校验（checksum + 安全解包检查必需条目），验证损坏 checksum、header、路径逃逸、符号链接和权限不安全文件不会被误报为有效；Docker E2E S10 覆盖 list/show/verify 成功路径。控制台列表只读元数据（见 BKP-11）。托管检查依赖 daemon，外部副本可离线校验，父目录别名不能绕过托管目录限制。

## BKP-04

**备份输出原子写入且拒绝覆盖既有文件**

- 测试层：Rust 单元测试、CLI 夹具 E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[导出规则](../../../commands/backup.md#backup-export)、[创建前检查与冲突处理](../../../../lkit-cli/src/commands/backup/create.rs)、[下载与副本写入](../../../../lkit-cli/src/commands/backup/export.rs)、[多终端导出重试](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：相对路径按工作目录解析，拒绝已有文件、符号链接、托管目录和缺失父目录。长度或摘要不匹配时清理临时文件，写入期间遇到同名文件时保留对方文件。中断下载后按同一备份 ID 重新导出，核对副本内容、`0600` 权限以及托管备份和任务数量。
- 证据：[Docker S10](../../../../scripts/docker/lifecycle/run-scenarios.sh) 在导出卷空间不足时验证源备份不变、无残留副本，释放空间后按原路径重试并校验。
- 证据：[创建并导出](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs) 验证输出文件已存在、父目录缺失或输出路径以 `/`、`/.` 结尾时不提交创建任务、不覆盖文件，修正后只创建一份托管备份。创建和导出到不存在的 `copies/` 或 `exports/` 时返回 `2`，不留下同名普通文件。向有效副本路径末尾追加 `/` 后，`show`、`verify` 和 `restore` 均返回 `2`，任务、事务和托管备份数量不变。

## BKP-05

**手工备份备注：`--remark`、交互输入与校验**

- 测试层：隔离单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[backup create](../../../commands/backup.md#backup-create)、[备注解析](../../../../lkit-cli/src/commands/backup/create.rs)、[备注校验](../../../../lkit-cli/src/backup/lkb/write.rs)、[终端输入和副本检查](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：`--remark` 优先；非交互或无法打开终端时缺省为空；超过 256 字符或含控制字符时返回参数错误 `2`。
- 说明：通过 PTY 输入 257 个字符后拒绝创建。重新输入有效备注，使用 `backup show --file` 核对导出副本中的备注。

## BKP-06

**`verify` 拒绝缺失必需条目的残缺备份**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[backup show 与 backup verify](../../../commands/backup.md#backup-show-与-backup-verify)、`rejects_backups_missing_required_entries`、`rejects_directory_entry_named_static_zip`（lkit-cli/src/backup/lkb/read.rs）、`verify_checks_config_and_rejects_incomplete_archives`（lkit-cli/src/commands/backup/）、`creates_verifies_and_extracts_backup`（解包目录/文件权限断言）
- 说明：归档缺少 `landscape-webserver`、`landscape_init.toml`、`static.zip`（或非普通文件）、`static`、`geo_tmp` 任一必需条目时 verify 返回失败。校验和正确的历史归档仍会报告空配置、无效 UTF-8、TOML 错误或版本冲突。校验流式读取条目，不写临时解包目录。恢复时解包目录与文件的权限分别为 `0700` 和 `0600`。

## BKP-07

**`list` 对权限/所有者不安全与符号链接条目显示 invalid 并返回失败**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[backup list](../../../commands/backup.md#backup-list)、`list_marks_symlinks_and_unsafe_permissions_invalid`（lkit-cli/src/commands/backup/）
- 说明：权限宽于 `0600`、非 root 所有以及符号链接形式的 `.lkb` 条目标记 invalid 并计入失败；符号链接不被跟随。

## RST-01

**从 `.lkb` 恢复同版本现有 systemd 安装**

- 测试层：CI fixture E2E、真实 Debian/systemd QEMU
- 状态：`已覆盖`
- 证据：[restore 命令](../../../commands/restore.md)、[原生恢复 fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)、[JNY-02](real-install-recovery.md#jny-02)
- 说明：恢复前自动创建保护备份；目标 release、空 data、初始化配置、服务身份和健康检查全部成功后等待网络确认。等待期间安装 state 保持原字节，确认后提交并关联原 restore 事务。

## RST-02

**恢复到较低或较高版本，不受 switch 升级方向限制**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[restore 命令](../../../commands/restore.md)、`restores_cross_version_with_systemd`（lkit-cli/src/workflows/restore/mod.rs）、[S13 systemd 跨版本 restore](../../../../scripts/docker/lifecycle/run-scenarios.sh)
- 说明：Rust 工作流测试覆盖跨版本恢复；Docker E2E S13 用早期版本备份降级恢复（5.0.0 → 2.0.0），断言事务 `from_version`/`target_version`、保护备份、`config.toml` 来源记录不变，恢复后 state 资产身份与备份内容一致。

## RST-03

**目标恢复激活或健康检查失败时自动恢复原状态并返回 `5`**

- 测试层：Docker E2E
- 状态：`已覆盖`
- 证据：[失败与恢复](../../../commands/restore.md#失败与恢复)、[S11 restore 激活失败自动回滚](../../../../scripts/docker/lifecycle/run-scenarios.sh)
- 说明：用 `delayed-ready` 版本（启动延迟 2500ms）创建备份，restore 改用 2000ms 启动超时的运行时，激活超时失败后 systemd 模式内联回滚：原 `current`、state、unit、enabled/active、resolv.conf 和数据全部恢复，事务标记 `rolled_back`，返回退出码 `5`；保护备份仍被创建并记录。

## RST-04

**保护备份失败时默认阻断，显式 `--allow-no-backup` 才能继续**

- 测试层：CLI fixture E2E、Rust workflow
- 状态：`已覆盖`
- 证据：[恢复前检查](../../../commands/restore.md#恢复前检查)、[保护备份阻断与授权单测](../../../../lkit-cli/src/workflows/restore/state.rs)、[终态写入与副本清理单测](../../../../lkit-cli/src/workflows/restore/backup.rs)、[`restore_retries_with_protection_after_fixing_export_token_permissions`](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：导出失败时默认阻断且现场不变。单测核对按 ID 直接引用的受管备份内容不变。指定 `--allow-no-backup` 继续恢复外部文件时，事务记录 `no_backup: true`、`backup: null`，原文件与事务副本均保留。该授权不跳过目标校验或恢复后的网络确认。
- 说明：导出令牌权限为 `0600` 时，按同一备份 ID 连续恢复三次，每次都返回 `1`，独立的操作回执指出权限上限为 `0400`。每个失败事务都记录目标备份，未生成保护备份。逐次核对安装状态、`current`、数据库内容、备份后写入的标记和服务 PID 不变。改回 `0400` 后按原 ID 重试，新事务经网络确认提交，标记消失，`backup verify` 校验其保护备份。
- 说明：Fixture e2e 的 `restore` 分片在每次失败后和重试提交后各输出一行 `restore-protection-copies`。四次均要求所有失败事务的 `target-backup.lkb` 已缺失，`bytes_by_attempt` 按失败顺序全部为 `null`，`retained_copies` 和 `retained_bytes` 均为零。原备份长度（`source_bytes`）和 SHA-256 保持不变。逐次核对失败事务记录的目标路径和摘要，成功事务的副本单独校验，内容须与原备份一致。
- 说明：单测模拟写入终态失败，要求事务保持 `preparing` 并保留副本。清理拒绝替换文件及软硬链接，保留原始失败原因并报告清理错误。副本已删除时重复清理成功。

## RST-05

**restore 中断后按 phase 恢复，回滚失败返回 `6` 并保留诊断现场**

- 测试层：Rust 事务测试、CI fixture E2E
- 状态：`已覆盖`
- 证据：[事务中断恢复](../../../deployment/transactions-and-recovery.md#中断恢复)、[原生恢复 fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)、[目录移动与重试单元测试](../../../../lkit-cli/src/workflows/restore/confirmation_tests.rs)、[旧格式事务回滚单测](../../../../lkit-cli/src/workflows/restore/rollback.rs)
- 说明：fixture 在目标激活后中断 daemon，重启后恢复原 data、current 和 state，事务标记 `rolled_back`。结束 CLI 观察不会触发回滚。单测覆盖移回 data 后中断重试，以及旧格式事务在服务启动后遇到 `current` 被目录占用的情况。后者必须在恢复链接时失败，保留原数据并标记 `failed`。
- 证据：[`native_restore_retries_rollback_after_service_start_failure`](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs) 用目录占用模拟服务的日志路径，目标服务和自动回滚后的原服务均无法启动。CLI 返回 `6`，原操作保持 `recovering`，事务保持 `rolling_back`。连续两轮调度中，删除保护备份的请求保持排队。核对原安装状态及其快照、目标副本和保护备份摘要、`data-recovery.json` 和已移回的原数据库。
- 说明：取消排队请求并移除日志路径障碍后，同一 daemon 自动重试，原事务进入 `rolled_back`，原操作以 `failed` 和退出码 `5` 结束。两份备份均不含模拟数据库，重试前后核对备份之后写入的数据、`current` 和保护备份数量。原服务恢复运行后可通过 daemon 再次创建备份。

## RST-06

**损坏、架构不匹配或缺少必要内容的备份在停止服务前拒绝**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[恢复前检查](../../../commands/restore.md#恢复前检查)、[BackupMetadata Schema v1](../../../backup/lkb-and-rollback.md#backupmetadata-schema-v1)、`rejects_tampered_files`、`rejects_escaping_tar_entries`、`rejects_backups_missing_required_entries`（lkit-cli/src/backup/lkb.rs）
- 说明：损坏 checksum、header、路径逃逸、符号链接和权限不安全文件不会被误报为有效；架构不匹配与归档缺少必要条目时拒绝，且不停止服务、不改变 current。
- 证据：[外部副本恢复](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs) 检查权限过宽和未复制完整的文件，拒绝时原数据、服务进程、安装状态及备份数量不变。

## RST-07

**systemd 恢复提交完整验证状态**

- 测试层：CLI fixture E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[激活与提交](../../../commands/restore.md#激活与提交)、`restores_cross_version_with_systemd`（lkit-cli/src/workflows/restore/mod.rs）
- 说明：Rust 工作流测试断言提交 `initialization.status: complete`、`service.verified: true`。

## RST-08

**确认拒绝或缺 `--yes` 时不创建事务、不改变现场**

- 测试层：Rust 工作流、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[恢复前检查](../../../commands/restore.md#恢复前检查)、[事务 schema](../../../deployment/transactions-and-recovery.md)、[交互拒绝和非交互缺少确认](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：非交互缺 `--yes` 时，`--file` 指向父目录不存在的路径、截断副本、完整副本或托管目录中的文件，以及 daemon 离线时按有效托管 ID 恢复，均返回参数错误 `2` 并提示缺少 `--yes`。用临时 Unix 套接字验证 CLI 不连接 daemon 查询语言。补上 `--yes` 后，截断副本返回 `1` 并提示文件过短。
- 说明：拒绝时无操作回执、无新增事务或保护备份，安装状态、`current`、备份后写入的数据及服务 PID 均不变。空机缺任一确认参数时，提示同时列出 `--yes` 和 `--accept-network-config`。

## RST-09

**激活失败触发内联自动回滚并提交原状态**

- 测试层：Rust 工作流、Docker E2E
- 状态：`已覆盖`
- 证据：[失败与恢复](../../../commands/restore.md#失败与恢复)、`rollback_restores_previous_data_from_transaction_dir`（lkit-cli/src/workflows/restore/rollback.rs）、[S12 restore 中断后 phase 恢复](../../../../scripts/docker/lifecycle/run-scenarios.sh)
- 说明：激活失败后自动回滚优先用事务目录中的 `previous-data`、`previous_current` 与 state 恢复原安装；恢复成功事务标记 `rolled_back`。

## RST-10

**备份 ID 格式错误、托管备份已移出或 `static.zip` 非普通文件时拒绝恢复**

- 测试层：Rust 单元、CI fixture E2E
- 状态：`已覆盖`
- 证据：[`lkit restore` 命令格式](../../../commands/restore.md)、[`.lkb` 校验](../../../backup/lkb-and-rollback.md)、[`rejects_malformed_backup_ids_before_creating_a_transaction`](../../../../lkit-cli/src/workflows/restore/backup.rs)、[`rejects_directory_entry_named_static_zip`](../../../../lkit-cli/src/backup/lkb/read.rs)、[`moved_backup_rejects_filename_and_stale_id_then_restores_by_file`](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：`--backup` 非 `YYYYMMDD-HHMMSS-8hex` 格式返回参数错误 `2` 且不创建事务；`static.zip` 为目录条目时解包校验拒绝，restore 不会继续。
- 说明：备份移到托管目录外后，向 `--backup` 传入带 `.lkb` 的文件名返回 `2`，传入原 ID 返回 `1` 并提示无法读取本地备份。两次均不提交任务、不创建事务或保护备份，安装状态、`current`、Geo 缓存和服务 PID 不变。改用 `--file` 并确认网络后，核对提交的备份 ID 和恢复的 Geo 缓存内容。

## RST-11

**非交互 `--yes` 确认开始恢复，不触发 TTY 确认**

- 测试层：Rust 工作流
- 状态：`已覆盖`
- 证据：[`lkit restore`](../../../commands/restore.md)、`restore_proceeds_with_non_interactive_yes`（lkit-cli/src/workflows/restore/mod.rs）
- 说明：`--non-interactive --yes` 时开始恢复的确认以 `--yes` 代替，不再调用 `/dev/tty`；应用备份后的网络确认仍需显式完成。

## RST-12

**同版本 restore 失败回滚恢复原 release 内容**

- 测试层：Rust 工作流
- 状态：`已覆盖`
- 证据：[失败与恢复](../../../commands/restore.md#失败与恢复)、`same_version_rollback_restores_the_original_release`（lkit-cli/src/workflows/restore/mod.rs）
- 说明：同版本 restore 激活失败时，被移入事务目录 `replaced-release` 的原 release 被移回；回滚后磁盘二进制/静态资源与回滚前一致，`verify_current_backend` 通过。

## RST-13

**控制台恢复确认绑定安装身份与备份内容**

- 测试层：Rust 单元、CI Fixture E2E
- 状态：`已覆盖`
- 证据：[恢复入口](../../../../lkit-cli/src/commands/restore.rs)、[控制台测试](../../../../lkit-cli/src/console/tests/backup.rs)、[原生恢复 fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)、[`console_restore_rejects_stale_confirmations_then_retries`](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：TUI 展示数据损失范围并传递类型化确认上下文；提交时验证安装身份、备份 ID 与摘要，备份被替换则拒绝。裸 `--console-confirmed` 不能绕过确认；daemon 不打开终端。
- 说明：已安装实例在真实终端中从备份详情自动校验进入恢复确认。核对数据丢失警告、保护备份默认选项和网络确认提示。发生冲突后重新打开详情并确认，核对新安装身份、目标备份 ID 和 SHA-256。等待网络确认时 Geo 缓存来自目标备份，安装状态仍是恢复前的内容。确认后核对同一事务提交、服务运行和保护备份校验结果。

## BKP-08

**控制台创建备份：备注输入、TUI 内执行与进度弹窗**

- 测试层：Rust 单元（console）、CI Fixture E2E
- 状态：`已覆盖`
- 证据：[交互控制台](../../../interaction/console.md)、`backup_create_runs_in_console_with_progress_dialog`（lkit-cli/src/console/tests/backup.rs，断言创建对话框渲染、备注逐字符输入、Enter 启动控制台内创建 后台线程、进度弹窗显示阶段文案）
- 说明：Enter 打开创建对话框，显示最小配置快照范围和备注输入框。备注最多 256 字符，可留空。Esc 取消，Enter 提交后通过 `create_managed` 请求 daemon 创建备份，居中弹窗显示导出、归档和落盘阶段。
- 证据：[终端夹具](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs) 在已安装实例输入备注并提交，核对成功提示、列表中的备注和唯一的托管文件。删除后在同一终端再次创建，另一终端可打开并校验。

## BKP-09

**switch、repair 与 restore 的保护快照带固定备注**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[`.lkb` 备份与回滚](../../../backup/lkb-and-rollback.md)、`restores_cross_version_with_systemd`（断言恢复后保护备份存在，lkit-cli/src/workflows/restore/mod.rs）、Docker E2E S10/S11/S13（断言 restore 创建保护备份并记录在事务中）
- 说明：保护快照 `auto: true` 且备注为固定本地化文案（`switch 前自动备份`、`repair 前自动备份`、`restore 前自动保护备份`）；Docker E2E 已断言保护备份存在，备注值由 Rust 工作流直接构造时以 `tr!` 生成。
- 缺口：Docker E2E 未断言保护备份的 remark 具体值（仅断言存在）。

## RST-14

**原生 restore 全屏页显示持久化阶段与独立结果文案**

- 测试层：Rust 单元（presentation/screens）、CI Fixture E2E
- 状态：`部分覆盖`
- 证据：[恢复规格](../../../commands/restore.md)、[操作观察器](../../../../lkit-cli/src/interaction/presentation/operation.rs)、[恢复页面](../../../../lkit-cli/src/interaction/presentation/screens/restore.rs)、[原生恢复 fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：前端观察持久化操作记录，映射准备、停止服务、激活和健康检查四步进度；恢复页独立显示进行中、成功与失败标题。页面单元验证步骤 Gauge 和结果措辞；fixture 验证原生恢复提交及崩溃后的原操作回执。
- 证据：[终端夹具](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs) 核对全屏失败标题和 daemon 回执中的拒绝原因，重试后从全屏等待页打开网络确认层并提交。
- 缺口：真实终端未逐阶段断言四步进度条。

## BKP-10

**备份创建进度：文件数上报与 CLI 内联进度条**

- 测试层：Rust 单元（lkb、presentation、commands）
- 状态：`已覆盖`
- 证据：[创建顺序与存放](../../../backup/lkb-and-rollback.md#创建顺序与存放)、`reports_file_count_progress_while_creating`（lkit-cli/src/backup/lkb.rs，断言归档事件数与总数一致：固定 3 个文件 + 目录树文件数，最后事件为落盘校验）、`renders_step_progress_with_test_backend`（lkit-cli/src/interaction/presentation.rs，断言 `N/M files` 百分比 Gauge）、`backup create` 交互终端 stderr 内联进度（lkit-cli/src/commands/backup/）
- 说明：归档按文件数上报进度（导出配置 → 归档 N/M，订阅不传输文件名 → 落盘校验），CLI 在交互终端用 2 行内联 Gauge 显示（如 `50% 3 / 6 files`），非终端或 `--non-interactive` 不显示；进度不影响退出码与输出。
- 缺口：真实慢速终端上的内联渲染刷新频率未做 E2E 断言。

## BKP-11

**控制台备份列表快速读取：只读 header 与 metadata，不校验归档体**

- 测试层：Rust 单元（lkb、commands）
- 状态：`已覆盖`
- 证据：[交互控制台](../../../interaction/console.md)、`streamed_metadata_reader_skips_the_archive_but_keeps_header_checks`（lkit-cli/src/backup/lkb.rs）、`metadata_list_mode_reads_only_the_metadata_region`（lkit-cli/src/commands/backup/，断言 `BackupListCheck::Metadata` 只读 header+JSON：归档体被篡改仍可展示，结构性损坏标记 invalid；`Full` 模式两者都拒绝）
- 说明：控制台列表通过 `read_backup_metadata_streamed` 只读 32 字节 header 与 `json_len` 字节 metadata JSON（流式，不读 1 MiB 零填充与归档体），切换面板几乎瞬时；完整校验保留给详情页 V 与 restore 流程。CLI `backup list` 仍使用完整校验。

## BKP-12

**删除备份：CLI 确认语义、文件校验与控制台删除层**

- 测试层：Rust 单元（commands、console）、CI fixture E2E
- 状态：`已覆盖`
- 证据：[`backup delete`](../../../commands/backup.md#backup-delete)、`deletes_a_valid_backup_file`、`refuses_unsafe_or_missing_backups_on_delete`、`delete_requires_yes_in_non_interactive_mode`、`delete_rejects_malformed_ids_before_submitting`（lkit-cli/src/commands/backup/）、`backup_delete_waits_for_daemon_and_does_not_resubmit_on_enter`、`backup_delete_esc_cancels_confirmation`（lkit-cli/src/console/tests/backup.rs）
- 说明：`backup delete` 只接受格式合法的备份 ID；目标必须是 root 所有、权限不宽于 `0600` 的普通文件（符号链接与权限不安全条目拒绝删除，不跟随链接）；交互模式要求输入 `yes` 确认、`--yes` 跳过、非交互缺 `--yes` 返回参数错误 `2`，删除前持安装锁。控制台列表/详情按 D 打开删除确认层（展示 ID、版本与永久删除提示），按 Enter 向 daemon 提交删除任务，等待期间再次按 Enter 不会重复提交。任务成功后自动刷新列表。在确认层按 Esc 可取消。
- 说明：单元测试验证 `rolling_back` 引用的保护备份和准备中的恢复目标均拒绝删除；事务终结后允许删除，事务损坏时保留备份。恢复周期释放安装锁不解除引用保护。
- 证据：[终端删除](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs) 验证非交互缺少授权、空输入、`y`、`no` 与完整 `yes`。拒绝时备份字节和操作清单不变。[恢复等待期间](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs) 从另一终端取消排队的保护备份删除请求，取消命令返回 `0`，原删除命令返回 `130`。确认恢复后核对文件，再显式删除。


## RST-15

**daemon 直接执行恢复并持久化结果**

- 测试层：CI fixture E2E
- 状态：`部分覆盖`
- 证据：[restore fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)、[restore 契约](../../../commands/restore.md)
- 说明：断言原生 restore 操作、v14 事务与目标备份副本；目标启动后等待网络确认，保留原已提交 state，确认后才提交成功，不请求仓库资产。等待期间 backup create 拒绝且不修改事务或创建备份。
- 缺口：OpenRC／SysVinit 完整恢复矩阵。

## RST-16

**确认后备份或安装状态变化时拒绝执行**

- 测试层：隔离单元、CI fixture E2E
- 状态：`已覆盖`
- 证据：[restore fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)、[请求校验](../../../../lkit-cli/src/daemon_operations/tests.rs)、[`console_restore_rejects_stale_confirmations_then_retries`](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：拒绝数据损失提示时不提交操作。通过 `--backup` 选择托管备份后，在两次交互确认之间将其换成同版本的另一份有效快照，daemon 报告备份已变更。通过 `--file` 选择托管目录外的副本后，在同一阶段用过短的文件替换副本，失败回执须指向外部路径、保留原备份 ID 并报告文件过短。两种替换均不创建事务、不修改 state。
- 说明：请求校验拒绝缺失摘要和相对路径，排队取消不读取备份。
- 说明：停在 TUI 恢复确认层时，另一终端删除选中的备份并创建新备份，旧确认仍指向已删除的 ID。另两种冲突分别是把另一份有效快照放到同一路径、执行同版本 `repair static` 提交新的安装状态。每次按 Enter 只产生一条失败恢复回执，保留原备份 ID 和摘要，事务 ID 为空。以冲突发生后的现场为准，事务和备份数量、安装状态、`current`、Geo 缓存及服务 PID 均保持不变。

## RST-17

**daemon 激活中断、等待确认重启与确认提交中断**

- 测试层：CI fixture E2E
- 状态：`部分覆盖`
- 证据：[restore fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)
- 说明：在指定检查点强杀 daemon，重启前核对事务阶段。激活时原数据标记应已消失，重启回滚后标记应恢复。等待确认的结果落盘前中断，重启后保留原确认截止时间并补写等待状态。确认已进入 finalizing 或已写 state 后中断，重启继续提交，即使截止时间已经过去也不回滚。按[分阶段等待规则](../../reliability.md#fixture-操作等待)核对同一操作和事务 ID，不重复创建保护备份，领取后的取消被拒绝。
- 缺口：尚未逐一覆盖所有持久化边界的故障注入。原服务启动失败后的自动重试见 [RST-05](#rst-05)。

## RST-18

**恢复后主动回滚、确认超时或跨启动回滚，恢复许可仅绑定当前启动**

- 测试层：隔离单元、CI Fixture E2E、真实 Debian/systemd QEMU
- 状态：`部分覆盖`
- 证据：[确认单元测试](../../../../lkit-cli/src/workflows/restore/confirmation_tests.rs)、[restore fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)、[启动屏障](../../../../lkit-cli/src/network/recovery.rs)
- 说明：用户在待确认时发现选错备份，可指定原事务 ID 执行 `network rollback`。回滚后核对备份之后写入的数据、当前版本、服务进程及原恢复任务的退出码。
- 说明：fixture 在等待确认时推进截止时间，断言原 data 恢复、事务 rolled_back、原操作返回 5，之后可正常备份。单元验证 schema14 的事务 ID、boot ID 和 pending state 路径绑定；同启动未超时等待、到期或换启动回滚、finalizing 优先完成；回滚期间没有当前启动的 restored-boot-id 不允许 Landscape 启动。
- 说明：真实业务回退由 [JNY-04](real-install-recovery.md#jny-04) 验证，包含实际确认超时、
  主动回滚、未确认重启及突然终止 QEMU 后的原配置与外部 LAN 检查。
- 证据：[启用恢复契约单元](../../../../lkit-cli/src/service/manager_enablement_restore_tests.rs)、[OpenRC 注册恢复单元](../../../../lkit-cli/src/service/openrc.rs)、[SysVinit 注册恢复单元](../../../../lkit-cli/src/service/sysvinit.rs)。
- 说明：启用恢复单元仅使用内存 fake 与临时目录，覆盖原启用／禁用状态恢复、重复恢复、
  错误传播和注册冲突；不启动服务进程或操作真实 init 系统。
- 说明：数据恢复依据事务工作目录及 `data-recovery.json` 的流程进度，不绑定设备号、
  inode 或其他目录身份。场景验证 lkit 正常移动、回滚和中断恢复；事务期间手工搬移、
  替换或清理受管 data、工作目录和进度记录不属于自动恢复保证范围。
- 缺口：恢复写入边界的故障注入，以及 OpenRC／SysVinit 真实完整 restore／回滚
  链，包括原本禁用服务的整机恢复验收。当前场景不验证任意存储断电点的数据持久性。

## BKP-13

**控制台区分完整性与恢复资格，并明确选择保护备份失败时是否继续**

- 测试层：隔离单元、TUI 组件
- 状态：`已覆盖`
- 证据：[控制台备份测试](../../../../lkit-cli/src/console/tests/backup.rs)、[备份面板](../../../../lkit-cli/src/console/backup/mod.rs)、[交互规范](../../../interaction/console.md)
- 说明：有效的其他架构备份完整性校验通过，但恢复资格失败，不显示损坏弹框或提交恢复。恢复确认默认要求保护备份；B 显式选择失败时继续，选择同时绑定到操作请求和确认上下文，关闭后重新打开恢复确认会复位。确认层解释当前配置快照缺失和恢复后的网络确认要求。

## BKP-14

**非官方与漂移现场如实快照并标注 `backend` 身份**

- 测试层：单元、workflow、CLI
- 状态：`部分覆盖`
- 证据：[`lkit backup`](../../../commands/backup.md)、[`create_writes_manual_backup_without_any_service_manager`](../../../../lkit-cli/src/commands/backup/mod.rs)、[`protection_snapshot_records_the_committed_takeover_interfaces`](../../../../lkit-cli/src/workflows/reinit.rs)、[`rejects_switch_on_non_official_backend_without_accept_flag_zero_side_effects`](../../../../lkit-cli/src/workflows/install/switch_tests.rs)
- 缺口：控制台备份列表状态列展示与 CLI `backup create` 端到端覆盖。
- 说明：手工快照记录漂移的磁盘后端，保护快照在漂移现场额外要求运行身份与磁盘一致。两者均写入 `backend` 对象并带上可用的接管网卡依据。`backup list` 与控制台展示 `official` / `custom` / `drifted` / `legacy` 状态。

## RST-19

**外部 `.lkb` 与历史 `legacy` 备份恢复不自动授予 `official`**

- 测试层：单元、workflow
- 状态：`部分覆盖`
- 证据：`verified_restore_hash_covers_the_exact_bytes_consumed`、`restored_version_activation_and_running_program_must_agree`、`external_and_legacy_backups_do_not_grant_official_status`（lkit-cli/src/workflows/restore/native.rs）、[`lkit restore`](../../../commands/restore.md)、[后端合法性与官方对照](../../../deployment/backend-legality.md#与-lkb-备份及历史状态的兼容规则)
- 说明：恢复前拒绝配置版本与归档不符，恢复时核对链接、实际运行版本、进程与磁盘程序。页面摘要来自正式发布的目录。历史或外部 `.lkb` 提供 `binary_sha256` 时交叉校验，提交的 `official_verification` 记为 `unverified`，绝不凭外部 metadata 声明自动授予 `official`；恢复漂移备份前要求显式确认执行风险。

## RST-20

**无已提交安装空机从 `.lkb` 执行首次克隆部署与网络确认**

- 测试层：单元、workflow、daemon
- 状态：`部分覆盖`
- 证据：[`lkit restore` 空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)
- 证据：`bootstrap_rejects_oversized_backup_before_reading`、`backup_is_bound_to_confirmed_bytes_and_stages_only_release_assets`、`refreshes_only_readable_interface_evidence`、`post_uninstall_retained_backup_can_be_inspected_exported_and_redeployed_by_id`（[restore fixture](../../../../lkit-cli/tests/install_fixture_e2e/restore.rs)）、`console_redeploy_from_retained_backup_after_uninstall`（[终端夹具](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)）
- 证据：[备份校验、目录及网卡映射](../../../../lkit-cli/src/workflows/bootstrap/tests.rs)、[首次安装操作与独立确认窗口](../../../../lkit-cli/src/daemon_operations/bootstrap.rs)、[冲突服务与前镜像回滚](../../../../lkit-cli/src/workflows/install/native.rs)、[网络恢复判定](../../../../lkit-cli/src/network/recovery.rs)
- 证据：[`legacy_equal_dhcp_endpoints_are_readable_but_rejected_on_submit_and_execution`](../../../../lkit-cli/src/daemon_operations/bootstrap.rs) 验证旧版 DHCP 起止地址相同的任务可列出、可按 ID 查询，新提交和排队执行均拒绝该计划，起止地址倒置的记录无法读取。
- 缺口：真实 systemd、OpenRC、SysVinit 接管、重启与管理链路重连由隔离环境验证。
- 说明：空机或卸载后 `restore --file <BACKUP.lkb>` 与 `restore --backup <ID>`（以及控制台未安装态 Backup 面板按 `R` 重新部署）均创建以备份为输入的首次安装事务（不伪造旧 state）；卸载后保留在 `/root/.lkit/backups/` 中的备份可通过 daemon 列出、查看、校验、导出及按 ID 重新部署；残留数据（如 `--keep-data` 留下的 `data/`）/冲突服务/无 daemon/无法验证接口映射时阻断；保存目标机原宿主网络现场并强制进入 `lkit network confirm` 窗口，确认前重启或超时在 systemd/OpenRC/SysVinit 下确定回滚。
