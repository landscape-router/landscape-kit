# 配置文件（`config.toml`）

## 职责

`/root/.lkit/config.toml` 是 lkit 地盘顶层的**用户维护**配置文件，独立于
`state/install-state.json`。它保存安装机器的持续分发通道偏好，不属于安装记录：
`state/install-state.json` 不包含任何仓库信息。

以下操作会写入 `config.toml`。

- 交互控制台按 `L` 切换语言会写回 `[ui] language`（见[语言预设](#语言预设)）。
- 控制台「下载代理」面板保存 `[proxy]` 段。
- 控制台「版本来源」面板保存默认仓库 `[repository]` 和自动核验策略 `[verification]`。
- `lkit self install --flare-psk-file` 配置私有发现。Linux daemon 首次启动时会记录发现模式。
- `lkit flare setup` 显式写回 `[flare]` 段。
- [前端管理](../commands/frontend.md)中的登记、选择和删除修改 `[frontend]`。立即应用远程或官方页面成功时，部署事务也会更新该段。

在「版本来源」面板按 S 保存或编辑 `config.toml` 可改变后续操作的默认来源。
安装、更新或修复时临时选择仓库只影响本次操作，成功、失败、回滚或中断恢复都不会改写默认来源。
配置文件不存在时默认使用官方 GitHub 仓库。

`config.toml` 允许存在于 lkit 地盘顶层（`lkit` 对顶层目录执行白名单检查，
`releases/`、`state/` 等受管目录之外的未知文件都会阻断命令）。没有该文件时首次安装
正常进行。config.toml 不属于任何 landscape 安装根：卸载 landscape 不删除它。

## Schema v1

建议权限 `0600`（`lkit` 写回时强制，见 [flare 恢复通道](#flare-恢复通道)；用户手工
编辑时自行设置）。解析时未知字段和未知 section 允许并忽略。

```toml
schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[ui]
language = "zh"
```

HTTP 仓库来源示例：

```toml
schema_version = 1

[repository]
kind = "http"
location = "https://repo.example.com/landscape/"
```

字段规则：

- `schema_version` 固定为整数 `1`；
- `repository.kind` 只允许 `github` 或 `http`；
- `repository.location` 是仓库位置：GitHub 为 `owner/repo`，HTTP 为 protocol v1 base URL
  （读取时按与 CLI 相同的规则校验并规范化，例如补全尾部 `/`）；
- `repository.location` 使用 HTTP 仓库时须为 HTTPS 地址，回环地址允许 HTTP。禁止携带凭据、查询参数和片段。
- `ui.language` 可选，只允许 `en` 或 `zh`；缺失、值不受支持（如 `fr`）或类型错误时
  忽略，语言解析回落到系统 locale（见[语言预设](#语言预设)）。
- 未知字段和未知 section 允许并忽略，供未来配置扩展。

Linux 上控制台通过 [daemon 配置接口](../service/socks/config.md)保存语言、下载代理、版本来源、自动核验策略、前端源和 Flare 设置。
尚未部署 daemon 时可以直接在本机配置。已部署的 daemon 不可达时，保存会提示失败，
避免绕过服务修改文件。两条路径写入时都在 `config.lock` 保护下读取并修改配置。

控制 socket 缺失或拒绝连接时，无参数的 `lkit flare setup` 以及 `lkit frontend status`、`list`、按来源 ID 执行的 `inspect` 可以读取本机保存的配置，并标明配置来源。
Flare 仅显示已有指纹和脱敏设置，无法查询实时监听状态。服务返回错误、权限不足或响应损坏时，命令保留错误。

## 下载代理（`[proxy]`）

```toml
[proxy]
mode = "manual"
http = "http://127.0.0.1:7890"
https = "http://127.0.0.1:7890"
no_proxy = ["repo.example.org", "10.0.0.0/8"]
```

`mode` 可选 `manual`、`environment` 或 `direct`。可用 `all` 为两种协议设置通用地址。
省略整个配置段时遵循进程环境。手动模式下 CLI 和常驻服务读取相同的配置，未覆盖的协议
直连。含认证信息的地址以明文保存在配置文件中，请保持权限为 `0600`。切换模式保留手动
字段，如需移除地址请在手动模式下清空相应字段后保存。详见[代理规则](../network/proxy.md)。

## 来源解析优先级

所有命令的仓库来源统一按以下顺序解析：

1. **显式 CLI**：`--repository`（裸参数 = 默认 HTTP 镜像；`github` = 官方 GitHub 仓库；
   URL = 自定义 protocol v1 HTTP 仓库）。显式参数绕过 `[repository]` 来源解析。外部下载仍需读取代理设置，
   因此文件必须是有效 TOML；
2. **配置**：`config.toml` 存在且有效时使用其中记录的来源；
3. **默认**：文件缺失时使用官方 GitHub provider（`ThisSeanZhang/landscape`）。

仓库来源只在命令**实际需要仓库**时才读取：

- 需要读取：首次安装（配置驱动来源）、`install`/`switch`/`update`（解析版本）、
  `repair`（解析来源）；
- 不读取：普通 `reconcile` 同版本检查、`check`、`restore`、`backup`、
  `network` 子命令、`install --force`，以及不通过安装适用性
  检查就报错的命令（例如空目录上运行 `switch`/`reconcile` 或已有安装上再次
  `install`）。这些命令不受损坏配置影响。

文件**存在但损坏**（TOML 解析失败、`repository` section 或 `schema_version` 字段
缺失、字段类型错误、`schema_version` 不支持、`kind` 非法、HTTP URL 不安全或 GitHub
名称非法）或**不可读**（例如权限不足）时，读取它的命令报配置错误并阻断，提示修复
或删除 `config.toml` 以回落官方 GitHub 默认；损坏很可能来自用户编辑错误，静默回落
会让用户误以为配置仍然生效。

## 自定义前端（`[frontend]`）

`[frontend]` 段登记多个前端源并选择激活项。配置了自定义前端时，`install`/`update`/
`switch` 构建版本目录后会按激活源解析前端包并整体替换 `static/`（`static.zip` 基线
文件保持不变）；`repair static` 按激活源意图恢复；`lkit frontend use` 一步应用并条件
写回本段。不配置该段或激活 `official` 等价官方前端。完整包格式与发布协议见
[前端开发规范](../frontend/developer.md)与 [`lkit frontend`](../commands/frontend.md)。

```toml
[frontend]
active = "vista"       # 激活源 id；缺省或 "official" = 官方前端

[[frontend.sources]]
id = "vista"
name = "Landscape Vista"
kind = "github"        # "github" | "http"
location = "Cloud370/landscape-vista"
prerelease = true      # 可选，允许选择最新非 draft 预发布（与 tag 互斥）
# tag = "v0.1.0-alpha.1"    # 可选，锁定特定 release tag
# asset = "static.zip"      # 可选，显式指定 release 中的 zip 资产名
# pin_sha256 = "<64-hex>"   # 可选，锁定允许的资产 SHA-256

[[frontend.sources]]
id = "community"
name = "社区前端"
kind = "http"
location = "https://frontend.example.com/ui/"
```

字段规则（严格校验，与 `[repository]` 同级）：

- `frontend.active` 可选；值只允许 `official` 或已登记 source 的 `id`，指向不存在
  的 id 时**阻断报错**并列出合法 id；
- `frontend.sources` 可选数组；`id` 必填、唯一且禁止使用保留字 `official`，`kind`
  只允许 `github` 或 `http`，`location` 按规则校验并规范化（GitHub 为 `owner/repo`，
  HTTP 为 protocol v1 base URL）；
- `frontend.sources.tag` 可选，与 `prerelease = true` 互斥；
- `frontend.sources.asset` 可选，显式指定 GitHub Release 资产文件名；
- `frontend.sources.pin_sha256` 可选，64 位小写十六进制 SHA-256；
- `frontend.sources.name` 可选，仅展示；
- 段缺失、缺失 source 或 `active` 缺省时等价官方前端；
- 未知字段和未知 section 允许并忽略。

需要解析前端源的命令（`install`/`update`/`switch`）在段损坏时阻断并提示修复或删除该段
以回落官方；不需要前端源的命令不受影响。`repair static` 宽容解析前端源，配置损坏或
缺失时按官方修复处理，保证显式 `--repository` 在配置损坏时仍能绕过配置工作。

## 官方对照探测（`[verification]`）

`[verification]` 控制非官方或未核验后端在联网操作时的按需官方对照探测（详见
[后端合法性与官方对照](backend-legality.md#按需官方对照探测与开关)）：

```toml
[verification]
auto_probe = true      # 缺省为 true；设为 false 完全关闭自动官方对照探测
```

- 探测策略独立于仓库和前端字段解析。配置文件无法读取或 TOML 语法、探测策略无效时禁用自动探测。
- `auto_probe` 缺省为 `true`：在 `update`/`switch`/TUI 检查更新以及 `custom`/`migrate`
  提交前按需只读拉取官方信任根摘要清单（几百字节，不下载后端二进制，不自动替换文件）；
- 设为 `false` 后，关闭额外的官方对照探测。按所选仓库下载仍可能访问 GitHub。`unverified` 状态一律按非官方处理，
  由用户显式通过 `lkit repair binary` 或 `--accept-custom-backend` 处理；
- 单次命令可通过 `--no-probe` 临时关闭，不修改 `config.toml`；
- 后台 daemon 周期循环与纯本地命令（`status`、`backup`、`restore`、`uninstall`、`reinit`）
  始终不主动发起外网探测。

## 语言预设

`[ui] language` 预设界面与命令输出语言（仅 `en` 或 `zh`）。语言在命令行解析完成后
按以下优先级解析：

1. 显式 CLI：`--lang`（放在子命令前后均可）；
2. 环境变量：`LKIT_LANG`；
3. 配置：`[ui] language`；
4. 系统 locale（`LC_ALL`/`LC_MESSAGES`/`LANG` 的主语言标签）；
5. 默认英文。

与仓库来源的严格校验不同，语言是**宽容读取**：`config.toml` 缺失、损坏、没有
`[ui] language`，或值不受支持时，该层被跳过、不阻断任何命令。损坏的配置文件仍然
会阻断需要读取仓库来源的命令（见上文），但不影响语言解析。

配置预设覆盖 CLI 输出、Ratatui 控制台、交互提示、进度与命令结果；clap 帮助与参数
错误在命令行解析阶段渲染，无法使用配置预设的语言，`--lang` 与 `LKIT_LANG` 可以。

CLI 和控制台在启动时读取语言预设。Linux 上优先查询 daemon，连接失败或等待超过 250 毫秒时
读取本机配置。daemon 自身直接读取文件。已有会话不随其他终端的修改切换语言。

交互控制台和任务进度页按 `L` 会原子写回 `[ui] language`，以最后一次成功保存为准。写回经
tmp + rename 完成，保留注释、未知 section/字段与原有顺序，并发读写安全，不会撕裂。
`config.toml` 缺失时切换会创建带默认仓库来源与语言的最小配置；TOML 损坏时切换
仍生效（只影响本次会话）但显示提示，且不改动原文件。CLI 命令只读配置预设，
`--lang` 与 `LKIT_LANG` 覆盖不写回文件。

所有 lkit 配置写入通过独立的 `run/config.lock` 串行化读取、修改与写回，不占用安装锁。
各项设置保留其他配置段，同一配置段的局部修改在锁内读取最新值。
写入使用唯一的 `0600` 临时文件，完整写入并同步后原子替换配置，随后同步配置目录。
这保证并发的 lkit 写入不会互相截断文件或覆盖其他配置段；外部编辑器不参与此锁。

## flare 恢复通道

`[flare]` 控制 Linux daemon 托管的 L2 恢复通道。新装默认允许公开发现。已有配置含 PSK 且没有 `public_discovery` 字段时使用私有发现，保留原密钥。私有模式缺少密钥或配置损坏时，运行中的服务保留上一份有效设置。

```toml
[flare]
enabled = true
public_discovery = true
device_name = "landscape-router"
ethertype = 0x88b6
forward_ports = [22, 6443]

[flare.devices]
mode = "all"
```

`enabled = false` 停止监听并保留设置。监听范围与公开发现、端口列表独立，发现和连接都受监听范围限制。
省略 `devices` 或在 `[flare]` 下写 `devices = []` 表示全部可用以太网接口，包括后来接入的网卡。
`devices = ["eth0", "eth1"]` 只监听这两张网卡。简写和下面的子表二选一。

| `[flare.devices]` 的 `mode` | `names` | 监听范围 |
| --- | --- | --- |
| `"all"` | 省略 | 全部 |
| `"include"` | `["br_lan", "eth1"]` | 只监听列出的网卡。显式指定 `names = []` 时停止监听 |
| `"exclude"` | `["wan0"]` | 监听列表以外的网卡。空列表表示全部 |

网卡名精确匹配，允许填写暂时不存在的网卡。daemon 按可用网卡监听，没有匹配时等待重试。
`exclude` 会监听新出现或改名后未列出的网卡。只允许从内网恢复时，建议用 `include` 指定内网接口。
配置可读取 `devices = "any"`、`devices = "eth0,eth1"` 和 `forward_ports = "22,6443"`。
修改 Flare 设置时统一写入子表和端口数组。端口列表允许 1 至 650 个非零 TCP 端口。

控制台概览按 `f` 打开恢复通道，`t` 切换启停，`p` 编辑允许映射的端口，`d` 选择网卡。左右切换模式，上下移动，空格勾选，Enter 应用或 Esc 取消，回到弹窗后按 `s` 保存。
命令行可用 `lkit flare setup --dev eth0,eth1` 指定网卡，`--exclude-dev wan0` 排除网卡，`--dev any` 恢复全部监听，`--enabled false` 或 `--enabled true` 控制启停。
控制台和 `lkit flare setup --forward-ports 22,6443,8000-8010` 都接受逗号分隔的端口和闭区间，
保存时展开成端口数组。运行 `lkit flare setup` 可核对实际监听和未绑定的指定网卡。
普通查询只显示密钥和令牌是否已设置。概览中可单独查看发现密钥。切回公开发现会清除密钥。
多终端同时编辑时，保存会核对 [Flare 配置版本](../service/socks/config.md#flare-恢复通道)。

前台运行的 `lkit flare serve` 也接受互斥的 `--dev` 和 `--exclude-dev`。

`mac` 和 `token` 可选。公开模式中的发现令牌对同网段可见。运行 `lkit flare setup --psk "$KEY"`，或设置 `public_discovery = false` 并提供 `psk`，即可启用私有发现。切回公开模式使用 `lkit flare setup --public-discovery`。daemon 在下个检查周期应用新的有效设置。

部署时可通过 `lkit self install --flare-psk-file PATH` 从 root 私密文件设置发现 PSK。省略此选项会保留已有设置。设备身份保存在独立的 `flare-identity.key` 文件，本机运行 `lkit flare setup` 可查看指纹。Flare 不验证 Landscape 或 root 密码。公开模式下，监听网卡所在二层网络的设备均能连接允许映射的端口。目标服务看到的连接来自本机，请勿依赖回环来源免登录。共享网络中建议配置 PSK 并限制监听网卡。[发现和映射协议](../flare/protocol.md)

## 来源变化与资产身份
`lkit reconcile --repository` 与同版本 `install`/`switch` 的显式来源诊断：

- 核对显式来源清单中的 static 摘要/大小与 state 记录一致；
- 下载解压后端二进制，核对落盘身份与 state 记录一致；
- 不一致则拒绝；成功后**不保存**来源，也不修改 `config.toml`。

`lkit repair` 始终验证本次实际使用的资产：static repair 对比 state 中的 static
archive 身份，binary repair 对比解压后的后端身份；来源解析仍按上述优先级，但资产
核对不以配置文件为基准。

## 兼容性

早期 `install-state.json` 可能包含 `repository` 字段。读取时把它作为未知兼容字段忽略，
后续写入不再保留，也不会迁移到 `config.toml`；这不会改变 `schema_version`。早期版本
写入的 `state/repository.json` 不再被读取或迁移，用户可自行删除；没有 `config.toml` 的
既有安装按"未记录来源"处理，缺省官方 GitHub。
