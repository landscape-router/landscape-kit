# 后端合法性与官方对照

本文定义受管后端二进制的**完整性**与**合法性**模型。唯一合法的后端是经独立可信官方来源验证的 Landscape 主线后端；自编译构建、离线未验证介质、第三方仓库产物以及被外部改动的磁盘二进制，在取得独立官方验证证据之前均不构成合法状态。

`official` 只表示当前磁盘二进制与受信主线发布物逐字节一致，不证明整台主机可信，也不表示曾执行过的自定义程序未在系统留下其他改动。

## 双身份与四项运行期事实

`install-state.json` 的 `assets.webserver` 保存后端完整性锚点与官方验证状态：

| 字段 | 语义 |
| --- | --- |
| `sha256` / `size` | **完整性锚点**：最近一次 lkit 部署事务提交时落盘二进制的实际身份 |
| `official_verification` | **官方对照记录**：显式区分 `verified`（附带可信 `official_sha256` 与验证来源）、`mismatch`（主线存在该版本但落盘不一致，附带 `official_sha256`）与 `unverified`（历史未知、离线未核验、非受信仓库或非主线版本） |

命令在运行期区分四项独立事实：

1. **原部署锚点**：`install-state.json` 中的 `assets.webserver.sha256`；
2. **当前磁盘身份**：现场计算活动 `landscape-webserver` 的 SHA-256；
3. **当前运行进程身份**：服务活跃时从运行进程（如 `/proc/<pid>/exe`）核对的二进制身份；
4. **官方对照身份**：经受信官方来源取得的该版本落盘形态 SHA-256。

对外展示与决策按以下优先级归类（`drifted > custom > official`）：

| 状态 | 判定 | 含义 |
| --- | --- | --- |
| `drifted`（漂移） | 磁盘哈希 ≠ `sha256` | 完整性破坏：二进制在 lkit 不知情的情况下被外部修改或损坏 |
| `custom`（非官方） | 磁盘哈希 == `sha256`，且 `official_verification` 为 `mismatch`、`unverified` 或 `official_sha256` ≠ `sha256` | 完整性成立，但不是已验证的官方主线后端（未核验时细标 `custom (unverified)`） |
| `official`（官方） | 磁盘哈希 == `sha256`，且 `official_verification` 为 `verified` 并满足 `official_sha256 == sha256` | 落盘内容与受信官方主线逐字节一致 |

完整性与合法性相互独立：任何受控部署事务（`install`、`switch`、`update`、`repair`、`restore`、`custom`、`migrate`）提交时都会把 `sha256` 重新锚定到本次落盘的二进制，而是否成为 `official` 取决于该二进制是否拥有独立可信的官方验证证据。

## 部署来源与官方信任根分离

**部署来源**（从哪里下载资产）与**官方对照信任根**（什么证据可以授予 `official`）严格分离：

