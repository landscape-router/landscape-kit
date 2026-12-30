# 界面语言与下载代理

[本机管理协议](README.md) 的 `config` 能力通过同一条 Unix socket 提供配置读写。
写入成功返回 HTTP 200 和保存后的视图。写入受 `config.lock` 保护，原子替换配置文件，
不占用安装锁，不创建任务，也不向已打开的终端推送设置。

| 方法 | 输入 | 响应 |
| --- | --- | --- |
| `GET /v1/config` | 无 | 同一次读取的 `ui` 和 `proxy` 视图 |
| `GET /v1/config/ui` | 无 | `language` 为 `en`、`zh` 或 `null` |
| `PUT /v1/config/ui` | 必填 `language`，只接受 `en` 或 `zh` | 保存后的 `ui` 视图 |
| `GET /v1/config/proxy` | 无 | 脱敏的 `proxy` 视图 |
| `PATCH /v1/config/proxy` | 必填 `revision` 和要修改的字段 | 保存后的 `proxy` 视图，包含新 `revision` |

## 语言

没有可用的语言预设时返回 `null`。客户端按[语言优先级](../../deployment/config.md#语言预设)
选择本次会话的语言。多个终端修改默认语言时，以最后一次成功写入为准。
切换语言立即影响当前终端，其他终端下次启动时才读取预设。

## 下载代理

| 字段 | 读取 | PATCH 中的含义 |
| --- | --- | --- |
| `revision` | 当前代理配置的不透明版本号 | 原样传回，限制此次修改所基于的配置 |
| `mode` | `environment`、`manual` 或 `direct` | 选择模式，保留未提交的地址 |
| `all`、`http`、`https` | 未设置时为 `null`，否则为含 `url` 和布尔值 `authenticated` 的对象 | 完整 URL 字符串替换地址及其凭据，显式 `null` 删除该地址及凭据 |
| `no_proxy` | 直连规则字符串数组 | 整体替换数组，空数组清空规则 |

省略字段保留原值。响应中的 `url` 只包含协议、主机和可选端口，`authenticated` 表示地址带有认证信息。
只提交修改过的字段。把脱敏 URL 作为新地址提交会删除原凭据。请求正文可能含明文凭据，不应记录。
视图不包含环境变量、其他配置段或任意 TOML 原文。手动模式至少需要一个有效地址，地址和直连规则见
[代理规则](../../network/proxy.md)。

daemon 在配置锁内重新读取文件并比较版本号。修改凭据也会改变版本号，修改语言或其他配置段不影响它。
daemon 重启后应重新读取版本号。请求断开、超时或发生冲突时，先重新读取配置，再决定是否提交草稿。

| 状态 | `error.code` | 处理方式 |
| --- | --- | --- |
| 400 | `invalid_params` | 检查字段、类型和版本号格式 |
| 409 | `config_changed` | 保留草稿，提示用户重新读取，避免自动覆盖他人修改 |
| 422 | `invalid_proxy` | 检查地址、模式和直连规则 |
| 500 | `config_unavailable`、`config_write_failed` | 检查配置文件格式和读写权限 |
