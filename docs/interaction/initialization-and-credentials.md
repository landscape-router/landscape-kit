# 初始化与凭据

## 初始化配置与凭据

### 初始化配置生成

`install` 和 `custom` 首次安装要求 Landscape ≥ `0.25.1`（不含 `0.25.1-rc.1` 等该版本的预发布版）。lkit 在激活前调用目标 release 目录中的
`landscape-webserver config --stdout`，将输出以 `0600` 权限写入
`<landscape-root>/data/landscape_init.toml`。

- 不接管网络时只传入管理员凭据和 `--stdout`，省略 WAN、LAN 和服务开关。
- [接管网络](../network/takeover.md)时通过同一命令传入接口、地址和服务参数。
- 账号格式由目标程序决定，支持 `[config.auth]` 和包含密码哈希的 `[[users]]`。
  lkit 不转换账号字段；在本地基线校验后，由目标程序完成最终凭据校验。
- 子命令执行限时 30 秒，标准输出上限为 4 MiB。退出失败、无效 TOML、缺少
  `version` 或版本不匹配都会中止安装，不回退到手写配置。
- 已有旧版部署的[重新初始化](../network/reinit.md)保留旧格式生成逻辑。
  [从备份恢复](../commands/restore.md)使用备份携带的配置。

配置生成、导入与运行数据的分工见[配置与数据所有权](../deployment/landscape-boundary.md#配置与数据所有权)。

`landscape_init.toml` 是一次性初始化输入。Landscape 首次启动成功后生成
`data/landscape_init.lock` 和持久运行配置 `data/landscape.toml`。
启动验证失败时按安装事务回滚。

### 管理员凭据

- 默认用户名为 `admin`；
- `--admin-user` 可覆盖，拒绝空值和控制字符；
- Ratatui Install 面板直接收集并掩码显示密码和确认密码，不要求用户创建密码文件；
- 交互模式通过 `/dev/tty` 隐藏输入密码并要求二次确认；
- 无法打开 `/dev/tty` 时必须使用 `--password-file`；
- lkit 不接受明文密码命令行参数；
- 不把密码写入日志、状态或事务文件。

安装与 reinit 的前端在确认后，通过本机 Unix 域 socket（`POST /v1/local/operations`）
提交密码与结构化请求；daemon 在落盘操作记录前将密码写入 lkit 地盘内
`run/operations/<id>.password`（目录权限 `0700`、文件权限 `0600`），按操作 ID 读取一次
并删除输入文件，密码不进入操作记录 JSON 或会话环境。
排队取消、提交失败和遗留输入清理同样删除该文件；恢复依赖事务与现场，不重放密码输入。

生成配置时 Landscape 的 `config` 接口通过子进程参数 `--admin-pass` 接收密码，
有权读取该进程参数的本机用户可能看到密码。lkit 不记录参数或命令输出。
[重置密码](../commands/auth.md)使用独立的 `auth reset-password --stdin` 接口。

### 交互规则

密码和所有确认输入只通过 `/dev/tty` 读取，不读取标准输入，避免消费管道或重定向数据。
CLI 前端的提示写入 `/dev/tty`；控制台通过表单收集输入和确认。所有交互在提交操作前完成，
daemon 执行期间禁止打开终端。隐藏输入完成后
始终输出换行，使两次密码提示和后续消息各自占一行。无法打开 `/dev/tty` 时视为非交互模式。

公开安装说明因此推荐先通过管道安装 `lkit`，再直接从终端运行 `sudo lkit` 并从 Install
面板启动；脚本继续使用明确的 `lkit install ...` 子命令。
把下载脚本与 `install` 合并在同一条管道命令中时，调用环境仍可能没有可打开的
`/dev/tty`；此时不会回退到 stdin，而是要求 `--password-file`。

全局 `--non-interactive` 即使在 `/dev/tty` 可用时也禁止打开终端。自动化调用应显式使用
该参数并提供所需的 `--password-file`、`--accept-*` 等专用参数，避免伪终端、CI runner
或测试框架改变交互判断。未指定 `--version` 的首次安装在该模式下使用 `latest`。

命令启动时保存原始终端属性。收到 Ctrl+C 后，在退出前恢复包括密码输入期间关闭的
`ECHO` 在内的属性，并显示光标，避免调用结束后 shell 留在不可见输入状态。

交互确认必须要求用户输入完整的 ASCII `yes`；空输入、其他内容、EOF 或中断都视为拒绝并停止当前操作。如果拒绝发生在事务创建后，保留当前事务，由下次执行按中断恢复规则处理。

非交互模式只能使用对应的专用参数：

- 受管 unit 兼容变化使用 `--accept-service-change`；
- 后端摘要不一致修复使用 `lkit repair binary`。

显式 `--repository` 已经表示使用该仓库，不再要求二次确认。上述命令和专用参数不能
绕过状态损坏、初始化锁缺失、未知冲突进程、systemd unit 所有权冲突、同版本资产身份
不一致、下载校验失败或未解决事务。

lkit 在调用目标程序（安装、reinit 与 `auth reset-password`）前执行以下密码基线校验：

- UTF-8 字节长度至少 `8`；
- 至少包含一个 ASCII 小写字母 `a-z`；
- 至少包含一个 ASCII 大写字母 `A-Z`；
- 至少包含一个 ASCII 数字 `0-9`；
- 不额外要求特殊字符；
- 非 ASCII 字符可以出现，但不能替代上述三类 ASCII 字符。

目标程序在生成配置或重置密码时执行最终校验。

密码文件必须：

- 是普通文件，打开最终路径时不得跟随符号链接，并在打开后通过文件描述符重新验证；
- 由 root 拥有；
- group 和 other 无任何权限；
- 大小不超过 `4 KiB`；
- 内容是单行有效 UTF-8，不包含 NUL；
- 读取后只移除一个行尾：末尾为 `\r\n` 时移除这两个字节，否则末尾为 `\n` 时只移除该字节；不 trim 其他空白；
- 非空并满足 Landscape 密码要求。

### 保留与变更

首次安装创建并保留 `data/landscape_init.toml`。初始化仍为 `pending` 且初始化锁尚未出现
时，该路径必须是当前受管用户所有、权限严格为 `0600` 的普通文件；生产环境的受管用户
是 root，因此对应 `root:root 0600`。缺失文件、符号链接、所有者不符或权限过宽都会
阻断后续管理操作。lkit 不解析或比较文件内容；内容是否能完成初始化由 Landscape 在
启动时判定。

初始化完成后，`landscape_init.toml` 只是保留的一次性输入，不再属于 lkit 的内容状态：

- 正常升级、同版本检查、repair 和 reconcile 不读取、不比较也不改写该文件；
- 不要求其中的 `version` 等于当前版本；
- 用户可以修改或删除该文件，无需确认或专用接受参数；
- state 不记录该文件的 SHA-256，旧 state 中历史 `config_sha256` 字段被兼容忽略。

这不改变 `.lkb` 的备份契约。`.lkb` 中的 `landscape_init.toml` 来自运行中实例的配置
导出 API，仍保留在归档中并参与归档完整性校验；回滚时使用它在新的 data 目录中重新
初始化旧版本。它与安装目录里保留的一次性 init 文件不是同一个信任判断。

如果存在数据库或 `landscape.toml`，或者安装状态记录 `initialization.status: complete`，但 `landscape_init.lock` 缺失，则属于高危异常。Landscape 可能重新读取初始化文件并清空配置；任何普通确认或 `--accept-*` 均不能绕过，安装必须停止。

首次安装提交的 `initialization.status: pending`、无数据库、无 `landscape.toml` 且无初始化锁是预期状态，不得误判为损坏。之后观察到数据库或 `landscape.toml` 已出现但初始化锁仍缺失时，立即按高危异常处理。

网络接管首次安装在确认前仍未提交。超时、确认前重启或手工 rollback 成功后，其整个
`data/` 会被删除；因此下一次 `lkit install` 可以重新提供 `--admin-user` 和
`--password-file`。如果回滚失败，必须先人工处理 `failed` 事务和残留数据，不能通过重复
提供初始化凭据绕过已有数据保护。
