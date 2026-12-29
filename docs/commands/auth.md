# `lkit auth reset-password`

以 root 身份直接在本机重置受管 Landscape 的用户密码（在 CLI 进程内执行，不经过
daemon）。需要已完成初始化的安装（`data/landscape_init.lock` 存在），且活动程序
必须支持 `auth reset-password --stdin`。lkit 在读取密码前执行带 5 秒超时的帮助
信息探测；不支持时返回参数错误并退出，不修改数据库或初始化文件。

```text
lkit [--non-interactive] auth reset-password [--user <NAME>] [--password-file <PATH>]
```

- 省略 `--user` 时由 Landscape 选择默认管理员。指定用户名时拒绝空值、控制字符和
  首尾空白；只重置该用户的密码，不请求启用已禁用的账号。
- 交互模式从 `/dev/tty` 隐藏读取并确认新密码。非交互模式必须传入 `--password-file`，
  文件必须为 root 所有的普通文件（不跟随符号链接），且 group 和 other 无任何权限
  （如 `0400` 或 `0600`）。lkit 在本地执行密码基线校验与单行无控制字符检查，完整
  规则见[管理员凭据](../interaction/initialization-and-credentials.md)。
- lkit 在读取密码前和取得安装锁后分别复核初始化状态和活动后端校验和（后端摘要漂移
  时拒绝操作）；持锁后同时拒绝存在未完成事务或部署状态已变化的情况。新密码通过标准
  输入管道交给活动版本的 `landscape-webserver`，指向受管安装的 `data` 目录，不进入
  命令行参数或 daemon 操作记录。
- 账号选择、密码写入、会话失效和启动参数覆盖提示均由 Landscape 处理。
  此命令不执行网络接管、重新初始化或服务重启。
- 退出码：成功返回 `0`，非 root、无受管安装、缺少必需参数或活动版本不支持该子命令
  返回 `2`，其余校验或执行失败返回 `1`。
