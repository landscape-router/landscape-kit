# `lkit set-mirror`

切换当前主机的 Linux 软件包管理器软件源（换源）。支持 apt（Debian/Ubuntu）、dnf
（Fedora、Rocky、AlmaLinux）、pacman（Arch Linux）与 apk（Alpine），预置官方源、中科大 USTC、
腾讯云、华为云、阿里云与六所大学镜像（南大 NJU、上交 SJTU、浙大 ZJU、兰大 LZU、
华科 HUST、北外 BFSU）以及清华 TUNA。展示顺序即友好程度：官方源第一（默认选中），
其余按镜像站对自动化下载的宽容度排列——中科大 USTC 最开放，清华 TUNA 反爬限制
最多垫底。

```text
lkit set-mirror <MIRROR> [--yes] [--replace-security] [--keep-cdrom]
lkit set-mirror --list
lkit set-mirror --show
lkit set-mirror --check
lkit set-mirror --restore [--yes]
```

`MIRROR` 为 `official`、`ustc`、`tencent`、`huawei`、`aliyun`、`nju`、`sjtu`、`zju`、
`lzu`、`hust`、`bfsu` 或 `tuna`。无参数且连接终端时进入交互选择：
先检测发行版，再列出可用镜像供选择，确认后执行。`--non-interactive` 且无参数时报参数
使用错误（退出码 `2`）。

## 镜像可用性探测

换源前，CLI 和控制台通过异步 HEAD 请求检查镜像站是否提供**当前发行版**的仓库。
同一批次的镜像站和候选路径并发探测，共用一份代理配置，每个 URL 超时 2 秒。
`Official` 恒可用，不发起探测。

| 家族 | 探测目标 |
| --- | --- |
| Debian | `<镜像>/debian/dists/<代号>/Release` |
| Ubuntu | `<镜像>/ubuntu/dists/<代号>/Release`（ports 架构走 `/ubuntu-ports/...`） |
| Fedora | `<镜像>/fedora/linux/releases/<主版本>/Everything/<架构>/os/repodata/repomd.xml` 与 `<镜像>/fedora/releases/<主版本>/...`（官方树带 `linux` 段，阿里云/腾讯云/清华 TUNA 等国内站无该段，两种布局任一命中即可；部分镜像站如 USTC 用 301 兼容官方路径） |
| Rocky、AlmaLinux | `<镜像>/rockylinux|<镜像>/almalinux/<主版本>/BaseOS/<架构>/os/repodata/repomd.xml` |
| Arch | `<镜像>/archlinux/core/os/<架构>/core.db` |
| Alpine | `<镜像>/alpine/v<主版本>.<次版本>/main/<架构>/APKINDEX.tar.gz`（`VERSION_ID` 含 `_alpha`/`_beta` 时使用 `edge`） |

探测结果分三档：

- **可用**：任一候选路径返回 200、301 或 302（按规则跟随重定向后），正常可换；
- **不可用**：全部探测目标都明确 404，说明该镜像未提供当前发行版——交互选择与
  控制台面板中置灰（删除线）且不可选中，导航自动跳过；**显式指定该镜像时直接拒绝**
  并提示，不修改任何文件；
- **未知**：网络失败/超时/TLS 异常/403（如 WAF 拦截）等无法确认的情况，或候选
  探测目标中混有未知结果（如一个布局 404、另一个超时）——仍可选择，但确认
  （CLI 的 `yes` 确认前 / 控制台确认层）会额外显示一行警告，提示换源可能失败。

`--list` 在每个镜像后标注 `[可用]`/`[不可用]`/`[未知]`。探测是只读网络操作，
不需要 root；结果在面板会话内缓存，重复进入不重新探测。离线时全部镜像按"未知"
处理（可选用但确认时警告），不会因探测失败误伤。探测请求的代理遵循与回环直连
规则见[网络出口与代理语义](../network/proxy.md)。

## 格式检查

