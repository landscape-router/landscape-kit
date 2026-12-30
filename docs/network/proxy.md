# 网络出口与代理语义

## 配置下载代理

在 `sudo lkit` 的「下载代理」面板中选择「手动配置」，填写通用代理并按 S 保存。
控制台通过[配置接口](../service/socks/config.md)读取脱敏地址。只修改模式或直连列表时保留已存凭据。
修改地址时需要输入含凭据的完整 URL，清空并保存可删除该地址和凭据。多窗口编辑发生冲突时，
原草稿会保留，按 Esc 放弃草稿后可重新读取最新配置。
也可以编辑 [`/root/.lkit/config.toml`](../deployment/config.md) 中的 `[proxy]` 段。

```toml
[proxy]
mode = "manual"
all = "http://127.0.0.1:7890"
no_proxy = ["repo.example.org", "192.168.0.0/16", "::1"]
```

| 模式 | 规则 |
|---|---|
| `environment`（跟随环境） | 未配置 `[proxy]` 时的默认行为。使用当前进程的 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`、`NO_PROXY`，也识别小写，优先大写。 |
| `manual`（手动配置） | 有 `[proxy]` 且省略 `mode` 时使用此模式。只使用文件中的代理地址和直连列表。 |
| `direct`（始终直连） | 所有请求直连，忽略环境变量和手动代理。 |

手动模式至少填写 `all`、`https`、`http` 中的一项。按**目标 URL** 的协议优先用
`https` 或 `http`，再用通用的 `all`，都没有则直连。外部仓库只接受 HTTPS，
单独设置 `http` 不会代理这些下载。代理地址可用 `http://`、`https://`、
`socks5://`（本机解析目标域名）或 `socks5h://`（由代理解析）。例如，
`https = "http://127.0.0.1:7890"` 表示通过 HTTP 代理的 CONNECT 隧道访问 HTTPS 目标。
代理地址不能带额外路径、查询参数或片段。

`no_proxy` 是字符串数组，支持域名（含子域名）、IP 字面量、CIDR 和 `*`（全部直连）。
IP 和 CIDR 只匹配 URL 中的 IP，不对域名解析结果匹配。环境变量 `NO_PROXY=*` 同样使
域名和 IP 都直连。配置语法错误或手动地址无效会阻止外部下载，镜像探测显示未知。

## 进程和生效时间

`install`、`switch` 和资源修复由常驻 daemon 下载。`update` 先由 CLI 或控制台查版本，
确认后由 daemon 查询指定版本并下载。`self upgrade` 在前台下载。daemon 不继承发起操作的
终端环境，因此希望各进程使用同一代理时应选择手动模式。新建的下载客户端在首次外部请求时
读取配置，同一客户端的重试和重定向沿用该设置。保存后无需重启 daemon，已开始的传输不切换。
此配置适用于 lkit 自身的下载与镜像探测，不修改系统代理、软件包管理器或其他程序的配置。

## 三个具名 client 角色

| 角色 | 实现位置 | 语义 |
|---|---|---|
| 外部下载 | `release/repository/download`（`DownloadClient`） | 按目标 host 分流 |
| 外部镜像探测 | `mirror/availability` | 按目标 host 分流 |
| 内部验证 | `service/health`（`HttpsDocsProbe`）、`backup/export`（`export_config`） | 恒直连 |

host 字面量判定共用 `lkit-cli/src/proxy.rs` 的 `is_valid_host`、`is_loopback_host` 与 `is_unspecified_host`。

## 分流规则（外部角色）

每个外部 client 内部持有两条通道，发出请求前按请求 URL 的 host 字面量判定：

- 回环 host（`localhost` 与 `*.localhost`，大小写不敏感且允许单个结尾 `.`；IPv4
  `127.0.0.0/8`；IPv6 `::1` 及 IPv4 映射回环 `::ffff:127.0.0.0/104`，含展开写法与
  方括号形式；与仓库协议允许明文 HTTP 的回环集合一致，见[发布仓库协议](../repository.md)
  的「URL 解析与安全」）→ 直连通道，不读取任何代理环境变量或 `[proxy]` 配置；
- 非法 host（如空标签、重复 `.`、非法字符）或未指定地址（`0.0.0.0`、`::`、
  `::ffff:0.0.0.0`，在 Linux 上连接会落到本机监听服务）→ 不属于合法目标：下载 URL
  安全校验直接拒绝，镜像探测直接判为未知且不发请求；
- 其余有效 host → 外部通道，按上述模式与直连列表选择出口。

判定基于 URL 字面量，不做 DNS 解析。重定向在发起请求的通道内跟随：下载通道每次跳转
仍须通过 URL 安全校验，且跳转目标的回环性必须与通道一致——外部通道不得借重定向进入
回环、未指定地址或非法 host，直连通道不得经重定向发往外部、未指定地址或非法 host；
违规或跨界跳转被终止，`3xx` 响应原样返回上层按错误处理。镜像探测通道同样只允许无凭据
HTTP(S) 目标，拒绝非法 host、未指定地址或跨回环边界的重定向，被拦截时返回未知而非可用。

## 内部验证角色

目标恒为本机 Landscape 服务（`https://127.0.0.1:6443` 上的 `/api/docs` 健康探测与
`/api/v1/system/config/export` 配置导出）。这类 client 构建时即禁用代理，代理环境变量
对其完全无效，也不参与分流。

## 为什么回环必须无条件直连

设置了代理环境变量的 shell 会把发往 `127.0.0.1` 的请求劫持进代理：本地代理通常按规则
拒绝或错误处理回环目标，远程代理则把 `127.0.0.1` 解析到代理自身所在主机。两种情况都会
使服务健康验证与本地 HTTP 仓库访问误报失败。因此回环直连是无条件的，不依赖用户正确
设置 `NO_PROXY`。

## 相关文档

- [发布仓库协议](../repository.md)：下载 URL 安全规则与重试策略；
- [服务、进程与健康检查](../service/runtime-and-health.md)：`/api/docs` 健康检查流程；
- [`.lkb` 备份与回滚](../backup/lkb-and-rollback.md)：配置导出 API；
- [`set-mirror`](../commands/mirror.md)：镜像可用性探测。
