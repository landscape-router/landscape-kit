# 本机配置管理

[本机管理协议](README.md) 的 `config` 能力通过同一条 Unix socket 提供配置读写。
写入成功返回 HTTP 200 和保存后的视图。写入受 `config.lock` 保护，原子替换配置文件，
不占用安装锁，不创建任务，也不向已打开的终端推送设置。

| 方法 | 输入 | 响应 |
| --- | --- | --- |
| `GET /v1/config` | 无 | 同一次读取的 `ui`、`proxy`、`sources`、`frontend` 和 `flare` 视图 |
| `GET /v1/config/ui` | 无 | `language` 为 `en`、`zh` 或 `null` |
| `PUT /v1/config/ui` | 必填 `language`，只接受 `en` 或 `zh` | 保存后的 `ui` 视图 |
| `GET /v1/config/sources` | 无 | 默认仓库与自动核验策略 |
| `PATCH /v1/config/sources` | 至少一个完整的 `repository` 或 `verification` 对象 | 保存后的两个配置段和各自的版本号 |
| `GET /v1/config/frontend` | 无 | 已登记的前端源、默认选择和配置版本 |
| `PATCH /v1/config/frontend` | `revision`、`action` 和对应参数 | 保存后的前端配置 |
| `GET /v1/config/proxy` | 无 | 脱敏的 `proxy` 视图 |
| `PATCH /v1/config/proxy` | 必填 `revision` 和要修改的字段 | 保存后的 `proxy` 视图，包含新 `revision` |

版本来源、前端源和 Flare 接口分别由 `config.sources`、`config.frontend` 和 `config.flare` 能力标识。切换语言不影响其他配置段的版本。

## 语言

