# lkit daemon 本机管理协议 v1

Landscape 的后端通过 Linux Unix 域流式 socket 调用 lkit。浏览器只访问 Landscape 的管理 API。
后端负责管理员授权、操作确认和参数映射。不要把客户端传来的任意 JSON 直接转发给 daemon。
两端各自定义请求和响应类型，按本文及[协议样例](daemon-socket-v1.jsonl)做兼容性测试，无需共享 Rust crate。
样例文件每行包含一对 `request` 和 `response`，以未安装且队列为空的环境为基准。只发送 `request` 的内容，版本号按实际构建变化。

## 连接与权限

- 固定路径为 `/run/lkit/daemon.sock`，使用 `AF_UNIX`、`SOCK_STREAM`。与安装路径、Flare、HTTP 代理和 TCP 端口无关。
- daemon 持有实例锁后创建目录和 socket。目录为 `root:root 0700`，socket 为 `root:root 0600`。服务端通过 `SO_PEERCRED` 检查对端 UID 为 0。其他连接直接关闭。协议不传递密码、会话或 API token。
- 退出时清理自己创建的 socket。异常退出后，只清理同路径、root 所有且连接被拒绝的旧 socket。遇到目录权限错误、符号链接、普通文件或仍在使用的 socket 时保留现场并记录错误，daemon 继续执行恢复和调度。
- 客户端连接失败时可暂时禁用管理入口，保持 Landscape 正常运行。启动或重连后先请求 `info`，按 `methods` 展示支持的操作。不要根据两个项目的软件版本推断能力。

以下命令以 root 身份读取能力，使用 Python 标准库。

```python
import json
import socket

def call(method, **params):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(75)
        client.connect("/run/lkit/daemon.sock")
        request = {"version": 1, "method": method, "params": params}
        client.sendall(json.dumps(request).encode("utf-8") + b"\n")
        with client.makefile("rb") as stream:
            return json.loads(stream.readline())

print(call("info"))
```

## 传输与兼容性

每次连接只处理一条请求。请求和响应各为一个 UTF-8 JSON 对象，以 LF 结尾。无需先关闭写端。
服务端写完响应后关闭连接。请求含 LF 最多 16 KiB，读取和写回各限时 5 秒。并发处理最多 16 条连接。
16 KiB 仅限制请求。含 50 条多字节备注的列表响应可超过 16 KiB，客户端应按 LF 读取完整响应。
仓库解析限时 60 秒。重启预检、升级解析、备份列表和恢复预检共用两个并发名额，已满返回 `busy`。
停止 daemon 时关闭空闲连接并取消等待中的仓库查询，已经进入落盘阶段的提交会完成。
恢复预检会读取并校验整个归档，客户端应按备份大小设置超时。

请求必须包含整数 `version`、字符串 `method` 和对象 `params`。无参数时也要发 `{}`。
可选参数不使用时省略字段。给 `offset`、`remark` 或 `confirm_drift` 传 `null` 会返回 `invalid_params`。
字段名区分大小写，未知字段、重复字段、类型错误均拒绝。v1 可增加方法和响应字段。
客户端应忽略未知响应字段，遇到未知状态时保留查询入口，不推定成功。破坏性改动使用新的协议版本。
协议版本与 daemon 内部操作记录的 schema 独立。

```json
{"version":1,"method":"info","params":{}}
```

```json
{"success":true,"result":{"protocol_version":1,"lkit_version":"0.8.0-rc2","methods":["info","operation.status","operation.list","service.restart","upgrade.check","upgrade.apply","backup.list","backup.create","backup.delete","backup.restore","backup.confirm","backup.rollback"]}}
```

查询返回 `result`。修改操作在持久化入队后返回 `operation_id`。请求被拒绝时返回 `error.code`。

```json
{"success":true,"operation_id":"019b0192-7320-7e46-a6b5-ca6516f88c15"}
```

```json
{"success":false,"error":{"code":"invalid_params"}}
```

## 方法

