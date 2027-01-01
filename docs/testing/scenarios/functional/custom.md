# 自定义验证包与后端合法性

## CUS-01

**`LKP1` 容器与标准 `tar` 双格式一致解析与严格拒绝畸形归档**

- 测试层：单元
- 状态：`部分覆盖`
- 证据：[程序验证与离线包格式](../../../deployment/package-format.md)、`formats_share_verification_and_reject_trailing_data`、`rejects_duplicate_unknown_special_or_reordered_payload`、`lkp_payload_encodings_are_equivalent_and_reject_extra_members`、`manifest_extensions_are_allowed_only_with_unique_keys`、`only_header_inspection_can_skip_corrupt_content_and_asset_limits_are_enforced`（lkit-cli/src/package/tests.rs）
- 说明：同一资产打包为 `LKP1`（none/zstd/gzip）与标准 `tar`/`tar.gz`/`tar.zst`（首条目 `manifest.json`）得到完全一致的验证产物；按前 4 字节 magic 路由且禁止扩展名绕过和 `LKP1` 回退 `tar`；`LKB1` 报错引导改用 `restore`；重复 manifest/binary、多余文件、符号链接、扩展 tar 头（GNU/PAX/稀疏）、截断/多 member gzip、拼接 zstd、非零尾部、超限嵌套 ZIP 及原始重复中央目录项全部拒绝。

## CUS-02

**`package create` / `package inspect` / `package fetch` 打包、零执行检验与离线抓取**

