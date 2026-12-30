# lkit daemon 本机管理协议（Unix 域 socket）

Landscape 后端负责管理员授权、操作确认和参数映射。浏览器只访问 Landscape 管理 API。
后端按允许的方法构造请求，禁止透传浏览器提交的任意 JSON。两端可独立定义协议类型。

[能力发现](#能力发现) · [管理方法](#管理方法) · [任务查询与断线](#任务查询与断线) · [备份下载](#备份下载) · [程序包与外部备份上传](upload.md) · [错误码](#错误码)

启用 `experimental-sse` 的构建还提供独立的 [全局状态、任务操作、备份与 SSE 订阅接口](events.md)。

## 连接与权限

- Linux 本机流式 socket（`AF_UNIX`、`SOCK_STREAM`）路径为 `/run/lkit/daemon.sock`，与安装路径、Flare、HTTP 代理和 TCP 端口无关。
- daemon 持有实例锁后创建目录（`root:root 0700`）和 socket（`root:root 0600`）。服务端通过 `SO_PEERCRED` 检查对端 UID，仅接受 UID 0，其他连接直接关闭。协议不传递密码、会话或 API token。
- 正常退出时清理自己创建的 socket。异常退出后只清理同路径、root 所有且连接被拒绝的旧 socket。目录权限异常、符号链接、普通文件或活跃 socket 会保留并记录错误，daemon 继续恢复和调度。
- 连接失败时可暂时禁用管理入口，保持 Landscape 正常运行。启动或重连后先查询 `info`。

## 请求与响应

每条连接处理一次请求。请求和响应头各为一行以 LF 结尾的 UTF-8 JSON 对象。管理请求无需先关闭写端。
`backup.download` 成功时响应头后附带二进制正文。上传先接收就绪响应，再发送文件并关闭写方向，
最后读取预览或错误响应，详见[上传握手](upload.md#上传握手)。服务端发送完毕后关闭连接。

请求必须包含整数 `version`、字符串 `method` 和对象 `params`。无参数时传空对象。
名称区分大小写。拒绝未知字段、重复字段和类型错误。可选参数不用时省略，传 `null` 返回 `invalid_params`。

| 请求结果 | 布尔值 `success` | 其他顶层字段 |
| --- | --- | --- |
| 查询成功、传输就绪或上传校验成功 | true | `result` 对象 |
| 任务已持久化入队 | true | 字符串 `operation_id`，无 `result` |
| 请求失败 | false | `error` 对象，含字符串 `code`，无 `message`。仅重启和本地备份恢复的 `confirmation_required` 附带 `confirmation_id` 和 `sha256` |

### 并发与超时

| 范围 | 限制与行为 |
| --- | --- |
| 连接 | 同时处理 16 条，含上传和下载。满额时暂停接收新连接，客户端可能等待或超时，不保证收到 `busy` |
| 请求与响应头 | 读取请求、写回响应头各限 5 秒。请求含 LF 最多 16 KiB，响应头可能更大，应读到 LF |
| 耗时操作 | `service.restart`、`upgrade.check`、`upgrade.apply`、`backup.list`、`backup.restore`、`package.apply`、`backup.apply` 共用 2 个名额，已满返回 `busy` |
| 升级解析 | `upgrade.check` 和 `upgrade.apply` 的仓库解析各限 60 秒 |
| 文件传输 | 上传和下载共用 2 个名额，已满返回 `busy`。正文单次读或写连续 30 秒无进展时断开，无总时限 |

5 秒的读写限制不含方法执行时间。恢复预检会读取整个归档，等待时间应考虑备份大小。

## 能力发现

以 `version=1` 调用 `info`。`result.lkit_version` 是 daemon 的构建版本字符串。
按下表选择请求版本和可用方法。版本字段为整数，方法列表为字符串数组。

| 能力 | 启用条件 | 请求版本 |
| --- | --- | --- |
| 管理 | `result.protocol_version` 为 1，且 `result.methods` 包含目标方法 | 1 |
| 下载 | `result.file_transfer.version` 为 2，且 `result.file_transfer.methods` 包含 `backup.download` | 2 |
| [上传](upload.md) | `result.file_transfer.version` 为 2，传输方法包含 `package.upload` 或 `backup.upload`，管理方法包含 `upload.preview`、`upload.delete` 和对应的确认方法 | 上传用 2，预览、删除和确认用 1 |

缺少 `file_transfer` 时隐藏上传和下载入口，管理功能仍可用。协议版本独立于软件版本和内部操作记录的 schema。
同一协议版本可增加方法和响应字段。忽略未知响应字段，遇到未知状态时继续查询，不推定成功。

## 管理方法

成功响应按顶层字段区分。所有 ID 均为字符串。

| 方法 | `params` 字段 | 成功响应 | 任务 `kind` |
| --- | --- | --- | --- |
| `info` | 无 | `result` 能力信息 | — |
| `operation.status` | `operation_id` | `result` 单条任务 | — |
| `operation.list` | 无 | `result.operations` 最近 20 条任务，按 ID 降序 | — |
| `service.restart` | 可选 `confirm_drift` | `operation_id` | `service_restart` |
| `upgrade.check` | 无 | `result` [升级信息](#升级) | — |
| `upgrade.apply` | `plan_id` | `operation_id` | `switch` |
| `backup.list` | 可选 `offset` | `result` [备份分页](#备份列表) | — |
| `backup.create` | 可选 `remark` | `operation_id` | `backup_create` |
| `backup.delete` | `backup_id` | `operation_id` | `backup_delete` |
| `upload.preview` | `upload_id` | `result` [文件预览](upload.md#读取预览与取消) | — |
| `upload.delete` | `upload_id` | `result` 空对象 | — |
| `package.apply` | [部署确认](upload.md#管理员确认) | `operation_id` | `custom` |
| `backup.apply` | [外部备份恢复确认](upload.md#管理员确认) | `operation_id` | `restore` |
| `backup.restore` | 本地 `backup_id`，可选 `confirm_drift` | `operation_id` | `restore` |
| `backup.confirm` | 原恢复任务的 `operation_id` | 新的 `operation_id` | `network_confirm` |
| `backup.rollback` | 原恢复任务的 `operation_id` | 新的 `operation_id` | `network_rollback` |

`info`、任务查询、`backup.confirm` 和 `backup.rollback` 不要求已有安装。确认和回滚以原恢复任务及其事务为准。
上传预览和删除仅按上传 ID 查询。其余方法要求已有安装。重启、升级、部署、创建、删除和恢复会绑定提交时的安装身份，执行时安装已变化可导致任务失败。
外部文件只能通过上传 ID 引用。接口不接受服务名、命令行、路径、下载地址或跳过保护备份的参数。

## 任务查询与断线

**收到 `operation_id` 只表示入队。** 保存 ID，建议每隔约 2 秒查询一次，按 `status` 判断结果。
`operation.status` 的 `result` 与 `operation.list` 的 `result.operations` 数组元素均包含以下字段。

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `operation_id` | 字符串 | 标准小写带连字符 UUID |
| `kind` | 字符串 | 见[管理方法](#管理方法)。共享队列也包含 CLI 和 TUI 提交的其他任务类型 |
| `status` | 字符串 | 任务状态，终态见下文 |
| `stage` | 字符串 | 当前执行阶段，仅用于展示 |
| `downloaded_bytes` | 非负整数 | 已下载字节数，初始为 0 |
| `total_bytes` | 非负整数或 null | 总字节数，未知时为 null |
| `exit_code` | 0 至 255 的整数或 null | 非终态也可能有退出码 |
| `backup_id` | 字符串或 null | 删除和恢复入队时即有目标 ID（外部备份的 ID 不代表本地存在该备份），创建任务生成备份后返回新 ID，其余为 null |
| `target_version` | 字符串或 null | `switch`、`custom` 或 `restore` 的目标版本。共享队列中的切换目标可能为 `latest` |
| `confirmation_deadline` | 字符串或 null | 恢复任务等待网络确认时的 RFC 3339 UTC 截止时间，不适用或不可读时为 null |

- 非终态为 `queued`、`running`、`recovering`、`awaiting_confirmation`。终态为 `succeeded`、`failed`、`interrupted`、`cancelled`。
- `stage` 包括 `checking`、`downloading`、`preparing`、`stopping`、`waiting_for_source_stop`、`activating`、`verifying`、`rolling_back`、`finished`。
- 任务对象不含 `message`、本机路径或原始请求。可在主机用 `lkit operation status <id> --debug` 排查。

断开连接不会取消已提交任务。daemon 停机时会关闭空闲连接、取消等待中的仓库查询，已进入落盘阶段的提交可能完成但未返回回执。
**未收到回执时先查 `operation.list`。** `package.apply` 和 `backup.apply` 可用原上传 ID 和相同参数重试，任务记录存在时返回原任务 ID。其他写请求不要自动重发。结果不明或状态为 `interrupted` 时请管理员核实现场，详见[串行执行与恢复](../daemon.md#串行执行与恢复)。

## 重启与恢复时的漂移确认

| 方法 | 触发 `confirmation_required` 的条件 | `error.sha256` 指向 |
| --- | --- | --- |
| `service.restart` | 磁盘后端与安装记录的大小或 SHA-256 不符 | 当前磁盘后端 |
| `backup.restore` | 目标备份的 `drifted_at_backup` 为 true | 整个备份文件 |

收到该错误时尚未入队。向管理员显示摘要并说明将以 root 身份执行已变化的程序。
管理员确认后，在原请求的 `params` 中附加 `confirm_drift`，原样传回 `error.confirmation_id`。
`error.confirmation_id` 和 `error.sha256` 均为 64 个小写十六进制字符。确认绑定方法、安装身份、目标和文件摘要。
收到 `plan_changed` 时丢弃旧确认。去掉确认值重发可能直接入队，必须重新征得管理员同意。

重启预检允许与安装记录一致的自定义程序。后端缺失、为空、不可执行或为符号链接、特殊文件时返回 `backend_unavailable`，不能通过确认放行。
重启和恢复在执行时复核程序、服务管理器、注册目标、服务定义及启动保护。重启可能中断 HTTP 请求，任务成功后仍需等待 Landscape 管理 API 恢复可用。

## 升级

`upgrade.check` 使用 lkit 配置的仓库，默认使用官方 GitHub 仓库。没有稳定版或解析失败时返回 `upgrade_unavailable`。
查询成功时 `result` 固定包含以下字段。

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `current_version` | 字符串 | 当前安装版本 |
| `target_version` | 字符串 | 仓库最新稳定版，即使没有更高版本也返回 |
| `available` | 布尔值 | 目标版本高于当前版本时为 true |
| `requires_cli` | 布尔值 | 有更新且后端来源或前端兼容性需人工处理时为 true，提示使用 `lkit update` |
| `plan_id` | 字符串或 null | 仅可直接升级时返回 64 个小写十六进制字符，否则为 null |

`available=false` 时，`requires_cli=false`，`plan_id` 为 null。仅在 `available=true` 且 `plan_id` 非空时提供升级入口。
展示两个版本，管理员确认后向 `upgrade.apply` 原样传回 `plan_id`。
该标识绑定安装状态、版本、仓库与资源校验信息，不授予权限，也不保证幂等。提交时重新解析，计划失效返回 `plan_changed`，需重新检查和确认。
入队后按 [switch 工作流](../../commands/switch.md)创建保护备份、校验和回滚。

## 备份与恢复

备份 ID 格式为 `YYYYMMDD-HHMMSS-xxxxxxxx`，末尾 8 位为小写十六进制。

### 备份列表

`backup.list` 的 `offset` 为非负整数，默认 0。`result.total` 是分页前的条目数，`result.backups` 为当前页数组，最多 50 条。
目录缺失或 `offset` 达到或超过总数时返回空数组。目录是符号链接时返回 `backup_unavailable`。

| `metadata_available` | 条目内容 |
| --- | --- |
| true | 包含 `backup_id`、`created_at`（RFC 3339）、`landscape_version`、`remark`、`auto` 和 `drifted_at_backup` |
| false | 仅包含 `metadata_available` 和 `backup_id`。文件名无效时 ID 为 null，其他元数据字段省略 |

时间、版本和备注为字符串。布尔字段 `auto` 表示是否自动备份，`drifted_at_backup` 表示创建时后端是否漂移，旧备份的漂移标记可为 null。
列表只读元数据。符号链接、特殊文件、属主或权限不符、元数据无效或 ID 与文件名不符的条目标记为不可用。

按创建时间降序、同时间按文件名升序排列，元数据不可用的条目排在末尾。每次请求重新排序后分页。
期间创建或删除备份可能导致重复或遗漏，客户端可按 ID 去重，变更后从第一页刷新。

### 创建与删除

入队前检查安装状态和参数。文件操作在任务执行时进行。

- `backup.create` 执行时导出配置并打包。`remark` 默认为空字符串，最多 256 个 Unicode 字符，禁止控制字符和换行。
- `backup.delete` 执行时检查文件是否存在、权限和事务引用。**删除不存在的备份可能先返回任务 ID，随后任务失败。**

### 恢复与网络确认

1. 管理员选定备份后提交 `backup.restore`。入队前校验内容、架构和目标版本，记录文件 SHA-256，必要时要求[漂移确认](#重启与恢复时的漂移确认)。执行时复验并按[恢复流程](../../commands/restore.md)创建保护备份。
2. 仅当原任务 `kind=restore` 且 `status=awaiting_confirmation` 时提供网络确认和回滚入口。共享队列中的其他待确认任务不适用。网络变化导致断线时，重连后按原 ID 查询。
3. 有 `confirmation_deadline` 时显示截止时间。管理员确认网络可用后发送 `backup.confirm`，或选择 `backup.rollback`。两者均传原恢复任务 ID，禁止自动确认。主机上也可使用 `lkit network confirm` 或 `lkit network rollback`。
4. 保存返回的新任务 ID，继续查询新任务和原恢复任务。原任务的终态可能在后续调度周期才更新。确认成功后原任务成功，回滚成功后原任务失败。

两种请求都要求事务仍在等待网络确认。到期或主机重启后，daemon 会自动回滚，`backup.confirm` 返回 `not_awaiting_confirmation`。
回滚请求入队时不检查截止时间或主机是否重启，执行时仍会复核事务状态。

## 备份下载

`backup.download` 仅接受 `backup_id`，不创建任务、不持有安装锁。已知 ID 时，即使 Landscape 已停止或卸载也可下载保留的备份。
daemon 按[本地备份规则](../../commands/backup.md)检查目录、文件类型、属主、权限、长度、头部和元数据 ID，不校验归档正文。

- 成功时 `result.filename` 为 `<backup_id>.lkb`，`result.size` 为字节数（非负整数）。响应头的 LF 后紧接原始文件字节，正文不附加换行。
- daemon 从同一文件描述符按 64 KiB 分块读取最初声明的字节数。替换或删除文件不会切换来源，文件增长时不发送多余字节。删除后磁盘空间可能要等最后一个读者关闭文件才释放。不要原地改写备份。
- 响应头发送前的错误通过 JSON 返回。传输中读写失败、文件截断或 daemon 停机时直接断开，不追加错误帧。接收端须核对长度，不支持断点续传。

浏览器转发、取消和落盘处理见[备份下载与转发](backup-download.md)。

## 错误码

| `error.code` | 含义与处理 |
| --- | --- |
| `invalid_request`、`invalid_params` | 请求结构或方法参数错误，修正后重试 |
| `unsupported_version`、`unknown_method` | 核对 `info` 中的方法与对应版本 |
| `request_too_large` | 请求含 LF 超出 16 KiB |
| `timeout`、`busy` | 请求读取或仓库解析超时，或操作名额已满，见[并发与超时](#并发与超时) |
| `not_installed`、`installation_unavailable` | 未安装或无法验证安装状态 |
| `backend_unavailable` | 重启或上传预检无法使用受管后端，检查文件和权限 |
| `confirmation_required` | 需确认后端漂移或核对[上传确认参数](upload.md#管理员确认) |
| `operation_not_found` | 任务 ID 格式合法但无对应记录 |
| `not_awaiting_confirmation` | 任务或事务不符合确认或回滚条件，重新查询原任务 |
| `upgrade_unavailable` | 无法获取稳定版本或解析升级信息 |
| `plan_changed` | 升级计划、上传预览或漂移确认已失效，重新检查并确认 |
| `backup_unavailable` | 列表读取、恢复预检或下载打开文件失败 |
| `submission_failed`、`internal_error` | 提交或内部处理失败，核对任务列表及 daemon 日志 |

文件上传专用错误见[上传错误](upload.md#上传错误)。

空连接关闭、对端无权限、响应写入超时或传输中断时，客户端可能收不到 JSON 响应。
