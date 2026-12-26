# `.lkb` 备份与回滚

## `.lkb` 配置级备份

### 目的与语义

正常版本切换和需要重启的后端 repair 必须通过运行中的 Landscape 导出当前配置，并创建
`.lkb` 备份。唯一例外是 systemd 管理的服务已经停止，且用户对版本切换显式指定
`--allow-no-backup`；后端 repair 不允许该例外。服务正在运行时，该参数只产生警告，
不会跳过备份。

`.lkb` 恢复是配置级重建，不是数据库字节级回滚：

- 不复制 `landscape_db.sqlite` 字节文件；
- 恢复时创建新的空 data 目录；
- 使用导出的 `landscape_init.toml` 重新初始化同版本 Landscape：首次启动时清空并重建
  数据库，配置记录等价恢复；
- 保证核心配置一致，不保证恢复日志、指标、缓存状态或 API token。

公开的 `lkit backup` 使用同一 v1 容器和 minimal scope。手工备份将 `auto` 设为 `false`，
并可写入用户提供的单行 `remark`。switch、后端 repair、restore、reinit 和 uninstall
创建的保护快照标记 `auto: true`，固定本地化备注说明所属操作。`backup create` 取得
安装锁后从当前运行实例导出配置，服务保持运行。

每个 v1 备份的 `static.zip` 条目从当前 `current/static/` 现场打包生成（按仓库解包
规则自校验），与归档内 `static/` 解压树同源同刻；不再读取
`releases/<version>/static.zip`。目录含符号链接、设备文件等非法条目时备份失败并
指明条目。restore 从备份内压缩包现场计算 `static_archive` 身份，state 因此始终
如实描述恢复内容，不要求与任何仓库 manifest 匹配；metadata 不需要记录仓库来源：
仓库来源是安装机器的持续分发通道，独立记录在 `config.toml` 中，restore 不读取也
不修改它，不属于备份内容。恢复后的静态身份若与仓库不一致，`repair static` 可从
仓库恢复官方身份（自定义前端源激活时按激活源意图恢复）。

### `landscape_init.toml` 与数据库重建

`.lkb` 不包含 `landscape_db.sqlite` 字节文件，但包含 `landscape_init.toml`，它可以恢复
数据库：`InitConfig` 承载全部配置实体（接口、NAT、DNS 规则、DHCP、已登记设备、证书、
DDNS 任务等），这些实体就是数据库中的配置记录。恢复或回滚后首次启动时，Landscape
检测到初始化 lock 缺失，读取 `landscape_init.toml`，清空现有数据库并重建全部配置记录，
然后写入 `config.toml` 和初始化 lock。因此配置数据以"重建数据库"的方式等价恢复，
但不是字节级恢复。

该恢复受版本锁定约束：`landscape_init.toml` 的 `version` 必须与消费它的二进制
`VERSION` 完全一致，启动时严格校验，不一致直接拒绝启动，不做隐式迁移。因此一个
版本的 init 文件只能恢复同版本的数据库。`lkit restore` 从同一个 `.lkb` 恢复二进制与
init 文件，两者版本恒等，该约束必然满足，不存在跨版本组合的情况。

不随 init 文件恢复的内容：SQLite 原始字节、未包含在 `InitConfig` 中的运行态数据、
API token、日志、指标历史、Unix socket 和缓存状态。备份之后新增的数据（含数据库记录）
在恢复后丢失。

### 配置导出

需要创建备份时，必须调用本机固定接口：

```text
GET https://127.0.0.1:6443/api/v1/system/config/export
Authorization: Bearer <token>
Accept: application/json
```

允许自签名证书。导出请求与部署健康检查一致，恒为直连、不经过代理
（见[网络出口与代理语义](../network/proxy.md)）。HTTP 成功响应必须是 UTF-8 JSON，最小结构为：

```json
{
  "data": {
    "filename": "landscape_init_v0.19.2.toml",
    "version": "0.19.2",
    "content": "version = \"0.19.2\"\n\n[config.auth]\nadmin_user = \"admin\"\nadmin_pass = \"...\"\n"
  }
}
```

外层字段规则：

- HTTP 状态必须为 `200`；
- `data` 必须是非 null 对象；
- `error_id`、`message` 和 `args` 可以缺失或为 null；任何非 null `error_id` 均视为业务失败；
- 未知外层字段允许忽略。

