# `check`：Landscape 部署前检查

## 目标

`lkit check` 用于在部署 Landscape Router 之前检查当前主机是否满足运行条件，并尽早发现会导致 Landscape 无法启动或网络功能异常的问题。

首版只检查**当前本机环境**，不检查待部署文件。Landscape 主体、静态页面、geoip/geosite 数据和初始化配置文件都将从远端下载，因此这些内容不属于本命令的检查范围。

检查逻辑应设计为可复用的函数，未来由 `install` 命令调用。CLI 只负责调用检查、格式化报告和设置退出码，检查函数本身不得直接打印终端文本或退出进程。

## 适用范围

- Landscape 依赖 Linux 内核独有的 eBPF 能力，`lkit` 仅支持 Linux，不支持 macOS、FreeBSD 或 Windows 等其他操作系统。
- `lkit` 静态发布产物可在 glibc 或 musl Linux 主机运行；Landscape 服务及可选软件的发行版兼容性仍取决于对应资产和系统后端。
- 内核版本要求为 `6.9` 或更高版本。
- 命令必须以 `root` 身份运行。
- 检查过程只读，不修改主机状态。
- 不停止、启用、禁用或重启任何系统服务。
- 不修改 `/etc/resolv.conf`、sysctl、网络接口、路由、防火墙或 SELinux 配置。
- 不通过短暂占用端口的方式进行探测。

非 Linux 或非 root 环境应报告错误，并仍尽可能输出已经能够完成的检查结果。发行版名称
只用于诊断，不作为部署门槛；依赖安装建议根据主机上实际可用的包管理器选择。

## 结果模型

检查函数返回结构化结果，至少包含：

- 检查项稳定标识符，例如 `platform.linux`、`kernel.version`、`port.dns`。
- 检查项标题。
- 检查状态：`pass`、`warning`、`error` 或 `unknown`。
- 当前检测到的值或状态。
- 原因说明。
- 建议的人工处理动作。
- 可选的详细信息，例如进程名、PID、监听地址或配置来源。

同时返回汇总状态：

- `pass`：检查已完成且条件满足，可以继续部署。
- `warning`：检查已完成，但存在非阻断风险，可以继续部署。
- `error`：检查已完成且确认存在部署阻断项，不应继续部署。
- `unknown`：由于权限、工具或系统接口不可用，无法完成检查，不能宣称环境满足要求。

状态聚合优先级为 `error` > `unknown` > `warning` > `pass`。CLI 输出使用人类可读的分组报告；存在 `error` 或 `unknown` 时返回非零退出码，只有 `warning` 时返回零退出码。未来的 `install` 默认也应在 `error` 或 `unknown` 时停止后续安装步骤。

检查工具缺失、权限不足或系统接口不可读取时，使用 `unknown`，并在结果中说明具体缺失项和人工处理建议；只有已经确认环境不满足要求时才使用 `error`。

## 检查项目

### 1. 运行身份与平台

| 标识符 | 检查内容 | 不满足时 |
| --- | --- | --- |
| `runtime.root` | 当前有效用户 ID 是否为 `0` | `error` |
| `platform.linux` | 当前系统是否为 Linux | `error` |
| `platform.distribution` | 记录 `/etc/os-release` 的发行版 ID，供诊断使用 | `pass` 或 `warning` |
| `platform.architecture` | 记录当前 CPU 架构，供后续安装包选择和诊断使用 | `pass` 或 `warning` |

发布产物支持 `x86_64`、`aarch64`、`riscv64` 和 `loongarch64`。检测到这四种架构时报告 `pass`；其他架构不直接判定为无法运行，但报告 `warning`，提示安装包或 eBPF 产物可能不可用。无法读取架构时报告 `unknown`。

发行版及其版本不使用白名单。兼容性由 Linux、架构、内核版本和后续运行能力检查决定；
`/etc/os-release` 无法读取时只报告 `warning`。`lkit` 本身以 musl 全静态二进制发布，
可在 glibc 和 musl Linux 主机直接运行。

### 2. 内核版本与配置

#### 内核版本

检查运行中的内核版本，要求满足 `>= 6.9`。版本低于要求时报告 `error`，并显示当前版本和要求版本。

