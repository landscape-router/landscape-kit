# `lkit switch`

将现有安装切换到更高的 stable 版本。目标版本必须按 SemVer 高于当前活动版本；目标版本
更低时返回参数用法错误，不创建切换事务，也不下载目标二进制和静态资产；目标版本相同
时沿用既有的同版本安装校验，不执行版本切换。降级限制同时适用于精确版本和 `latest`
解析出的版本。

`switch`、`update` 和 `install` 的 `--version` 接受 `latest` 或完整的稳定版本号
（如 `1.2.3`、`v1.2.3`）。格式错误（如版本号不完整、带预发布标识或构建信息）时返回 `2`。
查询仓库时找不到指定版本则返回 `1`。

```text
lkit switch --version <VERSION> [--repository [<BASE_URL>]]
            [--accept-custom-backend] [--no-probe]
            [--accept-service-change] [--allow-no-backup]
```

允许升级时，目标资产必须在停止当前服务前完成下载和校验。daemon 按安装记录中的 systemd、OpenRC 或 SysVinit 后端停止、激活、
启动并验证。正常路径在停止服务前创建 `.lkb`，失败时用它重建旧版本；服务已经停止且
用户显式指定 `--allow-no-backup` 时是唯一例外，此时仍恢复文件、服务状态、`current`
和 `/etc/resolv.conf`，但无法从快照重建 data。

`switch` 的 `.lkb` 是升级事务的自动保险，不接受用户选择备份，也不允许把目标版本降到
更低版本。需要主动创建、查看、验证或从历史 `.lkb` 恢复时，使用 [`lkit backup`](backup.md)
和 [`lkit restore`](restore.md)；restore 的版本方向独立于 switch。

生产环境中，CLI／TUI 提交结构化操作，由常驻 daemon 直接执行。请求绑定安装根、
当前版本与安装状态摘要，并携带目标版本、仓库选择及显式授权标志。daemon 领取后
重新校验现场，解析一次目标版本。交互确认替换非官方后端时，CLI 固定展示的目标版本与仓库；`latest` 的解析结果保存在操作记录中。
SSH 断开或前端退出不终止操作，查询和重新连接不创建新的切换。事务在 stop 前写入
`stopping`；daemon 重启后恢复未完成事务，不重放工作流。
landscape 根从 `install-state.json` 发现，命令不接收 `--install-dir`。

未指定 `--repository` 时按 显式 CLI > `config.toml` > 官方 GitHub 的优先级解析来源
（文件缺失时官方 GitHub，损坏时报错阻断，见[配置文件](../deployment/config.md)）。
显式指定的仓库用于本次切换，不单独询问是否更换来源。切换成功、失败或回滚均保留
`config.toml` 原样。

初始化完成后，switch 不读取、比较或改写现场保留的
`data/landscape_init.toml`。该文件内容变化或删除不需要接受参数；初始化锁缺失仍属于
不可绕过的高危状态。

## 升级合法性门槛与前端兼容提示

切换到更高版本默认要求当前后端处于 `official` 状态（详见
[后端合法性与官方对照](../deployment/backend-legality.md)）：

- 若当前为 `custom (unverified)` 且未关闭探测（`[verification] auto_probe = true` 且
  未传 `--no-probe`），升级前按需只读探测官方信任根摘要清单；磁盘哈希一致则直接按
  官方放行；
- 确认为非官方（`custom`、`custom (unverified)` 或 `drifted`）时默认拒绝（退出码
  `1`，不创建事务、不下载后端）；交互模式须追加后端替换确认并输入完整 `yes`，
  非交互与 daemon 结构化提交必须显式携带 `--accept-custom-backend`；
- 授权替换漂移后端时，仅放行受管服务的主进程，要求执行路径与参数属于本安装，且摘要匹配旧状态锚点或本次磁盘检查结果；
- 自动保护备份要求导出前后的受管进程和磁盘程序一致，即使版本号相同也要校验摘要；
- 升级成功后目标资产来自受信任官方主线时提交为 `official`（门槛只生效一次）；来自
  自定义第三方仓库的升级提交为 `custom (unverified)`；
- 若本次将应用的第三方前端的 `frontend.json` 声明与目标后端版本不兼容，输出
  明确兼容告警；
- 同版本 `switch --version <CURRENT>` 要求核验为 `official`，`--accept-custom-backend` 仅授权升级。其他状态
  直接拒绝（提示使用 `lkit repair binary` 或 `lkit custom --allow-same-version`）。

## 停止服务后的切换

配置导出 API 由运行中的服务提供，`.lkb` 快照也依赖它。受管服务已停止时，切换默认**拒绝**：

```text
install: the managed service is not running: the managed service is stopped;
start it with `systemctl start landscape-router.service` and retry, or re-run
with --allow-no-backup to switch without a configuration snapshot
```

用户必须先启动服务再重试。显式 `--allow-no-backup` 时继续切换，但必须清楚后果：

- 不查询配置导出 API、不创建 `.lkb`，事务记录 `no_backup: true` 且无 `backup`；
- 目标版本激活失败时仍自动回滚到旧版本（停止目标进程、恢复 unit 注册与
  enabled/active 状态、恢复 `/etc/resolv.conf` 与 `current` 链接，
  切换前服务在运行时才重新启动旧版本），但**无法恢复被目标版本重新初始化过的数据**；
- 服务正在运行且没有停止时，`--allow-no-backup` 被忽略并输出警告，
  仍然创建 `.lkb`。

## 交互式升级

希望交互选择读取渠道、解析最新或指定 stable 版本并在执行前确认时，使用
[`lkit update`](update.md)。交互 switch 和 update 共用升级预览，由用户确认精确版本、具体来源、
构建身份与本次前端。仅在目标更高且选用第三方前端时临时读取该前端包检查兼容性。
无法预览时，用户可取消或明确选择本次使用仓库自带页面。确认后提交同一 switch 操作，
复用本命令的完整流水线；执行时不重新解析 latest。

## 进度、取消与恢复

通过 `lkit operation list|status|cancel` 查询或取消操作。排队时可以取消；领取后仅在
目标资产下载阶段接受取消。同版本校验和版本解析不开放执行中取消。目标资产及自定义
前端在事务目录内准备，既有目标版本目录经校验后复制复用；取消清理不得改变现场目录。
备份、停止、激活及健康检查阶段拒绝取消。daemon 不读取终端，不从前端继承环境或凭据。

服务定义被修改时，必须显式提供 `--accept-service-change`；安装归属、结构安全、
初始化锁和后端完整性检查不可绕过。服务定义与注册由已安装后端校验。

事务保存旧安装状态及服务状态，无备份切换同样保存旧状态。回滚失败保留事务与诊断
现场，阻止后续修改并由 daemon 重试。进入 `finalizing` 后中断时只补做清理与提交。
事务已提交而操作结果未保存时，只补写结果。
退出码为成功 `0`、一般失败 `1`、参数错误 `2`、已回滚 `5`、恢复失败 `6`、取消 `130`。
无 `.lkb` 的回滚恢复旧版本和服务状态，但不能恢复目标进程已经修改的数据。