`data` 字段规则：

- `filename`、`version`、`content` 都是必填字符串；
- `version` 必须是规范化后与当前运行版本一致的 SemVer；
- `filename` 必须等于 `landscape_init_v<version>.toml`，只用于一致性校验，不作为归档路径；
- 手工备份和自动保护备份要求 `content` 是最大 8 MiB 的非空 TOML 表。若含顶层
  `version`，该值须与导出版本一致。校验通过后按原字节写入 `landscape_init.toml`；
- 未知 data 字段允许忽略。

API token 固定存放在当前 Landscape home path：

```text
<landscape-root>/data/landscape_api_token
```

读取规则：

- 必须是 root 所有的普通文件，不跟随符号链接；
- 文件权限不得宽于 `0400`，group 和 other 不能拥有任何权限；
- 文件大小必须在 `1..=1 MiB`，按 UTF-8 读取；
- token 读取后只移除一个行尾：末尾为 `\r\n` 时移除这两个字节，否则末尾为 `\n` 时只移除该字节；不 trim 其他空白。Landscape 自身生成的文件没有行尾，该规则同时兼容通过 `echo` 或文本工具写入的文件；
- 移除允许的单个行尾后，token 必须非空且不能再包含 `\r`、`\n` 或其他 ASCII 控制字符；
- 作为 `Authorization: Bearer <token>` 仅保存在内存中，请求完成后尽快释放；
- 文件缺失、权限过宽、为空、非法 UTF-8 或认证失败时中止备份；
- token 不得写入 `.lkb`、事务、状态、安装日志或错误详情。

API 返回中的 `content` 才是备份归档内的 `landscape_init.toml`。不得复制安装时保留的原始初始化文件作为运行态备份。

当前 Landscape 导出配置包含 `config.auth.admin_user` 和 `config.auth.admin_pass`，因此 `.lkb` 包含可用于恢复的管理员凭据，属于高敏感备份。导出配置不包含每次启动生成的 `landscape_api_token`；该 token 只能临时用于调用导出 API，不得进入 `.lkb`。`.lkb`、生成过程中的临时文件和解包目录必须始终为 `root:root` 且文件权限不宽于 `0600`、目录权限不宽于 `0700`，日志不得输出导出 TOML 内容。

在需要备份的版本切换或后端 repair 中，以下任一情况必须中止操作：

- API 无法认证或连接；
- HTTP 或业务响应失败；
- 响应字段缺失或格式错误；
- API 返回版本、TOML 中版本和当前运行版本不一致；
- TOML 无法解析或验证；
- 归档所需文件无法完整读取。

### v1 minimal 内容

v1 只允许 `scope: "minimal"`，不定义或接受 `full`。

归档内容如下，网卡映射为可选条目：

```text
.
├── landscape-webserver
├── landscape_init.toml
├── lkit-interfaces.json （可选）
├── static.zip
├── static/
│   └── 当前实际静态页面
└── geo_tmp/
    ├── ip/
    └── site/
```

备份写入和解包使用相同的上限。未压缩的 tar 流（含头部和填充）最多 2 GiB，
最多 100,000 个条目，路径深度不超过 66 层，包含归档内的 `static/` 或 `geo_tmp/` 前缀。

内容来源：

