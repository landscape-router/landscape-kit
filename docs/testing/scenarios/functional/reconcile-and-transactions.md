# Reconcile 与事务场景

## REC-01

**初始化完成后忽略现场 init 文件内容变化并保持文件原样**

- 测试层：Docker E2E
- 状态：`已覆盖`
- 证据：[S9 reconcile](../extended.md#s9-reconcile)

## REC-02

**接受受管 unit 内容变化并更新 service metadata**

- 测试层：Rust workflow/CLI E2E
- 状态：`已覆盖`
- 证据：[服务定义核对](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)、[`lkit reconcile`](../../../commands/reconcile.md)
- 说明：非交互模式缺少授权时拒绝。排队期间服务定义再次变化时，daemon 保留原安装状态，CLI 只输出一次失败原因。重新核对并批准后，更新 `definition_sha256`，服务保持运行。
- 说明：在终端拒绝保留修改时不提交任务，服务定义、安装记录及运行 PID 保持原样。

## REC-03

**显式仓库覆盖无需二次确认且验证活动版本资产身份**

- 测试层：Rust workflow/CLI E2E
- 状态：`已覆盖`
- 证据：`corrupted_config_blocks_repository_commands_but_not_plain_reconcile` 与
  `explicit_repository_bypasses_preset_config_without_modifying_it`
  （lkit-cli/tests/install_fixture_e2e/install.rs，正负路径均已覆盖）

## REC-04

**无变化时 reconcile 幂等成功且无需确认**

- 测试层：Docker E2E
- 状态：`已覆盖`
- 证据：[S9 reconcile](../extended.md#s9-reconcile)

## REC-05

**缺失或损坏 state、缺失或漂移的 `current` 不被猜测重建**

- 测试层：Rust state 测试、Docker E2E
- 状态：`已覆盖`
- 证据：[S9 reconcile](../extended.md#s9-reconcile)

## TX-01

**同一 lkit 地盘上的并发管理命令被非阻塞锁拒绝**

- 测试层：Rust lock 测试
- 状态：`已覆盖`
- 证据：[验收标准](../../../acceptance.md#安装状态与路径)

## TX-02

**锁文件残留但没有进程持锁时允许继续**

- 测试层：Rust lock 测试
- 状态：`已覆盖`
- 证据：[验收标准](../../../acceptance.md#安装状态与路径)

## TX-03

**install、switch、repair 和 migration 的未完成事务按 phase 恢复**

- 测试层：Rust 事务测试、Docker E2E
- 状态：`部分覆盖`
- 说明：install（activating）与 switch（preparing + Docker S8 确定性现场）已覆盖；
  repair 只有 preparing 一档，activating/verifying（含 static/binary 备份恢复）无测试；
  migrate 的 `recover_migrate`/`rollback_migrate` 全分支零测试；见
  [S8](../extended.md#s8-中断事务恢复)。

## TX-04

**损坏或路径不安全的 state/transaction 被拒绝且不修改现场**

- 测试层：Rust state 与事务测试、Fixture E2E
- 状态：`已覆盖`
- 证据：[事务与中断恢复](../../../deployment/transactions-and-recovery.md)、[首装待确认](../../../../lkit-cli/tests/install_fixture_e2e/network.rs)、[已提交安装](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)
- 说明：`network_takeover_confirms_from_any_ssh_session` 验证待确认记录的 JSON 或网络字段损坏时，
  `network status` 返回 `6`，恢复文件后可继续确认。`corrupted_config_blocks_repository_commands_but_not_plain_reconcile`
  验证已提交事务版本不受支持时，`network status`、指定事务的网络确认和 `reconcile` 返回 `6`，
  无新操作回执，安装状态和损坏文件保持原样。
