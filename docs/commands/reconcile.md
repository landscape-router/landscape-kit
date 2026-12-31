# `lkit reconcile`

检查活动版本，并协调受管元数据的外部变化。

```text
lkit reconcile [--repository [<BASE_URL>]] [--accept-service-change]
```

Linux 上，CLI 向 daemon 提交维护任务并按任务 ID 跟踪结果。存在未完成事务时先处理该事务。
发现安装状态或事务文件损坏时，命令返回 `6`，不覆盖损坏的文件。
CLI 在请求确认前校验 systemd 服务定义，不合法时直接拒绝。非交互调用可用 `--accept-service-change`。
定义未变或服务管理器不使用 systemd 时，CLI 提示该参数已忽略。
daemon 取得安装锁后核对安装身份和已确认的服务定义摘要。排队期间内容变化时拒绝写入，需要重新核对。

该命令不切换版本、不修复发布资产。它用于确认受管服务定义内容变化、核对显式
仓库覆盖的资产身份（见[配置文件](../deployment/config.md)），以及观察
pending 初始化是否已经完成。普通 `reconcile` 在 `official` 与 `custom` 状态下均允许
接受受管服务定义变化并如实展示后端合法性状态（`drifted` 报告漂移且不改写锚点）；
显式 `--repository` 执行严格资产核对，不一致则拒绝且不自动重新锚定。普通 reconcile
不读取配置，显式 `--repository` 绕过配置；两种情况下都不会写入或修改 `config.toml`。
landscape 根从 `install-state.json` 发现，命令不接收 `--install-dir`。初始化完成后，
现场 `data/landscape_init.toml` 的内容或存在性不属于受管元数据，reconcile 不读取也
不改写它。
