# 自定义前端

## FE-01

**自定义前端源配置解析与阻断**

- 测试层：单元
- 状态：`已覆盖`
- 证据：`load_frontend`/`resolve_active_frontend`（lkit-cli/src/deployment/config.rs）、[配置文件](../../../deployment/config.md)、[前端开发规范](../../../frontend/developer.md)
- 说明：`[frontend] active` 与 `[[frontend.sources]]` 解析；active 指向不存在的 id
  或 sources 中 id 重复/位置非法时阻断并列出合法 id；缺失 `[frontend]` 段或
  `active = "official"` 等价官方前端。

## FE-02

**GitHub 前端源 latest 解析**

- 测试层：单元
- 状态：`已覆盖`
- 证据：[前端开发规范](../../../frontend/developer.md)、`resolves_frontend_with_digest_fallback_single_zip_and_conflicts`（lkit-cli/src/release/repository/github.rs）
- 说明：通过测试注入的本地回环 API 根覆盖 `/releases/latest`、固定 `tag`、`prerelease`、单 `.zip` 兜底与 `SHASUM256sum.txt`/原生 `digest` 校验及冲突拒绝。

## FE-03

**HTTP 前端源 stable 解析**

- 测试层：单元 + e2e fixture
- 状态：`已覆盖`
- 证据：[前端开发规范](../../../frontend/developer.md)、`frontend_files_for`（lkit-cli/tests/install_fixture_e2e/support/repo.rs）
- 说明：`repository.json` → `channels/stable.json` → `releases/<version>/manifest.json`
  （`webserver` 空对象、只声明 `static`）；按 `assets.static` 校验下载。

## FE-04

**自定义前端应用与版本构建**

- 测试层：单元 + e2e fixture
- 状态：`已覆盖`
- 证据：`install_applies_the_configured_custom_frontend`、
  `install_blocks_on_an_unreachable_frontend_source`（lkit-cli/tests/install_fixture_e2e/frontend.rs）
- 说明：install/update/switch 构建版本目录后按激活源应用自定义前端，原子替换
  `releases/<version>/static/`，`static.zip` 保持官方基线；源不可达时整个命令阻断
  并提示逃生路径（移除 `[frontend]` 或 `select official`）。

## FE-05

**备份现场打包与恢复不校验**

- 测试层：单元 + e2e fixture
- 状态：`已覆盖`
- 证据：[备份与回滚](../../../backup/lkb-and-rollback.md)、`backup_packs_live_static_and_restore_returns_snapshot`（lkit-cli/tests/install_fixture_e2e/frontend.rs）
- 说明：备份从 `current/static/` 现场打包 `static.zip`（自校验）；目录含符号链接等
  非法条目时备份失败并指明条目；恢复不校验 static 身份，恢复内容即备份快照。

## FE-06

**repair static 按来源意图修复与显式选择官方页面**

- 测试层：单元 + e2e fixture
- 状态：`部分覆盖`
- 证据：[`lkit repair`](../../../commands/repair.md)、`repair_static_restores_custom_frontend_then_official_flag`（lkit-cli/tests/install_fixture_e2e/frontend.rs）
- 说明：激活源非官方时 `repair static` 重新拉取自定义前端，否则恢复发布仓库的页面并
  更新 state 身份、刷新版本目录 `static.zip`。`--official` 跳过自定义前端源，默认只使用
  受信官方来源，显式指定第三方仓库时记录真实类型和位置。
  自定义源不可达时操作失败并提示 `--official`，daemon 不读取终端或隐式回退。
  用户明确选择官方后以新 ID 提交，原操作保持失败；配置中的自定义源不被修改。
- 缺口：交互控制台内显式选择官方修复的确认流程；CLI fixture 覆盖来源失败结果、显式官方请求与独立操作 ID。

## FE-07

**GitHub URL、固定 tag、prerelease 与单 ZIP 资产解析**

