# `lkit repair`

修复现有安装的受管发布资产或服务定义。

```text
lkit repair static [--repository [<BASE_URL>]] [--official]
lkit repair binary [--repository [<BASE_URL>]] [--yes]
lkit repair service
```

- `static`：备份当前静态目录并恢复活动版本的静态页面，不创建 `.lkb`。恢复目标按
  配置的意图决定：激活了自定义前端源（[`[frontend]`](../deployment/config.md#自定义前端frontend)）时
  直接拉取该前端源并整体替换 `static/`（**不查询后端官方 Release**，开发版后端与离线
  前端调试场景均可独立工作）；否则恢复所选发布仓库的页面；
- `--official` 跳过自定义前端源。未指定 `--repository` 时只使用受信官方来源，默认仓库为
  第三方时使用内置官方镜像。显式指定的仓库优先，第三方页面按实际来源记录为
  `http` 或 `github`，并保留仓库位置。下次 `switch`/`update` 仍会应用已激活的自定义前端；
- `binary`：作为非官方后端回到主线的标准转正与修复入口（详见
  [后端合法性与官方对照](../deployment/backend-legality.md#转正与逃生路径)），按三分支执行：
  1. 落盘字节与受信官方摘要一致且运行进程一致 → 执行带轻量可恢复事务证据的**纯元数据
     转正**（更新 `official_verification` 为 `verified`，不下载、不停服、不创建 `.lkb`）；
     若磁盘已一致但运行进程仍为旧构建，阻止转正并要求先处理进程和磁盘不一致；
  2. 官方主线存在活动版本但落盘不一致（`custom` 或 `drifted`）→ 经显式确认后下载并
     校验官方后端，创建保护 `.lkb`、替换并执行完整健康检查（失败自动回滚）。
     非交互替换须指定 `--yes`，daemon 按确认时的磁盘摘要复核，纯元数据转正无需授权替换；
  3. 官方主线不存在活动版本（如 prerelease 开发版）→ 明确提示无法原地转正，引导使用
     `update --accept-custom-backend`、`restore` 或 `uninstall`。
- 所有修复都只允许现有安装，并且不会隐式切换版本。landscape 根从
  `install-state.json` 发现，命令不接收 `--install-dir`。
- 未指定 `--repository` 时按 显式 CLI > `config.toml` > 官方 GitHub 的优先级解析来源
  （文件缺失时官方 GitHub，损坏时报错阻断，见[配置文件](../deployment/config.md)）。
  `repair static` 指定 `--repository` 时，即使 `config.toml` 损坏也能从指定仓库恢复页面。
- static/binary repair 始终验证本次实际使用的资产：下载物与本次解析来源的元数据（manifest /
  `SHASUM256sum.txt`）严格一致；从发布仓库恢复页面后更新 state 中的 static archive 身份
  并刷新版本目录 `static.zip`（恢复备份/手工替换造成的身份漂移）。binary repair
  在导出配置和停服前校验下载程序的 ELF 格式及本机架构。使用第三方仓库时还要求
  解压后的后端身份与安装锚点一致。磁盘后端已漂移时，
  从任何仓库替换都需要交互确认或 `--yes`。下载后 daemon 再次核对准备阶段读取的磁盘摘要。
  成功后不写入、不修改 `config.toml`。
- 自定义前端源不可达时，本次操作失败并提示使用 `--official`。交互前端可在用户
  确认后提交新的官方修复请求；daemon 不读取终端，也不隐式回退。

自定义前端包的格式、发布协议与校验规则见[前端开发规范](../frontend/developer.md)。

纯元数据转正使用 schema v16 的同版本 `repair` 事务。允许的阶段为
`preparing`、`committed`、`failed`，禁止资产备份、服务操作与网络接管。中断恢复依据
`install-state.json` 的事务 ID、版本及现场官方摘要判断是否已发布，未发布时结束为
`failed`，已发布且一致时补记 `committed`。

## 执行、查询与取消

三种修复都由 daemon 直接执行，CLI／TUI 只提交结构化参数并展示持久化状态，不创建
lkit worker。daemon 必须支持对应操作类型；缺失或版本不匹配时拒绝提交，不能改为
前端内联执行。安装锁被占用或存在阻断事务时保持排队，领取后重新验证现场。
static／binary 请求绑定提交时的活动版本；排队期间版本变化会使请求失败。
binary 请求携带批准的磁盘摘要时，daemon 在查询仓库、转正或停服前核对现场。
摘要变化要求重新确认，磁盘恢复成安装锚点或与官方构建一致时也适用。

提交后输出操作 ID。`lkit operation status <id>` 查询当前阶段、下载进度、可取消
状态及结果，`lkit operation list` 列举记录；前端断开后记录仍保留，重新查询不重放
操作。CLI 的 Ctrl+C 结束等待，不取消 daemon 工作流。

`lkit operation cancel <id>` 可以取消排队请求；static／binary 在下载阶段还允许
协作取消，完成临时文件清理后才报告取消成功。开始准备、备份、停服务或修改文件后
拒绝取消；service 领取后不允许取消。取消与阶段切换的竞争由 daemon 裁定，前端
展示的进度不构成修改许可。完整规则见[daemon 操作管理](../service/daemon.md)。

## 资产修复与恢复

static 修复不停止服务。修改前保存静态目录、原 `static.zip` 及旧安装状态。
同一文件系统支持 `RENAME_EXCHANGE` 时原子交换静态目录，否则使用可恢复的两步改名。恢复
必须让这些对象保持一致，不能只恢复页面而保留新归档或新摘要。不创建 `.lkb`，不
重建 Landscape data。binary 修复按安装记录的 systemd、OpenRC 或 SysVinit 后端
管理服务。停止服务前必须创建完整的保护备份，导出的版本须与活动版本一致，配置须为
非空且有效的 TOML。磁盘后端已漂移且与运行进程不一致时，daemon 在下载替换二进制前
拒绝修复。
激活失败使用 `.lkb`、旧二进制、旧状态和服务快照恢复，并执行相应健康验证。

两种资产修复提交前中断按各自事务恢复；事务已经提交但操作结果未写入时补写成功，
不重新执行。恢复失败保留诊断现场和阻断依据。详见
[Repair 阶段转换](../workflows/lifecycle.md#4-repair-阶段转换)。

## 服务定义修复

`lkit repair service` 将现有 Landscape 的受管服务定义更新为当前 lkit 对应后端的
定义，包含 `lkit network startup-check`。支持 systemd、OpenRC 和 SysVinit；不切换
后端、不下载资产、不修改 Landscape 配置和数据、不创建 `.lkb`，不接受仓库参数。
`repair static` 和 `repair binary` 不承担服务定义迁移。

命令要求已提交的安装、可用的匹配后端和支持服务修复操作的运行中 daemon。
写入前验证安装状态中的定义摘要及系统注册链接；定义被手工修改、注册指向外部路径
或身份无法验证时拒绝覆盖，并报告冲突路径。

事务保存原定义字节、权限、注册信息、开机启动状态和安装状态快照。新定义先在临时
文件中生成并校验，再原子替换；systemd 同步系统盘上的受管启动副本并执行
`daemon-reload`，OpenRC／SysVinit 使用各自的定义校验和注册检查。验证后提交原件的新
摘要。更新不启动、停止或重启 Landscape，不改变启用状态、持久或运行时的 systemd
启动成员、runlevel 或 SysVinit 启停链接顺序。

同一次主机启动内，中断恢复保留原运行时成员并校验原运行状态；整机重启后，
systemd 运行时成员到期，不重新创建，也不要求服务仍具有重启前的运行状态。
恢复仍不主动启动或停止 Landscape，安装状态记录实际有效的启用状态。

systemd 定义包含安装根的 `RequiresMountsFor`。即使原件字节已经匹配，只要注册仍
直接指向安装根或启动副本需要同步，修复仍通过事务完成该工作；原件、副本和注册
均匹配时才直接返回。迁移仅接受已知属于本安装的链接，损坏副本或外部链接不覆盖。

进入提交阶段前失败或进程中断，恢复原定义、权限、注册和安装状态，校验并同步对应
启动副本后重新加载服务管理器。提交阶段持久化后，中断恢复续做新定义及启动副本
校验与安装状态提交。
恢复失败保留事务和备份，由恢复入口重试，不能标记修复成功。提交成功后可以执行 reinit。
