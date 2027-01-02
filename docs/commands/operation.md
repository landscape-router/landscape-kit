# 查询任务与继续处理

SSH 断开或关闭观察页后，已提交给 daemon 的任务仍由 daemon 处理。以 root 身份在
另一终端查询原任务。未收到回执时先核对记录，避免重复提交。

命令行等待任务时，进度和错误写入标准错误。进度只显示已知的字节数，任务结束时不会重复打印已经显示的同一条消息。

| 目的 | 命令 |
| --- | --- |
| 找回操作 ID | `lkit operation list` |
| 查询指定操作 | `lkit operation status <id>` |
| 同时向标准错误输出调试信息和可用的时间线 | `lkit --debug operation status <id>` |
| 请求取消指定操作 | `lkit operation cancel <id>` |

命令成功时输出 JSON。用 `id`、`kind` 和 `install_root` 核对目标，`<id>` 使用操作 ID。
查询成功只表示已读到记录。先看 `status`，任务结束后再看 `exit_code`。
关联事务时，`transaction_id` 标识该事务，与操作 ID 用途不同。

`status` 和 `cancel` 的 `<id>` 必须是带连字符的小写 UUID，格式错误返回 `2`。
格式正确但记录不存在，或 daemon 不可达导致无法提交取消请求时，返回 `1`。

在 Linux 上，`status <id>` 和 `list` 会向 daemon 查询正在下载的任务，用实时快照补充
`downloaded_bytes` 和 `total_bytes`。总量未知时 `total_bytes` 为 `null`。
daemon 不可达、请求超时或快照与本地记录不匹配时，命令仍返回本地记录，字节数可能滞后。
下载结束、取消或失败后，记录保留 daemon 收尾时已知的最后进度。

## 全局状态（Linux）

root 用户可直接查看
[全局状态](../service/socks/events.md#全局状态)。

| 命令 | 行为 |
| --- | --- |
| `lkit status` | 查看已提交版本、服务状态、执行进度、排队数、待处理事务和最近结果。 |
| `lkit status --watch` | 首次显示完整状态，随后在状态变化时刷新。等待网络确认或自定义版本试跑确认时显示倒计时。Ctrl+C 只结束观察。 |
| `lkit status --json` | 向标准输出写入一次结构化快照。与 `--watch` 互斥。 |

一次性查询成功返回 0，任务本身的结果见快照。无法获取快照时输出错误，返回非零。
daemon 不可达时，用 `lkit operation list` 和 `status <id>`
查询持久化任务。观察期间订阅满额会显示“定时刷新”，启动时 daemon 不可达或观察期间断线时会自动重连。

观察期间，客户端根据最新快照的截止时间每秒更新倒计时，无需额外查询 daemon。
剩余不足一秒时显示 `00:01`。到期后显示确认窗口已关闭，停止提示确认和回滚命令。
终端在原位更新倒计时。重定向到文件或管道时，每次倒计时变化只追加一行摘要和事务 ID。
断线时停止倒计时，重连后以新快照为准。

Linux 上，CLI 和 TUI 统一通过 [任务操作接口](../service/socks/events.md#任务操作)
提交取消、网络确认和手工回滚。接口不可用时不会直接修改本机队列，仍可用
`lkit operation list` 和 `lkit operation status <id>` 查询记录。取消成功受理后，
下载任务仍需完成清理，最终以任务状态为准。

## 根据状态选择下一步

| `status` | 可以做什么 |
| --- | --- |
| `queued` | 等待执行，或请求取消。若 daemon 已领取，按实际阶段处理。 |
| `running` | 查看 `stage` 和进度。仅在支持取消的下载阶段可请求取消，随后查询记录确认结果。 |
| `awaiting_confirmation` | 先区分自定义版本试跑与网络确认，再按下方说明处理。 |
| `recovering` | 等待 daemon 恢复，继续查询原操作。 |
| `succeeded`、`failed`、`cancelled`、`interrupted` | 查看结果。遇到中断时先核对现场，避免重复执行。 |

## 判断需要确认的内容

### 自定义版本试跑

若 `kind` 为 `custom` 且 `custom.trial` 有值，运行
`lkit frontend status` 核对候选版本、摘要与截止时间。按[试跑规则](custom.md)
验证后用 `lkit custom confirm` 保留版本，或用 `lkit custom rollback` 撤销试跑。
也可重新打开控制台查看试跑详情，在 F4 面板确认或回滚。脚本可用 `--transaction <ID>` 绑定决定。仅凭 `kind=custom` 无法判断是否在试跑，
自定义程序包首次安装也可能需要确认网络。

### 网络确认

首次接管网络、重新初始化或恢复备份后，运行 `lkit network status`，
将显示的事务 ID 与原任务的 `transaction_id` 核对。若安装锁被占用或无法核对，先重新查询。

确认窗口仍开放时，验证新网络可达后执行 `lkit network confirm --transaction <事务ID>`。
需要撤销变更时执行 `lkit network rollback --transaction <事务ID>`。也可以重新打开
`lkit`，在[网络接管屏](../interaction/ui/pending-takeover.md)选择确认或回滚。

确认和回滚各自生成新的操作 ID。保留原操作 ID 和本次决定的操作 ID，分别查询结果。
原任务的状态可能稍后才更新。若另一终端已处理或期限已过，重新查询事务和原任务。

详见[网络确认与回滚](network.md)和[任务状态与恢复规则](../service/daemon.md#操作状态)。