- **`--repository` 与 `[repository]`** 只决定资产从哪里下载；任意自定义第三方 GitHub 或 HTTP 仓库的元数据可以证明下载完整性，但**不能自动授予 `official` 身份**；
- **可授予 `official` 的信任根**包括：
  1. 默认官方 GitHub 仓库（`ThisSeanZhang/landscape`）对应 Release 的 `SHASUM256sum.txt`（记录原始未压缩落盘二进制的 SHA-256）；
  2. 受信任的官方镜像仓库中携带 `sha256_decompressed` 且通过受信镜像策略校验的 `manifest.json`（见[发布仓库协议](../repository.md#资产结构)）；
  3. 未来版本中由内置官方 Ed25519 公钥离线验签通过的 `.lkp` 容器签名块（见[程序包格式](package-format.md#签名扩展预留)）。

| 数据源 | 对照方式 | 能否授予 `official` |
| --- | --- | --- |
| 默认官方 GitHub（`ThisSeanZhang/landscape`） | 读取对应 Release 的 `SHASUM256sum.txt`（仅元数据，不下载二进制） | 可以 |
| 受信官方 HTTP 镜像，manifest 含 `sha256_decompressed` | 读取 manifest 落盘摘要 | 可以 |
| 受信官方 HTTP 镜像，manifest 缺 `sha256_decompressed` | 无法仅凭压缩摘要比对；须对照官方 GitHub 或完整下载校验解压产物 | 仅在取得可信落盘摘要后 |
| 任意自定义第三方 GitHub / HTTP 仓库 | 仅用于下载完整性校验 | 不可以（记为 `unverified`） |

已有 release 目录缓存复用必须核对落盘二进制身份：缺少解压后摘要的 HTTP 源不得仅凭目录存在或压缩包摘要直接复用并认定 `official`（见[发布仓库协议](../repository.md#下载与发布目录)）。

## 按需官方对照探测与开关

lkit 采用**按需只读探测、默认开启、可关闭**策略，**绝不后台静默外联，也绝不自动替换用户二进制**：

- **默认触发探测的时机**：本来就需要联网或提交新部署的操作——`update`、`switch`、TUI 检查更新，以及 `custom`、`migrate` 提交前的尽力对照（仅当版本属于 `StableVersion` 时）；
- **探测内容**：只向官方信任根读取对应版本的摘要清单（几百字节），不下载完整后端二进制；
- **探测结果处理**：
  - 当前为 `unverified` 且磁盘哈希与受信官方摘要逐字节一致：当场确认其为官方构建，升级路径免于误拦截并在后续提交或轻量转正中补全 `verified` 记录；
  - 磁盘哈希与官方摘要不一致：判定为真实 `custom` 并执行知情确认门槛；
  - 网络不可达、超时或版本不在官方主线：保持 `unverified`，不阻断 `custom` 或 `migrate` 部署本身；
- **不主动探测的时机**：常驻 daemon 后台循环以及纯本地命令（`status`、`backup`、`restore`、`uninstall`、`reinit`）不发起外网探测，仅做本机磁盘哈希校验与状态展示。

用户可通过以下方式完全关闭自动探测：

- 持久化配置：`config.toml` 中设置 `[verification] auto_probe = false`（见[配置文件](config.md#官方对照探测verification)）；
- 单次命令行覆盖：`--no-probe`。

关闭自动探测后，所有命令都不主动联系官方信任根，`unverified` 一律按非官方处理，由用户显式通过 `lkit repair binary` 核验/修复或携带 `--accept-custom-backend` 继续。

## 命令行为矩阵

| 命令 | `official` | `custom` / `custom (unverified)` | `drifted` | 说明 |
| --- | --- | --- | --- | --- |
| `install` | N/A | N/A | N/A | 仅首次安装，不处理已有安装 |
| `switch` / `update`（升级） | 允许 | `unverified` 默认先按需探测；非官方默认拒绝，确认/`--accept-custom-backend` 后继续 | 默认拒绝，确认/`--accept-custom-backend` 并检查可恢复性后继续 | 升级成功后提交为 `official`，门槛只生效一次 |
| `switch --version <当前>`（同版本校验） | 严格校验 | 拒绝，提示 `repair binary` | 拒绝，无越过参数 | 主线同版本校验保持严格 |
| `reconcile`（普通） | 允许 | 允许接受服务定义变化并如实展示身份 | 报告漂移，不改锚点 | 不把 `custom` 用户挡在服务定义协调之外 |
| `reconcile --repository` | 严格对照 | 对照并报告差异 | 拒绝自动重新锚定 | 显式仓库诊断 |
| `repair binary` | 校验一致返回 | 一致则纯元数据转正；不同则确认后下载替换；非主线版本给出出路 | 确认后下载主线替换恢复 | 见[转正与逃生路径](#转正与逃生路径) |
| `custom`（已安装） | 允许（需版本/确认规则） | 允许 | 需交互确认或 `--accept-drift` | 见[`lkit custom`](../commands/custom.md) |
| `migrate` | N/A | 提交前按 `auto_probe` 尽力对照 | N/A | 一致标 `official`，否则标 `custom (unverified)` |
| `backup create` | 允许 | 允许 | 允许（符合结构安全要求） | 如实快照并标注 `backend` 与 `drifted_at_backup` |
| `restore` | 允许 | 允许 | 允许（保护备份遵循运行/磁盘一致性规则） | 外部 `.lkb` 不自动授予 `official` |
| `uninstall` / `reinit` | 允许 | 允许 | 允许 | 遵循结构安全、服务归属与初始化锁硬检查 |

文件缺失、符号链接、设备文件、无法读取等结构错误，以及服务注册归属与初始化锁检查，在所有命令下均不可绕过。

## 升级门槛与知情确认

升级路径（`update`、`switch` 切换到更高版本）默认只直接放行 `official` 状态：

1. 若当前为 `unverified` 且未关闭探测，先按需对照官方信任根；一致则视为官方放行；
2. 确认为非官方（`custom`、`unverified` 或 `drifted`）时默认拒绝，明确说明当前状态与可选路径；
3. 交互模式在确认版本后追加一次后端替换确认，说明当前后端并非已验证的官方主线、升级将替换为目标版本、保护备份如实记录当前现场，输入完整 `yes` 继续；
4. 非交互模式（含 daemon 结构化提交）必须显式携带 `--accept-custom-backend`；
5. 拒绝或缺少确认时返回普通失败 `1`，不创建事务、不下载资产、不修改现场。

自动保护备份在导出前后核对受管主进程 PID 和可执行文件摘要。即使磁盘仍匹配安装记录，也要检查运行中的程序。

- 自动保护备份不得静默把 A 的导出配置与 B 的磁盘二进制混装为可自动回滚快照；
- lkit 必须明确报告进程与磁盘不一致并拒绝生成不可恢复的混合保护快照，由用户先明确处置或使用手工取证快照后继续；
- 手工 `lkit backup create` 允许记录漂移现场并标注 `drifted_at_backup: true`，用户主动 `restore` 漂移备份时须显式确认执行风险。

## 转正与逃生路径

[`lkit repair binary`](../commands/repair.md) 是非官方状态回到主线的标准入口，按三个分支执行：

1. **落盘字节与受信官方摘要一致**：
   - 若运行进程也与磁盘一致，执行**纯元数据转正**（通过轻量可恢复事务记录更新 `official_verification` 为 `verified`，不下载、不停止服务、不创建 `.lkb`）；
   - 若磁盘已与官方一致但运行进程仍是旧构建，明确提示不能仅凭磁盘字节宣称运行实例已转正，按受控重启/替换处理；
2. **官方主线存在该版本但落盘不一致**：经显式确认后走完整替换事务（保护 `.lkb`、下载校验替换、健康检查、失败自动回滚），提交后成为 `official`；
3. **官方主线不存在该版本**（如 prerelease 开发版）：明确说明无法原地转正，引导通过以下任一路径回到主线：
   - 携带 `--accept-custom-backend` 升级到更高的官方 stable 版本；
   - 通过 `lkit restore` 恢复历史官方 `.lkb` 备份；
   - `lkit uninstall` 后重新 `lkit install`。

## 与 `.lkb` 备份及历史状态的兼容规则

- **历史 `install-state.json`（缺失 `official_verification`）**：迁移读取为 `unverified`（保留既有完整性锚点 `sha256`），**绝不自动认定为 `official`**。通过默认按需探测，实际运行官方版本的既有机器在下次 `update`/`switch` 时可自动核验通过，无须人工干预；而曾通过 `migrate` 收编或自定义仓库安装的机器不会被错误授信。
- **历史 `.lkb`（缺失 `backend` 对象）**：在列表与详情中展示为 `legacy`，`restore` 后 `official_verification` 记录为 `unverified`。
- **外部新 `.lkb`**：`.lkb` 内部校验和只覆盖压缩归档而不证明 metadata 来源，因此外部备份 metadata 中的 `backend.official_sha256` 仅作历史声明展示，`restore` 校验归档实际二进制摘要后不凭该声明自动授予 `official`。
- **本机事务自动保护备份**：回滚时通过事务持久化的整包摘要与回滚前 `previous-state` 快照恢复原有官方验证状态。
- **`.lkb` 中的 `drifted_at_backup`**：记录备份时刻的漂移审计事实；用户主动 `restore` 后，lkit 将活动 `sha256` 重新锚定到解包二进制，运行态表现为 `custom (unverified)` 而非 `drifted`。
