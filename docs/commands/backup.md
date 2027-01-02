# `lkit backup`

`backup` 管理可长期保留的 `.lkb` minimal 配置级备份。`backup create` 创建手工快照。
switch、后端 repair、restore、reinit 和 uninstall 创建自动保护快照，
统一使用[备份与回滚](../backup/lkb-and-rollback.md)规定的检查。

```text
lkit backup create [--remark <TEXT>] [--output <PATH>]
lkit backup export --backup <ID> --output <PATH>
lkit backup list
lkit backup show (--backup <ID> | --file <PATH>)
lkit backup verify (--backup <ID> | --file <PATH>)
lkit backup delete --backup <ID> [--yes]
```

`--non-interactive` 和 `--lang` 仍是全局参数，可放在子命令前后。

备份存放在 `/root/.lkit/backups/`，与 Landscape 安装根无关。安装根从
`install-state.json` 发现，命令不接收 `--install-dir`。

本地列表和按 ID 操作要求 `backups/` 为真实目录。目录缺失时列表为空，目录是符号链接时
列表报错。创建备份时也会检查暂存目录 `backups/.tmp/`，拒绝向符号链接目录写入。
恢复任务执行时会重新打开并检查本地备份。外部备份仍可通过 `--file <PATH>` 指定。

`backup create`、`backup export` 的 `--output` 和 `backup show`、`backup verify`、`restore` 的 `--file`
都必须写明文件名。路径以 `/`、`/.` 或 `/..` 结尾时返回参数错误 `2`。
例如，`copies/` 尚不存在时，`backup create --output copies/` 不会提交任务或创建名为 `copies` 的文件。
应先创建目录，再指定 `--output copies/manual.lkb`。

Linux 上，创建和删除由 daemon 持锁执行。CLI 输出任务 ID，断线后可在另一个终端用
`lkit status` 或 F4 核对进度和结果。写请求没有收到回执时先查询任务列表，避免重复创建。