- 测试层：单元、CLI
- 状态：`部分覆盖`
- 证据：[`lkit package` 与 `lkit custom`](../../../commands/custom.md#lkit-package)、`formats_share_verification_and_reject_trailing_data`、`fetch_repackages_a_verified_cross_arch_release_for_offline_use`（lkit-cli/src/commands/package.rs）
- 说明：`package create` 自动读取 ELF64 推导架构并支持跨架构打包；传入前端目录时拒绝源码仓库特征文件；`inspect` 绝不执行包内二进制，区分只读元数据与 `--verify` 完整校验；`package fetch` 从仓库拉取指定官方 stable 版本并打包为离线 `.lkp`。

## CUS-03

**ELF 架构校验与主机不匹配阻断**

- 测试层：单元、CLI
- 状态：`部分覆盖`
- 证据：[程序验证与离线包格式](../../../deployment/package-format.md#严格解析与资源安全契约)、`magic_header_manifest_and_elf_bounds_are_mandatory`
- 说明：`manifest.arch`、ELF64 `e_machine` 与当前主机架构任一不一致时，在创建事务或修改现场前返回参数错误 `2`。

## CUS-04

**未安装主机离线首次部署 `.lkp` / `tar`**

- 测试层：单元、workflow、e2e fixture
- 状态：`部分覆盖`
- 证据：[`lkit custom` 未安装分支](../../../commands/custom.md#未安装分支首次部署)、`stages_prerelease_offline_and_preserves_live_pages_only_by_policy`
- 说明：无已提交安装时通过 `--install-dir`、`--admin-user`、`--password-file`（及可选网络接管）完成首次安装；离线或 `[repository]` 不可达时不阻断；包不含 `static.zip` 时要求已配置可用 `[frontend]` 源，否则拒绝。

## CUS-05

**`custom` 跨版本升级（含 prerelease）与全生命周期兼容**

- 测试层：单元、workflow、e2e fixture
- 状态：`部分覆盖`
- 证据：[双轨版本契约](../../../deployment/layout-and-state.md#双轨版本契约)、[`lkit custom`](../../../commands/custom.md#已安装分支受控切换与同版本验证)、`stages_prerelease_offline_and_preserves_live_pages_only_by_policy`、`approval_digest_and_private_staging_are_bound_to_request`、`cross_version_no_backup_rollback_restores_missing_target`（lkit-cli/src/backup/rollback.rs）
- 说明：支持从 stable 升级到 prerelease（如 `0.29.2 -> 0.30.0-dev.42`）及再升回更高 stable；部署后 `backup`、`restore`、`update`、`reconcile`、`repair`、`uninstall` 均可正常加载与执行；低于当前版本直接返回参数错误 `2`。无备份切换失败时恢复原 `current` 和服务状态，原本缺失的目标目录恢复为缺失。

## CUS-06

**同版本完整 release 替换与多中断点恢复**

- 测试层：单元、workflow、e2e fixture
- 状态：`部分覆盖`
- 证据：[`lkit custom` 同版本完整替换](../../../commands/custom.md#已安装分支受控切换与同版本验证)、`same_version_trial_rollback_preserves_original_mode_and_digest_on_retry`、`full_release_swap_restores_distinct_baseline_tree_and_binary`（lkit-cli/src/workflows/trial.rs）、`parses_trial_decisions_and_rejects_unprotected_swaps`（lkit-cli/src/commands/custom.rs）
- 缺口：真实服务与守护进程的中断、重启和健康检查场景由集成测试验证。
- 说明：同版本覆盖必须显式 `--allow-same-version` 或交互确认，禁止与 `--allow-no-backup` 组合，禁止同版本缓存复用；在发布前、原子交换后、启动验证中、状态写入后分别注入失败或中断，均完整恢复原始二进制、基线 `static.zip`、静态树与旧状态（不产生旧后端 + 新前端混合态）。

## CUS-07

**运行版本与配置导出契约不一致触发自动回滚**

- 测试层：workflow、e2e fixture
- 状态：`部分覆盖`
- 证据：`custom_export_requires_nonempty_valid_matching_toml`、`published_binary_must_match_authorized_bytes`、[运行版本与导出契约闭环](../../../commands/custom.md#运行版本与导出契约闭环)、`stages_prerelease_offline_and_preserves_live_pages_only_by_policy`
- 说明：`manifest.version` 与实际运行后端导出版本不一致或导出契约不满足时，提交前拒绝并自动回滚到旧版本（退出码 `5`）。

## CUS-08

**Root 执行授权、`--expect-sha256` 与私有队列 `.pkg` 交接生命周期**

- 测试层：单元、CLI、daemon
- 状态：`部分覆盖`
- 证据：[`lkit custom` 交接与授权](../../../commands/custom.md#root-执行授权与预校验)、[安装布局与状态](../../../deployment/layout-and-state.md#lkit-地盘rootlkit)、`approval_digest_and_private_staging_are_bound_to_request`、`verified_snapshot_survives_input_rebuild`
- 说明：执行任何包内程序前展示身份并完成确认；`--expect-sha256` 不一致立即拒绝；CLI 独占复制到 `run/operations/<op-id>.pkg`（`0600`），daemon 在同一打开 FD 复核摘要；覆盖复制中断、未入队、取消与完成后孤儿 `.pkg` 回收；`config` 子进程超时与 stderr 脱敏生效。

## CUS-09

**官方对照信任根分离与自定义 `--repository` 不自动授信**

- 测试层：单元、workflow
- 状态：`部分覆盖`
- 证据：[后端合法性与官方对照](../../../deployment/backend-legality.md#部署来源与官方信任根分离)、`trust_root_separation_rejects_third_party_repositories`、`staged_zstd_without_disk_digest_downloads_instead_of_copying_cache`、`matching_digest_does_not_bypass_webserver_architecture_check`（lkit-cli/src/release/artifacts.rs）
- 说明：自定义第三方 GitHub / HTTP 仓库提供的资产提交后记为 `custom (unverified)`；默认官方 GitHub 与受信官方镜像的合法性由仓库来源与通过验证的构建共同确定。缓存须核对落盘摘要与 ELF 架构。HTTP Zstd 缺少解压摘要时重新下载并校验，原目标目录在激活前保持原样。

## CUS-10

**按需官方对照探测与 `[verification] auto_probe` / `--no-probe` 开关**

- 测试层：单元、CLI、workflow
- 状态：`部分覆盖`
- 证据：[按需官方对照探测与开关](../../../deployment/backend-legality.md#按需官方对照探测与开关)、[配置文件](../../../deployment/config.md#官方对照探测verification)、`probes_official_sha256_without_downloading_binary`、`verification_auto_probe_defaults_true_and_respects_config`
- 说明：`unverified` 状态在联网操作前默认只读探测官方清单，一致则免误拦并补齐核验；`auto_probe = false` 或 `--no-probe` 下零外网探测；后台 daemon 与纯本地命令不发起外网探测。

## CUS-11

**历史 state 与外部 `.lkb` 兼容不自动授予 `official`**

- 测试层：单元、workflow
- 状态：`部分覆盖`
- 证据：[与 `.lkb` 备份及历史状态的兼容规则](../../../deployment/backend-legality.md#与-lkb-备份及历史状态的兼容规则)、`classifies_backup_backend_labels_for_legacy_official_custom_and_drifted`、`external_and_legacy_backups_do_not_grant_official_status`
- 说明：缺失 `official_verification` 的历史 `install-state.json` 迁移为 `unverified`（保留原锚点）；外部 `.lkb` 即使 metadata 声称官方，restore 后仍为 `unverified`；本机事务保护备份通过事务保存的整包摘要与旧 state 快照恢复原状态。

## CUS-12

**漂移现场运行进程与磁盘不一致时的保护备份防混装**

- 测试层：单元、workflow
- 状态：`部分覆盖`
- 证据：`authorized_drift_requires_managed_pid_paths_and_known_digest`、[升级门槛与知情确认](../../../deployment/backend-legality.md#升级门槛与知情确认)、`protection_rejects_mixed_process_disk_identity_and_pid_changes`（lkit-cli/src/deployment/legality.rs）
- 说明：磁盘文件与运行进程哈希不同时，自动保护备份拒绝静默混装运行进程配置与磁盘未知二进制；结构性损坏、服务归属与初始化锁检查不可被 `--accept-drift` 豁免。

## CUS-13

**验证包无 `static.zip` 与 `--keep-frontend` 静态页优先级**

- 测试层：单元、workflow
- 状态：`部分覆盖`
- 证据：[`lkit custom` 静态页优先级](../../../commands/custom.md#已安装分支受控切换与同版本验证)、`stages_prerelease_offline_and_preserves_live_pages_only_by_policy`
- 说明：包内含 `static.zip` 默认应用包内前端，`--keep-frontend` 保留当前实际页面；包不含 `static.zip` 时沿用当前静态树快照并打包为新版本非官方基线 `static.zip`，且均不修改 `config.toml`。

## CUS-14

**`--trial` 试跑确认窗口、`custom confirm` 与超时/重启自动回滚**

- 测试层：workflow、控制台、daemon、e2e fixture
- 状态：`部分覆盖`
- 证据：[试跑确认窗口](../../../commands/custom.md#试跑确认窗口--trial)、`old_cli_confirmation_finishes_publication_before_the_daemon_receipt`、`trial_rollback_failure_persists_exit_six_without_ending_recovery`、`trial_startup_guard_checks_boot_expiry_and_rollback_permit`、`daemon_recovery_needs_a_live_owned_link_at_boot`（lkit-cli/src/service/host_network.rs）、`same_version_commit_removes_only_owned_staging_and_can_retry`、`trial_deadline_is_exclusive_and_boot_bound`（lkit-cli/src/workflows/trial.rs）、`parses_trial_decisions_and_rejects_unprotected_swaps`（lkit-cli/src/commands/custom.rs）、`trial_is_read_only_and_distinguishes_builds_even_for_the_same_version`（lkit-cli/src/workflows/status.rs）、`trial_screen_shows_both_builds_and_requires_an_explicit_unexpired_choice`（lkit-cli/src/console/tests/app.rs）、`cross_version_trial_restores_the_target_cache_on_rollback_retry`（lkit-cli/src/backup/rollback.rs）、`prepublication_and_interrupted_renames_restore_the_cache`、`committed_publication_cleans_cache_and_input_without_removing_evidence`、`legacy_rollback_restores_only_when_publication_can_be_proven`、`rollback_preserves_a_foreign_directory_and_the_saved_cache`（lkit-cli/src/workflows/switch/publication.rs）
- 缺口：真实服务与守护进程的中断、重启和健康检查场景由集成测试验证。
- 说明：携带 `--trial` 且启动验证通过后进入 `awaiting_trial_confirmation`。状态查询和控制台用摘要区分同版本的正式与候选构建。控制台默认稍后决定，确认和回滚绑定当次试跑。页面或压缩包改变时只允许回滚。`lkit custom confirm` 提交候选并清理保存的目标缓存和本次候选暂存目录，保留事务证据和保护备份。超时、确认前重启或 `lkit custom rollback` 由 daemon 恢复上一个稳定版本、保护 `.lkb` 与目标版本目录原状；目录移动中断或服务重启失败后可重试。

## CUS-15

**试跑失联后超时回滚**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_faults](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：断开 QEMU LAN 并验证 SSH 失联，恢复后核对试跑截止时间、原进程文件摘要、页面和业务配置。

## CUS-16

**试跑中断电后冷启动**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_faults](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：在 600 秒试跑窗口内强制终止 QEMU，同盘重启后须在原截止时间前完成回滚。

## CUS-17

**同版本替换发布后 daemon 崩溃**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_faults](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：候选页面已发布且事务仍处于激活或验证阶段时终止 daemon，核对新 PID 和原版本恢复结果。

## CUS-18

**空机恢复后网络确认超时**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_bootstrap](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：通过另一台相同网卡身份的全新虚拟机导入备份，核对待确认状态和运行中的构建。默认窗口内验证 LAN 业务。[确认窗口](../../qemu-network-takeover.md)自然到期后检查回滚开始时间、原 WAN 和宿主服务。

## CUS-19

**自定义与官方前端反复切换**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_offline](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：联网后两轮切换页面，核对 HTTP 响应、来源、官方 ZIP 和后端 PID。

## CUS-20

**自定义后端回到官方构建**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_offline](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：确认同版本试跑，使用 repair binary 替换不同摘要的实际程序，验证运行进程和官方身份。

## CUS-21

**离线首装与跨版本升级**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[run_custom_offline](../../../../scripts/qemu/network/custom.sh)、[客户机断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：预取和校验两个版本的 .lkp，断开 WAN 后首装和升级，逐次验证登录、导出版本与文件摘要。

## CUS-22

**试跑期间修改业务数据后撤销**

- 测试层：QEMU / systemd / LAN
- 状态：`已覆盖`
- 证据：[故障序列](../../../../scripts/qemu/network/custom.sh)、[真实 API 和 DNS 断言](../../../../scripts/qemu/network/journey.py)
- 说明：试跑期间修改和删除原有 DNS 规则、新增规则并缩短 DHCP 租期，回读配置、导出和实际 DNS 应答。失联超时、断电或回滚中断后逐项比对试跑前快照，确认新规则消失、原规则和租期恢复。

## CUS-23

**启动即退出和实际版本不符的候选程序自动回滚**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[异常候选及事务断言](../../../../scripts/qemu/network/custom_guest.py)、[故障序列](../../../../scripts/qemu/network/custom.sh)
- 说明：同版本包使用来宾的 `/usr/bin/false`，跨版本包使用实际导出版本低于声明版本的 Landscape。验证候选已发布且进入验证阶段，未进入试跑确认或提交，CLI 退出码为 5，原服务和业务配置恢复。

## CUS-24

**回滚期间 daemon 崩溃后继续恢复**

- 测试层：QEMU / systemd
- 状态：`已覆盖`
- 证据：[回滚中断注入](../../../../scripts/qemu/network/custom_guest.py)、[故障序列](../../../../scripts/qemu/network/custom.sh)
- 说明：主动撤销试跑，等同一事务处于 `rolling_back`、原程序已恢复且已写入本次启动许可时终止 daemon。监管进程不变，新 daemon 必须完成原事务并恢复试跑前数据。

## CUS-25

**空机恢复确认后重启保持已提交安装**

- 测试层：QEMU / systemd / LAN
- 状态：`已覆盖`
- 证据：[空机恢复流程](../../../../scripts/qemu/network/custom.sh)、[提交和重启断言](../../../../scripts/qemu/network/custom_guest.py)
- 说明：在新磁盘导入备份，LAN 验证后显式确认网络。重启前后核对同一安装事务、版本、运行程序和服务自启状态。待确认、确认后和重启后核对物理网卡身份、实际静态 WAN 地址与默认网关。重启后验证 LAN 登录、DNS 和 DHCP 配置。
