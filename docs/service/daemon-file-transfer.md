# daemon 文件传输设计草案

**状态为提案，尚未实现。** 当前客户端以 [本机管理协议 v1](daemon-socket.md) 和运行中 daemon 的 `info` 为准。本文中的方法名、报文和限额供两端实现前评审，不属于已发布的接口。

## 实施顺序

| 阶段 | 范围 | 验收条件 |
| --- | --- | --- |
| A · 收敛管理接口 | 保持 v1 的 12 个方法，处理重启、恢复确认、备份列表和退出行为 | 协议样例、队列单测和真实 socket 隔离测试通过，可独立接入 Landscape |
| B · 下载备份 | 按 ID 下载已有 `.lkb` | 能逐字节导出，慢下载和断线不阻塞任务查询、恢复确认或停机 |
| C · 上传程序包 | 上传并预览 `.lkp`，管理员确认后部署，允许丢弃暂存包 | 未确认不运行程序，重复提交只产生一个任务，断线、崩溃后可查结果 |

三个阶段分别提交和验证。B 和 C 共用同一个 Unix socket 及流式读写代码。外部 `.lkb` 导入单独评审，需先确定备份 ID 冲突、来源标识、敏感配置和恢复确认规则。首轮不做任意文件读写、分片续传、程序包仓库或共享 Rust crate。

## A · 管理接口边界

重启和恢复的漂移确认、安装身份检查、备份分页和停机语义见 [v1 协议](daemon-socket.md)。文件传输仅承担字节流和只读预览。程序部署沿用持久化任务队列，用户确认与任务提交独立于上传连接。

## 连接与能力发现

浏览器通过 Landscape 的管理 API 传输文件。Landscape 负责校验管理员权限、展示预览和收集确认。lkit 负责打开文件、校验内容、管理临时文件及调度任务。保留 `/run/lkit/daemon.sock`、目录和文件权限、对端 UID 检查。Landscape 不接触 lkit 内部路径。

普通请求继续使用 v1 单行 JSON。文件传输使用独立的 `version: 2` 帧，仅用于带文件正文的方法，避免旧客户端把二进制数据当成 JSON。每次连接只处理一个方法。两端通过 v1 的 `info` 发现扩展，下面仅展示 C 阶段的相关响应字段。

```json
{
  "file_transfer": {
    "version": 2,
    "methods": ["backup.download", "package.upload"],
    "max_package_bytes": 536870912
  }
}
```

B 阶段只声明 `backup.download`。C 阶段的 `package.apply` 和 `package.delete` 走普通 v1 JSON，列入 `info.result.methods`。客户端仅在同时支持上传、提交和清理时开放程序包入口。缺少 `file_transfer` 或无法识别其版本时隐藏文件功能，仍可使用 v1 管理接口。

JSON 头用 UTF-8 编码，以 LF 结尾，请求头含 LF 最多 16 KiB。`size` 为正整数，单位是字节，表示文件原始长度，不含头部。正文直接传原始字节，不使用 Base64，不在文件末尾添加换行。读取头部和正文时使用同一缓冲读取器，保留预读的字节。16 KiB 限长仅作用于读行操作，不能将限长器留在正文流的底层。双方均按块转发并遵守下游背压。

## B · 下载已有备份

客户端发送一行请求。

```json
{"version":2,"method":"backup.download","params":{"backup_id":"20261228-120000-1234abcd"}}
```

daemon 完成打开和检查后返回一行响应，随后发送恰好 `size` 字节并关闭连接。

```json
{"success":true,"result":{"filename":"20261228-120000-1234abcd.lkb","size":38572032}}
```

1. 服务端只接受合法的本地备份 ID。按 [备份规则](../commands/backup.md) 在固定目录中打开文件，拒绝符号链接和特殊文件。通过同一文件描述符检查所有者、权限、长度及元数据 ID，读完元数据后将同一文件描述符的偏移量重置为 0，再复制恰好 `size` 字节。下载不执行完整归档验证，完整验证由 `backup verify` 或恢复预检负责。
2. Landscape 收到成功头后才发送 HTTP 响应头。使用 `application/octet-stream`、附件文件名、精确的 `Content-Length` 和 `Cache-Control: no-store`。备份可能含管理员凭据，禁止记录正文、生成公开下载链接或放入静态资源目录。
3. 成功头之前失败时只返回 JSON 错误。正文传输中出错时关闭流，接收端按长度识别截断，禁止在正文后拼接 JSON。浏览器取消时 Landscape 关闭 socket。下载不持有安装锁，已打开文件被删除后读者仍可完成下载。

## C · 上传和部署程序包

仅面向已有的受管安装。用户选择 `.lkp` 后，客户端为本次上传生成随机 UUID 作为 `package_id`，在发送文件前保存它。Landscape 根据文件本身的长度发起上传。HTTP 表单的总长度包含表单边界，不能用作文件长度。推荐浏览器直接发送文件正文。

```json
{"version":2,"method":"package.upload","params":{"package_id":"84940997-d093-487c-90c9-40b73d57ee32","size":42103612}}
```

daemon 检查安装、并发和配额，独占登记该 ID 后返回一行接收许可。接收中、待确认或已有提交回执的 ID 均拒绝覆盖。若返回 `success:false`，客户端无需发送文件。

```json
{"success":true,"result":{"ready":true}}
```