CLI 和控制台通过 [daemon socket](../service/socks/README.md#lkit-主机客户端) 获取托管备份列表、按 ID 查看和校验备份、执行恢复/重新部署预检及下载副本。
这些只读查询和导出接口不要求当前存在已安装的 Landscape：卸载后保留在 `/root/.lkit/backups/` 下的备份仍可通过运行中的 daemon 列出、查看、校验、导出或按 ID 重新部署。
创建与删除备份仍要求已登记的安装。daemon 不可用或拒绝请求时，客户端报告错误，不直接读取托管目录。跨版本试跑时，列表仍按托管目录读取，创建、删除和恢复仍需通过各自的部署状态检查。

控制台（裸 `lkit`）在 Backup 面板提供同样的能力：列表做快速读取（只读 32 字节 header 与
metadata JSON，不做归档校验和与解包校验），Enter 查看 metadata 详情，V 对选中备份执行与 `backup verify` 相同的完整校验，列表和详情页按 E 可[导出副本](#backup-export)。
已安装时提供“创建备份”动作（输入备注后提交任务，进度以文件数显示在居中弹窗，如 `归档 12/87 个文件`，完成后自动刷新列表，不退出控制台）、D 删除确认层和 R 恢复确认层；未安装时隐藏创建与删除入口，保留列表、详情、校验、导出与 R 重新部署确认层（展示目标安装根、接口与 MAC 映射、网络地址和确认窗口）。
确认通过后由控制台把结构化 `Restore` 请求交给共享命令分发，由 daemon 原生执行。面板在非 root 或安装状态不可读时明确提示不可用。
完整性通过后还需检查恢复或重新部署条件。可执行文件与声明的架构不符、前端归档为空、当前主机架构不匹配、缺少网络映射依据、目标目录残留 `data/` 或网卡不匹配时，面板会说明无法操作的原因，并禁用确认提交。

## `backup create`

创建备份不会停止、启动或重启 Landscape，也不改变 `current`、安装状态或仓库来源。
daemon 取得安装锁后执行，避免与 switch、repair 或 restore 同时运行。
发现未完成事务时直接拒绝创建，并提示由 daemon 完成恢复或网络确认；daemon 不可用时
仍然拒绝，不在 CLI 或 TUI 的备份线程中代替 daemon 停启服务、回滚或继续卸载。
事务记录、当前安装和恢复现场保持不变。

创建前必须满足：

- 安装状态完整且当前版本与 `current` 一致；
- 当前实例正在运行，并能通过固定配置导出 API 返回与活动版本一致、非空且有效的 TOML；
- 磁盘后端二进制、`static/` 和 `geo_tmp/` 能按 `.lkb` v1 规则读取（非官方 `custom`
  与 `drifted` 状态不阻断手工取证快照，后端身份与 `drifted_at_backup` 如实写入
  metadata 的 `backend` 对象，详见[后端合法性与官方对照](../deployment/backend-legality.md)）；
- 当前架构为 `x86_64`、`aarch64`、`riscv64` 或 `loongarch64`。

备份从运行中的受管服务导出配置。
无法导出配置、token 不安全、配置版本不一致或归档自校验失败时，不生成最终备份文件。

默认备份写入：

```text
/root/.lkit/backups/<backup-id>.lkb
```

`--output <PATH>` 额外保存一份[外部副本](#backup-export)。CLI 在提交前检查目标和父目录可写性，
等待任务时不保留临时文件。CLI 提前退出时，已受理的创建任务仍由 daemon 执行。
若备份已创建但副本写入失败，CLI 返回非零并报告托管备份 ID 和路径。
可在另一个终端用 `lkit backup list` 查找 ID，再用 `backup export` 重试。

`--remark` 是最多 256 个字符的单行说明，不得包含控制
字符；手工备份写入 metadata 的 `auto: false`。

未提供 `--remark` 时：交互模式在创建前通过 `/dev/tty` 提示输入备注，直接 Enter 表示不写
备注；非交互模式（`--non-interactive` 或无法打开终端）缺省为空。无论来自参数还是
交互输入，备注都统一校验（最多 256 字符、单行、无控制字符），非法时返回参数错误 `2`。

备份包含后端二进制、当前静态页面、备份时从 `current/static/` 现场打包的
`static.zip`（与 `static/` 树同源同刻，含自校验；目录含符号链接等非法条目时备份
失败并指明条目）、导出的 `landscape_init.toml` 和 `geo_tmp`，不包含：

- `landscape_db.sqlite` 及其他数据库文件；
- `landscape_api_token`；
- 日志、指标、socket 和其他运行时文件。

因此它是配置级恢复能力，不是数据库级灾难备份。

在交互式终端直接运行 `lkit backup create` 时，stderr 显示内联进度条：先显示导出配置，
然后按文件数显示归档进度（如 `50% 3 / 6 files`），落盘校验阶段显示完成。事件不包含归档文件名。
进度条只用于展示，不改变命令的退出码与输出；非终端或 `--non-interactive` 下不显示。

## `backup export`

`lkit backup export --backup <ID> --output <PATH>` 从 Linux daemon 下载已有的托管备份。
使用 `backup list` 中的备份 ID，不能传任务 ID 或 `--file`。导出要求可用的 daemon，不要求当前存在已安装的 Landscape（卸载后保留的备份同样可按 ID 导出）。
每次重试都从头下载同一份备份，不创建新快照或后台任务。

`backup export` 和 `backup create --output` 使用相同的写入规则。

- 目标必须在托管备份目录之外，相对路径按当前工作目录解析。父目录必须存在且可写。
- CLI 通过 `show` 获取文件长度和整文件 SHA-256，下载到目标目录内的私有临时文件。
  长度和摘要一致时才原子发布权限为 `0600` 的副本。即使同名文件在下载期间出现，也拒绝覆盖文件或符号链接。
- 下载失败会清理临时文件。在 `backup export` 下载期间按 Ctrl+C 会清理临时文件并以退出码 `130` 结束。
  要完整检查归档内容，可对副本执行 `lkit backup verify --file <PATH>`。

## `backup list`

枚举 lkit 地盘（`/root/.lkit/backups/`）下的 `.lkb` 文件。按创建时间降序排列，时间相同时按文件名升序排列。
文件名必须与内部备份 ID 一致。异常条目排在末尾，打开时已被删除的文件会跳过。输出至少包含备份
ID、创建时间、Landscape 版本、后端状态（`official` / `custom` / `drifted` / `legacy`）、
架构、`auto`、scope、remark 和 metadata 状态。除内容校验
外，每个条目还执行与 `show`/`verify` 相同的安全校验：必须为 root 所有、权限不宽于
`0600` 的普通文件。损坏、权限或所有者不安全以及符号链接条目显示为 invalid 并使命令
返回普通失败；符号链接不会被跟随。

## `backup show` 与 `backup verify`

`--backup <ID>` 只解析 lkit 地盘备份目录的备份 ID，ID 必须符合备份 ID 格式
`YYYYMMDD-HHMMSS-<8位小写hex>`，其他取值视为参数错误；`--file <PATH>` 用于检查外部
复制的备份。外部文件由客户端离线检查，无需安装 Landscape 或启动 daemon。路径必须指向 root 所有、权限不宽于 `0600` 的普通文件。
`--file` 的父目录经解析后必须位于托管备份目录之外。直接指定托管文件或通过父目录别名指向它时，命令提示改用 `--backup <ID>`。

`show` 校验 header、metadata、零填充和 tar.gz checksum，展示 metadata 和备份边界；`verify` 还会流式检查归档路径、条目类型和内容完整性，但不会改变安装现场。内容完整性要求
与 restore 相同：`landscape-webserver`、`landscape_init.toml` 与 `static.zip` 必须为
普通文件，`static/` 与 `geo_tmp/` 必须为目录；缺失任一必需条目的备份拒绝通过。
`verify` 检查 `landscape_init.toml` 是否为非空的 UTF-8 TOML。配置声明 `version` 时，
该值须与 metadata 的 Landscape 版本一致。错误输出不包含配置内容。
校验和恢复共用归档遍历与路径校验。校验时流式读取归档条目和后端摘要，最多读取
16 MiB 配置内容，避免在路由器的临时分区展开整份备份。

## `backup delete`

`--backup <ID>` 只解析 lkit 地盘备份目录的备份 ID，ID 必须符合备份 ID 格式
`YYYYMMDD-HHMMSS-<8位小写hex>`，其他取值视为参数错误。目标必须存在且为 root 所有、
权限不宽于 `0600` 的普通文件（不跟随符号链接），符号链接、权限不安全与缺失的备份
拒绝删除。删除前取得安装锁，并校验持久化事务中的保护备份和恢复目标引用。
尚未终结的事务引用该备份时拒绝删除，即使事务正在等待下一次恢复重试、当前没有
执行线程持锁也一样。事务不可读取或损坏时不能证明备份可安全删除，删除操作失败。

交互模式先提示输入完整 `yes` 确认（其他输入视为取消并返回普通失败）；`--yes` 跳过
确认；非交互模式缺少 `--yes` 视为参数错误。删除不可恢复；用户确认不能绕过事务引用保护。

`verify` 读取 v1 `.lkb`，包括缺少 `backend` 元数据及网卡依据的历史备份。
所有 v1 备份都携带 `static.zip`，restore 可以从备份
内容现场计算静态资产身份（该身份不要求与任何仓库 manifest 一致；恢复后如需回到
仓库身份，`repair static` 可恢复），不需要在 metadata 中记录仓库来源。