#### BPF、BTF 和 Cgroup

检查项应覆盖 Landscape eBPF 运行所需的核心能力：

| 标识符 | 检查内容 | 不满足时 |
| --- | --- | --- |
| `kernel.bpf` | 通过只读 `bpf()` 系统调用探测 BPF 子系统，并检查 BPF JIT 状态 | `error` 或 `unknown` |
| `kernel.bpffs` | `/sys/fs/bpf` 是独立挂载、可读写的 BPF 文件系统 | `warning` |
| `kernel.btf` | 内核 BTF 信息存在且可读取，优先检查 `/sys/kernel/btf/vmlinux` | `error` 或 `unknown` |
| `kernel.cgroup` | Cgroup 文件系统已挂载且可用 | `error` |
| `kernel.cgroup_cpu` | Cgroup CPU controller 可用 | `error` |
| `kernel.cgroup_bpf` | Cgroup BPF 支持已启用 | `error` |
| `kernel.bpf_events` | BPF events 支持已启用 | `error` |

`kernel.bpffs` 只读检查当前挂载命名空间的 `/proc/self/mountinfo`、可见文件系统类型和
只读标志，不以目录存在作为已挂载的依据。未挂载、只读、被其他文件系统占用或无法读取
状态时均报告 `warning`，不阻断安装。daemon 启动时会尽力挂载缺失的 bpffs，失败只记日志。

`kernel.bpf` 的系统调用探测必须使用不会创建或修改 BPF 对象的操作，例如 `BPF_PROG_GET_NEXT_ID`：

- 返回成功或 `ENOENT`：说明 syscall 和 BPF 子系统可用，继续检查 JIT；
- 返回 `ENOSYS`：说明内核不支持 BPF syscall，报告 `error`；
- 返回 `EPERM`/`EACCES`：说明当前权限不足，root 场景报告 `error`，其他场景报告 `unknown`；
- 其他错误：报告 `unknown`，保留 errno 和错误文本，不将其误判为支持或不支持。

BPF JIT 使用只读方式检查 `/proc/sys/net/core/bpf_jit_enable`：值为 `1` 或 `2` 时通过，值为 `0` 时报告 `error`；文件不存在或不可读时，结合 `CONFIG_BPF_JIT` 配置判断，配置和运行状态都无法确认时报告 `unknown`。

内核配置读取应按可用性尝试以下来源：

1. `/proc/config.gz`（进程内直接解压并施加 `16 MiB` 读取上限，不依赖外部 `zcat` 命令）；
2. `/boot/config-<running-kernel>`；
3. `/lib/modules/<running-kernel>/config`。

配置文件不可读取时，不能简单地将所有配置判定为关闭；相关配置检查应报告 `unknown`，并给出对应的诊断信息。BTF 文件实际不存在时报告 `error`；BTF 文件存在但不可读取时报告 `unknown`，除非已经确认内核接口明确返回不支持。

如果配置项为模块（`m`）而不是内置（`y`），应根据该能力是否已实际加载判断；不能只根据配置文本判断通过。

### 3. 资源限制

| 标识符 | 检查内容 | 不满足时 |
| --- | --- | --- |
| `resource.memory` | 记录主机总内存和可用内存；低于 `512 MiB` 时警告 | `warning`，但不阻断安装 |

检查结果应同时记录总内存和可用内存。总内存低于 `512 MiB` 或信息读取失败时仅提示警告，不阻断部署。

`RLIMIT_MEMLOCK` 由 install 通过 systemd unit 的 `LimitMEMLOCK=infinity` 保证，check 不再检查当前进程的 memlock 限制；install 必须确保该配置存在，否则 Landscape 的 eBPF 加载可能失败。

### 4. 必需命令与运行时依赖

以下依赖属于首版硬性要求：

| 标识符 | 检查内容 | 不满足时 |
| --- | --- | --- |
| `dependency.iproute2` | `ip` 命令存在且可执行；Alpine 需原生 `ip`/`tc` 而非 BusyBox applet | `error` |
| `dependency.tc` | `tc` 命令存在且可执行，并支持 BPF 相关功能 | `error` 或 `unknown` |
| `dependency.pppd` | `pppd` 命令存在且可执行；Alpine 还需 PPPoE 插件 | `error` |

