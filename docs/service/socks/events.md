# 备份任务的 HTTP 与 SSE 接口

Linux 构建启用 `experimental-sse` 时，daemon 在 `/run/lkit/events.sock` 提供 HTTP/1.1。
此功能默认关闭。它与 [daemon.sock](README.md) 使用相同的目录、文件权限和对端 UID 检查，
单独限制为 16 条并发连接，不监听 TCP 端口。订阅占用连接，连接满时新请求会等待。
两种入口共享持久化任务队列、安装锁和备份目录。

## 创建备份

`POST /backups` 接受 `application/json` 对象，请求体最多 16 KiB，请求头和正文分别限时 5 秒。可选字段 `remark`
遵循 [backup.create](README.md#创建与删除) 的限制。返回 HTTP 202 和包含
`success`、`operation_id` 的 JSON 对象，表示任务已入队。若另一条 HTTP 请求正在提交，
返回 503 和 `busy`。提交锁只覆盖入队过程。两次独立受理的请求即使备注相同，
也会各自创建任务，daemon 持安装锁逐个执行。未收到回执时先用 `operation.list` 核对，避免重复提交。

## 订阅与重连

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
