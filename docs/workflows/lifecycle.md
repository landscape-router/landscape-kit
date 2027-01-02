# 安装、切换与修复生命周期

## 部署决策与恢复边界

一次变更依次回答三个问题。

1. **本次装什么。** 版本用于排序，构建以架构和程序内容摘要识别。仓库更新预览固定已解析
   的目标、资产身份及前端选择。兼容提示依据本次将应用的页面。命令行与控制台使用相同的
   计划，daemon 在锁内核对现场与批准内容。第三方页面无法预览时，只能取消或显式选择
   本次使用仓库页面。后端修复一旦带有批准的磁盘摘要，无论当前身份如何都须核对。
   影响本次决定的变化要求重新确认。
2. **失败后如何继续使用。** 自动保护备份在停服前检查导出版本和配置内容，记录实际后端
   及可用的网卡依据。保护备份失败时遵守各操作已有的无备份授权规则。候选发布与可复用
   缓存分开管理。回滚既恢复原服务，也恢复目标版本目录的原状，允许再次升级。
   历史试跑修改过页面时，恢复旧服务优先，保留无法证明身份的候选供排查。
3. **当前正在运行什么。** 正式安装状态只在提交时更新。读操作结合未完成事务和候选状态
   展示稳定版本、试跑版本、截止时间与可执行的操作。异常的现场仍须报告。写操作继续使用
   严格的状态和锁检查。恢复按事务的操作、确认方式及恢复依据处理，旧格式在事务层解释。

安装目录、已有命令、历史备份和未完成事务保留原有入口。配置级回滚的范围见
[备份与回滚](../backup/lkb-and-rollback.md)，事务兼容规则见
[事务与中断恢复](../deployment/transactions-and-recovery.md)。

## 安装与版本切换流程

### 1. 准备

1. 验证 root、平台和架构；
2. 解析并固定 lkit 地盘与 landscape 安装根真实路径；
3. 获取 `/root/.lkit/run/install.lock` 非阻塞独占锁；
4. 读取安装状态和未完成事务；
5. 检测危险目录、旧部署、进程和 systemd unit 冲突；
6. 调用部署前检查；
7. 解析仓库和目标版本；
8. 创建 `preparing` 事务。

无法获取安装锁时立即失败，说明另一个安装过程可能正在运行。

### 2. 准备目标资产

1. 下载后端和静态压缩包；
2. 校验大小、SHA-256、架构和压缩包安全；
3. 构造完整目标版本目录；
4. 按 [`repository.md`](../repository.md) 的“下载与发布目录”规则复用可信已有目录或阻断不可信目录；
5. 在停止当前服务前完成所有网络下载。

### 3. 首次安装初始化

首次安装的共同准备阶段固定如下：

1. 创建 `preparing` 事务后，创建目录布局；
2. 获取并验证管理员凭据；
3. 创建 `data/landscape_init.toml`，权限 `0600`；
4. 记录 `systemd_before`，备份 `/etc/resolv.conf` 并写入 `resolv_conf_backup`；
5. 准备 unit；
6. 确认目标版本目录、初始化文件以及当前环境所需的其他文件均已完整落盘后，将事务从 `preparing` 更新为 `prepared`；
7. 在第一次修改 `current` 或 systemd 注册链接前，将事务更新为 `activating`；
8. 原子创建 `current`。

继续执行：

9. 注册、启用并启动服务；
10. 目标进程成功创建后、开始健康检查前，将事务更新为 `verifying`；
11. 完成 180 秒启动检查和 10 秒稳定观察；
12. 记录 `initialization.status: complete`、初始化锁状态和 `service.verified: true`；
13. 原子提交 `install-state.json`；
14. 状态文件提交成功后，将事务更新为 `committed`。

首次安装在 `activating` 或 `verifying` 阶段失败或中断时没有 `.lkb`，必须执行首次安装失败清理，不得进入配置级回滚。

