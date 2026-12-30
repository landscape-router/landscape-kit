# 全局状态、任务操作与备份的 HTTP 和 SSE 接口

Linux 构建启用 `experimental-sse` 时，daemon 在 `/run/lkit/events.sock` 提供 HTTP/1.1。
此功能默认关闭。它与 [daemon.sock](README.md) 使用相同的目录、文件权限和对端 UID 检查，
仅允许本机 UID 0 连接，不监听 TCP 端口。两种入口共享持久化任务队列和备份目录。

HTTP 同时处理最多 32 条连接，全局和单任务 SSE 共享其中最多 16 个名额。订阅满额时
新的订阅返回 HTTP 503 和 `busy`，已连接的窗口不受影响。HTTP 总连接满时新请求等待。
单次写入持续阻塞 5 秒时断开连接。网络决定通过[网络命令](../../commands/network.md)
提交，不占用 SSE 名额。

## 全局状态

`GET /state` 返回 JSON 快照。`GET /events` 返回 `text/event-stream`，首个 `state`
事件包含当前完整快照，状态变化时发送同样结构的完整快照。每 5 秒空闲时发送保活注释。
各窗口共用同一份公开状态，语言及编辑内容留在客户端。

| 字段 | 含义 |
| --- | --- |
| `daemon_id`、`seq` | 本次启动的实例 ID 和实例内递增序号。重连后以首帧为准。 |
| `deployment` | 已提交版本、服务是否运行、未完成事务阶段和状态读取异常标记。服务状态可为 `null`，探测结果缓存 5 秒。 |
| `active_operation` | 执行或恢复中的操作，空闲时为 `null`。执行网络决定时指向该决定的操作。 |
| `pending_confirmation` | 网络或试跑事务的类型、事务 ID、原操作 ID（可为空）、阶段、截止时间、管理地址提示、目标版本和可用动作。无事务时为 `null`。 |
| `reconciling_operation_id` | 原操作仍待核对结果，但对应事务已不在待确认列表时的操作 ID。 |
| `queued_count`、`queued_operations` | 排队总数和队列中前 16 条摘要。 |
| `recent_operations` | 按操作 ID 降序排列的最近 10 条终态摘要。 |

操作摘要含操作 ID、类型、状态、阶段、退出码和 `available_actions`。执行中的操作可带
`started_at`（时间线中的开始时间）与 `progress`。下载进度按字节计，归档进度按文件数计。
任务级动作是 `cancel`。网络事务可提供 `confirm` 和 `rollback`，决定入队后暂时隐藏。
自定义版本试跑由独立的[试跑入口](../../commands/custom.md)校验和处理。

状态查询不获取安装锁。连续更新可合并，任务从当前列表消失时按操作 ID
[查询最终结果](../../commands/operation.md)。断开订阅不会取消任务。订阅失败时
TUI 和 `lkit status --watch` 立即查询 `/state`，空闲时每 3 秒一次，有任务或事务时
每秒一次。每隔 5 至 30 秒重试订阅，收到首帧后停止轮询。

## 任务操作

`POST /actions` 接受一个 `application/json` 对象，正文最多 16 KiB，请求头和正文分别限时 5 秒。
`action` 指定动作。只允许下表中对应的字段，ID 为小写、带连字符的 UUID。

| `action` | 必填目标 | 可选字段 | 受理条件 |
| --- | --- | --- | --- |
| `cancel` | `operation_id` | 无 | 排队中或允许取消的下载阶段。重复取消返回原任务 ID。 |
| `confirm` | `transaction_id` | `language` | 当前网络事务等待确认，期限和主机启动标识有效。 |
| `rollback` | `transaction_id` | `language` | 当前网络事务仍等待决定，未接受确认。 |

`language` 为 `zh` 或 `en`，省略时用 daemon 的语言。daemon 按事务查找安装根。
受理返回 HTTP 202，正文包含 `success=true` 和 `operation_id`。取消返回目标任务 ID，
网络决定返回独立任务 ID。任务的最终结果需按该 ID 查询。客户端断线不会撤回已受理的操作。

daemon 在队列锁内按事务 ID 核对已有决定。排队中、执行中、恢复中或已成功的同一决定复用任务 ID，
相反决定返回 HTTP 409、`error.code=decision_conflict` 及 `error.operation_id`。
取消排队决定后，若事务仍允许处理，可以重新决定。失败或中断的决定不自动重放。
此规则与管理 socket 的 `backup.confirm` 和 `backup.rollback` 共用。

无效参数返回 400，找不到任务返回 404 和 `operation_not_found`。不能取消时返回 409 和
`not_cancellable`，事务失效或确认窗口关闭时返回 409 和 `not_awaiting_confirmation`。
没有收到有效回执时先用 [任务命令](../../commands/operation.md) 核对，避免重复提交。

## 创建备份

`POST /backups` 接受 `application/json` 对象，请求体最多 16 KiB，请求头和正文分别限时 5 秒。可选字段 `remark`
遵循 [backup.create](README.md#创建与删除) 的限制。返回 HTTP 202 和包含
`success`、`operation_id` 的 JSON 对象，表示任务已入队。若另一条 HTTP 请求正在提交，
返回 503 和 `busy`。提交锁只覆盖入队过程。两次独立受理的请求即使备注相同，
也会各自创建任务，daemon 持安装锁逐个执行。未收到回执时先用 `operation.list` 核对，避免重复提交。

## 单任务订阅与重连

`GET /operations/{id}/events` 返回 `text/event-stream`，无效 ID 返回 400，找不到任务返回 404。
每个 `operation` 事件的 `data` 是完整的[公开任务状态](README.md#任务查询与断线)，另有以下字段。

| 字段 | 含义 |
| --- | --- |
| `revision` | 持久化任务记录的修订号，同一修订号下可能有多次进度更新 |
| `progress.phase` | 备份执行期间可选，取值为 `exporting`、`archiving` 或 `finalizing` |
| `progress.done`、`progress.total` | 归档阶段已处理和预计处理的文件数 |

连接建立后立即推送当前快照。daemon 通过 inotify 观察任务记录的原子替换，
包括其他进程提交的取消操作。备份回调只保留最新进度，不保存文件名。
连续变化可能合并，客户端应整体替换快照，不依赖逐条回放，也不能仅按修订号去重。

多个客户端可以同时订阅同一 ID。连接断开不影响任务或其他订阅。客户端用原 ID 重连，收到终态后停止重连。已结束的任务只返回一条快照。
daemon 重启时内存中的进度丢失，排队的备份仍可执行，执行中的备份按[任务恢复规则](../daemon.md#串行执行与恢复)
标记为 `interrupted`，不自动重做。已成功的任务仍可查询 `backup_id`。