`--check` 只读检查受管软件源文件的格式（仅 apt 家族；dnf/pacman/apk 主机提示不支持），
不需要 root。按 one-line/deb822 解析全部受管文件，报告无法识别的行与行号：

- `NotADebLine`：one-line 文件里类型不是 `deb`/`deb-src` 的内容行（可能是混入的
  deb822 段落或其他内容）；
- `MissingUri`：`deb`/`deb-src` 行缺少 URI（缺失，或 `[options]` 括号不配对）；
- `NotAField`：deb822 文件里不是 `字段: 值` 的行（可能是混入的 one-line 行）；
- `StanzaWithoutUris`：deb822 stanza 有字段但缺 `URIs`。

存在问题时逐行打印 `文件: 第 N 行：描述` 并返回退出码 `1`；干净文件打印
"no source format issues found" 并返回 `0`。没有任何源文件时视为干净（与 `apply`
的兜底语义一致）。

换源（`apply`）前也会先做同样的格式检查：能识别的条目照常重写，无法识别的行
字节级原样保留，并在结果里提示 "另有 N 行无法识别，已保留原样"。

## 检测与支持范围

从 `/etc/os-release` 的 `ID` 读取发行版家族：

| 家族 | 软件包管理器 | 修改的文件 |
| --- | --- | --- |
| Debian | apt | `/etc/apt/sources.list`、`/etc/apt/sources.list.d/` 下文件名仅含 `[A-Za-z0-9_.-]` 且不以 `.` 开头的 `*.list` 与 `*.sources`（兜底时可能新建 `sources.list.d/lkit-mirror.list`） |
| Ubuntu | apt | 同上 |
| Fedora、Rocky、AlmaLinux | dnf | `/etc/yum.repos.d/*.repo` 与 `/usr/share/dnf5/repos.d/*.repo` |
| Arch | pacman | `/etc/pacman.d/mirrorlist` |
| Alpine | apk | `/etc/apk/repositories` |

不支持的其他发行版直接报错，不修改任何文件。检测失败同样报错阻断。

## 重写规则

apt 换源先按源文件格式（one-line `sources.list` 与 deb822 `*.sources`）把内容解析为
条目（类型、URI、suites、components、options、是否启用、是否 CD 源），再对命中的启用
条目做 URI 替换（被 `#` 注释的行与 `Enabled: no` 的 deb822 段落保持原样）：只替换 URI
片段，其余字节（注释、缩进、多行折叠字段与内联 `Signed-By` 密钥块等其他字段）逐字保留：

- Debian：`deb.debian.org/debian`、`deb.debian.org/debian-security`、
  `deb.debian.org/debian-backports`、`deb.debian.org/debian-ports` 与
  `security.debian.org/debian-security` 的 `http(s)://` 主机替换为镜像主机；
- Ubuntu：`archive.ubuntu.com/ubuntu`、`security.ubuntu.com/ubuntu`、
  `archive.ubuntu.com/ubuntu-ports` 与 `ports.ubuntu.com/ubuntu-ports` 替换为镜像主机
  （`-ports` 映射到镜像的 `ubuntu-ports` 路径）；
- 原始协议（`http://` 或 `https://`）保持不变，未被识别的 URL（如 PPA 与自定义源）
  原样保留；带显式端口（`deb.debian.org:443`）或凭证（`user:pass@`）的 URL 同样
  按主机匹配并重写，端口随主机一起丢弃、凭证保留；
- 不符合规范的行也尽力修复：一行里多出的 URL（重复粘贴、或误放在 components 位置）
  同样识别为 URI 一并重写，避免换源后"一半镜像一半官方"；缺 suites/components、
  括号不配对等无法安全猜测的行保持原样；
