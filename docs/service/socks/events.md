# 状态快照、任务操作与 SSE 订阅

全局状态和单任务订阅共用 [daemon 本机接口](README.md#连接与权限)。
SSE 名额已满时新订阅返回 HTTP 503 和 `busy`，已有订阅不受影响。查询和操作不占用订阅名额。

## 全局状态

`GET /v1/state` 返回 JSON 快照。`GET /v1/events` 返回 `text/event-stream`，首个 `state`
事件包含当前完整快照，状态变化时发送同样结构的完整快照。每 5 秒空闲时发送保活注释。
各窗口共用同一份公开状态，语言及编辑内容留在客户端。

lkit 在首次连接和重新订阅前[核验协议能力](README.md#能力发现)。连接中断时撤销旧快照上的操作。
轮询期间若 `daemon_id` 改变，客户端撤销旧快照，重新核验接口后再显示可执行操作。
TUI 断线重连或切换 daemon 实例后会关闭未提交的确认、回滚、取消和重启提示。即使离线通知与新快照合并，也需要重新选择操作。
管理接口不可用或不兼容时，每 2 秒重试探测，恢复后以新快照为准。
订阅名额耗尽时，兼容的客户端仍可轮询 `/v1/state`，并定期尝试恢复订阅。

| 字段 | 含义 |
| --- | --- |
| `daemon_id`、`seq` | 本次启动的实例 ID 和实例内递增序号。重连后以首帧为准。 |
| `deployment` | 已提交版本、规范化 Landscape 配置目录（`--config-dir` 对应路径）的 SHA-256 摘要 `config_dir_sha256`（仅已安装时返回，用于本机客户端核对是否为同一实例，不含明文路径）、服务是否运行、未完成事务阶段和状态读取异常标记。服务状态可为 `null`，探测结果最多缓存 5 秒，可能改变服务状态的任务执行或自动恢复结束后清除缓存。 |
| `active_operation` | 执行或恢复中的操作，空闲时为 `null`。执行网络决定时指向该决定的操作。 |
| `pending_confirmation` | 网络或试跑事务的类型、事务 ID、原操作 ID（可为空）、阶段、截止时间、管理地址提示、目标版本和可用动作。无事务时为 `null`。 |
| `reconciling_operation_id` | 原操作仍待核对结果，但对应事务已不在待确认列表时的操作 ID。 |
| `queued_count`、`queued_operations` | 排队总数和队列中前 16 条摘要。 |
| `recent_operations` | 按操作 ID 降序排列的最近 10 条终态摘要。 |

操作摘要含操作 ID、类型、状态、阶段、当前步骤 `current_step`、退出码、`failure_code` 和 `available_actions`。执行中的操作可带
`started_at`（时间线中的开始时间）与 `progress`。下载进度按字节计，归档进度按文件数计。
任务级动作是 `cancel`。网络事务与自定义版本试跑可提供 `confirm` 和 `rollback`，决定入队后暂时隐藏。
[试跑决定](../../commands/custom.md)仅供本机客户端提交。

试跑窗口有效且尚无决定排队时，`rollback` 可用。daemon 核实原安装状态、候选程序、运行进程、
`static/` 和 `static.zip` 后才列出 `confirm`。各客户端共用同一事务的后台核验结果。
有状态查询或订阅时，结果满 3 秒后可重新核验，满 5 秒后失效。首次核验或旧结果失效时，
订阅可先收到仅有回滚的快照，核验通过后再收到可确认的快照。`GET /v1/state` 最多等待
本次核验 2 秒。服务运行状态独立缓存，候选核验失败或超时只影响确认权限。
状态查询不会提交决定，执行确认时仍会重新核验。

状态查询不获取安装锁。连续更新可合并，任务从当前列表消失时按操作 ID
[查询最终结果](../../commands/operation.md)。断开订阅不会取消任务。订阅失败时
TUI 和 `lkit status --watch` 立即查询 `/v1/state`，空闲时每 3 秒一次，有任务或事务时
每秒一次。每隔 5 至 30 秒重试订阅，收到首帧后停止轮询。

## 任务操作

下列 POST 接口使用 JSON 对象，省略可选字段时传 `{}`。

| 路径 | 目标 | 可选字段 | 受理条件 |
| --- | --- | --- | --- |
| `/v1/operations/{id}/cancel` | 任务 ID | 无 | 排队中或允许取消的下载阶段。重复取消返回原任务 ID |
| `/v1/network/{id}/confirm` | 事务 ID | `language` | 当前网络事务等待确认，期限和主机启动标识有效 |
| `/v1/network/{id}/rollback` | 事务 ID | `language` | 当前网络事务等待决定或正在回滚，未接受确认 |
| `/v1/local/trials/{id}/confirm` | 试跑事务 ID | `language` | 确认窗口有效，执行时核对候选程序、前端和服务 |
| `/v1/local/trials/{id}/rollback` | 试跑事务 ID | `language` | 试跑待决定或正在回滚。已受理的回滚以同一事务的最终结果为准 |

`language` 为 `zh` 或 `en`，省略时用 daemon 的语言。daemon 按事务查找安装根。
受理返回 HTTP 202，正文包含 `operation_id`。取消返回目标任务 ID，
网络和试跑决定返回独立任务 ID。任务的最终结果需按该 ID 查询。客户端断线不会撤回已受理的操作。
自动恢复先于队列完成回滚时，已受理的回滚按原事务的 `rolled_back` 结果报告成功，不会作用于另一笔事务。

daemon 在队列锁内按事务 ID 核对已有决定。排队中、执行中、恢复中或已成功的同一决定复用任务 ID，
相反决定返回 HTTP 409、`error.code=decision_conflict` 及 `error.operation_id`。
取消排队决定后，若事务仍允许处理，可以重新决定。失败或中断的决定不自动重放。
[按原恢复任务确认或回滚](README.md#恢复与网络确认)也使用同一队列。

无效参数返回 400，找不到任务返回 404 和 `operation_not_found`。不能取消时返回 409 和
`not_cancellable`，事务失效或过期后请求确认时返回 409 和 `not_awaiting_confirmation`。
没有收到有效回执时先用 [任务命令](../../commands/operation.md) 核对，避免重复提交。

## 单任务订阅与重连

`GET /v1/operations/{id}/events` 返回 `text/event-stream`，无效 ID 返回 400，找不到任务返回 404。
每个 `operation` 事件的 `data` 是完整的[公开任务状态](README.md#任务查询与断线)，另有以下字段。

| 字段 | 含义 |
| --- | --- |
| `progress.phase` | 备份执行期间可选，取值为 `exporting`、`archiving` 或 `finalizing` |
| `progress.done`、`progress.total` | 归档阶段已处理和预计处理的文件数 |

连接建立后立即推送当前快照，空闲时每 5 秒发送保活注释。同一 `revision` 下可能有多次进度或 `current_step` 更新。daemon 通过 inotify 观察任务记录与时间线的原子替换，
包括其他进程提交的取消操作。备份回调只保留最新进度，不保存文件名。
连续变化可能合并，客户端应整体替换快照，不依赖逐条回放，也不能仅按修订号去重。

多个客户端可以同时订阅同一 ID。连接断开不影响任务或其他订阅。客户端用原 ID 重连，收到终态后停止重连。已结束的任务只返回一条快照。
daemon 重启时内存中的进度丢失，排队的备份仍可执行，执行中的备份按[任务恢复规则](../daemon.md#串行执行与恢复)
标记为 `interrupted`，不自动重做。已成功的任务仍可查询 `backup_id`。
