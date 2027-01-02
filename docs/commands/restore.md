# `lkit restore`

`restore` 支持两种模式：在已有有效安装内恢复指定 `.lkb`（不限版本方向，允许同版本、
降级或升级），或在无已提交安装的空机／卸载后主机上从外部 `.lkb` 或保留的托管备份 ID
执行首次克隆部署。两种模式均不下载仓库资产，目标版本由备份 metadata 决定。

```text
# 已有安装恢复
lkit restore (--backup <ID> | --file <PATH>)
             [--allow-no-backup] [--yes]

# 空机或卸载后首次克隆部署（无已提交安装状态时）
lkit restore (--backup <ID> | --file <PATH>) [--install-dir <PATH>]
             [--accept-network-config] [--yes]
```

`--non-interactive` 和 `--lang` 是全局参数。交互模式必须确认当前版本、目标版本、备份 ID
和 minimal scope 的数据损失。非交互模式用 `--yes` 确认恢复计划与数据损失。
缺少 `--yes` 时，CLI 在解析 `--file` 路径、读取或校验备份、联系 daemon 之前返回参数错误 `2`。
即使副本损坏或按托管 ID 恢复时 daemon 离线，也优先提示缺少确认。空机提示同时列出
`--yes` 和 `--accept-network-config`。