报告中应显示缺失的具体命令和适用于当前包管理器的安装建议，而不是只显示“依赖缺失”。
常见映射如下：

| 包管理器 | `ip` / `tc` | `pppd` |
| --- | --- | --- |
| Debian/Ubuntu `apt` | `iproute2` | `ppp` |
| Fedora/RHEL `dnf` 或 `yum` | `iproute` | `ppp` |
| Arch Linux `pacman` | `iproute2` | `ppp` |
| openSUSE `zypper` | `iproute2` | `ppp` |
| Alpine `apk` | `iproute2`（包含 `iproute2-tc` 依赖） | `ppp ppp-pppoe` |

尤其应明确 `pppd` 是命令名，软件包名通常是 `ppp`。无法识别包管理器时，提示用户安装
提供相应命令的软件包，不猜测一条可能不可用的安装命令。
Alpine 即使已有 `pppd`，若 `/usr/lib/pppd/` 或其版本子目录中缺少 `pppoe.so` /
`rp-pppoe.so`，仍报告缺少 PPPoE 插件并建议 `apk add --no-cache ppp ppp-pppoe`。

`tc` 的 BPF 能力检查使用只读命令 `tc filter help`：命令必须成功退出，且合并后的标准输出和标准错误中（大小写不敏感）包含 `bpf`。`tc` 命令不存在时报告 `error`，因为 `iproute2` 是硬性依赖；命令存在但执行失败或输出无法读取时报告 `unknown`；命令成功但帮助文本不包含 `bpf` 时报告 `error`。不执行 `tc filter add` 等会改变网络状态的命令。

Docker/Podman 属于软性依赖：

| 标识符 | 检查内容 | 不满足时 |
| --- | --- | --- |
| `dependency.container_runtime` | `docker` 或 `podman` 至少一个可用 | `warning` |

缺少容器运行时不阻断基础部署，但必须说明：需要将流量分流到容器时必须安装并配置 Docker 或 Podman。

### 5. 端口冲突

使用只读方式从 `/proc/net/{tcp,tcp6}`（以及 DNS 端口的 `/proc/net/{udp,udp6}`）解析本机监听套接字（TCP 仅匹配 `LISTEN` 状态），不得通过 bind/close 方式抢占端口。当主机禁用 IPv6（如 `ipv6.disable=1`）导致 `/proc/net/tcp6` 或 `/proc/net/udp6` 不存在、但对应 IPv4 表可读时，按无 IPv6 监听处理而不报告 `unknown`；IPv4 表不可读或 IPv6 表出现权限等其他读取错误时，除非可读表中已确认存在外部/非受管冲突（保持 `error`），否则报告 `unknown`（即使可读表中仅见受管监听者也不返回 `pass` 或 `warning`）。发现监听者时尽可能解析：协议、监听地址、端口、进程名和 PID，并在结构化结果中记录套接字表完整性与监听者归属分类。

| 标识符 | 默认端口 | 检查内容 | 不满足时 |
| --- | ---: | --- | --- |
| `port.dns` | `53` | TCP/UDP DNS 端口是否已被其他服务占用 | `error` |
| `port.http` | `6300` | Landscape HTTP 管理端口是否已被其他服务占用 | `error` |
| `port.https` | `6443` | Landscape HTTPS 管理端口是否已被其他服务占用 | `error` |

DNS `53` 端口是硬性冲突，Landscape DNS 服务无法在端口被占用时启动。HTTP/HTTPS 管理端口同样属于启动所需端口；如果未来支持自定义端口，应由调用方传入待检查端口，而不是把 `6300/6443` 永久写死在检查层。

已部署并运行的 Landscape 实例会长期监听 `53`、`6300` 和 `6443`。端口检查读取安装状态（`install-state.json`）并复用部署侧的服务进程判定，按监听者身份区分处理：

