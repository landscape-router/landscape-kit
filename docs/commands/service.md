# Landscape 服务管理

Linux 主机上的 root 用户通过 [daemon 本机接口](../service/socks/README.md) 管理已注册的 Landscape 服务。

| 命令 | 行为 |
| --- | --- |
| `lkit service status` | 显示运行、停止或未安装。状态未知或 daemon 不可达时返回非零。服务探测结果最多缓存 5 秒。重启操作结束后立即失效。 |
| `lkit service restart` | 请求重启，输出任务 ID，等待 daemon 执行服务管理器的重启操作。 |
| `lkit service restart --confirm-drift <TOKEN>` | 批准本次预检发现的后端变更。仅在核对摘要后使用。 |

重启可能中断管理连接。重启任务成功表示服务管理器已完成操作，管理 API 恢复可能还需等待。
可用 `lkit status` 或控制台 F4 查看任务，断线后按[原任务 ID](operation.md) 查询。

后端与安装记录不符时，daemon 暂停提交。交互模式显示磁盘后端的 SHA-256 和以 root 身份执行的风险，
输入完整的 `yes` 才继续。指定 `--non-interactive` 或无法打开控制终端时，命令输出摘要和携带确认令牌的命令，返回非零。
令牌绑定本次安装和后端文件。目标变化后需重新检查。后端不存在、不可执行或为符号链接时，确认无法放行。

修复服务注册使用 [`lkit repair service`](repair.md)。重启 lkit daemon 使用 [`lkit self restart`](self.md)。
