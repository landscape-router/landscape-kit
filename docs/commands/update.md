# `lkit update`

交互选择来源和目标 stable 版本，确认后向 daemon 提交 `switch` 操作。CLI／TUI 负责
解析目标与确认，daemon 直接执行切换、备份、服务管理、健康检查和恢复，不启动 update
worker，也不读取终端。操作类型为 `switch`、操作 schema 为 v3，事务类型为 `switch`、
事务 schema 为 v8；执行规则见 [`lkit switch`](switch.md)。

```text
lkit update [--version <VERSION>] [--repository [<BASE_URL>]]
            [--accept-custom-backend] [--no-probe]
            [--accept-service-change] [--allow-no-backup]
```

landscape 根从 `install-state.json` 发现，命令不接收 `--install-dir`。来源选择不创建、
更新或删除 `config.toml`。

## 交互流程

1. **渠道**：未显式指定 `--repository` 时，在前端选择来源。配置存在且有效时首项为
   “当前来源”，直接 Enter 接受；配置不存在时默认官方 GitHub；配置损坏时阻断默认
   来源解析，提示修复配置或显式指定来源。可选官方 GitHub、默认 HTTP 镜像、自定义
   HTTP 仓库。显式 `--repository` 跳过渠道提问。
2. **解析目标**：前端读取安装根、活动版本与完整安装状态摘要，将来源解析为具体的
   provider kind 和 location，再查询该来源的 `latest` 或指定 stable 版本。只有真实升级
   且启用第三方前端时，才临时下载并校验该前端包以读取兼容声明。预览使用私有临时目录，
   不下载后端或仓库自带页面，不创建事务，也不持安装锁等待输入。
3. **比较与确认**：
   - 相同：输出已是最新并返回 `0`，不提交操作、不创建事务、不下载资产；不执行
     switch 的同版本资产校验，不持久化所选来源。
   - 更低：返回参数错误 `2`，不提交操作或创建事务。
   - 更高：展示具体来源及 `当前 <X> → 目标 <Y>`，要求完整 `yes` 确认。若当前后端为
     `unverified` 且未关闭探测，前端先按需只读探测官方信任根；确认属于非官方
     （`custom` / `drifted`）时追加后端替换确认（或由 `--accept-custom-backend`
     显式授权）。若本次将应用的第三方前端的 `frontend.json` 声明不兼容目标后端版本，
     同时给出兼容告警并允许用户本次改用目标仓库自带的页面。第三方页面无法预览时，
     用户须明确选择本次使用仓库页面才能继续确认。取消时返回 `1`，不提交操作或创建事务。
4. **提交**：确认绑定精确版本 `<Y>`、具体来源、安装根、原活动版本、状态和当前磁盘后端
   摘要、目标架构及资产、前端配置指纹与本次前端选择，携带
   `accept_service_change`、`allow_no_backup` 的显式取值，提交一个持久化 `switch`
   操作并显示操作 ID。请求不携带 `latest`、待解析的默认来源或任意命令行。
5. **执行**：daemon 在安装锁内复核现场与批准内容，只从固定来源查询精确版本。暂存资产和
   前端与确认内容一致后才继续。状态、磁盘后端、资产或前端配置发生变化时要求重新确认，
   并在停服前退出。本次选用仓库自带前端保持 `[frontend]` 配置原样。

确认后仓库发布新的 latest、默认来源或默认镜像配置发生变化，都不能改变本次请求的
目标版本与仓库地址。精确版本不可获取时报告失败，不改选其他版本或来源。版本固定不
表示跳过 daemon 的元数据查询、资产完整性、服务归属或初始化安全检查。

## 授权与非交互环境

升级确认只授权展示的来源、版本和安装现场，不隐含接受服务定义变化或无备份切换。
`--accept-service-change` 与 `--allow-no-backup` 按 switch 规则处理，daemon 不再询问
用户是否手工停止服务，也不从前端继承环境或凭据。

命令行 update 的渠道选择与升级确认要求交互终端。无 `/dev/tty` 或全局
`--non-interactive` 时返回 `1`，提示使用非交互入口：

```text
lkit switch --version latest
```

需要指定来源时追加 `--repository <BASE_URL>`。update 提交前检查 `switch-v3.pid`
能力；daemon 不可用或不支持协议时明确失败，不回退到 worker 或前台执行。

## 控制台分发

[Update 面板](../interaction/console.md)在后台解析版本，只有解析成功且目标更高时
显示确认层。确认层显示精确版本、具体来源与本次前端；修改来源或版本输入、刷新解析结果会使
原确认失效。第三方页面无法预览时，先按 F 选择仓库自带的页面，再按 Enter 提交。
Esc 关闭确认层且不提交操作。

共享分发使用已解析的精确版本、具体来源和确认时的安装状态摘要，不能用表单中的
`latest` 替换精确版本，也不能在提交时重新读取 state 并把新摘要当成已获确认的现场。
隐藏标记 `--console-confirmed` 仅表示终端交互已完成；它不替代完整确认上下文，也不
跳过 daemon 的校验。缺少精确目标、具体来源或确认上下文的内部请求直接拒绝。

## 进度、断开与恢复

提交后 CLI／TUI 按操作 ID 观察持久化阶段、下载进度和结果。前端退出、Ctrl+C 或 SSH
断开只停止观察；重连查询同一操作，不自动重新提交。显式取消通过
`lkit operation cancel <ID>` 或控制台的取消操作提交：排队和下载阶段允许取消，进入
preparing、备份、停服务及后续阶段后拒绝取消。清理完成后才报告 cancelled。

daemon 重启后按 switch 事务恢复；事务已提交而操作结果尚未保存时只补写结果。
回滚失败保留证据、阻止后续修改并继续恢复。退出码沿用 switch：成功 `0`、普通失败
`1`、参数错误 `2`、已回滚 `5`、恢复失败 `6`、已取消 `130`。

## 与 `lkit switch` 的关系

update 的交互与只读解析发生在前端，执行阶段复用 switch 操作队列和工作流，不定义
独立操作类型或事务类型。非交互 `switch --version latest` 由 daemon 领取后解析，
交互 `switch` 与 `update` 在确认前解析并展示同一计划，执行使用确认的精确版本。

需要在同版本校验其他来源的资产时，使用 `lkit switch --version <CURRENT>
--repository <BASE_URL>` 或 `lkit reconcile --repository <BASE_URL>`，不要依赖
update 的“已是最新”路径。