客户端收到许可后发送恰好 `size` 字节，再关闭 socket 写端，保留读端接收最终结果。daemon 在收到完整正文和 EOF 后执行只读校验。少传、多传、写入失败或超时都要丢弃临时文件。只有最终成功响应表示已完成暂存。丢失预览响应或收到 `plan_changed` 时，使用已保存的 ID 调用 `package.delete`，确认清理后换新 ID 重新上传。

```json
{"success":true,"result":{"package_id":"84940997-d093-487c-90c9-40b73d57ee32","size":42103612,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","current_version":"1.2.3","current_backend_sha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","version":"1.2.4","arch":"x86_64","build_id":"ci-1234","commit":"abc1234","backend_sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","frontend":"package","same_version":false,"current_backend_drifted":false,"expires_at":"2026-12-29T12:30:00Z"}}
```

- 按 [程序包规范](../deployment/package-format.md) 检查 `LKP1`、清单、资产摘要、资源上限、ELF 架构与可选页面包。上传和预览不得运行包内程序。SHA-256 用于绑定用户确认的文件，不能证明发布者身份。
- `build_id` 和 `commit` 缺失时返回 null。提供页面包时 `frontend` 为 `package`，否则为 `current_snapshot`。遵循 [custom 部署规则](../commands/custom.md)，低版本拒绝，同版本替换和当前后端漂移需要分别确认。
- 每个 `package_id` 对应一次不可变预览，绑定当前安装身份、后端实际摘要 `current_backend_sha256`、整包摘要和部署选项。Landscape 展示预览，明确告知程序将以 root 运行及自动回滚的范围。管理员确认后另开连接提交。

```json
{"version":1,"method":"package.apply","params":{"package_id":"84940997-d093-487c-90c9-40b73d57ee32","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","authorize_root_execution":true}}
```

同版本替换需显式传 `allow_same_version:true`，当前后端漂移需显式传 `accept_drift:true`。两者默认关闭。提交时核对预览与当前安装身份、实际后端摘要和整包摘要，变化时返回 `plan_changed`。将这些值与确认参数写入 `custom` 任务回执，执行前在安装锁内再次核对，禁止将对文件 A 的确认用于文件 B。离线部署关闭在线探测（`no_probe=true`），保留保护备份，不允许服务定义变化、覆盖前端选择或试跑。复用现有 `custom` 队列、校验、部署和回滚流程。

每个包最多提交一次。成功返回 v1 的 `operation_id`，它与上传 ID 分开生成。处理顺序如下。

1. 在队列锁内先按 `package_id` 查已有回执。即使暂存已释放、预览已过期或安装已变化，原样重试仍返回原任务 ID，摘要或确认选项冲突则返回 `package_conflict`。
2. 未提交时检查暂存和预览，将输入交给任务队列。在实际提交时生成 UUIDv7 作为任务 ID，保持按提交顺序领取和展示。耗时复验放在队列锁外，最终发布前在锁内再次查重并核对暂存所有权。
3. 若提交响应丢失，客户端可以原样重发 `package.apply` 找回任务 ID，再用 `operation.status` 查询。这是 v1 写请求重试规则的特例，不能推广到其他方法。

取消预览时，客户端可主动释放暂存空间。

```json
{"version":1,"method":"package.delete","params":{"package_id":"84940997-d093-487c-90c9-40b73d57ee32"}}
```

删除未提交包后返回 `{"success":true,"result":{}}`。已过期或已删除视为成功，已提交返回 `package_conflict`。接收完成、删除、提交和过期清理按同一包 ID 串行。删除接收中的包须先取消接收并等待写入结束，避免删除成功后暂存再次出现。

## 资源和故障处理

- 建议默认允许 2 个并发文件传输，独立于仓库解析配额，名额已满立即返回 `busy`，保留管理连接容量。正文传输和等待上传 EOF 时连续 30 秒无进展则中止，不把控制请求的 5 秒读写超时套在整个文件上。停机取消未提交传输，不取消已入队任务。
- 单包和队列的 512 MiB 上限针对压缩输入。CLI 的 `custom`、`frontend` 与 socket 上传均须在 `queue.lock` 下登记跨进程可见的字节预留。接收中、待确认和已发布的 `.pkg` 共用预算，同一份文件只计一次。失败、取消或过期时释放预留。传输及只读预览不持队列锁或安装锁。执行阶段保留安装锁内复验。
- 暂存目录由 daemon 私有管理，目录权限 `0700`，文件权限 `0600`。未提交包与现有队列的 `.pkg` 孤儿清理分开。建议预览有效期为 30 分钟，daemon 重启时清理未提交包。预览校验副本和解包目录位于 daemon 私有工作区，按格式上限管理，校验结束立即清理，启动时回收残留。交接到队列时在同一文件系统内原子改名，先持久化私有输入，再发布任务记录。跨崩溃清理以已发布的任务记录为准。
- 沿用 v1 的错误结构和通用错误码。传输专用错误包括 `file_too_large`、`quota_exceeded`、`size_mismatch`、`invalid_package`、`package_expired`、`package_conflict` 和 `confirmation_required`。连接中断后可重新下载或上传，首轮不提供断点续传。

## 验收重点

用内存双工流和临时目录验证头部拆分与正文预读、截断和多传、并发配额、过期清理、重复提交、预览后安装变化、上传不执行程序，以及旧客户端仍能调用全部 v1 方法。CI 隔离容器验证真实 Unix socket 半关闭、下载与删除并发、慢速传输时的恢复确认、daemon 重启及提交前后崩溃的清理行为。