`.lkb` 包含网络配置，所有恢复均有独立的网络确认窗口。`--yes` 只确认开始恢复，
不代替应用配置后的连通性确认。本机健康检查通过后，操作进入 `awaiting_confirmation`，
CLI 返回 `0` 表示正在等待确认；用备份中的管理地址重新连接并检查业务后执行
`lkit network confirm`，或在控制台确认。`lkit network rollback` 主动恢复原现场。
[确认窗口](../network/takeover.md#确认窗口)默认 600 秒。超时或确认前整机重启由 daemon 自动回滚，仅重启 daemon 不延长期限。

已有安装的根从 `install-state.json` 发现，命令不接收 `--install-dir` 和 `--accept-network-config`；`--backup <ID>`
由 daemon 按 ID 打开托管备份并执行恢复预检，CLI 和控制台使用同一份预检结果。
daemon 不可用时，客户端无法按 ID 预检。`--file <PATH>` 只接受托管目录之外的独立副本。
两种恢复模式都要求 `--file` 按[外部备份路径规则](backup.md)写明文件名。
例如，`--file copy.lkb/` 返回参数错误 `2`，即使 `copy.lkb` 是有效备份也不会提交恢复任务。

CLI 与 TUI 负责确认，daemon 直接执行持久化 restore 操作，不启动子命令进程。
前端提交安装根、当前版本、完整安装状态摘要、备份位置及已验证字节的 SHA-256；
daemon 持锁后复核安装根路径、活动版本、安装状态摘要和备份摘要；这些已确认的值
变化时拒绝执行，要求重新确认。该检查不检测安装目录被原样复制或替换。
目标备份读取并验证后以同一份字节执行，不再次读取原路径来选择内容。
控制台完整校验产生的确认上下文包含同一份安装状态和备份摘要，并直接传给提交入口；
选择项与校验结果不一致时要求重新校验。单独传 `--console-confirmed` 不构成确认，
缺少内存上下文时返回参数错误，不能重新读取现场来替代用户已确认的内容。

用户拒绝交互确认时返回 `1`，空机校验使用的私有临时目录随校验结束删除。
交互确认被拒绝或非交互模式缺少 `--yes` 时，CLI 不提交操作、不创建事务或保护备份，
服务与安装现场保持不变。`--backup <ID>` 只接受
备份 ID 格式 `YYYYMMDD-HHMMSS-<8位小写hex>`，其他取值视为参数错误（`2`）。

## 空机首次克隆部署

当 lkit 地盘不存在已提交 `install-state.json` 且提供 `--backup <ID>` 或 `--file <PATH>` 时，`restore`
在内部创建**以备份为输入的首次安装事务**（绝不伪造旧 state 复用已有安装的 Restore
事务），复用首次安装的前置主机检查、前镜像记录与多 init 后端（systemd、OpenRC、
SysVinit）注册能力：

- 使用 `--backup <ID>` 时，CLI 与控制台通过 daemon 的 `/v1/local/backups/{id}/review` 按 ID 校验备份并提取部署计划，客户端不直接打开托管目录中的 `.lkb`；使用 `--file <PATH>` 时只接受托管目录之外的独立副本；
- 输入文件上限 512 MiB，页面从已校验的 `static.zip` 解压并部署，忽略并列的 `static/` 副本；
- 要求目标安装根无残留 `current`/`data`/冲突服务（例如卸载时带 `--keep-data` 保留了 `data/` 的目录不能直接复用，须清理或改用新的 `--install-dir`），且支持该能力的运行中 daemon 已就绪
  （无 daemon 时给出明确 `lkit self install` 引导）；
- 交互与 `--yes` 确认必须明确告知该操作将导入 `.lkb` 内的原机 `landscape_init.toml`
  （含原机管理员账号密码、接口绑定与路由/NAT/DNS 配置）；
- 展示备份绑定的物理接口名称和 MAC。网络角色、管理地址与 DHCP 等业务配置由备份中的 Landscape 版本解释，用户应预先确认原管理入口和本地救援方式；
- 接管前保存目标机的宿主网络现场。`--accept-network-config` 授权应用备份。启动后仍需通过恢复的网络连接设备并执行 `lkit network confirm`。超时、确认前重启或手动回滚均触发宿主服务和安装现场恢复。

空机非交互部署必须同时传入 `--yes` 和 `--accept-network-config`，拒绝 `--allow-no-backup`。
`--yes` 授权以 root 身份执行来自可信备份的程序。管理员凭据保留在原始配置内，
`bootstrap-v2.pid` 对应的 daemon 请求仅携带路径、版本、整文件摘要和已核对的物理接口身份。
若 daemon 仍是旧版，先执行 `lkit self install`。升级前已排队但尚未执行的旧版空机请求会在接管前停止，
需重新运行 `lkit restore` 并确认。已进入网络确认阶段的事务沿用其记录的计划。
CLI 与 daemon 分别从受限普通文件读取并验证备份，daemon 持锁后核对用户确认的摘要，
核对 ELF 架构及二进制摘要，按原样恢复静态目录、压缩包、初始配置和 Geo 缓存。
外部备份的后端身份为 `unverified`，前端来源为 `backup`。启动健康检查与导出版本校验成功后，
待确认状态保存在安装事务中，连通性确认通过才提交正式状态。

空机部署保留 TOML 语法和版本检查，按原字节安装 `landscape_init.toml`。
`lkit-interfaces.json` 记录物理接口。对 `ifaces` 中标为 `no_need_to_create` 的接口，
可用内嵌 MAC 补充旧备份的身份信息；同时存在的 MAC 必须一致。物理接口列表不能为空。
接口名和单播 MAC 必须唯一，且与目标机匹配。缺少证据或身份不符会在接管前拒绝部署。
lkit 不推算 WAN 类型、LAN 角色、DHCP 绑定或管理地址，不因配置缺少 `iface_name` 拒绝部署。
配置能否启动由 Landscape 和健康检查验证。服务健康不代表目标网络可达，确认前须自行验证。
见[接管确认与回滚](../network/takeover.md#确认与回滚)。

不满足空机克隆条件时，可在合适的已有安装中按普通恢复流程处理备份。

备份标注 `drifted_at_backup` 时，恢复确认明确警告将以 root 身份运行漂移程序。
非交互 `--yes` 同时确认此项风险。解包阶段在停止服务前核对实际二进制与
`backend.binary_sha256`，历史无此字段的备份按现场重算；历史官方声明不作为授信依据。

## 恢复前检查

已有安装路径要求存在有效 `install-state.json`。daemon 在创建恢复事务前检查服务注册归属、服务定义和恢复启动检查。systemd、OpenRC
与 SysVinit 的 Landscape 服务均须在启动前执行 `lkit network startup-check`，防止
主机重启后运行尚未确认的配置。服务定义缺少此检查时，恢复拒绝执行并提示先运行
[`lkit repair service`](repair.md#服务定义修复)，修复成功后重新确认恢复计划；
`--yes` 与 `--allow-no-backup` 均不能跳过这项检查。拒绝时不创建恢复事务、保护备份，
也不停止服务或修改安装现场。

在停止服务前完成：

1. 分块读取目标 `.lkb`，校验文件头、元数据、归档校验和及配置，计算整文件 SHA-256；
2. 检查归档中 `landscape-webserver` 的 ELF 头、程序段和入口地址，核对实际架构与备份声明、
   主机和现有安装一致；
3. 交互确认恢复计划与 minimal scope 数据损失（非交互模式以 `--yes` 代替）；
4. daemon 从预检时打开的文件复制目标备份到事务目录，核对长度和整文件摘要。
   默认创建当前实例的保护 `.lkb`，并将其记录在 restore 事务中；
5. 在事务临时目录安全解包归档并完成完整内容校验：`landscape-webserver`、
   `landscape_init.toml` 与 `static.zip` 必须为普通文件，`static/` 与 `geo_tmp/` 必须为
   目录，解包目录与文件分别保持 `0700`/`0600`。解包时重新计算整文件摘要，
   与确认时的摘要不一致则终止恢复。

目标备份损坏、架构不匹配、归档缺少必要内容或保护备份创建失败时，保持当前服务和现场
不变。保护备份带固定备注（`restore 前自动保护备份`，auto 标记为 true）。
`--allow-no-backup` 只允许在保护备份无法创建时继续，明确表示不产生可移植的当前
配置快照；它不跳过目标备份校验或用户确认。

因保护备份失败而中止时，daemon 先将事务记为 `failed`，再删除本次事务的
`target-backup.lkb` 副本。原备份、事务记录和日志保留，可用原 ID 或原文件重试。
如果无法写入终态，daemon 保留副本。若副本被替换或删除失败，操作回执会同时报告
保护备份失败的原因和清理错误。

解包在停止服务前完成，解包结果供激活阶段直接使用；解包过程不修改运行态，
内容写入当前事务的受限目录。

控制台观察持久化操作状态，全屏操作页显示步骤进度条：准备（`1/4`）、停止服务
（`2/4`）、激活（`3/4`）、初始化与健康检查（`4/4`）。
restore 不下载仓库资产，进度条表示阶段进度而非字节进度。

## 激活与提交

restore 使用全局安装事务锁，由 daemon 执行。systemd、OpenRC 和 SysVinit 均由安装记录对应的服务后端管理：

1. 记录恢复前的 `current`、state、unit、enabled/active、resolv.conf 和原 data 是否存在；
2. 将当前 `data/` 原子移动到安装文件系统上的事务工作目录，记录移动进度，作为中断恢复现场；
3. 从 `.lkb` 重建目标版本 release、空 `data/`、`landscape_init.toml` 和 `geo_tmp`；
4. 原子切换 `current`，注册并启动目标 unit；
5. 完成初始化和完整健康检查后保存待提交 state，开始网络确认窗口；确认后提交目标 state。

恢复前校验归档内容。配置可省略顶层 `version`，声明时必须与备份版本一致。
本机健康检查通过后，daemon 核对活动链接、磁盘程序、运行进程和配置导出 API 返回的版本，
全部一致才进入确认窗口，时长与网络接管一致。旧 state、data 和 release 恢复依据一直保留。
已有安装恢复不重新接管宿主网络，也不按旧接管计划核对 `br_lan` 成员。
请从恢复后的网络验证访问，并在截止前留出请求排队时间。已有安装的恢复以 daemon 持有安装锁
并开始确认核验的时间为准。仅排队的请求仍可能过期。按时开始的核验会完整检查本机健康、
运行进程、活动链接和启动标识，即使稳定性观察结束时已过截止时间，核验通过仍会提交。
只有确认决定持久化后，daemon 或主机中断才会续做提交。此前核验失败或中断时仍按原期限
和启动标识决定是否回滚，恢复原 data、release、服务状态及 DNS 文件。
该能力需要支持 `restore-v2` 的 daemon，旧 daemon 在提交前被拒绝并提示升级。

恢复期间，`data/`、事务工作目录和恢复进度记录由 lkit 管理。手工搬移、替换或清理
这些内容不属于自动恢复保证范围。恢复判断依据受控路径、真实目录和流程进度，不以
设备号、inode、文件系统 UUID 或目录身份标记绑定原 data。

恢复成功后，事务目录中的旧 data 现场保留用于诊断和中断恢复。`.lkb` 不包含 SQLite
数据文件，但包含 `landscape_init.toml`：恢复后首次启动时 Landscape 会清空并重建
数据库。init 文件须由同版本程序消费，详见 [`.lkb` 备份与回滚](../backup/lkb-and-rollback.md#landscape_inittoml-与数据库重建)。
API token、日志和指标不包含，备份之后新增的数据会丢失。

## 失败与恢复

- 激活或健康检查失败，自动恢复成功：事务为 `rolled_back`，返回 `5`。
- 自动恢复失败：保留未完成事务和恢复依据，操作为 `recovering`，观察者返回 `6`；daemon 重试恢复并阻止后续修改。
- 准备阶段失败时不改变运行状态；停止阶段失败先恢复原服务状态。
- 参数错误返回 `2`，用户拒绝或普通失败返回 `1`。
- Ctrl+C 只退出观察，返回 `130`，不取消 daemon 操作。显式取消只接受尚未领取的排队操作；restore 没有下载阶段。
- daemon 重启按关联事务恢复；已提交事务补写成功结果，不重复创建保护备份或再次恢复目标。

受管后端自动回滚的顺序固定为：停止目标服务 → 恢复 unit 注册与 enabled 状态 →
（同版本 restore 时把被替换的原 release 从事务目录移回）→ 恢复 `current` 与 `data/` →
仅在恢复前服务活跃时启动并做完整健康检查 → 重新提交恢复前 state。同版本 restore 回滚
后，release 内容与回滚前完全一致（不是备份内二进制/静态资源的重建版本）。

OpenRC／SysVinit 恢复注册时同时恢复并复查原 enabled 布尔值，原本禁用的服务保持
禁用。此步骤不启动 Landscape；启动仍在原 `current` 和 data 恢复后按原 active
状态执行。启用快照的后端边界见[服务管理器契约](../service/manager.md#trait-契约)。

回滚优先移回事务工作目录中的 `previous-data`。该目录已被正常恢复流程移回时，
持久化进度允许重试继续使用原 `data/`，避免再次删除；目标 `data/` 的存在本身不能
证明原数据已经恢复。无法使用原 data 而改用保护 `.lkb` 时，只能重建备份包含的配置，
不保证保留数据库原文件、API token、日志或指标。原生 v14 事务在 `data/` 与
`previous-data` 之间移动目录后同步源和目标父目录；具体进度和兼容恢复规则见
[restore 事务](../deployment/transactions-and-recovery.md#原生-restore-事务schema-v14)。

恢复不得伪造成功，也不得在没有必要事实时猜测 service manager 或 `current`。
恢复提交的 state 中：`active_version` 取备份 metadata（符合 `DeployVersion`）；
`webserver` 身份从解包二进制现场计算并与 `backend.binary_sha256` 交叉校验，
`official_verification` 对历史无 `backend` 对象的 `.lkb` 及外部 `.lkb` 一律记录为
`unverified`（外部备份 metadata 中的官方声明不自动授予 `official`，详见
[后端合法性与官方对照](../deployment/backend-legality.md#与-lkb-备份及历史状态的兼容规则)）；
`static_archive` 身份从备份内 `static.zip` 现场计算，`frontend` 记录为
`origin = "backup"`。恢复后如需回到官方或配置前端，运行 `repair static` 或
`repair binary`。restore 不下载仓库资产，不读取也不改写 `config.toml`。