- 重写后重复的条目自动去重：同一类型（`deb`/`deb-src`）、同一仓库目标（协议
  http/https 与路径尾 `/` 不区分，与 apt 的判定一致）、同一 suite、选项约束一致
  （one-line 行头含 `[options]` 相同；deb822 除 `URIs` 与 `Components` 外的归一化字段键值如
  `Architectures`、`Signed-By` 等完全一致）的启用条目，若某条 components 是另一条
  的子集，则删除子集条目（保留 components 超集的那一条；deb822 段落被去重时其附带的 `#`
  注释行保留为独立注释块）。常见场景：两个镜像站
  各自配置了同 suite 的条目，换源后落到同一镜像，apt 会报 "configured multiple
  times"——换源时自动合并。components 互相不构成子集（如 `main contrib` 与
  `main non-free`）时不动；已处于目标镜像但存在重复条目的文件也会被修复
  （有实际改动，不算 no-op）；
 - 除官方主机外，已识别的十一个公共镜像（USTC、腾讯云、华为云、阿里云、NJU、
   SJTU、ZJU、LZU、HUST、BFSU、TUNA）之间也可以互转：选择其中一个时，其余镜像的
   URL 会一并替换为所选镜像；自定义内网镜像等未识别主机不受影响；
- Debian 的独立 security 仓库（`deb.debian.org/debian-security` 与
  `security.debian.org/debian-security`）默认**不替换**，保持官方源（安全补丁讲究
  时效，部分镜像站也不镜像 security）；需要一并替换时加 `--replace-security`。
  Ubuntu 的 security 内容与主仓库合并镜像，没有独立路径，始终随主仓库一起替换，
  该选项对 Ubuntu 不生效；
- 启用的 one-line `deb cdrom:` 条目默认**注释掉**（在行首缩进后插入 `# `，保留其余字节；
  被注释的 cdrom 行与 deb822 段落不动）。否则换源后 apt 仍会尝试读取安装介质、在
  `apt update` 时提示 "Media change"，安装介质不在场时还会卡住。跨全部受管源文件统一判定：
  只要任一受管文件改写出或已处于目标网络源，其余仅含 `deb cdrom:` 的文件也会一并注释；
  需要保留 CD 源时加 `--keep-cdrom`。

没有任何条目可重写（例如离线安装后只有 `deb cdrom:` 行、或默认源被换成自定义/内网
源）且未处于目标状态时，不再报错，而是自动兜底。以下情况都会进入兜底：

- 存在启用的 `deb cdrom:` 条目且**未**加 `--keep-cdrom` → 注释全部受管文件中的启用
  `deb cdrom:` 行，并用检测到的发行版代号合成镜像条目追加到首个文件（避免注释后系统没有
  任何可用源）；
- 存在启用的 `deb cdrom:` 条目且加了 `--keep-cdrom` → 把该条目中的 `cdrom:` URI 转换为
  所选镜像（保留同一条目中其他自定义 URI 及其 suites/components，如
  `deb cdrom:[...]/ bookworm contrib main` →
  `deb https://mirrors.tuna.../debian bookworm contrib main`）；被注释的 cdrom 行
  不转换；Ubuntu 在 arm64 等 ports 架构（`uname -m` 判定）上转 `/ubuntu-ports`
  （官方回落 `ports.ubuntu.com`），其余架构转 `/ubuntu`，避免换源后 apt 找不到包；
- 否则用检测到的发行版代号合成新条目追加到 `sources.list`（不存在时写入
  `sources.list.d/lkit-mirror.list`）：Debian 追加 `main contrib non-free` 主仓库与
  官方 security 行（`--replace-security` 时 security 一并换到镜像），Ubuntu 追加
  `main universe restricted multiverse` 主仓库与 security 行（ports 架构同样落
  `/ubuntu-ports`）；`official` 目标同样合成官方主机条目；
- `sources.list` 为空文件、只有注释、或系统里完全没有源文件（`sources.list` 与
  `sources.list.d` 都不存在，`sources.list.d` 目录缺失也会自动创建）时同样合成
  新条目，`--restore` 后文件回到原状态（事先已存在的 `lkit-mirror.list` 恢复其原内容与权限，
  本次新建时恢复为空占位文件）；
- 只有检测不到代号（Debian/Ubuntu 的 os-release 缺 `VERSION`/`VERSION_CODENAME`）
  这种极端情况才保留 "没有可识别的官方软件源" 错误。

