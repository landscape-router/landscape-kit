# 网络重配置(reinit)

`lkit reinit` 对已接管宿主网络的 systemd、OpenRC 或 SysVinit 安装重新收集 WAN/LAN 计划并重建配置。接口
发现、交互选择与确认机制复用[网络接管](takeover.md),差异只在本页描述。

## 使用边界

按接口接管的安装要求重新选择相同 WAN 和 LAN，保留原管理器与首次安装的恢复快照。可以修改地址与 DHCP 范围。
更换网卡、交换 WAN 和 LAN，或原管理器重新接管了所选接口时，lkit 会在停止 Landscape 前拒绝重配。

- 只接受已提交、受支持服务后端 且宿主网络服务已被接管的安装;未接管时
  返回参数错误,reinit 不负责首次接管;
- 网卡始终由用户重新选择,lkit 不按默认路由或接口名自动决定 WAN/LAN;无线、loopback
  和虚拟接口不列入选择;
- reinit 不停止、不重新 disable/mask 宿主网络服务(它们维持已接管状态),由 daemon 管理
  确认期限与重启恢复(确认窗口与首次接管一致);
- 与首次接管相同,reinit 不收集 PPPoE 用户名、密码或 MTU,不卸载任何软件包。

## 网络计划收集

与 `lkit install --takeover-network` 完全一致:

- CLI 通过 `discover` + 交互提示选择 WAN,再从剩余接口选择零个或多个 LAN;未选择 LAN
  时按 WAN-only 处理;
- 静态信息完整时使用所选 WAN 发现顺序中的首个 IPv4/prefix 与首个默认网关生成静态
  WAN,任一缺失时生成 DHCP WAN;多网口默认管理地址 `192.168.10.1/24`，默认 DHCP 范围
  按管理子网推导为左闭右开区间（默认网段为 `[192.168.10.100, 192.168.10.255)`，结束地址不参与分配），均可交互修改，规则见[网络接管](takeover.md#多网口)。
- 向导结束前显示完整计划摘要并要求确认;控制台复用相同的 NetworkWizard。

## 新配置生成

生成 `landscape_init.toml` 时，`version` 必须等于当前活动版本。

- 活动版本 ≥ `0.25.1` 时，lkit 与首次安装共用[配置生成接口](../interaction/initialization-and-credentials.md)。
  活动版本的 `landscape-webserver config --stdout` 接收管理员凭据、网络拓扑、
  地址、DHCP 范围与租期（43200 秒）、适用的静态映射和 `--enable firewall --disable nat`。
- 已有部署的活动版本低于 `0.25.1` 时，由 lkit 使用 `LandscapeInit` 生成旧格式配置。
  适用范围见[配置结构的直接依赖](../deployment/landscape-boundary.md#配置结构的直接依赖)。

两条路径都按以下规则重建配置。

- 凭据:用户重新输入的 admin 用户与密码;
- 网络实体:WAN 物理接口与静态 IPv4/prefix/网关或 DHCP client、WAN route、Landscape
  firewall,静态 WAN 下 TCP 22 和 6443 到 `Local` 的静态映射;RoutedLan 额外创建
  `br_lan`、LAN DHCP 与 LAN route;只有 `br_lan` 的 zone type 为 `lan`,所选 LAN 物理
  接口的 zone type 为 `undefined`,仅通过 controller(上游)关联到 `br_lan`;
- 除以上实体外的全部配置清空,由 Landscape 重建数据库;自签名证书等派生资产由
  Landscape 重新生成。

## `br_lan` 与地址清理

Landscape 按新配置创建或清理网桥、同步成员。已有 `br_lan` 不阻止重新初始化。启动新配置前，lkit 只清理本次选中的
LAN 物理接口上的 IPv4 和 IPv6 地址，不修改其他接口的地址。

确认时 lkit 按新计划核对实际网络状态。只有含 LAN 且未配置 WAN IPv4 的计划，才会在确认检查
通过后清理 WAN 继承的 IPv4 地址。各网络模式的核对规则见[网络接管](takeover.md#确认与回滚)。

## 确认与回滚

重配置可能使 SSH 断线。即使管理地址不变，也需要用户确认连通性。

- 停止服务前保存网络计划和恢复依据，检查 daemon 可用。启动并通过健康检查后保存待提交状态，进入 `awaiting_network_confirmation`。
- `lkit network status` 显示事务阶段、新管理地址与确认截止时间。
- `lkit network confirm` 复核网络、进程和健康状态，确认仍在有效期内且主机未重启后，持久化 `finalizing` 并提交安装状态。
- [确认窗口](takeover.md#确认窗口)内未确认、确认前主机重启或用户执行 `lkit network rollback` 时，lkit 停止 Landscape，
  恢复旧 `data/` 和原服务状态。原本运行的服务按旧配置启动并接受健康检查，网桥由 Landscape 接管。
  原本停止的服务保持停止，此时不保证网络可达。开机启动设置保持不变。
- 回滚成功后事务标记为 `rolled_back`。中断时，daemon 继续完成 `rolling_back` 或 `finalizing`，
  不撤销已接受的确认。判定规则见 [daemon 恢复契约](daemon-recovery.md#确认与恢复)。

## 边界

- 等待确认期间不能再次执行 `reinit` 或启动其他需要修改部署的工作流。
- 重配置默认创建保护 `.lkb`。指定 `--allow-no-backup` 后，创建失败时仍可继续。
  事务回滚使用保留的旧 `data/`。重配置提交后，如需恢复被清空的非网络配置，可用 `lkit restore` 恢复已成功创建的保护备份。