- 测试层：单元
- 状态：`已覆盖`
- 证据：[`lkit frontend`](../../../commands/frontend.md#位置解析与归一化)、[前端开发规范](../../../frontend/developer.md#github-形式)、`same_url_preserves_source_pins_and_options` / `detects_kind_by_location_shape` / `resolve_use_source_prevents_default_id_collision_across_owners`（lkit-cli/src/commands/frontend.rs）、`resolves_frontend_with_digest_fallback_single_zip_and_conflicts`（lkit-cli/src/release/repository/github.rs）
- 说明：`https://github.com/<owner>/<repo>` 与 `/releases/tag/<tag>` 正确归一化为 GitHub 源，非法 GitHub 路径直接报参数错误不降级为 HTTP v1；`tag` 与 `--prerelease` 互斥；`static.zip` 优先，不存在时唯一上传 ZIP 或 tar 系列资产兜底且绝不选 GitHub 自动源码 ZIP；多 `.zip` 报错列候选，无 Release 引导本地 `frontend apply`。

## FE-08

**`SHASUM256sum.txt` 与 GitHub 资产 `digest` 严格两级回退**

- 测试层：单元
- 状态：`已覆盖`
- 证据：[前端开发规范](../../../frontend/developer.md#github-形式)、`resolves_frontend_with_digest_fallback_single_zip_and_conflicts`（lkit-cli/src/release/repository/github.rs）
- 说明：两者均存在且一致通过，冲突直接拒绝；清单存在但损坏或缺失条目直接拒绝不降级；仅清单资产不存在且 `digest` 有效时回退使用 `digest`；两者均缺拒绝；`pin_sha256` 精确核对。

## FE-09

**双布局 ZIP 与 tar 预览、安全校验与重复条目拒绝**

- 测试层：单元
- 状态：`已覆盖`
- 证据：[前端开发规范](../../../frontend/developer.md#包格式)、`zip_preview_rejects_duplicates_and_uses_deployed_layout`、`rejects_inconsistent_eocd_counts_and_extents`、`inspect_and_extract_tar_variants_and_reject_unsafe_entries`（lkit-cli/src/frontend/archive.rs）、`rejects_raw_duplicate_central_directory_entries` / `extracts_both_nested_and_flat_frontend_zip_layouts`（lkit-cli/src/release/repository/archive.rs）
- 说明：全量扫描原始中央目录，精确重复或规范化冲突文件名一律拒绝；兼容嵌套 `static/index.html` 与扁平根目录 `index.html`（含 `static/assets/` 资源子目录），拒绝同时存在双入口或仅 `dist/index.html`。

## FE-10

**`frontend use` 一步生效、后端仓库解耦与跨配置并发保护**

- 测试层：单元、daemon、Linux root PTY fixture E2E、回环仓库
- 状态：`已覆盖`
- 证据：[`lkit frontend use`](../../../commands/frontend.md#frontend-use一步生效)、[`daemon_frontend_preferences` / `correct_frontend_choices`](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、
  [`update_frontend_if_unchanged_detects_concurrent_changes`](../../../../lkit-cli/src/deployment/config.rs)、
  [`frontend_recovery_restores_config_pages_archive_and_state`、`official_frontend_ignores_untrusted_config_and_rejects_explicit_third_party`、`custom_frontend_repair_static_decouples_from_backend_repo_and_supports_prerelease`](../../../../lkit-cli/src/workflows/repair.rs)
- 说明：地址与已登记 ID 冲突时，CLI 在下载前拒绝。预览通过后，若 daemon 下载 ZIP 时连接中断，或另一终端在信任确认期间切换默认源，
  操作记录标为失败，保留本地页面、安装状态和最新配置。重新选择正确来源后，核对默认源、实际来源、归档摘要和页面内容，确认本地专属资源已移除。
  整个过程不查询后端仓库、不替换官方 `static.zip`、不重启服务。daemon 按确认时的 `[frontend]` 版本条件写入，保留其他配置段的并发修改。

## FE-11

**`frontend apply` 本地 ZIP / 构建目录离线一次性应用**

- 测试层：单元、CLI、Linux root daemon fixture E2E、回环仓库
- 状态：`部分覆盖`
- 证据：[`lkit frontend apply`](../../../commands/frontend.md#frontend-apply本地一次性调试)、[`daemon_frontend_preferences` / `correct_frontend_choices`](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、`rejects_frontend_source_repo_markers`（lkit-cli/src/release/repository/archive.rs）、`frontend_local_archive_stages_cancels_cleans_orphans_and_verifies_sha256`（lkit-cli/src/daemon_operations/tests.rs）
- 缺口：直接传入本地 ZIP 文件的 CLI 到 daemon 端到端流程。
- 说明：误选含 `package.json` 和 `index.html` 的源码根目录时，CLI 指出源码标记并提示改选 `dist/`，原页面和安装状态保持不变。
  改选构建目录后，核对入口、嵌套资源和 `origin = "local"`，确认目录树摘要长 64 字符且切回远端后发生变化。`frontend status` 提示如何同步到配置源。
  两次操作均不访问前后端回环仓库，`config.toml` 和官方基线 `static.zip` 逐字节不变。

## FE-12

**实际落盘前端身份记录与切回官方防缓存复活**

- 测试层：单元、workflow、e2e fixture
- 状态：`部分覆盖`
- 证据：[安装状态文件](../../../deployment/layout-and-state.md#schema-v1)、[发布仓库协议](../../../repository.md#下载与发布目录)、`reuses_trusted_existing_release_without_downloading`（lkit-cli/src/release/artifacts.rs）、`custom_frontend_repair_static_decouples_from_backend_repo_and_supports_prerelease`（lkit-cli/src/workflows/repair.rs）
- 缺口：e2e 切换回官方后的缓存复用断言。
- 说明：`install-state.json` 的 `frontend` 对象如实记录实际落盘来源与目录树摘要；`frontend status` 同时显示配置意图与实际落盘状态；切回 `official` 后复用历史版本目录时重新从已验证官方 `static.zip` 解压，防止旧第三方页面复活。

## FE-13

**`frontend.json` 兼容区间告警与后端升级联动提示**

- 测试层：单元、CLI
- 状态：`部分覆盖`
- 证据：[前端开发规范](../../../frontend/developer.md#可选元数据-frontendjson)、[`lkit update`](../../../commands/update.md)、`ignores_absent_or_invalid_frontend_metadata`（lkit-cli/src/frontend/mod.rs）
- 证据：`update_shows_nonofficial_and_api_warnings_and_preserves_selection`（lkit-cli/src/console/tests/frontend.rs）。
- 缺口：真实交互终端与 daemon 联动升级。
- 说明：切换前端或升级后端超出 `api_min_version` / `api_max_version` 时输出明确兼容警告；交互 `update` 提供本次同步切回官方前端的选择。

## FE-14

**双终端登记前端源、设为默认与立即应用**

- 测试层：Rust 单元测试、Linux 双 PTY fixture E2E、回环仓库
- 状态：`已覆盖`
- 证据：[配置接口](../../../service/socks/config.md#自定义前端源)、[HTTP 测试](../../../../lkit-cli/src/daemon_operations/socket/tests.rs)、[控制台测试](../../../../lkit-cli/src/console/tests/frontend.rs)、[双终端](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：安装前登记与选择不下载页面，冲突后重新读取仍保留草稿。首次安装使用默认源，CLI 切换默认源后当前页面保持不变，确认立即应用后核对页面内容和部署记录。控制 socket 缺失时可以查看已配置的前端和部署状态，拒绝修改默认源。