使用 `--takeover-network` 时，健康检查通过后先写入 pending install state 并进入
`awaiting_network_confirmation`；此时安装尚未提交。只有运行 `lkit network
confirm`（不限制 SSH 会话来源）通过复检才能提交状态。daemon 按[确认期限](../network/takeover.md#确认窗口)和
主机启动标识执行自动回滚，手工
`lkit network rollback` 都进入同一回滚路径；回滚成功后删除整个未提交 `data/`，恢复宿主
网络，并回到可重新首次安装的状态。

### 4. Repair 阶段转换

repair 使用[daemon 操作管理](../service/daemon.md)的结构化请求与持久化结果。
操作与事务的关联先于事务创建；操作阶段独立于事务阶段。下载取消窗口在导出、备份
和任何活动资产修改前关闭。恢复不重新提交工作流，也不重新解析资产来源。

需要替换后端的 repair 按安装记录的服务管理后端使用以下阶段边界：

1. `preparing`：下载并校验原始可信后端，导出配置并创建 `.lkb`；
2. `.lkb`、修复后端和修复前二进制完整落盘；记录 `systemd_before`，完成 `/etc/resolv.conf` 备份并写入 `resolv_conf_backup`，然后更新为 `prepared`；
3. 在调用 stop 前先更新为 `stopping`，再由 `lkit` 停止服务；
4. 第一次替换后端前更新为 `activating`；
5. 启动修复后进程，并在健康检查前更新为 `verifying`；健康检查成功并提交状态后更新为 `committed`；
6. 启动失败时更新为 `rolling_back`，使用 `.lkb` 和修复前二进制恢复；恢复成功后更新为 `rolled_back`。

`lkit repair static` 不停止 Landscape，也不创建 `.lkb`：

- `preparing` 时下载并校验选定来源的静态包；结束下载取消窗口后，备份当前
  `static/`、版本目录中的 `static.zip`（或记录不存在）和安装状态；
- 备份和目标静态目录准备完成后更新为 `prepared`；
- 修改版本归档或替换静态目录前更新为 `activating`，不在备份前刷新 `static.zip`；
- 静态文件由运行中的 Landscape 热加载，替换完成后直接提交状态，不执行 `/api/docs` 探测或任何运行态检查；
- 提交前失败或中断时恢复静态目录、版本归档和旧安装状态，更新为 `rolled_back`；
  恢复失败保留失败现场和阻断依据，不能只恢复其中一项后报告完成。

### 5. 版本切换准备

1. 按 `DeployVersion` SemVer 比较当前活动版本和目标版本。目标版本更低时，在创建
   切换事务和下载目标二进制、静态资产前拒绝；目标版本相同时转入同版本安装校验，
   只有更高版本可以继续；
2. 验证当前后端状态（完整性、运行进程一致性与官方合法性，见
   [后端合法性与官方对照](../deployment/backend-legality.md)）和安装记录中后端的
   服务状态；`unverified` 默认先按需只读探测官方信任根，确认为非官方时默认阻断，
   经交互确认或 `--accept-custom-backend` 后继续；
3. 服务已停止时，默认在创建事务前拒绝。显式 `--allow-no-backup` 时记录 `no_backup: true`。
4. 记录原版本和目标目录，在独立事务目录构建候选。下载取消窗口结束后，将候选文件备齐并同步到安装盘工作区，校验目标目录。
5. 运行中的服务始终需要保护备份。导出前后核对受管进程 PID 和磁盘程序摘要，写入并校验 `.lkb`。
6. 保存服务状态、`/etc/resolv.conf` 和旧安装状态。无备份时同样保存这些信息。
7. 完成最终检查，将事务标记为 `prepared`。

需要备份时，在 `.lkb` 完整落盘并自校验前不得停止当前 Landscape。无备份例外只适用于
已经停止的受管服务，不适用于后端 repair。若服务在准备期间恢复运行，切换会在停服前
退出并要求重试，避免沿用无备份授权。

### 6. 激活

1. 将事务标记为 `stopping`；
2. 停止当前服务并确认进程退出；
3. 在 `activating` 中记录本次系统启动标识和候选尚未获准启动的事实。
4. 发布已备齐的目录，再用临时软链接和原子 rename 更新 `current`，保留可撤销的原目录。
5. 恢复注册并启用受管服务。
6. 持久化 `verifying` 后才调用启动命令。执行 180 秒启动检查和 10 秒稳定观察。

启动获准前的失败只撤销发布并恢复原服务，保留原数据。启动命令本身也可能触发数据库迁移，
放行后失败时使用保护备份恢复。旧事务和跨重启恢复的判定见[事务与中断恢复](../deployment/transactions-and-recovery.md#daemon-switch-事务)。

### 7. 成功提交

1. 普通切换写入新安装状态后持久化 `finalizing`。试跑保留正式状态等用户确认，
   确认时先持久化 `finalizing`，再写入候选状态。
2. 保留旧版本与保护备份，清理本次发布临时保存的目标缓存或同版本原目录。
3. 将事务标记为 `committed`。
4. 释放安装锁；
5. 输出版本、目录、服务状态、管理地址、备份 ID 和主机 warning。

成功状态必须最后提交。

生产安装、重初始化、迁移、切换、修复、恢复、卸载和网络确认／回滚均由 daemon 直接执行结构化操作；前端负责确认、提交与观察持久化结果。
CLI 等待进程退出不会中止已接受的操作。daemon 按持久化事务恢复中断现场；修复
及 switch 事务提交后补写操作结果，不能因前端未收到结果而重新执行。

### 8. 手工备份与恢复

`lkit backup create` 是不改变运行态的只读管理操作：取得安装锁后拒绝未完成事务，
不驱动恢复，即使 daemon 不可用也不修改现场。安装可用时读取当前 state、校验运行实例
和路径，通过配置导出 API 取得 TOML，再按 `.lkb` v1 minimal 规则流式生成并自校验最终
文件。它不创建业务事务、不停止服务、不更新 `install-state.json`。导出目标先检查；
后续外部复制失败时保留已验证的本地 `.lkb`，错误明确给出备份 ID 和路径。

`lkit restore` 使用独立的 schema v14 `restore` 事务，所有新恢复都要求网络确认：

1. 前端确认目标、备份范围和当前安装身份，daemon 重新验证目标 `.lkb`、架构和归档；
2. 默认创建当前实例的保护 `.lkb`，记录目标备份、保护备份和独立网络确认依据；
3. 保存 `previous_current`、原 state、服务事实、必要的 DNS 文件及原 data 是否存在的流程记录；
4. 在 `prepared` 后进入 `stopping`，将旧 `data/` 原子移动到安装文件系统的事务工作目录；
5. 在 `activating` 从目标备份重建版本目录、空 data、初始化配置和 Geo 缓存；
6. 进入 `verifying`，通过启动和稳定健康检查后保存 pending state，开始网络确认窗口。
   旧已提交 state 保持不变；目标 state 的 `static_archive` 身份从备份内压缩包计算，
   仓库来源记录（`config.toml`）保持不变；
7. 用户用备份中的网络重新连接并验证访问后执行 `lkit network confirm`。daemon 复核
   安装身份、后端、PID、健康、期限与主机启动标识，持久化 `finalizing` 后写入目标
   state 并提交 `committed`；旧 data 事务现场与备份保留。

开始恢复时的 `--yes` 不替代应用后的网络确认。待确认期间 daemon 重启不延长期限；
期限到达、确认前整机重启或手工回滚均恢复原现场。`finalizing` 表示确认决定已经
接受，之后 daemon 或主机重启继续提交，不能因期限到达而改为回滚。

目标激活或健康检查失败时进入 `rolling_back`，优先移回 `previous-data` 并恢复原 release
和 state。`data-recovery.json` 记录原目录存在事实、已移出和开始移回阶段，使正常中断
恢复可识别已移回的原 data；缺少 `previous-data` 时不能仅凭目标 data 存在认定恢复
完成。原生 v14 restore 在 `data/` 与 `previous-data` 之间移动目录后同步源和目标
父目录。必要时使用保护 `.lkb` 做配置级重建。
每次回滚重试撤销旧启动放行凭据；原配置恢复后写入当前主机启动标识，才允许启动
原服务。恢复成功进入 `rolled_back` 并
返回 `5`；恢复失败保留未完成阶段与依据，返回 `6` 并由 daemon 重试。
`--allow-no-backup` 只允许保护备份失败时继续，不跳过目标校验、用户确认、网络确认或
中断恢复事实。原 data 丢失且无可用保护备份时阻断恢复，不能将目标 data 误认作旧数据。

事务期间，data、工作目录和恢复进度记录由 lkit 管理，外部手工搬移、替换或清理不在
自动恢复保证范围内。恢复流程不记录设备号或 inode，也不采用文件系统 UUID 或目录
身份标记绑定原 data。

### 9. 卸载

`lkit uninstall` 是独立的 `uninstall` 事务,只处理已提交安装,不负责空目录或状态损坏
现场。它只卸载 landscape 安装根;lkit 地盘与常驻 daemon 不属于卸载范围。完整命令
规格见 [`lkit uninstall`](../commands/uninstall.md)。

1. 获取安装锁并恢复未完成事务;读取已提交 state(记录 landscape 根),不存在则参数错误;
2. 交互确认卸载计划，再确认默认删除数据或按 `--keep-data` 保留整个 `data/`。
   检测到网络接管特征时需单独确认宿主网络警告。非交互模式以 `--yes` 代替这些确认。
3. 创建 `preparing` 卸载事务并尝试创建保护 `.lkb`。失败时仅在已指定
   `--allow-no-backup` 时允许继续。
4. 记录原服务和安装状态、可用备份引用及主机恢复依据。
5. 更新为 `stopping` 后停止服务并确认进程退出,再更新为 `activating`,
   执行 `disable`、注销注册链接和 `daemon-reload`;
6. 删除 landscape 根受管内容(`releases/`、`data/`、`service/` 与 `current`);
   `--keep-data` 保留 `data/`;lkit 地盘(`config.toml`、`backups/`、`transactions/`)
   原样保留;
7. 提交 `committed`,输出卸载结果、保护备份 ID 与保留物清单。

卸载中断恢复采用前向完成:继续注销服务、删除文件并提交,不自动回滚;恢复再次失败
保留未完成阶段与现场，由 daemon 重试并阻止后续修改。卸载成功后 lkit 地盘视为无已提交安装,
再次 `lkit install` 按全新首次安装处理。

### 10. 重新初始化

`lkit reinit` 是独立的 `reinit` 事务，只接受已提交、由 systemd／OpenRC／SysVinit
管理且宿主网络服务已接管的安装。配置级重建不复制数据库字节文件，版本与 release
保持不变。完整规格见 [`lkit reinit`](../commands/reinit.md)。

1. 前端收集凭据与网络计划，展示破坏性计划并确认；确认绑定安装根、版本与状态摘要。
   拒绝时不创建事务或修改现场，密码通过独立受限输入文件交接。
2. daemon 领取请求并获取安装锁，复核安装身份、服务所有权与网络接管状态。
3. 创建并关联事务，保存原 state、服务状态、宿主网络与 DNS 恢复依据；默认创建保护
   `.lkb`。失败时只有指定 `--allow-no-backup` 才能继续，仍须保存旧数据和其余恢复依据。
4. 停止服务后将旧 `data/` 移入事务现场，创建新 data 并写入新初始化配置，按计划清理
   新选 LAN 地址；桥接的创建、成员同步与清理由 Landscape 完成。
5. 启动服务并完成健康检查，写入 pending state，进入 `awaiting_network_confirmation`。
   操作记录为 `awaiting_confirmation`，释放执行线程与安装锁；普通修改请求等待。
6. 显式网络确认复核接口、管理地址、桥成员、PID 与健康后提交；确认期限到达、主机
   重启或手工回滚时，由 daemon 恢复旧 data、原服务与宿主网络状态。

崩溃恢复不重放凭据或工作流。激活前按事务恢复准备现场；激活后恢复原数据与服务；
已提交状态的身份匹配时补齐成功回执。回滚成功返回 `5`，未恢复完成保留未完成阶段并
返回 `6`，daemon 继续重试。待确认事务不会由 daemon 代替用户确认。

### 11. 手工部署迁移

`lkit migrate` 把运行中的手工部署迁移为同版本受管安装，使用独立 `migrate` 事务。
旧 unit 识别与接管要求 systemd，目标安装根必须全新，lkit 地盘不能已有已提交安装。
完整规格见 [`lkit migrate`](../commands/migrate.md)。

1. 前端只读检查源目录、进程身份与导出版本，展示计划并确认。请求绑定源目录身份、
   PID 与启动时刻、二进制与命令行摘要、旧 unit 与版本；拒绝确认不创建事务或备份。
2. daemon 在安装锁下重新验证，先关联操作与事务，再创建完整迁移 `.lkb`，包含导出
   配置、运行二进制和现场 static 内容；备份校验通过才进入停止阶段。
3. 修改旧 unit 前保存文件身份与 enabled/active 状态，再停止、禁用和解除注册冲突。
   无受管 unit 时提示 PID，等待用户从另一会话停止源进程；超时失败，不能以确认
   代替进程退出，不自动杀死无受管 unit 的源实例。
4. 从备份重建 release、data 与初始化配置，原子创建 current，注册、启用和启动
   新受管服务，完成健康检查后写入带本次事务 ID 的 state 并提交。

前端断开只停止观察；迁移领取后不允许取消。准备中断不重新执行备份，停止或激活
中断恢复原 unit 并清理未提交目标；同事务的已提交安装状态可补齐成功回执。回滚失败
保留 `rolling_back` 供 daemon 重试；源目录始终保留，无受管 unit 的前台实例由用户
自行重新启动。成功后保留备份，输出旧部署清理提示。

### 12. lkit 自身生命周期

lkit 自身(CLI 与全局常驻 daemon)与 landscape 安装解耦,由 [`lkit self`](../commands/self.md)
管理,不创建业务事务:

- `lkit self install`:把 lkit 注册为全局常驻服务(`/usr/local/lib/lkit/lkit.service`,
  `ExecStart=/usr/local/bin/lkit daemon`,注册链接指向全局原件),启用并启动,校验
  MainPID 非零;重复执行时 restart 刷新;
- `lkit self upgrade [--version <TAG>]`:从 GitHub Release 下载对应架构二进制与
  `SHA256SUMS`,校验、`--version` 自检后原子替换 `/usr/local/bin/lkit`;与目标版本
  相同时返回 `0` 不修改;daemon 已注册且运行则 `restart`,未运行不启动,未注册仅升
  CLI 并提示;
- `lkit self remove`:停止并注销 daemon,删除全局 unit 原件;幂等可重复,不删除
  `/usr/local/bin/lkit`,不触碰 lkit 地盘元数据。

daemon 固定读取 `/root/.lkit/`,pidfile 写入 `/root/.lkit/run/lkit.pid`,周期恢复
目标从 lkit 地盘状态与事务发现 landscape 根。卸载 landscape 不停止 daemon;daemon
在无未完成事务时保持空闲。

## 首次安装失败

首次安装启动失败时：
- 停止失败服务；
- 恢复或移除本次创建的 `current`；
- 按事务中的 `systemd_before` 恢复 systemd 注册链接以及 enabled/active 状态并 reload；
- 按事务中的 `resolv_conf_backup` 恢复 `/etc/resolv.conf` 原始状态；
- 不写入成功状态；
- 保留必要的 root-only 日志和事务信息；
- 将事务标记为 `failed`。

不得留下已启用但无法启动的 Landscape 服务。