| 端口监听者 | 结果 |
| --- | --- |
| lkit 受管实例（执行文件摘要、`releases/<active-version>` 路径与运行参数均与安装状态一致） | `pass`，文案「已安装；端口由 lkit 受管实例监听」，`details` 列出监听套接字 |
| 安装路径与参数指向受管安装、但运行二进制摘要与安装记录不一致（摘要漂移） | `warning`，提示运行 `lkit repair binary` 修复，不引导用户执行 `migrate` |
| 非 lkit 管理的 Landscape 实例（外部或遗留部署） | `error`，文案提示「如需接管请运行 `lkit migrate`，或停止该实例」 |
| 其他外部进程、混合占用、属主不可读 | `error`，维持现有冲突文案与建议 |

未安装或安装状态不可读时按无状态判定，所有 `landscape-webserver` 监听者均归入「非 lkit 管理」分支处理。

无法识别占用进程但确认端口监听时，仍报告错误，并在详细信息中说明“监听者信息不可读取”。

### 6. 系统服务与安全策略

这些项目不修改系统，只检查当前状态并提供处理建议。

| 标识符 | 检查内容 | 结果规则 |
| --- | --- | --- |
| `service.network_manager` | `NetworkManager` 是否安装、运行或开机启用 | 运行中为 `error`；仅安装/启用为 `warning` |
| `service.systemd_resolved` | `systemd-resolved` 是否运行或开机启用 | 运行中且占用 DNS 端口时由 `port.dns` 报 `error`；其他情况为 `warning` |
| `service.firewalld` | `firewalld` 是否运行或开机启用 | 运行中或开机启用为 `error`，提示其可能阻断 Landscape 网络规则 |
| `security.selinux` | SELinux 是否启用及是否为 enforcing | enforcing 为 `warning`，提示需要额外放行 Landscape 权限 |

服务检查需要区分“未安装、已安装未运行、正在运行、已启用”，避免把所有状态都混为一个结果。
systemd 使用 `systemctl`；OpenRC 使用 `/etc/init.d/` 脚本存在性、`rc-service <服务> status`
与 `/etc/runlevels/` 注册信息（NetworkManager 兼容 `networkmanager` / `NetworkManager`）；
SysVinit 使用 `/etc/init.d/` 脚本存在性、LSB `status` 退出码（`0` 为运行中，`1`–`3` 为未运行，
`4` 或其他异常码为未知）与 `/etc/rc[0-6S].d/S[0-9][0-9]*` 启动符号链接的规范化目标比对
（与 `/etc/init.d/` 已安装脚本规范路径一致方计为已启用，悬空或指向其他目录的链接不计为已启用，
无法判定的检查错误报 `unknown`；NetworkManager 兼容 `network-manager` / `NetworkManager` /
`networkmanager`）。OpenRC 与 SysVinit 下
未安装的服务不会调用外部状态查询，也不会因为缺少 `systemctl` 被报告为未知；实际查询失败或
异常退出码仍为 `unknown`。这些检查描述跨后端的服务风险，仍使用通用 `service.*` ID。

### 7. DNS 配置风险

| 标识符 | 检查内容 | 结果规则 |
| --- | --- | --- |
| `dns.resolv_conf` | 检查 `/etc/resolv.conf` 是否存在、是否为符号链接以及当前 nameserver 内容 | 正常为 `pass`；存在可恢复性风险时 `warning` |

必须明确提示：Landscape 启动 DNS 服务时可能把 `/etc/resolv.conf` 指向 `127.0.0.1`；停止 Landscape 后如果主机无法解析域名，应优先检查该文件。本项只读，不自动备份或修改文件。

### 8. lkit 常驻服务

