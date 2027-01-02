# lkit daemon 本机管理协议（Unix 域 socket）

Landscape 后端负责管理员授权、操作确认和参数映射。浏览器只访问 Landscape 管理 API。
后端按允许的方法构造请求，禁止透传浏览器提交的任意 JSON。两端可独立定义协议类型。

[能力发现](#能力发现) · [管理方法](#管理方法) · [配置管理](config.md) · [任务查询与断线](#任务查询与断线) · [备份下载](#备份下载) · [程序包与外部备份上传](upload.md) · [错误码](#错误码)

## 连接与权限

- Linux 本机流式 socket（`AF_UNIX`、`SOCK_STREAM`）路径为 `/run/lkit/daemon.sock`，与安装路径、Flare、HTTP 代理和 TCP 端口无关。
- daemon 持有实例锁后创建目录（`root:root 0700`）和 socket（`root:root 0600`）。服务端通过 `SO_PEERCRED` 检查对端 UID，仅接受 UID 0，其他连接直接关闭。连接认证依赖本机进程身份。代理配置写入可能包含代理凭据。
- 若 `/run/lkit` 属于 `root:root`、权限为 `0755` 或 `0750`，且唯一条目是 `root:root 0700` 的 `operations/` 目录，daemon 将父目录权限收紧到 `0700`，保留其中的文件。
- 正常退出时清理自己创建的 socket。异常退出后只清理同路径、root 所有且连接被拒绝的旧 socket。其他目录权限异常、符号链接、普通文件或活跃 socket 会保留并记录错误，daemon 继续恢复和调度。
- 连接失败时可暂时禁用管理入口，保持 Landscape 正常运行。启动或重连后先查询 `GET /v1/info`。

## 请求与响应

通过 Unix socket 发送 HTTP/1.1 请求，每条连接处理一次请求。所有接口都使用 `/v1` 前缀。
POST 和配置写入的正文是 `application/json` 对象，无参数时传 `{}`。未知字段、重复字段和类型错误会被拒绝。
代理地址和配置接口中指定的可清空字段允许显式 `null`，表示删除。GET 和 DELETE 不需要正文。文件内容使用 `application/octet-stream`。

| HTTP 状态 | 响应 |
| --- | --- |
| 200 | 查询结果、已保存的配置视图、删除暂存后的空对象、文件正文或 SSE 流 |
| 201 | 上传申请已受理，返回 `upload_id` |
| 202 | 操作已受理，返回 `operation_id`。任务最终结果按 ID 查询 |
| 4xx、5xx | 应用错误返回 `error.code`，部分错误带确认信息或冲突任务 ID |

### 并发与超时

| 范围 | 限制与行为 |
| --- | --- |
| 连接 | 同时处理 32 条，满额时暂停接收新连接。全局与单任务 SSE 合计最多 16 条 |
| 请求 | 请求头、JSON 正文分别限时 5 秒。管理方法的 JSON 正文最大 16 KiB，本机专用提交接口的限制见下文。响应和文件正文不受该大小限制 |
| 耗时操作 | 重启预检、升级、前端预览与应用、备份列表、恢复预检和上传确认共用 2 个名额 |
| 远程解析 | 每次升级仓库或自定义前端源解析限时 60 秒 |
| 文件传输 | 上传申请、接收校验和下载共用 2 个名额。等待上传正文或响应写入连续 30 秒无进展时中断，无整文件时限 |

订阅、耗时操作或文件传输名额不足时返回 503 和 `busy`。恢复预检会读取整个归档，等待时间应考虑备份大小。

## 能力发现

`GET /v1/info` 返回协议版本 `protocol_version=1`、daemon 构建版本 `lkit_version`、功能列表
`capabilities`（`state`、`events`、`operations`、`network`、`config`、`config.sources`、`config.frontend`、`config.flare`、`service`、`upgrade`、`frontend`、`backups`、`uploads`）
以及上传限制 `max_upload_bytes`、`reservation_ttl_seconds`、`upload_ttl_seconds`。

lkit 在检查管理接口、启动或重启服务、读取状态和建立订阅时，用 `GET /v1/info` 核验基础能力。
单次探测限时 1 秒，包含连接和读取响应。要求协议版本为 1，且同时支持 `state`、`events` 和 `operations`。
允许额外能力和不同的构建版本。路由不存在、方法不支持、协议版本不符或缺少基础能力时提示不兼容。
连接失败、超时、服务繁忙或响应损坏时提示接口不可用。具体操作仍须通过各自的能力和参数检查。

## 管理方法

任务 ID、网络事务 ID 和上传 ID 分别标识不同对象，均使用小写带连字符的 UUID。
下表中的路径均相对于 `/v1`。状态快照、事件和多终端操作见[状态与订阅](events.md)。

| HTTP 方法及路径 | 输入 | 响应或任务类型 |
| --- | --- | --- |
| `GET /config` | 无 | [配置总览](config.md) |
| `GET /config/ui`、`PUT /config/ui` | 写入时传 `language` | 语言预设 |
| `GET /config/sources`、`PATCH /config/sources` | 写入时仅提交改动的配置段及各自的 `revision` | [默认仓库与自动核验](config.md#版本来源) |
| `GET /config/frontend`、`PATCH /config/frontend` | 写入时传 `revision`、`action` 和对应参数 | [自定义前端源](config.md#自定义前端源) |
| `GET /config/proxy`、`PATCH /config/proxy` | 写入时传 `revision` 和修改字段 | 脱敏代理视图 |
| `GET /config/flare`、`PATCH /config/flare` | 写入时传 `revision` 和修改字段 | [Flare 配置及监听状态](config.md#flare-恢复通道) |
| `POST /config/flare/psk` | 空对象，仅用于显式查看 | 发现密钥和配置版本 |
| `GET /state`、`GET /events` | 无 | 全局快照、全局 SSE |
| `GET /operations` | 无 | `operations` 数组，最近 20 条任务，按 ID 降序 |
| `GET /operations/{id}`、`GET /operations/{id}/events` | 任务 ID | 单条任务、单任务 SSE |
| `GET /operations/{id}/timeline` | 任务 ID | 类型化步骤时间线 |
| `POST /operations/{id}/cancel` | 任务 ID | 被取消的任务 ID |
| `POST /operations/{id}/confirm`、`POST /operations/{id}/rollback` | 原恢复任务 ID | `network_confirm`、`network_rollback` |
| `POST /network/{id}/confirm`、`POST /network/{id}/rollback` | 事务 ID，可选 `language` | `network_confirm`、`network_rollback` |
| `POST /service/restart` | 可选 `confirm_drift` | `service_restart` |
| `GET /upgrade/check` | 无 | [升级信息](#升级) |
| `POST /upgrade/apply` | `plan_id` | `switch` |
| `POST /frontend/check` | `target` | [前端应用预览](#前端应用) |
| `POST /frontend/apply` | `target`、`plan_id`，自定义源需 `confirm_same_origin` | `frontend` |
| `GET /backups` | 可选查询参数 `offset` | [备份分页](#备份列表) |
| `POST /backups` | 可选 `remark` | `backup_create` |
| `DELETE /backups/{id}` | 备份 ID | `backup_delete` |
| `GET /backups/{id}/download` | 备份 ID | [备份文件](#备份下载) |
| `POST /backups/{id}/restore` | 备份 ID，可选 `confirm_drift` | `restore` |
| `POST /uploads` | `kind`、`size` | 上传 ID |
| `PUT /uploads/{id}/content` | 原始文件正文 | [文件预览](upload.md#读取预览与取消) |
| `GET /uploads/{id}`、`DELETE /uploads/{id}` | 上传 ID | 文件预览、空对象 |
| `POST /uploads/{id}/apply` | [管理员确认](upload.md#管理员确认) | `custom` 或 `restore` |

重启服务、应用前端、创建和删除备份可用请求头 `Accept-Language` 指定操作记录的语言，取值为 `zh` 或 `en`。省略或不支持时使用 daemon 默认语言。

重启、升级、应用前端、部署、创建、删除和恢复会绑定提交时的安装身份。上表中的管理接口不接受服务名、命令行、路径、下载地址或跳过保护备份的参数。

## lkit 主机客户端

`/v1/local/` 供同机 lkit CLI 和控制台使用，与管理方法共用 root 专用 socket 和队列。
该路径可以携带主机路径、安装凭据及用户已确认的部署选项，禁止从 Landscape API 转发。
它与上面的管理方法依靠同一套主机权限，路径本身不提供额外的权限隔离。

| HTTP 方法及路径 | 用途 |
| --- | --- |
| `POST /v1/local/operations` | 提交安装、安装状态核对、迁移、重新初始化、版本切换、恢复、空机导入、修复、卸载、前端应用或本地包部署。正文含绝对安装根、语言和一项类型化操作，上限 1 MiB。返回 202 和任务 ID。 |
| `POST /v1/local/trials/{id}/confirm`、`POST /v1/local/trials/{id}/rollback` | 按试跑事务 ID 提交决定，返回 `trial_confirm` 或 `trial_rollback` 任务 ID。见[任务操作](events.md#任务操作)。 |
| `GET /v1/local/backups/metadata` | 控制台列表返回文件名 `name`、字节数 `size` 和完整元数据 `metadata`。不要求当前已安装 Landscape。无法安全打开时大小为 null，元数据不可用时为 null。 |
| `GET /v1/local/backups/full` | CLI 列表使用相同结构，逐项完整校验归档。不要求当前已安装 Landscape。 |
| `GET /v1/local/backups/{id}/show` | 校验容器和归档校验和，返回 `metadata`、`metadata_bytes`、整文件字节数 `size` 和整文件摘要 `sha256`。不要求当前已安装 Landscape。 |
| `GET /v1/local/backups/{id}/verify` | 完整检查归档内容和配置，成功响应同 `show`。不要求当前已安装 Landscape。 |
| `GET /v1/local/backups/{id}/review` | 控制台校验及按 ID 恢复／重新部署预检。返回 `metadata` 和 `confirmation`。完整性通过后，已安装时 `Ok` 携带绑定安装身份和文件摘要的 `restore` 上下文，未安装时 `Ok` 携带含物理接口身份的 `bootstrap` 上下文，`Err` 说明不能恢复或重新部署的原因。 |

客户端按自身工作目录解析本地输入路径，daemon 在入队前暂存本地程序包和前端归档。
收到受理回执后，CLI 在等待任务结果前释放自己的临时副本。
恢复请求携带已核对的备份摘要和安装身份，执行时重新核对。安装密码由 daemon 写入私有输入文件，
不出现在回执、任务 JSON 或事件中。调用端不得记录请求正文。
托管备份的列表、单项检查与本地文件暂存共用耗时操作名额。列表响应上限为 64 MiB，单项检查响应上限为 2 MiB。
单项检查只接受备份 ID，文件名与元数据 ID 必须一致。检查不创建任务。客户端遇到错误时不回退到本机目录。
`backup export` 和 `backup create --output` 按备份 ID 下载副本，客户端用 `show` 的长度和摘要核对[下载](#备份下载)的数据流。外部文件的独立查看和校验在客户端完成。

## 任务查询与断线

保存 `operation_id`，通过[单任务订阅](events.md#单任务订阅与重连)或查询跟踪结果。
`GET /v1/operations/{id}` 与 `GET /v1/operations` 的 `operations` 数组元素均包含以下字段。

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `operation_id` | 字符串 | 标准小写带连字符 UUID |
| `kind` | 字符串 | 见[管理方法](#管理方法)。共享队列也包含 CLI 和 TUI 提交的其他任务类型 |
| `status` | 字符串 | 任务状态，终态见下文 |
| `revision` | 非负整数 | 持久化任务记录的修订号 |
| `stage` | 字符串 | 当前执行阶段，仅用于展示 |
| `current_step` | 字符串或 null | 最近一条类型化执行步骤枚举，尚未记录步骤时为 null |
| `downloaded_bytes` | 非负整数 | 已下载字节数，初始为 0 |
| `total_bytes` | 非负整数或 null | 总字节数，未知时为 null |
| `exit_code` | 0 至 255 的整数或 null | 非终态也可能有退出码，语义见下表 |
| `failure_code` | 字符串或 null | 仅 `status=failed` 时非空，取值为 `failed`、`invalid_usage`、`rolled_back`、`recovery_incomplete` |
| `backup_id` | 字符串或 null | 删除和恢复入队时即有目标 ID（外部备份的 ID 不代表本地存在该备份），创建任务生成备份后返回新 ID，其余为 null |
| `target_version` | 字符串或 null | `switch`、`custom`、`restore` 或 `bootstrap` 的目标版本。共享队列中的切换目标可能为 `latest` |
| `confirmation_deadline` | 字符串或 null | 恢复任务等待网络确认时的 RFC 3339 UTC 截止时间，不适用或不可读时为 null |

- 非终态为 `queued`、`running`、`recovering`、`awaiting_confirmation`。终态为 `succeeded`、`failed`、`interrupted`、`cancelled`。
- `stage` 包括 `checking`、`downloading`、`preparing`、`stopping`、`waiting_for_source_stop`、`activating`、`verifying`、`rolling_back`、`finished`。
- `GET /v1/operations/{id}/timeline` 返回 `operation_id` 与按递增 `sequence` 排列的 `entries` 数组（上限 128 条）。每条包含 `sequence`、`at`（RFC 3339 UTC）和严格枚举的 `event`（`{"step": ...}`、`{"stage": ...}` 或 `{"status": ...}`），不含日志、路径或自由文本。
- 任务对象不含 `message`、本机路径或原始请求。可在主机用 `lkit operation status <id> --debug` 排查。

| `exit_code` | 常见 `status` | `failure_code` | 含义 |
| --- | --- | --- | --- |
| `0` | `succeeded` | `null` | 执行成功 |
| `1` | `failed` | `failed` | 一般执行失败 |
| `2` | `failed` | `invalid_usage` | 参数错误或运行平台/环境不满足要求 |
| `5` | `failed` | `rolled_back` | 执行失败并已自动回滚到先前状态 |
| `6` | `failed` | `recovery_incomplete` | 回滚失败、恢复未完成或状态/事务损坏，需要人工介入 |
| `130` | `cancelled` | `null` | 任务已取消 |

断开连接不会取消已提交任务。daemon 停机时会关闭空闲连接、取消等待中的仓库查询，已进入落盘阶段的提交可能完成但未返回回执。
**未收到回执时先查 `GET /v1/operations`。** `POST /v1/uploads/{id}/apply` 可用原上传 ID 和相同参数重试，任务记录存在时返回原任务 ID。其他写请求不要自动重发。结果不明或状态为 `interrupted` 时请管理员核实现场，详见[串行执行与恢复](../daemon.md#串行执行与恢复)。

## 重启与恢复时的漂移确认

| 方法 | 触发 `confirmation_required` 的条件 | `error.sha256` 指向 |
| --- | --- | --- |
| `POST /v1/service/restart` | 磁盘后端与安装记录的大小或 SHA-256 不符 | 当前磁盘后端 |
| `POST /v1/backups/{id}/restore` | 目标备份的 `drifted_at_backup` 为 true | 整个备份文件 |

收到该错误时尚未入队。向管理员显示摘要并说明将以 root 身份执行已变化的程序。
管理员确认后，在原请求的 JSON 正文中附加 `confirm_drift`，原样传回 `error.confirmation_id`。
`error.confirmation_id` 和 `error.sha256` 均为 64 个小写十六进制字符。确认绑定方法、安装身份、目标和文件摘要。
收到 `plan_changed` 时丢弃旧确认。去掉确认值重发可能直接入队，必须重新征得管理员同意。

重启预检允许与安装记录一致的自定义程序。后端缺失、为空、不可执行或为符号链接、特殊文件时返回 `backend_unavailable`，不能通过确认放行。
重启和恢复在执行时复核程序、服务管理器、注册目标、服务定义及启动保护。重启可能中断 HTTP 请求，任务成功后仍需等待 Landscape 管理 API 恢复可用。

## 升级

`GET /v1/upgrade/check` 使用 lkit 配置的仓库，默认使用官方 GitHub 仓库。没有稳定版或解析失败时返回 `upgrade_unavailable`。
查询成功时响应对象包含以下字段。

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `current_version` | 字符串 | 当前安装版本 |
| `target_version` | 字符串 | 仓库最新稳定版，即使没有更高版本也返回 |
| `available` | 布尔值 | 目标版本高于当前版本时为 true |
| `requires_cli` | 布尔值 | 有更新且后端来源或前端兼容性需人工处理时为 true，提示使用 `lkit update` |
| `cli_reasons` | 字符串数组 | 需要改用 CLI 的结构化原因枚举，可选值为 `backend_warning`、`frontend_incompatible`、`frontend_preview_unavailable`；`requires_cli=false` 时为空数组 |
| `plan_id` | 字符串或 null | 仅可直接升级时返回 64 个小写十六进制字符，否则为 null |

`available=false` 时，`requires_cli=false`，`cli_reasons` 为 `[]`，`plan_id` 为 null。仅在 `available=true` 且 `plan_id` 非空时提供升级入口。
展示两个版本，管理员确认后向 `POST /v1/upgrade/apply` 原样传回 `plan_id`。
该标识绑定安装状态、版本、仓库与资源校验信息，不授予权限，也不保证幂等。提交时重新解析，计划失效返回 `plan_changed`，需重新检查和确认。
入队后按 [switch 工作流](../../commands/switch.md)创建保护备份、校验和回滚。

## 前端应用

`POST /v1/frontend/check` 与 `POST /v1/frontend/apply` 提供与升级一致的两步预览和确认流程，用于立即切换运行中的静态页面并同步更新默认前端配置。
`target` 仅接受 `"official"` 或已在 `[frontend.sources]` 登记的来源 ID，不接受任意 URL、GitHub 仓库路径或本机文件路径。未知或未登记的 `target` 返回 HTTP 422 和 `invalid_frontend`。

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `target` | 字符串 | `"official"` 或已登记的前端来源 ID |
| `origin` | 字符串 | `"official"`、`"github"` 或 `"http"` |
| `source_name` | 字符串或 null | 已登记来源的显示名，官方前端或未命名时为 null |
| `backend_version` | 字符串 | 当前安装的 Landscape 版本 |
| `config_revision` | 字符串 | 当前 `[frontend]` 配置段版本号（64 位小写十六进制） |
| `sha256` | 字符串或 null | 自定义源解析后的归档 SHA-256；官方前端为 null |
| `same_origin_warning` | 布尔值 | 自定义前端与 `/api/v1/*` 同源时为 true，官方前端为 false |
| `compatible` | 布尔值 | 元数据声明的 API 区间与当前后端兼容时为 true |
| `compatibility` | 字符串 | `compatible`、`backend_too_old` 或 `backend_too_new` |
| `metadata` | 对象或 null | 自定义前端归档的 `frontend.json` 元数据（`name`、`version`、`author`、`description`、`api_min_version`、`api_max_version`）；官方前端为 null |
| `plan_id` | 字符串 | 64 位小写十六进制，绑定安装身份、后端版本、前端配置版本及自定义源解析摘要 |

管理员确认后向 `POST /v1/frontend/apply` 提交 `target` 和 `plan_id`。自定义前端还必须显式传入 `confirm_same_origin: true`，否则返回 HTTP 409 和 `confirmation_required`。
提交时会重新校验安装状态、配置版本及自定义源归档，任一变化返回 HTTP 409 和 `plan_changed`；存在未完成事务时返回 HTTP 409 和 `transaction_pending`；上游不可达或归档无效时返回 `frontend_unavailable`。

## 备份与恢复

备份 ID 格式为 `YYYYMMDD-HHMMSS-xxxxxxxx`，末尾 8 位为小写十六进制。

### 备份列表

`GET /v1/backups` 的 `offset` 为非负整数，默认 0。`total` 是分页前的条目数，`backups` 为当前页数组，最多 50 条。
目录缺失或 `offset` 达到或超过总数时返回空数组。目录是符号链接时返回 `backup_unavailable`。

| `metadata_available` | 条目内容 |
| --- | --- |
| true | 包含 `backup_id`、`size`（文件字节数或 null）、`created_at`（RFC 3339）、`landscape_version`、`remark`、`auto` 和 `drifted_at_backup` |
| false | 仅包含 `metadata_available`、`backup_id` 和 `size`。文件名无效时 ID 为 null，无法安全打开时 `size` 为 null，其他元数据字段省略 |

时间、版本和备注为字符串。布尔字段 `auto` 表示是否自动备份，`drifted_at_backup` 表示创建时后端是否漂移，旧备份的漂移标记可为 null。
列表只读元数据。符号链接、特殊文件、属主或权限不符、元数据无效或 ID 与文件名不符的条目标记为不可用。

按创建时间降序、同时间按文件名升序排列，元数据不可用的条目排在末尾。每次请求重新排序后分页。
期间创建或删除备份可能导致重复或遗漏，客户端可按 ID 去重，变更后从第一页刷新。

### 创建与删除

入队前检查安装状态和参数。文件操作在任务执行时进行。

- `POST /v1/backups` 执行时导出配置并打包。`remark` 默认为空字符串，最多 256 个 Unicode 字符，禁止控制字符和换行。
- `DELETE /v1/backups/{id}` 执行时检查文件是否存在、权限和事务引用。**删除不存在的备份可能先返回任务 ID，随后任务失败。**

### 恢复与网络确认

1. 管理员选定备份后提交 `POST /v1/backups/{id}/restore`。入队前校验内容、架构和目标版本，记录文件 SHA-256，必要时要求[漂移确认](#重启与恢复时的漂移确认)。执行时复验并按[恢复流程](../../commands/restore.md)创建保护备份。
2. 仅当原任务 `kind=restore` 且 `status=awaiting_confirmation` 时提供网络确认和回滚入口。共享队列中的其他待确认任务不适用。网络变化导致断线时，重连后按原 ID 查询。
3. 有 `confirmation_deadline` 时显示截止时间。管理员确认网络可用后发送 `POST /v1/operations/{id}/confirm`，或选择 `POST /v1/operations/{id}/rollback`。两者均传原恢复任务 ID，禁止自动确认。主机上也可使用 `lkit network confirm` 或 `lkit network rollback`。
4. 保存返回的新任务 ID，继续查询新任务和原恢复任务。原任务的终态可能在后续调度周期才更新。确认成功后原任务成功，回滚成功后原任务失败。

按原恢复任务 ID 提交新决定时，事务必须仍在等待网络确认。处于 `rolling_back` 时可通过[按事务 ID 回滚](events.md#任务操作)继续。到期或主机重启后，daemon 会自动回滚，`POST /v1/operations/{id}/confirm` 返回 `not_awaiting_confirmation`。
回滚请求入队时不检查截止时间或主机是否重启，执行时仍会复核事务状态。

## 备份下载

`GET /v1/backups/{id}/download` 仅接受 `backup_id`，不创建任务、不持有安装锁。已知 ID 时，即使 Landscape 已停止或卸载也可下载保留的备份。
daemon 按[本地备份规则](../../commands/backup.md)检查目录、文件类型、属主、权限、长度、头部和元数据 ID，不校验归档正文。

- HTTP 200 响应使用 `Content-Disposition` 指定文件名 `<backup_id>.lkb`，`Content-Length` 指定原始文件的字节数。客户端按声明长度读取正文。
- daemon 从同一文件描述符按 64 KiB 分块读取最初声明的字节数。替换或删除文件不会切换来源，文件增长时不发送多余字节。删除后磁盘空间可能要等最后一个读者关闭文件才释放。不要原地改写备份。
- 响应头发送前的错误通过 JSON 返回。传输中读写失败、文件截断或 daemon 停机时直接断开，不追加错误帧。接收端须核对长度，不支持断点续传。

浏览器转发、取消和落盘处理见[备份下载与转发](backup-download.md)。

## 错误码

| `error.code` | 含义与处理 |
| --- | --- |
| `invalid_request`、`invalid_params` | 请求结构或方法参数错误，修正后重试 |
| `not_found`、`method_not_allowed` | 核对接口路径与 HTTP 方法 |
| `state_unavailable` | 暂时无法生成状态快照 |
| `not_cancellable`、`decision_conflict` | 刷新任务状态，核对已有决定 |
| `timeout`、`busy` | 请求读取或远程解析超时，或操作名额已满，见[并发与超时](#并发与超时) |
| `transaction_pending` | 创建备份、应用前端或核对安装状态时有未完成事务，等待恢复或完成确认后再试 |
| `not_installed`、`installation_unavailable` | 未安装或无法验证安装状态 |
| `backend_unavailable` | 重启或上传预检无法使用受管后端，检查文件和权限 |
| `confirmation_required` | 需确认后端漂移、自定义前端同源风险或核对[上传确认参数](upload.md#管理员确认) |
| `operation_not_found` | 任务 ID 格式合法但无对应记录 |
| `not_awaiting_confirmation` | 任务或事务不符合确认或回滚条件，重新查询原任务 |
| `upgrade_unavailable` | 无法获取稳定版本或解析升级信息 |
| `frontend_unavailable` | 无法解析或预检目标前端归档 |
| `plan_changed` | 升级计划、前端应用计划、上传预览或漂移确认已失效，重新检查并确认 |
| `backup_unavailable` | 列表读取、恢复预检或下载打开文件失败 |
| `archive_changed` | 暂存源文件不可读或与确认时内容不一致，检查路径并重新预览 |
| `corrupted_state` | 持久化安装状态内容损坏，管理命令（含 `service restart`）返回 `6` |
| `corrupted_transaction` | 提交前发现持久化事务记录损坏，管理命令（含 `reconcile`、网络确认和回滚）返回 `6`，不创建操作回执 |
| `daemon_changed`、`submission_rejected` | 入队前 daemon 身份检查或请求预检未通过 |
| `submission_failed`、`internal_error` | 提交或内部处理失败，核对任务列表及 daemon 日志 |

配置和文件上传的错误分别见[配置错误](config.md#配置错误)和[上传错误](upload.md#上传错误)。

空连接关闭、对端无权限、响应写入超时或传输中断时，客户端可能收不到 JSON 响应。
