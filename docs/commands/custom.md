# `lkit package` 与 `lkit custom`

`lkit package` 负责打包、查看与离线抓取 Landscape 程序包（`.lkp` / `tar`）；`lkit custom` 负责将本地不可变程序包受控部署到主机（支持首次安装、跨版本升级与显式同版本替换验证）。

`custom` 是**受控部署通道**，不是自动合法化通道：部署后二进制是否属于 `official` 取决于是否通过独立可信官方来源验证，详见[后端合法性与官方对照](../deployment/backend-legality.md)与[程序验证与离线包格式](../deployment/package-format.md)。

---

## `lkit package`

```text
lkit package create --binary <PATH> --version <DEPLOY_SEMVER>
                    [--static <ZIP_OR_DIR>] [--build-id <STR>]
                    [--commit <STR>] [--note <STR>]
                    [--format lkp|tar.zst|tar.gz|tar]
                    -o <OUTPUT_PATH>

lkit package inspect <PACKAGE_FILE> [--verify]

lkit package fetch --version <STABLE_SEMVER> [--arch <ARCH>]
                   [--repository [<BASE_URL>]] -o <OUTPUT_PATH>
```

### `package create`

从本地二进制与可选静态资源打包生成不可变程序包：

- 自动读取 `landscape-webserver` 的 ELF64 头部推导并校验架构（允许跨架构打包）；
- `--static` 可接收已打包的 `static.zip` 或本地前端构建目录；传入目录时按[前端开发规范](../frontend/developer.md#包格式)安全校验并打包为 `static.zip`（拒绝源码仓库特征文件如 `.git/`、`.env`、`node_modules/`、`package.json` 及符号链接/特殊文件）；
- 计算所有资产的精确大小与 SHA-256，生成 `manifest.json`；
- 默认 `--format lkp`（`LKP1` + `zstd`），也可输出 `tar.zst`、`tar.gz`、`tar`（首条目为 `manifest.json`）。

### `package inspect`

只读查看程序包元数据，**绝不执行包内二进制**：

- 默认模式：读取 `LKP1` 头部或 tar 首条目 `manifest.json`，输出版本、`build_id`、`commit`、架构、声明资产摘要与备注，并明确标示**未做整包载荷校验**；
- `--verify`：额外完整流式验证压缩帧/成员、严格 tar 子集、所有资产大小与 SHA-256、ELF 头部与内层 `static.zip` 结构安全，输出整包 SHA-256（可用于部署时传入 `--expect-sha256`）。

### `package fetch`

在有网环境中从发布仓库下载指定官方 stable 版本并打包为离线 `.lkp`（默认当前架构，支持 `--arch` 跨架构打包），用于拷贝至尚未联网的软路由执行离线装机。下载、校验与解压规则遵循[发布仓库协议](../repository.md)。

---

## `lkit custom`

```text
lkit custom <PACKAGE_FILE>
            [--install-dir <PATH>]
            [--admin-user <NAME>] [--password-file <PATH>] [--takeover-network]
            [--repository [<BASE_URL>]] [--no-probe]
            [--expect-sha256 <HEX>]
            [--allow-same-version] [--keep-frontend]
            [--trial <DURATION>]
            [--accept-drift] [--accept-service-change] [--allow-no-backup]
            [--yes]

lkit custom confirm [--transaction <ID>]
lkit custom rollback [--transaction <ID>]
```

- `<PACKAGE_FILE>` 必须是单文件不可变包（`.lkp` 或标准 `.tar`/`.tar.gz`/`.tar.zst`）；**不接受散装目录**（请先通过 `lkit package create` 打包）；
- `--expect-sha256 <HEX>`：可选（CI 非交互推荐），严格核对暂存后的整包 SHA-256，不一致立即拒绝；
- `--no-probe`：关闭本次部署提交前的按需官方对照探测（见[后端合法性与官方对照](../deployment/backend-legality.md#按需官方对照探测与开关)）；
- `--non-interactive` 与 `--lang` 为全局参数。

### Root 执行授权与预校验

受管 Landscape 进程以 `root` 运行，且首次安装会在激活前调用目标程序的 `config` 子命令并传入管理员凭据。因此在**任何包内程序执行之前**：

1. CLI 单次读取输入包并同步计算摘要、写入私有临时副本。预览与入队均使用该副本，CLI 在本地完成整包严格校验（格式、资源上限、SHA-256、ELF 本机架构匹配、内层 `static.zip` 校验）；
2. 向用户完整展示即将执行的程序身份：版本、`build_id`/`commit`、架构、整包 SHA-256、后端 SHA-256 与前端来源，并明确告知以 root 身份执行的风险边界（自定义程序可能修改系统状态，自动回滚仅保障受管文件、服务与网络快照）；
3. 交互模式须显式确认，非交互模式须提供 `--yes`（推荐配合 `--expect-sha256`）；
4. 调用包内 `config` 子命令时限制执行时间为 30 秒、标准输出为 4 MiB，并禁止将密码、完整 TOML、API token 或未脱敏 stderr 写入操作记录、日志与 TUI。

### CLI → daemon 私有输入交接

预校验与确认完成后，CLI 通过本机 socket 提交私有文件路径和整包摘要。daemon 将文件独占复制到私有操作队列目录（`/root/.lkit/run/operations/<operation-id>.pkg`，目录 `0700`、文件 `0600`，`O_NOFOLLOW`），不持 `queue.lock` 执行大文件拷贝，并受单包体积与队列总配额限制。

daemon 在入队前比对暂存文件与已确认的 SHA-256。领取任务后在同一已打开文件描述符上复核整包 SHA-256 并执行解包与事务。操作完成、取消或复制中断后的孤儿 `.pkg` 与 `.password` 由统一队列清理机制回收。

### 未安装分支（首次部署）

机器上无已提交安装状态时，`custom` 以 `ReleaseInput::VerifiedPackage` 进入完整首次安装流水线（对齐 [`lkit install`](install.md)）：

- 首次安装要求程序包声明的 Landscape 版本至少为 `0.25.1`，包括预发布版本在内按
  SemVer 比较。例如 `0.25.1-rc.1` 低于下限。包内 `config --stdout` 输出的版本必须与
  程序包版本一致。此下限不用于打包、检查程序包或切换已有安装。
- 支持 `--install-dir`（或 `LKIT_INSTALL_DIR` / 默认 `/root/.lkit/landscape`）、`--admin-user`、`--password-file` 与网络接管选项，覆盖 systemd、OpenRC、SysVinit；
- **完全支持离线部署**：离线或未配置仓库时绕开仓库解析，不被损坏或不可达的 `[repository]` 阻断；
- **静态页规则**：包内含 `static.zip` 时使用包内前端；不含 `static.zip` 时要求主机已显式配置且可获取的 `[frontend]` 源，否则参数错误拒绝。

### 已安装分支（受控切换与同版本验证）

已有已提交安装时，landscape 根从 `install-state.json` 发现（不接受 `--install-dir`、`--admin-user`、`--password-file`）：

- **构建身份**由 ELF 架构与落盘后端 SHA-256 确定。同一版本的自定义包也从本次授权的包准备候选。
- **版本方向规则**（按 `DeployVersion` SemVer 比较）：
  - **更高版本**（含 prerelease，如 `0.29.2 -> 0.30.0-dev.42`）：默认允许，复用跨版本切换流水线；
  - **相同版本**（如开发阶段反复编译重刷）：默认拒绝，须显式指定 `--allow-same-version`（或交互确认）进入**同版本完整 release 替换事务**；
  - **更低版本**：拒绝（参数错误 `2`），降级统一走 [`lkit restore`](restore.md)。
- **同版本完整 release 替换事务**：
  - 新构建始终在独立事务目录构建，禁止同版本缓存复用；
  - 激活前持久化旧 release 的完整恢复位置与资产身份，通过同文件系统 `RENAME_EXCHANGE`（不支持时走带恢复标记的多步 rename）原子交换整个 `releases/<version>`；
  - 失败回滚恢复**整套原始二进制、基线 ZIP 与静态树**，仅提交后清理旧目录；
  - **首版禁止 `--allow-same-version` 与 `--allow-no-backup` 组合**。
- **跨版本目标目录**在事务内准备，激活时暂存原有的目标版本目录。切换失败或试跑回滚后，
  有原目录则原样恢复，无原目录则恢复为缺失。提交后清理事务保存的旧目标目录。
- **静态页优先级**：
  - 包内含 `static.zip`：默认应用包内前端；显式指定 `--keep-frontend` 时保留当前实际运行页面（重新打包为新版本本地非官方基线 `static.zip`）；
  - 包内不含 `static.zip`：沿用当前实际静态树快照并重新打包为新版本本地非官方基线 `static.zip`，如实记录来源，不伪装官方 ZIP；
  - 均不修改 `config.toml` 的 `[frontend]` 配置。
- **完整性与服务门槛**：当前处于 `drifted` 时须交互确认或 `--accept-drift`（并遵守运行进程与磁盘一致性保护规则）；受管服务定义变化须 `--accept-service-change`；服务已停止且允许跨版本无备份切换时须 `--allow-no-backup`。

### 运行版本与导出契约闭环

目标进程通过基础端口与 `/api/docs` 健康检查后、提交事务前，lkit 验证实际运行后端版本及配置导出契约与 `manifest.version` 一致。导出响应上限 16 MiB，`data.content` 必须是非空的有效 TOML（最多 8 MiB），其中的可选 `version` 必须与部署版本一致。提交前重新读取已发布的活动二进制并核对授权包中的大小和 SHA-256。若版本不匹配或无法满足导出契约，立即触发自动回滚，防止留下后续无法备份、升级或卸载的不可管理现场。

### 试跑确认窗口（`--trial`）

已安装实例须具备运行中的服务、保护备份和有效的 `lkit network startup-check` 启动检查。
试跑还要求 lkit daemon 正在运行、已启用开机自启并支持自动恢复，以便重启后能撤销未确认的切换。
OpenRC 需要 `default` 运行级的有效启动链接。SysVinit 检查 `inittab` 指定的默认多用户
运行级，未指定时检查受管脚本声明的 2、3、4、5 级。链接须指向受管的可执行脚本。
仅在其他运行级启用、链接失效或无法确认开机启动时，拒绝试跑。
systemd 的 `[Service]` 中须有未被清空且不忽略失败的 `ExecStartPre`。OpenRC 和 SysVinit
脚本须在检查失败时终止启动。满足条件后可通过 `--trial <DURATION>`（如 `--trial 5m`，
范围 1 秒至 24 小时，支持 s、m、h）启用试跑确认窗口：

1. 目标版本通过健康检查与版本契约校验后不立即提交，而是写入 pending 状态并进入 `awaiting_trial_confirmation`，CLI 返回 `0` 并输出确认命令与截止时间；
2. 开发者在窗口内实测转发、DNS、Web UI 与管理连通性后执行 `lkit custom confirm`完成提交；
3. 若新包导致断网失联、整机重启或窗口超时，daemon 自动使用保护 `.lkb` 与完整 release 恢复依据回滚到上一个稳定版本；用户也可主动运行 `lkit custom rollback` 立即回滚。

用 `lkit status` 查看事务 ID。确认或回滚命令可用 `--transaction <ID>` 指定已核对的试跑。
ID 必须是带连字符的小写 UUID。格式错误时 CLI 在解析参数时以 `2` 退出，不向 daemon 提交请求。
省略时，CLI 读取当前试跑事务的 ID。提交新决定时，若 ID 与当前试跑不符，daemon 拒绝请求，
CLI 提示事务已变更或不再等待确认并返回 `2`。daemon 按事务 ID 排队，保留候选版本时复核启动标识和截止时间。
试跑仍待决定或正在回滚时，可用 `custom rollback` 请求或跟踪回滚。若自动恢复先完成，已受理的回滚任务根据同一事务记录成功。
重复提交已受理的同一决定会返回原任务 ID。另一终端可通过 F4 选择该事务，按 C 保留版本或按 R 回滚，再按 Enter 提交。

通过 `lkit frontend status` 或打开控制台查看正式版本和试跑版本的程序摘要、
待确认前端和截止时间。服务已停止、运行身份无法核实、候选页面或 `static.zip` 发生变化或缺失时，
试跑主屏、F4 和 `lkit status` 在有效窗口内只提供回滚。F4 会撤销失效的确认提示。
修复后等待后台核验，或按 F5 刷新主屏。控制台只对屏幕所示事务提交决定。

状态提示可能滞后数秒。daemon 执行确认时在安装锁内重新核对原安装状态、候选程序、
`static/` 目录和 `static.zip` 的摘要、服务运行身份、启动标识和截止时间。
核验失败时拒绝保留候选，仍可执行 `lkit custom rollback`。

激活前持久化启动标识。激活、验证阶段跨重启及确认窗口过期时禁止启动候选版本。
回滚期间仅在旧版本与数据均恢复、`restored-boot-id` 与本次开机匹配时才允许服务启动。
同版本回滚按完整目录摘要恢复原目录和文件权限。daemon 回滚失败时在
`transactions/<id>/rollback-failed.txt` 写入脱敏原因，并在关联操作记录中按提交语言写入失败类别和退出码 `6`。
`custom rollback` 根据回滚任务的状态报告失败并返回 `6`。
daemon 继续重试，回滚成功后删除该文件。

### 官方对照判定与退出码

- 若 `manifest.version` 为 `StableVersion` 且未禁用自动探测（`[verification] auto_probe = true` 且未传 `--no-probe`），提交前尽力对照官方信任根：一致提交为 `official`，不一致提交为 `custom (mismatch)`，离线/不可达提交为 `custom (unverified)`；
- `manifest.version` 为 prerelease 或禁用探测时直接提交为 `custom (unverified)`；
- 退出码沿用生命周期契约：成功 `0`、普通失败 `1`、参数错误 `2`、激活失败自动回滚成功 `5`、回滚未完成 `6`、取消/停止观察 `130`（见[输出与退出码](output-and-exit-codes.md)）。