| 方法 | params | 结果 |
| --- | --- | --- |
| `info` | `{}` | 协议版本、lkit 版本和方法列表，无需已安装 Landscape |
| `operation.status` | `{"operation_id":"…"}` | 单条任务状态 |
| `operation.list` | `{}` | `{"operations":[…]}`，按 ID 降序返回最近 20 条，含 CLI 和 TUI 任务 |
| `service.restart` | `{}` | 重启当前受管服务，发生漂移时可附带 `confirm_drift` |
| `upgrade.check` | `{}` | 从 lkit 配置的仓库检查最新稳定版本，无配置时使用官方 GitHub |
| `upgrade.apply` | `{"plan_id":"…"}` | 复核升级计划并提交切换任务 |
| `backup.list` | `{"offset":0}` | 从偏移量开始最多 50 条，省略 offset 从 0 开始 |
| `backup.create` | `{"remark":"维护前"}` | 创建本机手工备份，备注可省略，最多 256 个字符且不含控制字符 |
| `backup.delete` | `{"backup_id":"…"}` | 删除指定本机备份，执行时检查文件权限及事务引用 |
| `backup.restore` | `{"backup_id":"…"}` | 恢复已有安装，发生漂移时可附带 `confirm_drift` |
| `backup.confirm` | `{"operation_id":"…"}` | 接受原恢复任务的网络配置，返回确认任务 ID |
| `backup.rollback` | `{"operation_id":"…"}` | 放弃原恢复任务，返回回滚任务 ID |

服务重启、升级、创建、删除和恢复都绑定提交时的安装身份。在执行前安装已变化时，任务可能失败。
接口不接受服务名、命令行、路径、下载地址、外部备份或跳过保护备份的参数。

### 任务查询与断线

```json
{"version":1,"method":"operation.status","params":{"operation_id":"019b0192-7320-7e46-a6b5-ca6516f88c15"}}
```

```json
{"success":true,"result":{"operation_id":"019b0192-7320-7e46-a6b5-ca6516f88c15","kind":"backup_create","status":"succeeded","stage":"finished","downloaded_bytes":0,"total_bytes":null,"exit_code":0,"backup_id":"20261228-120000-1234abcd","target_version":null,"confirmation_deadline":null}}
```

- `operation_id` 使用标准小写连字符 UUID。提交成功仅表示入队。客户端应保存 ID，每隔约 2 秒查询状态。连接断开不取消已提交操作。重启服务可能中断原 HTTP 请求，重新连上 Landscape 后继续查询。
- 如果未收到提交回执，先用 `operation.list` 核对近期操作。v1 没有请求去重键，不要自动重发写请求。无法确定时请管理员核实。
- `kind` 对应 `service_restart`、`switch`、`backup_create`、`backup_delete`、`restore`、`network_confirm`、`network_rollback` 等。共享队列也可能出现其他类型。
- `status` 的非终态为 `queued`、`running`、`recovering`、`awaiting_confirmation`。终态为 `succeeded`、`failed`、`interrupted`、`cancelled`。断电或 daemon 崩溃后按[操作恢复规则](daemon.md)处理，已领取的非事务操作不会自动重放。`interrupted` 时需核对现场，动作可能已经发生。
- `stage` 用于展示，包括 `checking`、`downloading`、`preparing`、`stopping`、`waiting_for_source_stop`、`activating`、`verifying`、`rolling_back`、`finished`。下载进度以字节计，`total_bytes` 未知时为 null。
- `exit_code` 是可空整数，以 `status` 判断是否已结束。创建成功后从 `backup_id` 取新备份 ID。版本切换和恢复可返回 `target_version`。不适用时这些字段为 null。原始错误和本机路径留在本地，可用 `lkit operation status <id> --debug` 排查。
- `service.restart` 在执行前核对服务管理器、注册目标、服务定义与启动保护。成功表示服务管理器完成重启。前端仍需等待 Landscape 的管理 API 恢复可用。

### 重启与恢复时的漂移确认

`service.restart` 在本地核对磁盘程序与安装记录的 SHA-256 和大小。通过 lkit 部署且仍与记录一致的自定义程序可直接重启。缺失、空文件、符号链接、特殊文件或无执行权限时返回 `backend_unavailable`，无法通过确认放行。领取任务后在安装锁内再次核对程序及服务，若后端已改变则任务失败，不调用重启。

`service.restart` 检测到后端与安装记录不符，或 `backup.restore` 检测到备份标记 `drifted_at_backup=true` 时，首次请求返回以下错误，不创建任务。

```json
{"success":false,"error":{"code":"confirmation_required","confirmation_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}
```

Landscape 须明确告知管理员将以 root 身份执行已变化的程序，显示 `sha256`。重启时它指向磁盘后端，恢复时它指向整个备份文件。管理员确认后，在同一方法的原参数中附加 `confirm_drift`，值为原样返回的 `confirmation_id`。不要自动重试或复用其他任务的确认。