- `landscape-webserver`：活动 release 的磁盘二进制。写入时对实际归档字节计算 SHA-256，与 `backend.binary_sha256` 不符则拒绝发布；
- `landscape_init.toml`：通过导出 API 获得的完整当前运行态配置；
- `lkit-interfaces.json`：可选的物理接口列表，每项包含 `name` 和 `mac`。手工备份和切换、
  修复、恢复、重初始化、卸载的保护备份从本次安装最近一次已提交的网络接管事务读取列表。Linux 上优先用备份时 sysfs 中的有效 MAC，无法读取时保留原值。该条目受归档摘要保护，
  仅用于[空机恢复](../commands/restore.md#空机首次克隆部署)时与配置和目标物理接口交叉验证；
  无接管历史的备份仍支持已有安装内的恢复；
- `static.zip`：备份时从 `current/static/` 现场打包的当前静态页面压缩包
  （含自校验），与 `static/` 树同源同刻；目录含非法条目时备份失败；
- `static/`：当前实际目录，包括用户自定义页面与自定义前端；
- `geo_tmp/`：当前 Landscape home 下的 GeoIP/GeoSite 数据缓存。

`geo_tmp` 不存在时允许备份，归档中创建空目录并报告 warning。目录存在但不能完整读取时备份失败并中止升级。

v1 不跟随归档源中的符号链接，只允许目录和普通文件。发现符号链接、设备文件、FIFO 或 socket 时失败。

明确排除：

- `landscape_db.sqlite`；
- `landscape_api_token`；
- `logs/`；
- `metric/`；
- `hostapd_tmp/`；
- Unix socket；
- 不存在的 `landscape_backup_index.json`。

### 容器格式 v1

```text
偏移 0:          32 字节二进制 Header
偏移 32:         json_len 字节 UTF-8 BackupMetadata JSON
其后:            全零填充至 1 MiB
偏移 1048576:    gzip 压缩的 tar 归档，直到 EOF
```

Header：

| 偏移 | 长度 | 字段 |
| ---: | ---: | --- |
| `0` | 4 | ASCII magic `LKB1` |
| `4` | 2 | 容器版本，`u16 LE`，v1 为 `1` |
| `6` | 4 | `json_len`，`u32 LE` |
| `10` | 6 | `reserved1`，必须全零 |
| `16` | 16 | `reserved2`，必须全零 |

规则：

- `json_len > 0`；
- `json_len <= 1048576 - 32`；
- JSON 后到 1 MiB 的填充必须全零；
- reserved 非零时 v1 读取器拒绝；
- 未知容器版本拒绝；
- 文件长度必须大于 1 MiB；
- tar 路径必须相对、规范化且不能逃逸目标目录；
- gzip/tar 解码失败或包含不允许类型时拒绝恢复。

### BackupMetadata Schema v1

```json
{
  "schema_version": 1,
  "backup_id": "20260801-163000-a1b2c3d4",
  "created_at": "2026-08-01T16:30:00Z",
  "landscape_version": "0.19.2",
  "lkit_version": "0.3.0",
  "architecture": "x86_64",
  "hostname": "router01",
  "remark": "升级前自动备份",
  "auto": true,
  "scope": "minimal",
  "contents": {
    "binary": true,
    "static": true,
    "static_archive": true,
    "init_config": true,
    "geo_cache": true
  },
  "backend": {
    "binary_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    "official_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    "drifted_at_backup": false,
    "original_anchor_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  },
  "checksum": "sha256:ab12cd34ef567890ab12cd34ef567890ab12cd34ef567890ab12cd34ef567890"
}
```

字段规则：

- `schema_version` 固定为整数 `1`；
- `backup_id` 格式为 `{YYYYMMDD-HHMMSS}-{8 位小写十六进制}`，其中时间部分固定使用 UTC，不使用主机本地时区；后缀由 UUID v7 的随机部分生成，不承担内容完整性校验；
- `created_at` 为 UTC RFC 3339，并与 `backup_id` 的 UTC 时间表示同一次创建操作；
- `landscape_version` 为规范化 `DeployVersion`（允许 prerelease，禁止 build metadata）；
- `architecture` 只允许 `x86_64`、`aarch64`、`riscv64` 或 `loongarch64`；
- `remark` 是字符串，可以为空；
- `auto` 表示是否为安装器自动创建的升级前备份；
- `scope` v1 只能为 `minimal`；
- `contents` 五个已定义布尔字段必须为 true；`static_archive` 表示归档携带备份时从
  `current/static/` 现场打包的静态压缩包，用于 restore 现场计算静态资产身份；
- `backend`（可选对象）记录备份时刻的后端身份快照：
  - `binary_sha256`：归档内 `landscape-webserver` 的 SHA-256；
  - `official_sha256`（可空）：备份时 state 中记录的主线对照身份（仅作历史审计声明，
    外部 `.lkb` 不凭此字段自动授予 `official`）；
  - `drifted_at_backup`（布尔）：备份时刻磁盘二进制是否偏离原部署锚点；
  - `original_anchor_sha256`（可空）：备份时刻 state 中的原部署锚点 SHA-256；
  缺失 `backend` 对象的历史 `.lkb` 在列表与详情中标注为 `legacy`；
- 归档中的 `static.zip` 条目必须是普通文件（目录或符号链接条目拒绝），解包校验时与
  `contents.static_archive: true` 一并确认；
- `checksum` 为 `sha256:` 加 64 位小写十六进制字符，校验偏移 1 MiB 到 EOF 的完整 tar.gz 字节；
- 未知字段允许忽略；必填字段缺失或非法时拒绝。

`checksum` 只覆盖归档体、不覆盖 metadata 自身，用于发现传输或落盘损坏，不是数字签名，
不能证明来源或官方身份可信。

手工和自动备份确认初始化文件状态，记录磁盘后端身份和已提交接管事务提供的可用网卡
依据。手工 `lkit backup create` 可记录漂移现场，并标注 `drifted_at_backup: true`。
所有受管服务的自动保护备份均要求导出前后均为同一受管进程，且其可执行文件摘要与磁盘一致。
详见[后端合法性与官方对照](../deployment/backend-legality.md#升级门槛与知情确认)。

### 创建顺序与存放

备份路径（lkit 地盘）：

```text
/root/.lkit/backups/<backup-id>.lkb
```

创建流程：

1. 在 `backups/.tmp/` 下新建 `0600` 临时文件，tar 与 gzip 边读边写（流式压缩，归档不
   整体保存在内存），同一写路径同步计算 tar.gz 的 SHA-256 与字节数；
2. 生成 `backup_id` 和 Metadata；同名目标存在时重新生成后缀，绝不覆盖已有备份；
3. 把 Header、metadata JSON、零填充与归档依次流式写入临时 `.lkb`，边写边计算整文件
   SHA-256（不复制完整备份到内存）；
4. 将临时 `.lkb` 完整重新读取并验证；
5. 设置 `root:root 0600`；
6. 原子发布到最终路径（不覆盖同名备份），清理 `backups/.tmp/` 中的中间文件。

创建过程按文件数上报进度事件（导出配置、归档 `N/M` 文件与当前文件名、落盘校验），
交互终端与控制台用它渲染进度条；进度只用于展示，不影响格式与退出码。

同名备份不得覆盖。自动备份和手工备份使用相同格式。v1 永久保留。

需要保护备份的操作在 `.lkb` 完整落盘并自校验后才能停止 Landscape。
`backup verify` 额外检查归档配置的 UTF-8、TOML 内容和声明版本，最多读取 16 MiB
配置以兼容历史导出。v1 的容器校验与事务恢复仍使用原格式。

事务文件只记录 `.lkb` 相对路径、backup ID 和整个 `.lkb` 文件 SHA-256，不重复复制备份内容。

## 手工 restore

事务 JSON、previous-state、可移植 `.lkb` 和解包验证现场保存在 lkit 地盘。需要原子移动
的活动目录保存在安装根的 `releases/.lkit-transactions/<transaction-id>/`，权限为
`0700`：restore/reinit 使用 `previous-data`，升级及后端修复回滚使用 `failed-data`，
release 替换使用 `replaced-release`。静态修复先把已校验资产复制到这个文件系统内，
完成准备后才以 rename 替换活动静态目录。安装根与 lkit 地盘可以处于不同文件系统，
活动目录移动不使用复制后删除的降级路径。激活和回滚 `current` 都在安装根创建独占的
临时链接，原子替换后同步安装根目录；失败时仅清理本次创建的临时链接。

restore 在地盘事务目录的 `data-recovery.json` 保存原 data 存在事实及移动进度；
原生 v14 restore 在 `data/` 与 `previous-data` 之间移动目录后同步源和目标父目录。
回滚优先恢复 `previous-data`，已移回的
原 data 按流程进度继续使用，不能仅凭目标 data 存在认定恢复完成。data、工作目录及
进度记录在事务期间由 lkit 管理，外部手工搬移、替换或清理不在自动恢复保证范围内。
恢复不以设备号、inode、文件系统 UUID 或目录身份标记绑定原 data，具体进度和兼容
规则见[restore 事务](../deployment/transactions-and-recovery.md#原生-restore-事务schema-v14)。

事务的 `install_workspace` 在修改活动现场前持久化，只接受绑定事务 ID 的上述相对路径，
拒绝越界、其他安装根和工作目录软链接。字段缺失的事务按地盘事务目录布局恢复，不猜测
或迁移其数据位置；此类事务遇到跨文件系统恢复失败时保留现场并报告错误。未激活的
工作目录随准备取消清理，已激活目录保留用于恢复和诊断，卸载随受管 releases 清理。

`lkit restore` 只接受已有且 state/current 一致的安装，目标可以是同版本、较低版本或较高
版本，不经过仓库下载。命令先完整验证目标备份与架构，交互模式确认当前版本、目标版本、
backup ID 以及 minimal scope 不包含 SQLite 数据文件（数据库在恢复后按 init 配置重建）；
确认先于事务创建完成：拒绝或非交互模式
缺少 `--yes` 时不创建事务、不写任何文件（`--file` 不产生暂存拷贝），返回 `1`/`2`。
`--backup <ID>` 只接受 `YYYYMMDD-HHMMSS-<8位小写hex>` 格式，其他取值视为参数错误。
归档内容校验在确认与保护备份之后、停止服务之前完成。

默认情况下，停止服务前先创建当前实例的保护 `.lkb`。保护备份失败时保持现场不变；
`--allow-no-backup` 才允许在当前实例无法导出配置时继续。该选项只跳过可移植保护备份，
不跳过目标备份验证和确认。

restore 事务在停止服务前先于事务临时目录完成安全解包与完整内容校验（`landscape-webserver`、
`landscape_init.toml`、`static.zip` 为普通文件，`static/`、`geo_tmp/` 为目录；解包目录
与文件分别保持 `0700`/`0600`，不使用可预测路径），停止服务后将旧 `data/` 原子移动到
事务目录，再从已解包内容创建空 data、导出的初始化配置和 Geo 缓存，并重建目标版本
release。目标启动并通过完整健康检查后等待网络确认，确认后才提交。

恢复成功后旧 data 事务现场保留用于中断恢复和人工诊断。它不是 portable 数据库备份：
数据库以初始化方式重建（见 [landscape_init.toml 与数据库重建](#landscape_inittoml-与数据库重建)，
受版本锁定约束），不提供字节级恢复；`.lkb` 不包含 SQLite 数据文件、API token、日志
和指标。

失败语义：目标激活或健康检查失败但恢复前状态自动恢复成功时返回 `5`，自动恢复失败
时返回 `6`；激活失败触发内联自动回滚，原生 restore 的回滚失败保留 `rolling_back`，
由 daemon 继续恢复并阻止后续修改。
自动回滚固定按"停止 → 注册恢复 → 恢复 current/data → 启动并健康检查"顺序执行；
同版本 restore 回滚时会把被替换的原 release 从事务目录移回，保证 release 内容与
回滚前一致。恢复阶段由 daemon 按持久化操作与事务 phase 恢复规则执行，不能猜测
缺失的 state、`current` 或 service manager。恢复提交的 state 中：
`active_version` 取经过运行程序核对的备份版本，`webserver` 和 `static_archive`
按备份内文件校验，前端目录摘要和页面元数据从正式发布的 `static/` 读取。`config.toml` 中的仓库
来源记录不修改、不猜测。

## 无备份切换的失败恢复

systemd 服务已经停止且用户显式指定 `--allow-no-backup` 时，事务记录 `no_backup: true`
且不记录 `backup`。目标版本激活失败后，`lkit` 仍停止目标进程并恢复旧 `current`、unit
注册、enabled/active 状态和 `/etc/resolv.conf`；切换前服务本来就是停止状态，因此恢复后
不启动旧版本。该路径不创建空 data、不执行配置级重建，也不能恢复目标版本可能已经修改
的数据。具体命令约束见 [`lkit switch`](../commands/switch.md)，事务恢复规则见
[事务与中断恢复](../deployment/transactions-and-recovery.md)。

## `.lkb` 回滚流程

切换或修复二进制时，候选尚未获准启动就发生故障，直接恢复旧程序、服务及主机设置，
不解压备份，不移动或重建 `data`。若已放行启动，进程即使启动失败也可能写过数据库。
此时有保护备份的受管服务按以下流程恢复。

1. 将事务标记为 `rolling_back`，校验事务目录（非符号链接、位于地盘内且归属当前用户）、`releases` 目录解析结果严格位于规范安装根内（支持根内符号链接，拒绝逃逸根外）以及回滚前 `previous-state` 快照（规范安装根、活动版本与服务后端均与事务一致），受恢复屏障保护的 restore 回滚同时撤销上次尝试可能遗留的 `restored-boot-id`；
2. 停止失败版本；
3. 保留失败日志和现场；
4. 校验事务引用的 `.lkb` 为地盘内的普通文件，验证整文件 SHA-256、`backup_id`、`landscape_version` 与架构均与事务和回滚前状态一致，并在非符号链接的事务临时目录安全解包 `.lkb`（校验归档路径、条目类型和 `static.zip` 条目存在且为普通文件）；校验失败时拒绝修改活动 `data/`、`releases/` 和 `current`；
5. 将失败后的 `data/` 原子移动到安装根 `releases/.lkit-transactions/<transaction-id>/failed-data/`；
6. 创建新的空 `data/`；
7. 恢复 `releases/<from_version>`：先协调未完成的 `release-rebuild.json` 替换标记；daemon 托管操作在原 release 目录及其真实 `static/`、`static/index.html` 与非空 `static.zip` 完好时保留原静态资源并使用独占临时文件（`0755`）原子替换 `landscape-webserver`；原 release 或静态文件缺失、为空或为符号链接以及兼容路径则在 `releases/` 同级临时目录完整暂存并同步备份内二进制、`static/`、非空 `static.zip` 与暂存哨兵，持久化 `release-rebuild.json` 后通过 Linux `renameat2(RENAME_EXCHANGE)`（或不支持时的事务绑定可恢复降级协议）原子发布，在 `releases/` 目录同步成功后将首次被替换的旧目录移至安装根 `releases/.lkit-transactions/<transaction-id>/replaced-release/`（重试时保留既有现场并清理被替换目录，中断后同版本 restore 回滚也可依据标记完整找回原 release）；
8. 将备份内 `geo_tmp/` 恢复到新 `data/geo_tmp/`；
9. 将 API 导出的配置以独占临时文件原子写为新 `data/landscape_init.toml`，权限 `0600`；
10. 确保新 data 中不存在数据库、`landscape.toml` 和 `landscape_init.lock`；
11. 原子恢复 `current -> releases/<from_version>`；
12. 恢复 `/etc/resolv.conf` 与服务注册、启用状态：事务前服务处于活跃状态时在注册恢复成功后写入启动放行凭据并使用备份内同版本、同架构二进制启动，Landscape 从导出配置重建数据库和持久配置后执行完整健康检查；事务前服务已停止时保持停止，不签发启动放行凭据、不执行运行态健康检查；
13. 按落盘的 `static.zip` 现场重新计算 SHA-256 和字节大小并重新提交旧版本安装状态（兼容路径同时按恢复后的 `landscape-webserver` 重算二进制摘要，daemon 托管路径保留回滚前快照中的二进制基线以保持漂移检测能力；使提交状态与磁盘 `static.zip` 字节一致、兼容后续版本复用校验；事务前服务已停止时因 `data/` 仅含未消费的 `landscape_init.toml`，初始化状态记录为 `pending`、`lock_present = false` 且 `service.verified = false`，以便后续命令和下次启动正常推进）；
14. 将事务标记为 `rolled_back`。

事务前服务活跃时，只有旧版本重新初始化并通过健康检查才能报告自动回滚成功；事务前服务停止时，恢复注册与停止状态后完成回滚。

回滚不会恢复：

- 原 SQLite 文件和非导出数据库状态（数据库以备份内 init 配置重建，版本锁定）；
- API token；
- 日志；
- 指标历史；
- Unix socket；
- 未包含在 `InitConfig` 和 `geo_tmp` 中的运行态数据。

回滚失败时：

- 兼容事务标记 `failed`（不继续自动重试），daemon 托管事务保留 `rolling_back` 以阻止后续修改并允许恢复继续执行；
- 保留 `.lkb`、失败 data、目标版本和旧版本；
- 返回退出码 `6`；
- 输出人工恢复所需路径和阶段。

版本切换或后端 repair 失败但自动回滚成功时返回退出码 `5`，因为用户请求的目标状态未成功激活。