| 标识符 | 检查内容 | 结果规则 |
| --- | --- | --- |
| `service.lkit_daemon` | 实例锁被持有，且地盘 pidfile 中的正 PID 对应存活进程 | root 下运行时为 `pass`，未运行为 `error`。非 root 报告 `warning`，提示以 root 核验 |
| `service.lkit_control` | Linux 上 root 确认进程存活后，通过 Unix socket 查询 [管理接口能力](service/socks/README.md#能力发现) | 接口响应正常且具备基础能力时为 `pass`，不可用或协议不兼容时为 `error` |

控制台部署前检查复用这两项。进程未运行时可用 `lkit self install` 注册并启动服务。
进程存活但接口不可用时，检查 `/run/lkit/daemon.sock` 的路径、权限和服务日志。
协议或能力不兼容时，核对当前 CLI 和服务加载的 lkit 版本。排除故障后执行 `lkit self restart` 并重新检查。
探测不提交任务，也不检查每项操作的业务条件。

### 9. 初始化系统与开机启动

systemd、OpenRC、SysVinit 是并列的初始化／服务管理后端，不与发行版名称绑定。
统一在“初始化系统与开机启动”分组中通过 `init.backend` 告知当前主机的实际方式和
对应的准备策略，仅生成当前后端的特有检查。通用内核能力仍使用 `kernel.*`，
后端专属条件使用相应的 `openrc.*` 等前缀，不改变内核分组的说明。

识别优先依据 PID 1（systemd）、运行中的 OpenRC 状态目录，以及 SysVinit 的 init
进程和受支持注册工具。`init.d` 是脚本目录，不能单凭它识别后端；安装了兼容命令也
不等于正在使用该后端。未知或不受支持的运行方式报告 `unknown`，不默认声称是 systemd。

| 标识符 | 检查内容 | 无法识别时 |
| --- | --- | --- |
| `init.backend` | 当前服务管理方式及对应启动准备策略 | `unknown` |

- systemd：由 manager 初始化 Cgroup 并管理启动顺序，仍须通过通用内核检查。
- OpenRC：核实下述 boot 注册，并提供用户确认后的自动准备。
- SysVinit：按主机启动脚本准备；不套用 OpenRC 命令，也不声称已验证所有平台的开机挂载策略。

| 标识符 | 检查内容 | 不满足时 |
| --- | --- | --- |
| `openrc.cgroup_boot` | `cgroups` 可执行服务已注册到 `boot` 运行级别，且链接指向正确原件 | `error` |

当前会话已经挂载 cgroup 并不能代替开机注册。控制台的检查阻断弹框可在用户确认后
立即准备 cgroup，并强制完成开机注册；两者不是可独立取消的选项。执行后重新检查，
失败不放行安装。该修复动作只在具备 OpenRC cgroups 服务时提供，`lkit check` 本身
仍为只读。systemd/SysVinit 主机不生成 `openrc.cgroup_boot`，只展示自己的当前策略。

## 输出顺序

CLI 按以下顺序输出，保证人工阅读和未来日志解析稳定：

1. 运行身份与平台；
2. 内核版本与内核能力；
3. 资源限制；
4. 必需命令与软性依赖；
5. 端口冲突；
6. 系统服务与安全策略；
7. DNS 配置风险；
8. lkit 常驻服务；
9. 初始化系统与开机启动（当前后端及其特有检查）；
10. 汇总结果和继续部署建议。

每个项目只输出一条主结果；详细的命令输出、配置来源和占用者信息放入该项目的 `details` 字段或 verbose 输出，避免默认报告过长。

## 非目标

- 不下载或校验 Landscape 发布文件。
- 不检查静态页面是否存在或内容是否完整。
- 不解析或验证 `landscape_init.toml`。
- 不检查具体 WAN/LAN 网卡配置、地址规划或路由拓扑。
- 不自动安装软件包。
- 不自动关闭 NetworkManager、systemd-resolved 或 firewalld。
- 不自动调整 SELinux、sysctl、Cgroup 或内核配置。
- 不启动 Landscape 进程作为探测手段。

## 验收标准

- 满足全部硬性条件的 glibc Linux 主机报告无错误并返回 `0`，非 Debian 的发行版 ID 不产生错误。
- 缺少 Docker/Podman 时只产生警告，仍返回 `0`。
- 缺少 `ip`、`pppd`、BTF 或核心 BPF/Cgroup 能力时产生错误并返回非零值；无法读取配置或系统接口时产生 `unknown` 并返回非零值。
- 发现 `53`、`6300` 或 `6443` 被其他服务占用时产生错误，并尽可能显示占用者；被 lkit 受管实例监听时报告 `pass`、摘要漂移时报告 `warning`（`details` 中列出占用详情）；被非 lkit 实例占用时报告 `error` 并提示 `lkit migrate` 或停止实例。
- 非 root、非 Linux 或低于内核 `6.9` 时产生错误。
- 检查过程中不修改任何系统文件或服务状态，不短暂监听或占用被检查端口。
- 检查结果可被未来 `install` 调用，而不需要解析 CLI 文本。