dnf/yum 按仓库块（`[section]`，支持首行 UTF-8 BOM 与节头行尾 `#`/`;` 注释）解析：

- 活动 `baseurl`（含缩进多行续行与可选成对单/双引号，重复键以最后一个赋值为准）严格优先于被注释的
  `#baseurl`：含活动 `baseurl` 的节只按最终生效的活动 `baseurl` 判定与改写，绝不解注释该节中的
  `#baseurl`，也不改动被覆盖的早期 `baseurl`；仅在无活动 `baseurl` 时才考察被注释的 `#baseurl`，并在
  命中官方或已识别公共镜像主机+锚定路径（或已指向所选非 `official` 镜像）时从第 0 列解注释输出；改写时
  同时把该块中活动的 `mirrorlist`/`metalink`（及其缩进续行）注释掉（前缀 `#lkit-mirror: `）；`baseurl`、
  `mirrorlist` 与 `metalink` 的 `=` 两侧支持可选水平空白，保留原键名空白、外层引号与文件末尾换行形态；
- Fedora：`download.fedoraproject.org/pub/fedora` 与 `.../pub/epel` 映射到镜像；
  原生模板中的 `download.example/pub/fedora` 在禁用 metalink 前解析为所选镜像，
  选择 `official` 时解析为规范官方主机，不留下无法使用的占位地址；
- DNF5 的 vendor 仓库目录与管理员目录同时发现、改写和按原路径备份恢复。即使
  `/etc/yum.repos.d/` 不存在也能处理 vendor 仓库；只读目录写入失败会报错，不重挂载
  或强制覆盖权限。vendor 文件受发行版包管理，升级后应复查镜像配置；
- Rocky：`dl.rockylinux.org/$contentdir`；AlmaLinux：`repo.almalinux.org/almalinux`；
  无活动 `baseurl`、同时具备非空 `mirrorlist`/`metalink` 与官方 `#baseurl` 的原生活动节已视为处于
  `official` 状态，选择 `official` 时为 no-op；
- 全部受管 `.repo` 文件的活动 `[section]` 中没有 `baseurl` 的仓库块原样保留并计入跳过统计，避免把
  仓库改成空配置；被注释的 `# [section]` 禁用块原样保留且不计入跳过统计；
- 第三方或自定义主机的仓库块（以及重写块中不匹配的第三方 `#baseurl` 行）字节级原样
  保留，既不解注释其 `#baseurl`，也不注释其 `mirrorlist`/`metalink`；已识别的十一个
  公共镜像（USTC、腾讯云、华为云、阿里云、NJU、SJTU、ZJU、LZU、HUST、BFSU、TUNA）
  之间可互转，选择其中一个时其余镜像的 URL 一并替换为所选镜像。

pacman 直接生成新的 `mirrorlist`：注释头说明来源，随后是单个选中的
`Server = https://<镜像>/archlinux/$repo/os/$arch`（官方源使用
`geo.mirror.pkgbuild.com`）。当前 `mirrorlist` 字节内容已与目标镜像生成结果一致时视为
no-op，不重写文件也不覆盖已有备份。

apk 逐行改写已启用的 `http(s)://<已识别主机>/alpine/...`，目标统一使用 HTTPS。
官方主机为 `dl-cdn.alpinelinux.org` 或 `dl-1` 至 `dl-5.alpinelinux.org`，公共镜像主机
与其他家族共用；`official` 回到 `dl-cdn.alpinelinux.org`。保留路径中的版本分支
（如 `v3.22`、`edge`）、`main/community/testing` 组件、`@tag`、缩进及注释，不启用
被注释的仓库。自定义主机、本地路径、带凭证/非默认端口或查询参数的 URL 原样保留。
文件不存在时报错；没有可重写条目或已处于目标状态时不写入、不覆盖已有备份。
实际修改前备份单个 repositories 文件，原子写入保留权限，写入失败尝试恢复原文件。

