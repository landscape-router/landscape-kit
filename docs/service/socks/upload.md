# 程序包与外部备份上传

仅用于已有受管安装。Landscape 后端先验证管理员权限，检查 [`info` 的能力声明](README.md#能力发现)，
把上传 ID 和预览绑定到当前管理员的操作。确认部署或恢复时再次校验权限。浏览器不直接连接 socket。

| 文件 | 上传方法（v2） | 确认方法（v1） | 入队后 |
| --- | --- | --- | --- |
| `.lkp` | `package.upload` | `package.apply` | [自定义程序包切换](../../commands/custom.md) |
| `.lkb` | `backup.upload` | `backup.apply` | [外部文件恢复](../../commands/restore.md) |

两种归档都能携带将以 **root** 身份运行的程序。校验摘要只能确认文件内容，不能证明发布者身份。
应只接受受信任来源的文件。备份还可能包含管理员凭据，禁止记录正文或向静态目录写入上传文件。

## 上传握手

1. 新建连接，按所选方法发送一行请求。`params` 仅含整数 `size`，表示文件本身的字节数。
   不传文件名、本机路径或 multipart 边界。单文件最大值见 `info.result.file_transfer.max_upload_bytes`。
2. 收到 `success=true` 且 `result.ready=true` 后保存 daemon 分配的 `result.upload_id`（标准小写 UUID）。
   首次响应失败时不发送文件。
3. 发送恰好 `size` 个原始字节，不追加换行。关闭本端写方向，保留读方向。
   服务端等待 EOF，连续 30 秒没有传输进展会中止。取消传输时关闭连接。
4. 读取第二行响应。只有最终成功才表示文件通过校验并生成预览。响应丢失时用
   `upload.preview` 查询。上传过程不执行包内程序、停止服务或修改本地备份列表。

同时保留的上传和待确认文件最多 16 个。接收前按声明长度预留空间，上传、CLI 程序包和前端暂存
共用 512 MiB 压缩输入配额。解包校验和正式部署需要额外磁盘空间。预览有效期见
`info.result.file_transfer.upload_ttl_seconds`（1800 秒），从校验成功开始计时。
预览到期后立即失效。daemon 在启动时及运行期间每分钟清理过期文件和遗留的暂存文件，
清理失败时记录日志并在下一轮重试。重启后未提交的上传失效，不支持断点续传。

## 读取预览与取消

用 v1 的 `upload.preview` 或 `upload.delete`，`params` 只传 `upload_id`。前者返回与上传最终成功
响应相同的 `result`。后者删除未提交文件并返回空对象，重复删除成功。删除失败返回
`storage_error`，可用原 ID 重试，未过期的预览仍然有效。接收或校验期间返回
`busy`。已提交文件由任务管理，两个方法均返回 `upload_committed`。

| 预览字段 | 含义 |
| --- | --- |
| `upload_id`、`kind`、`size`、`sha256` | 上传 ID、类型（`package` 或 `backup`）、字节数、整文件 SHA-256 小写十六进制值 |
| `version`、`arch`、`expires_at` | 目标版本、架构、预览到期时间（RFC 3339 UTC） |
| `current_version`、`current_backend_sha256`、`current_backend_drifted` | 受管安装版本、当前磁盘程序摘要、是否偏离安装记录 |
| `same_version`、`requires_drift_confirmation` | 是否为同版本程序替换、是否需要额外漂移确认 |
| 程序包专有的 `backend_sha256`、`build_id`、`commit`、`frontend` | 包内程序摘要、构建标识和提交（后两项可为空）、使用包内页面 `package` 或当前页面快照 `current_snapshot` |
| 备份专有的 `backup_id`、`created_at`、`remark`、`drifted_at_backup` | 归档原始 ID、时间、备注、创建时程序是否漂移（旧备份可为 null） |

程序包只接受 `LKP1`，校验清单、文件摘要、ELF 架构和可选页面，拒绝降级。
备份按 `LKB1` 校验归档校验和、条目和配置。预览前检查 `landscape-webserver` 的 ELF 头、
程序段和入口地址。程序架构与归档声明不一致时返回 `invalid_backup`，与主机或受管安装
不兼容时返回 `incompatible_backup`。归档内的备份 ID 仅用于展示和复核，
即使与本地 ID 重名也不会覆盖本地文件。将预览中的构建标识和备注作为不可信纯文本展示。

## 管理员确认

展示预览、root 执行风险和恢复影响，取得明确确认后另开连接发送 v1 请求。
两个确认方法均要求传回原 `upload_id`、`sha256` 和 `authorize_root_execution=true`。

- 仅 `package.apply` 的同版本替换需要 `allow_same_version=true`。
- `requires_drift_confirmation=true` 时需要单独确认并传 `accept_drift=true`。
  程序包检查当前后端，备份检查创建备份时的后端。未要求的确认开关应省略或传 false。
- 确认时复核安装身份、当前程序和整文件摘要。变化时返回 `plan_changed`，应删除暂存并重新上传。
- 成功返回顶层 `operation_id`，按[任务状态](README.md#任务查询与断线)跟踪执行。
  两种操作均保留保护备份。程序包走离线部署，不启用试跑。恢复进入 `awaiting_confirmation`
  时仍须通过 [网络确认或回滚](README.md#恢复与网络确认) 决定结果。
- 确认响应丢失时使用相同参数重试。任务记录存在期间，重试返回原任务 ID，即使已重启或任务已结束。
  更改摘要、文件类型或确认选项不会创建第二个任务。删除上传不能取消已入队的任务。

## 上传错误

通用错误见[协议错误码](README.md#错误码)。

| 错误码 | 处理 |
| --- | --- |
| `file_too_large`、`quota_exceeded` | 缩小文件或释放暂存空间后重新上传 |
| `size_mismatch`、`timeout` | 核对文件长度、连接和写端半关闭，重新上传 |
| `invalid_package`、`invalid_backup`、`incompatible_backup` | 检查格式、完整性、版本和架构 |
| `downgrade_not_allowed` | 不支持使用程序包降级 |
| `upload_unavailable`、`upload_committed` | 暂存不存在或已交给队列，确认结果不明时用原参数重试确认 |
| `upload_conflict`、`confirmation_required` | 核对原预览、摘要及管理员的确认选项 |
| `storage_error` | 检查本机磁盘空间和私有目录权限 |