```json
{"version":1,"method":"backup.restore","params":{"backup_id":"20261228-120000-1234abcd","confirm_drift":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
```

确认绑定方法、安装身份、目标和文件摘要。收到 `plan_changed` 时丢弃旧确认，重新发起不带 `confirm_drift` 的请求前需再次征得管理员同意。该请求在无需确认时会直接入队。恢复后的网络确认仍独立进行。

### 升级

```json
{"success":true,"result":{"current_version":"1.2.3","target_version":"1.2.4","available":true,"requires_cli":false,"plan_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
```

1. 调用 `upgrade.check`。只有 `available=true` 且 `plan_id` 非空时才提供升级按钮。无更高稳定版本时 `plan_id` 为 null。后端来源或前端兼容性需要人工处理时，`requires_cli=true` 且 `plan_id` 为 null，使用 `lkit update` 处理。
2. 显示当前和目标版本，管理员确认后原样传回 `plan_id`。这个 64 位十六进制标识绑定安装状态、版本、仓库及资源校验信息。它不授予权限，也不保证请求幂等。
3. `upgrade.apply` 重新解析并比对计划。收到 `plan_changed` 需重新检查和确认。入队后由 [switch 工作流](../commands/switch.md)执行，保留保护备份、校验和回滚机制。

### 备份与恢复

```json
{"success":true,"result":{"total":1,"backups":[{"backup_id":"20261228-120000-1234abcd","created_at":"2026-12-28T12:00:00Z","landscape_version":"1.2.3","remark":"维护前","auto":false,"drifted_at_backup":false,"metadata_available":true}]}}
```

列表先核对文件名与元数据 ID，再按创建时间降序排列。创建时间相同时按文件名升序，元数据不可用的条目排在末尾。完成排序后分页。列表只读取元数据。`drifted_at_backup` 表示创建时后端是否偏离安装记录，旧备份缺少记录时为 null。元数据不可用或 ID 与文件名不一致时只返回 `metadata_available=false` 和 `backup_id`，文件名无效时 ID 为 null。备份 ID 格式为 `YYYYMMDD-HHMMSS-xxxxxxxx`，末尾 8 位为小写十六进制。

1. 管理员确认恢复目标后发送 `backup.restore`。daemon 在入队前校验内容、架构及目标版本，记录文件 SHA-256。执行时重新校验，按[恢复流程](../commands/restore.md)创建保护备份。
2. 保存原任务 ID。网络变化可能导致断开。重新连接后若状态为 `awaiting_confirmation`，显示 `confirmation_deadline`（RFC 3339 UTC，暂不可用时为 null），由管理员确认网络可用后发送 `backup.confirm`，或选择 `backup.rollback`。两者都传原恢复任务 ID。不要自动确认。
3. 跟踪确认或回滚任务和原恢复任务。确认提交成功时原任务成功，回滚完成时回滚任务成功、原恢复任务失败。确认超时或确认前主机重启触发自动回滚，也可从主机使用 `lkit network confirm` 或 `lkit network rollback`。

## 错误码

| error.code | 含义与处理 |
| --- | --- |
| `invalid_request`、`invalid_params` | 请求结构或方法参数错误，修正后重试 |
| `unsupported_version`、`unknown_method` | 检查协议版本和 `info.methods` |
| `request_too_large`、`timeout`、`busy` | 请求过长、读取或仓库解析超时、繁忙。缩小请求或稍后再试 |
| `not_installed`、`installation_unavailable` | 未安装或安装状态无法验证 |
| `backend_unavailable` | 无法读取或执行受管后端，请先检查文件和权限 |
| `confirmation_required` | 后端发生漂移，需要管理员明确确认 |
| `operation_not_found` | 操作 ID 合法但无对应记录 |
| `not_awaiting_confirmation` | 目标不处于可确认或可回滚的恢复窗口，重新查询原任务 |
| `upgrade_unavailable`、`plan_changed` | 无法获取可信升级计划，或升级、重启、恢复的确认条件已变化 |
| `backup_unavailable` | 无法列出或校验备份 |
| `submission_failed`、`internal_error` | 无法完成提交或读取内部状态，核对操作列表及 daemon 日志 |

响应写入超时、对端无权限或传输中断时可能收不到 JSON 响应。
