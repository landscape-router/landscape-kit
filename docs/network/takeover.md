# 网络接管

## 使用边界

`lkit install --takeover-network` 是首次安装的显式破坏性模式，要求 root、真实可通信的
服务管理器（systemd、OpenRC 或 SysVinit）、启用且运行中的 lkit daemon 和交互终端。网卡始终由用户选择，lkit 不按默认路由或接口名自动决定 WAN/LAN。
网卡发现会跳过 `bonding_masters` 等 sysfs 普通属性文件。无线、loopback 和虚拟接口不列入选择，网络计划校验同样拒绝 `lo` 与保留桥接名 `br_lan` 作为 WAN/LAN 接口。不受支持的活动网络管理器
（wicked、connman、netifd 或独立 dhcpcd），或 SELinux 已加载/配置为 enabled/permissive
时，在停止服务前失败。SELinux 加载状态以内核 `enforce` 接口是否存在判定，空的
`/sys/fs/selinux` 挂载点不表示已加载。已有 `br_lan` 不阻断安装。
Landscape 按配置创建、维护或清理网桥。lkit 在接管事务中记录和核对网络状态，见[确认与回滚](#确认与回滚)。

网络发现和部署运行时通过 PATH 调用完整 iproute2 的 `ip`，不假定它安装在
`/usr/sbin/ip`。网络向导与后台部署使用同一命令选择；显式测试运行时仍可覆盖命令路径。
调用失败时诊断包含命令和参数，而不只显示缺少文件的 I/O 错误。
三个后端的控制台安装均进入网络向导。网络接管的恢复契约见
[daemon 网络接管恢复](daemon-recovery.md)。

systemd 支持 systemd-networkd、NetworkManager、Debian ifupdown、firewalld 和 systemd-resolved；
OpenRC 支持 `networkmanager`／`NetworkManager`、`networking` 和 `firewalld` 服务脚本；
SysVinit 支持 `network-manager`／`NetworkManager`／`networkmanager`、`networking` 和 `firewalld`
服务脚本。预检查、接管发现与连接快照共用按后端区分的 NetworkManager 服务别名；按实际存在的
脚本名称分别保存、停止与恢复，不改写各发行版的原生脚本名。
网络接管预检豁免上述宿主网络服务检查项；对 `port.dns`（TCP/UDP 端口 53），仅当 `/proc/net`
套接字表完整可读、systemd 后端下 `systemd-resolved.service` 处于运行态且全部检测到的 53 端口
监听者进程均归属于该系统单元（经 `/proc/<pid>/cgroup` 验证）时放行，独立 DNS 进程（如
`dnsmasq`、`unbound`、`named`）、脱离系统单元独立运行的 `systemd-resolved`、混合监听、
属主或 cgroup 未知、单元未运行或非 systemd 后端仍阻断安装。
不存在的服务不操作。服务状态无法可靠查询时在接管前失败（SysVinit 遵循 LSB `status`
退出码：`0` 为运行中，`1`–`3` 为未运行；OpenRC 仅将 `0` 视为运行中、`3` 视为未运行）。
systemd 使用整组先 mask 再 stop，不调用 disable/enable；回滚只移除对应 mask 并保留原启动链接；
OpenRC/SysVinit 停止服务并保存、移除其开机链接（SysVinit 按规范化目标路径匹配
`/etc/rc[0-6S].d/[SK][0-9][0-9]*` 含别名符号链接，悬空或指向其他目录的链接不移除，
无法判定的链接错误直接失败），回滚恢复原始 runlevel、链接名、目标与运行状态。
接管不卸载软件包，不收集 PPPoE 凭据或 MTU。

首次安装调用目标 release 的 `landscape-webserver config --stdout` 生成配置。
已有部署按[重新初始化规则](reinit.md)选择生成方式。

## 单网口

用户选择唯一 WAN 后必须确认 Landscape 不支持单臂 WAN/LAN 路由。CLI 优先使用该接口
发现顺序中的第一个 IPv4/prefix 和第一个默认网关生成静态 WAN；任一静态信息缺失时生成
DHCP WAN。初始化配置只创建：

- WAN 物理接口，以及静态 IPv4/prefix/网关或 DHCP client；
- WAN route 与 Landscape firewall；
- 静态 WAN 下 TCP 22 和 6443 到 `Local` 的静态映射。

不创建 LAN bridge、LAN DHCP、PPPoE 或额外 WAN 地址。

## 多网口

用户先选择一个 WAN，再从剩余接口中选择零个或多个 LAN。选择一个或多个 LAN 时，lkit
在初始化配置中声明 `br_lan`，由 Landscape 创建桥接并把所选 LAN 物理接口加入 bridge。
管理地址默认 `192.168.10.1/24`，可在交互中修改。DHCP 范围采用左闭右开区间
`[起始, 结束)`，结束地址不参与分配：默认地址池优先从子网内 `.100` 开始（不足时从
首个可用主机地址开始）到广播地址（不含），若管理地址落在该区间内则自动避开并取
较大一侧；默认管理网段对应 `[192.168.10.100, 192.168.10.255)`，可分配 `.100` 到
`.254`。手动调整时，起始地址须为子网内可用主机地址，结束地址不得超过广播地址（可
等于广播地址或管理地址），起始地址必须小于结束地址，且分配范围不能包含管理地址。所有静态 IPv4 CIDR 须使用 `1..=30` 前缀与子网内可用主机地址，且 RoutedLan 模式下静态 WAN 子网不能与 LAN 管理子网重叠。未选择 LAN 时按 WAN-only
模式处理，不创建 `br_lan`，也不启用 LAN DHCP；其他未选物理接口不进入 Landscape 配置。

WAN-only 模式初始化配置与单网口模式相同：静态模式设置 WAN IPv4、默认网关、WAN route、
Landscape firewall 和管理端口的 Local 静态映射；DHCP 模式设置 WAN DHCP client、route
与 firewall。RoutedLan 模式同样显式写入 WAN 的静态或 DHCP 配置，并设置 `br_lan` 的 LAN
route 和 DHCP。初始化配置中只有 `br_lan` 的 zone type 为 `lan`，所选 LAN 物理接口的
zone type 为 `undefined`，只通过 controller（上游）关联到 `br_lan`。CLI 使用所选 WAN
发现顺序中的首个 IPv4 和该接口首个默认网关；缺任一项时
使用 DHCP。控制台向导展示相同的 IPv4 与网关：WAN 配置面板顶部用静态 / DHCP 客户端
两个 tab 切换模式，选中 WAN 后预填两项（完整对默认 Static，缺任一项默认 DHCP），静态
模式下地址/CIDR 与网关在同一页编辑，页面底部是“确认并继续”按钮；LAN 的 DHCP 配置
（管理地址、地址池起始与结束（不含））在同一页表单中一次性填写并确认。向导结束前显示完整计划
摘要并要求用户确认；摘要明确所选 LAN 会清理 IPv4/IPv6 地址，未选择接口不会接管或修改。
网络计划中的接口列表只包含 WAN 和用户选中的 LAN，不自动接管其他物理接口。

停止宿主网络服务后，lkit 只对用户选中的 LAN 物理接口执行 IPv4 和 IPv6 address flush，
再启动 Landscape；未选择接口不执行地址清理，也不写入 Landscape 初始化配置。

## 确认与回滚

向导首次接管和 [`reinit`](reinit.md) 以用户确认的网络计划（`NetworkPlan`）为核对依据。
[空机克隆](../commands/restore.md#空机首次克隆部署)使用 `backup` 模式，仅绑定物理接口身份。
lkit 从本次事务的 `network_takeover.plan` 读取预期值，通过 sysfs 和 `ip` 查询宿主机的实际状态。

1. **应用计划前**，lkit 核对所选物理接口的名称和 MAC，保存网络计划。含 LAN 时还记录
   `br_lan` 是否已存在。首次接管在停止宿主网络服务前保存服务状态和 NetworkManager 活动连接快照，
   并检查 daemon 的恢复能力。
2. **Landscape 启动并通过健康检查后**，事务进入 `awaiting_network_confirmation`，暂不提交安装状态。
   用户应从新网络验证管理入口可达，再执行 `lkit network confirm`。
3. **执行确认时**，lkit 检查期限和主机启动标识，复核接口名称与 MAC，按下表检查地址和桥接成员，
   再核对 Landscape 主进程和服务健康。检查未通过时不接受确认，用户可在期限内排除问题后重试或手动回滚。

| 网络计划 | 确认时核对的网络状态 |
| --- | --- |
| 仅 WAN，静态 IPv4 | WAN 具有计划中的 IPv4 地址和前缀长度 |
| 仅 WAN，DHCP | WAN 已获得 IPv4 地址 |
| 含 LAN | `br_lan` 具有计划中的管理 IPv4 地址和前缀长度，所有选定的 LAN 接口均已加入该桥。额外成员不阻止确认 |
| 空机备份部署 | 复核接口与 MAC、启动标识、确认时限与服务健康，管理入口由用户在恢复的网络上验证 |

空机部署不会根据备份推测接口角色或清空继承地址。应核对宿主原有地址是否仍在使用。
若接管前没有 `br_lan`，服务启动稳定后仅记录成员均为已验证物理接口且只有一个 IPv4 地址的桥。
回滚只在同次启动、桥索引、成员、MAC 和地址均匹配记录时尝试移除该地址。
在记录形成前启动失败、桥已变化或归属不明时，宿主服务仍执行恢复，运行时地址可能残留。
管理网络不可达时可通过[Flare](../flare/README.md)或本地控制台检查并决定是否重启。

仅当向导计划含 LAN 且未配置 WAN IPv4 时，lkit 在上述检查通过后清理 WAN 继承的 IPv4 地址。
随后再次检查期限与主机启动标识，持久化 `finalizing` 后提交。提交后 lkit 不再按该计划持续检查或调整网桥。

## 确认窗口

首次网络接管、重新初始化、从备份部署到空机和已有安装的备份恢复共用确认窗口。
服务启动和健康检查通过、事务进入待确认阶段时开始计时。默认 600 秒。
在 **daemon 的服务环境**中设置 `LKIT_NETWORK_CONFIRM_TIMEOUT_SECS` 可指定 20 至 3600
之间的整数秒数，包含两个端点。空值、带单位或超出范围会使 daemon 报错并以状态码 2 退出。
仅给发起安装或恢复的 CLI 设置变量不会改变 daemon 的配置。

例如，在 systemd 上用 `systemctl edit lkit.service` 配置以下内容，保存后重启
`lkit.service`。20 秒适合自动化测试，远程操作应为重连、核对业务和确认留出时间。

```ini
[Service]
Environment=LKIT_NETWORK_CONFIRM_TIMEOUT_SECS=20
```

新配置只影响新事务。以 `lkit network status` 或控制台显示的截止时间为准。
到期未确认或确认前主机重启会触发自动回滚，daemon 自身重启沿用原期限。
截止时间决定何时停止接受确认，回滚由 daemon 检查到期后执行，恢复服务还需要额外时间。
向导首次接管前若没有 `br_lan`，同次开机内回滚时 lkit 会尝试移除该桥上本次配置的管理 IPv4 地址，并恢复宿主网络服务。
回滚失败时保留 `rolling_back` 并重试。已进入 `finalizing` 的事务继续提交。
新事务不创建专属恢复 unit，旧事务的 systemd 恢复 unit 在处理完成时清理。

## systemd-networkd 接管

networkd 主服务、netlink/varlink 等配套 socket、wait-online 服务及模板构成接管组，
模板使用 unit 文件状态查询，不作为运行实例启停；已加载的 wait-online 实例逐个保存，支持 systemd 的 `\xHH` 转义实例名。
不存在的单元跳过。整组运行状态和启用状态先写入事务，再将整组 mask，最后停止。
接管保留启动链接和 `.network`/`.netdev` 配置，不调用 networkd 的 disable/enable，
避免 `Also=` 连带改变 socket、网络生成器和 wait-online 的启用配置。

回滚仅删除指定单元指向 `/dev/null` 的 mask 并执行 daemon-reload，不调用会连带
清理链接的 `systemctl unmask`。mask 被外部改成其他链接或文件时拒绝覆盖，保留事务。
状态保存时检查 mask 路径；同名本地 unit 文件或非 mask 链接会在停止服务前被拒绝，
避免覆盖自定义 unit。
先解除整组屏蔽，再恢复原本运行的单元，随后停止原本不运行的单元，并还原
原有 persistent/runtime mask。只有 mask、没有底层 unit 文件的单元也恢复原始屏蔽，
已停止或不存在的运行实例不执行 stop。恢复可重复执行；任何失败保留事务供 daemon 重试。
确认后整组保持停用和屏蔽。此支持限定 systemd 后端；OpenRC/SysVinit 不自动接管
名为 systemd-networkd 的自定义服务脚本。

## NetworkManager 连接恢复

活动的 NetworkManager 必须提供可用的 `nmcli`。接管前保存非 loopback 活动连接的
UUID、接口、物理接口永久 MAC，以及当时具备的 IP 地址族和默认网关。回滚按 UUID 显式
激活原连接，并检查绑定接口、地址族和默认网关；DHCP 租约地址允许变化。接口被替换、
连接被删除或连接尚未恢复时，事务保持 `rolling_back`，daemon 重试，不宣告回滚完成。
只恢复服务进程的 active 状态不能代替连接校验。Flare 所需的网卡拉起保留，
NetworkManager 不依赖对提前收到 IPv6 RA 的接口自动选对连接。
systemd 的 `NetworkManager.service` 与 OpenRC/SysVinit 的对应脚本别名使用相同的
连接保存和恢复规则；任何已发现的活动别名都要求连接快照。

旧事务缺少新快照标识时按原启用状态恢复服务；未记录的自定义启动链接无法重建。
缺少连接快照时输出需要人工核验连接的提示；
不推断或激活无法证明属于原部署的连接。