没有可用的语言预设时返回 `null`。客户端按[语言优先级](../../deployment/config.md#语言预设)
选择本次会话的语言。多个终端修改默认语言时，以最后一次成功写入为准。
切换语言立即影响当前终端，其他终端下次启动时才读取预设。

## 版本来源

`sources` 包含两个独立版本的对象。读取和保存只校验配置，不连接仓库。
没有配置文件时使用官方 GitHub 仓库并开启自动核验，读取不会创建文件。
已有配置无法解析时，总览中的 `sources` 为 `null`，单独请求返回 `config_unavailable`。

| 对象 | 字段 | 规则 |
| --- | --- | --- |
| `repository` | `revision`、`kind`、`location` | `github` 使用 `owner/repo`。默认镜像和自定义 HTTP 仓库均用 `http`，返回补齐末尾 `/` 的基础 URL |
| `verification` | `revision`、`auto_probe` | 布尔值控制联网操作是否按需向官方查询后端摘要。只影响额外核验，不改变下载来源 |

PATCH 省略未改动的对象，提交的对象必须包含表中全部字段，不接受 `null` 或未知字段。
原样传回对应的 `revision`，daemon 在同一个配置锁内只检查已提交段的版本。
任一段校验失败或版本过期时整次请求都不写入。成功后使用返回的两个对象刷新本地视图。
daemon 重启后须重新读取。单次命令参数遵循[来源解析优先级](../../deployment/config.md#来源解析优先级)。

## 自定义前端源

`frontend` 视图包含 `revision`、可选的默认来源 ID `active` 和已登记来源数组 `sources`。
省略 `active` 表示官方前端，省略 `sources` 表示列表为空。每个来源的字段见
[前端配置](../../deployment/config.md#自定义前端frontend)。前端配置无效时，单独读取或修改返回
`config_unavailable`，总览中的 `frontend` 为 `null`。

每次 PATCH 传回该视图的 `revision`，用 `action` 指定一个操作。服务在配置锁内复核前端段版本，
拒绝过期写入。修改语言、下载代理或版本仓库不会使前端版本失效。

| `action` | 必填字段 | 行为 |
| --- | --- | --- |
| `add` | `id`、`location` | 登记新来源，禁止重复 ID 和保留名 `official`。可传 `name`、`tag`、`prerelease`、`asset`、`pin_sha256` 和 `activate`。仅 `activate=true` 时同时设为默认 |
| `select` | `id` | 选择已登记来源或 `official`，供后续部署使用 |
| `remove` | `id` | 删除已登记且未选为默认的来源 |

`location` 接受 GitHub 仓库名、GitHub 地址或 HTTP 仓库地址，按
[位置解析规则](../../commands/frontend.md#位置解析与归一化)确定类型。配置操作不访问仓库，也不替换运行中的页面。
立即应用可通过管理接口 [`POST /v1/frontend/check` 与 `POST /v1/frontend/apply`](README.md#前端应用) 或本机命令 [`frontend use`](../../commands/frontend.md) 走预览与确认流程，使用同一份配置快照的版本号。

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

## Flare 恢复通道

`GET /v1/config/flare` 返回配置和运行状态。`PATCH /v1/config/flare` 需要最近一次读取的
`revision`，只写入指定字段，返回保存后的视图。指定密钥或令牌时，请勿记录请求正文。

| 字段 | 读取与写入 |
| --- | --- |
| `revision` | Flare 配置版本，包含密钥和令牌变更。daemon 重启后重新获取 |
| `enabled` | 布尔值，关闭监听时保留配置 |
| `public_discovery` | 布尔值。显式设为 `true` 会清除 PSK。设为 `false` 时需要已有密钥或同时提交新密钥 |
| `psk_set`、`token_set` | 只读，分别表示已配置发现密钥和令牌 |
| `psk`、`token` | 只写。省略保留原值，`null` 清除。私有模式不能单独清除 PSK。新密钥至少 12 字节，不接受控制字符 |
| `devices` | 对象，`mode` 为 `all`、`include` 或 `exclude`。后两种模式需要网卡名数组 `names`。空包含列表表示不监听 |
| `forward_ports` | 允许映射的本机 TCP 端口数组，含 1 至 650 个介于 1 和 65535 的整数，整体替换 |
| `device_name`、`mac`、`ethertype` | 设备名称、可清空的 MAC 地址、整数形式的以太网类型（0x88B5 至 0x88B7） |
| `fingerprint` | 只读的本机身份指纹，尚不可用时为 `null` |
| `runtime` | 只读，daemon 最近观察到的监听状态 |

只有用户主动查看发现密钥时才调用 `POST /v1/config/flare/psk`。请求正文为空对象，
响应只含 `revision` 和 `psk`，未配置时密钥为 `null`。响应带 `Cache-Control: no-store`。
调用方应避免缓存或记录明文。常规查询、写入响应和事件均不包含密钥或令牌明文。

### 监听状态

HTTP 200 表示配置已保存。daemon 在检查周期内应用变更，客户端可重读视图核对结果。
`runtime.active_revision` 标识实际打开监听的配置，尚未监听时为 `null`。
`listening` 为已绑定的网卡名数组，`any` 表示通配监听。网卡绑定不保证物理链路可用。
`missing` 列出包含模式下未绑定的指定网卡。

| `runtime.state` | 含义 |
| --- | --- |
| `pending` | 等待应用或正在启动，仍在监听的旧配置可能与当前配置不同 |
| `running` | 已按当前配置打开监听 |
| `partial` | 只绑定了部分指定网卡 |
| `failed` | 监听任务退出，daemon 会重试 |
| `disabled` | 已停止监听，或包含列表为空 |

## 配置错误

| 状态 | `error.code` | 处理方式 |
| --- | --- | --- |
| 400 | `invalid_params` | 检查字段、类型和版本号格式 |
| 409 | `config_changed` | 保留草稿，提示用户重新读取，避免自动覆盖他人修改 |
| 422 | `invalid_frontend` | 检查来源 ID、默认选择、地址和发布选项 |
| 422 | `invalid_repository` | 检查 GitHub 仓库名或 HTTP 仓库地址 |
| 422 | `invalid_proxy` | 检查地址、模式和直连规则 |
| 422 | `invalid_flare` | 检查发现模式、密钥、网卡和端口列表 |
| 500 | `config_unavailable`、`config_write_failed` | 检查配置文件格式和读写权限 |