`official` 把已识别的镜像主机 URL 恢复为官方主机（反向映射），用于换回官方源；
已在官方源或已处于所选镜像的重复执行不会修改文件，视为成功 no-op（打印
"nothing was changed" 提示，退出码 `0`）。

## 备份与恢复

执行换源前把受管源文件备份到 `/var/lib/lkit/mirror-backup/<family>/`（保留相对路径），
成功后才修改正式文件。每次实际修改都会覆盖上一份备份；no-op（已在目标状态）不会
触碰已有的备份，因此重复执行同一目标不会丢掉上一次保存的原源。写入源文件与从备份
写回均通过目标文件同目录下的唯一临时文件完成：显式设置原文件权限位（不受进程
`umask` 影响，新建文件默认 `0644`）、执行文件 `fsync`、原子 `rename` 并同步父目录，
出错时清理临时文件；从备份恢复时若目标内容与权限未变化则跳过写入，若目标为存活符号
链接则原子写回其指向的真实文件以保留符号链接。

`--restore` 把备份的文件按原路径原子写回并删除备份目录。没有备份时返回错误提示先执行换源。
`--show` 打印当前受管源文件的路径与内容，`--list` 列出当前发行版可用的镜像。

## 权限与确认

修改软件源（换源与恢复）要求 root（euid 0）；`--list` 与 `--show` 只读，不需要 root。
交互终端中默认要求输入 `yes` 确认（与 `lkit update` 一致），`--yes` 或
`--non-interactive` 跳过确认。交互选择 Debian 镜像时，在确认前会额外询问是否同时
替换 security 仓库，默认保留官方（对应 `--replace-security`）；源文件里存在启用的
`deb cdrom:` 条目时（Debian/Ubuntu）会再询问是否注释 CD 源，默认注释
（对应默认行为，`--keep-cdrom` 为保留）。取消确认时输出提示并
不做任何修改，返回退出码 `1`。

换源成功后打印修改的文件数、备份路径与跳过的仓库数（适用时）；源文件已处于目标
镜像/官方状态时打印 "nothing was changed" 并以成功退出。apt 走兜底路径（CD 源转换、
CD 源注释或合成新条目）时额外打印对应提示；注释了 CD 源时打印被注释的条目数。
命令级失败（发行版不支持、没有源文件、没有备份）返回退出码 `1` 并打印原因。

## 索引刷新

换源或 `--restore` 实际修改了源文件后，会立即刷新软件包索引让新源生效
（apt 家族 `apt-get update`、dnf 家族 `dnf makecache`、Arch `pacman -Sy`、Alpine `apk update`），
输出流到终端；刷新失败只警告，不回滚已写入的源文件。索引刷新失败时，后续
`apt install` 等操作可能基于空索引报 "Unable to locate package"，需要用户自行
处理源配置或重试刷新。控制台面板换源后在后台刷新索引（不阻塞 TUI），刷新完成前
再次换源会被提示等待；测试注入（`skip_refresh`）下跳过刷新，不派生包管理器进程。

## 控制台入口

交互控制台（裸 `lkit`）侧栏新增“Mirror（换源）”面板：进入面板时检测发行版并显示
主机摘要，后台并行探测镜像可用性（面板底部显示"正在检查镜像可用性…"，结果回填
后不可用镜像置灰不可选），提供十二个镜像选项与“恢复备份的原软件源”动作；Enter 打开
居中确认层，确认层内有两行开关：默认勾选的“注释 CD-ROM 源条目”（apt 家族）与
默认不勾选的“同时替换 security 仓库”（仅 Debian）；Up/Down 在开关行间移动焦点、
Space/←/→ 切换焦点行，探测为"未知"的镜像在确认层内额外显示
一行警告，确认后在控制台内同步执行（与 CLI 相同的备份、重写与恢复语义），结果写入
底栏；实际修改后后台刷新软件包索引，完成前禁止再次换源。面板不依赖 Landscape
安装状态，未安装或已安装均可使用。
