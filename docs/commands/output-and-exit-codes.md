# 输出与退出码

管理操作输出顺序：

1. 安装根目录和当前状态；
2. 未完成事务处理；
3. 部署前检查；
4. 仓库和目标版本；
5. 下载与校验；
6. `.lkb` 备份；
7. 激活与健康检查；
8. 成功结果或回滚结果；
9. 后续人工提醒。

`backup create` 输出备份 ID、文件路径、Landscape 版本、scope 和 warning。
`backup export` 成功时输出备份 ID 和副本路径。`backup list`、
`show`、`verify` 输出稳定的字段顺序，不输出归档中的初始化配置内容。`restore` 在破坏性
确认前先输出当前版本、目标版本、备份 ID 和“minimal 不含数据库”warning，之后沿用事务阶段、
健康检查和回滚结果的顺序。`uninstall` 交互确认当前版本和数据处理方式，默认警告数据
将永久删除，指定 `--keep-data` 时说明整个 `data/` 将保留。检测到网络接管特征时
追加宿主网络服务警告，之后沿用事务阶段顺序，并在成功时输出保护备份 ID 与保留物。
`self` 命令输出被操作对象与结果（安装/升级/移除的
daemon 或 `/usr/local/bin/lkit`），`upgrade` 输出目标版本与校验结果。

交互终端中的 warning 使用标题、原因和建议分行显示。daemon 把阶段、下载字节数和
结果说明写入持久化操作记录，CLI 输出阶段变化，TUI 读取记录渲染全屏页。daemon 不打开
终端、不生成前端展示事件文件。非交互调用不产生 ANSI 控制序列；`--non-interactive`
禁用交互提示。

用户可见文案支持英文和简体中文，语言选择与不翻译的机器契约见
[命令行本地化](../interaction/i18n.md)。语言只改变文案，不改变输出顺序、结构化事件、
状态键或退出码。

不得输出：

- 管理员密码；
- 初始化配置内容；
- API token；
- 证书私钥；
- 带 query 或 fragment 的预签名 URL。

退出码：

- `0`：目标状态达到；只有 warning 且安装成功时仍返回 `0`；
- `1`：普通失败，当前已提交安装状态未被破坏，包括用户拒绝、安装锁冲突、首次安装失败和 `--force` 提示手工清理；
- `2`：CLI 参数或参数组合错误，沿用 Clap 的用法错误退出码；
- `5`：目标版本、后端 repair、restore 或迁移激活失败，但原安装状态（迁移场景为旧
  实例）自动恢复成功；
- `6`：回滚失败、事务或状态损坏，或者需要人工恢复。
- `130`：用户按 Ctrl+C，或等待中的命令收到任务已取消（`cancelled`）的回执。

管理命令读取 `state/install-state.json` 或 `transactions/<id>.json` 时，如果 JSON 无法解析、
结构版本不受支持或字段校验失败，返回 `6` 并保留损坏文件。事务 ID 与文件名不符也属于记录损坏。
首次接管尚未提交安装状态时，`network status` 从事务发现安装根，遵循相同规则。
既无安装状态也无未完成事务时，`network status` 返回 `2`。

daemon 在提交前拒绝损坏记录时，CLI 直接返回 `6`。排队后才发现损坏时，daemon 在操作回执中
记录 `6`，不执行业务操作。恢复时无法验证已关联的事务，操作保持 `recovering` 并报告 `6`。
命令行参数校验失败仍返回 `2`。普通读取错误、仓库配置 `config.toml` 解析失败和无效的备份内容
按普通失败处理。

`uninstall` 没有自动回滚语义；恢复尚未完成时操作回执使用 `6`，不定义 `5`。卸载中断
恢复采用前向完成，失败时保护 `.lkb` 与事务现场保留在 lkit 地盘，见
[`lkit uninstall`](../commands/uninstall.md#中断恢复)。`self` 系列不创建事务、不定义
`5` 和 `6`；`upgrade` 与目标版本相同或已是最新时返回 `0`，版本参数非法返回 `2`。

除业务码 `0/1/2/5/6` 和取消状态 `130` 外，v1 不定义其他 `lkit` 管理命令退出码。
前端保持连接时返回持久化操作的业务退出码。等待 daemon 操作时，Ctrl+C 只停止观察。
SSH 或终端断开时，调用方可能收不到退出状态，daemon 继续提交或恢复。daemon 或主机
重启后按事务证据更新同一操作回执；没有充分证据时标记中断，不伪造成功、不重放请求。

`backup create`、`backup delete` 和 `service restart` 只允许在排队时取消。
在另一终端运行 `lkit operation cancel <id>` 成功后，取消命令返回 `0`。
原命令通过实时通知、轮询或断线后读取同一任务的回执确认已取消时返回 `130`。
这三类任务普通失败或中断时，原命令返回 `1`。回执报告安装状态或事务记录损坏时返回 `6`。

## 首版非目标

- 不自动卸载 NetworkManager。
- 不自动停止、禁用或 mask `systemd-resolved`。
- 不自动修改 `/etc/network/interfaces` 或选择 WAN/LAN 网卡。
- 不自动修改防火墙、SELinux、sysctl、Cgroup 或内核配置。
- 不自动安装系统软件包、PPP 或容器运行时。
- `install` 不迁移 `/root/.landscape-router` 等旧手工部署；迁移使用 `lkit migrate`
  （备份 → 确认 → 停止旧实例 → 重建 → 接管），见 [`lkit migrate`](migrate.md)。
- 不保证所有发行版的系统服务、网络后端和可选软件都受支持；lkit 的 musl 静态
  发布产物可用于 Alpine，各功能支持范围以对应文档为准。
- 不支持 `x86_64`、`aarch64`、`riscv64` 和 `loongarch64` 以外架构。
- Landscape 安装不接受 prerelease；lkit 自身的 `self upgrade` 可通过
  `--include-prerelease` 自动选择预发布版本，或通过 `--version` 显式指定。
- 不实现 AWS S3 profile、region 或 access key 鉴权。
- 不自动删除旧版本、事务或 `.lkb`；`uninstall` 是唯一显式清理入口，删除 landscape 根
  受管内容并保留 lkit 地盘（`config.toml`、`backups/` 与 `transactions/`），不支持
  `--purge-root`。
- 网络接管未确认回滚成功时删除本次未提交的整个 `data/`；已提交安装、旧版本和事务日志
  不在该清理范围内。
- 不实现 `.lkb` full scope。
- 不备份数据库、API token、日志和指标历史。
- 不支持自定义端口。
- 除网络接管未确认回滚按事务契约清理未提交首次安装的 `data/`、以及 `uninstall` 按
  命令规格清理已提交安装外，不自动清理安装目录；v1 的 `--force` 只提示用户手工处理。

## 调试观察

`--debug` 是全局选项，可放在子命令前后，例如 `lkit install --debug ...` 或
`lkit --debug operation status <id>`。daemon 操作的调试信息写入 stderr，包含受限步骤
时间线和操作／事务标识、阶段、进度、退出码；不会启用 shell 命令回显或输出凭据。
TUI 默认显示详细步骤，不需要开启该选项。操作记录保留最近 128 条步骤，可在前端断开后查询。
