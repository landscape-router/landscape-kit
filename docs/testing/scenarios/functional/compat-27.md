# Landscape 跨版本数据库迁移

## JNY-27

**候选 lkit 将正式 Landscape 0.28.3 直接升级到 0.29.2，核对原库业务数据、保护备份和整机重启后的服务**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[安装、切换和重启](../../../../scripts/qemu/network/compat-27.sh)、[业务和迁移断言](../../../../scripts/qemu/network/compat_27.py)、[正式版本身份](../../../../scripts/qemu/network/journey-guest.sh)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[保护备份引用](../../../../scripts/qemu/network/compat_18.py)、[上游迁移清单](https://github.com/ThisSeanZhang/landscape/blob/v0.29.2/landscape-database/migration/src/lib.rs)
- 说明：候选 lkit 在 `/srv/landscape` 安装并确认 `0.28.3`。LAN 客户端通过该版本的 HTTPS API
  创建流 27，匹配 `192.168.10.227/32`，以权重 7 引用真实 WAN 链路。该流关联
  `203.0.113.0/24` 目标 IP 规则和带独立上游的 `flow27.lkit.test` DNS 规则。
  客户端还创建 DNS 重定向，配置静态路由和带选项 66 的 DHCP 地址池。仅旧版本接受配置写入。
- 说明：执行一次 `lkit switch --version 0.29.2`。旧版写入后、升级后和整机重启后均核对运行程序、
  静态资源摘要、原管理员登录、HTTPS 首页、API 及 TOML 导出版本与业务字段。检查 WAN、IPv4、
  防火墙和 DHCP 的运行状态。在 LAN 上查询 `upgrade27.lkit.test → 198.51.100.27`，
  从独立 TAP 获取 DHCP OFFER 和 ACK，核对地址位于 `[192.168.10.140, 192.168.10.160)`，
  网关及 DNS 为 `192.168.10.1`，租期为 1800 秒。
- 说明：只读检查 SQLite 一致性、数据库 inode、初始 TOML 和初始化锁。保留旧迁移及其时间戳，
  精确匹配两版间的 16 条迁移。将 `wan_links.session` 内的协议、IPv4 和 PD 与旧列逐项比较，
  核对 PD 默认路由为真、VLAN 为 `none`，链路 UUID、链 ID、挂载接口和服务配置不变。
  检查流的 `balance_mode` 为 `dst_ip`，目标 IP 和 DNS 规则的 `qos` 均为 SQL NULL，
  保留规则标识、匹配条件、优先级、标记、出口和上游引用。
- 说明：核对物理接口类型转为带标签的 JSON，生命周期为 `external`。原 `br_lan` 桥成员
  作为未打标签的端口绑定到 LAN 网络。DHCP 和从旧路由数组拆出的 `198.18.27.0/24`
  静态路由共同引用该网络 UUID，下一跳为 `192.168.10.254`。重启后复核 LAN 和路由 UUID。
- 说明：安装状态指向唯一已提交的切换事务，事务保留原安装状态快照。验证自动保护备份的权限、
  摘要、版本及 `lkit backup verify` 结果，在来宾机内检查旧版程序和包含上述写入的导出配置。
  重启后复核事务、安装状态、保护备份和迁移时间戳。
- 说明：从升级并重启后的 0.29.2 创建备份，导入两块全新虚拟磁盘，物理接口身份保持一致。
  待确认时和确认重启后逐字节核对初始化文件，验证 LAN UUID 与 DHCP、静态路由绑定，检查
  真实管理登录、WAN 与网关、流规则、DNS 回答和 DHCP 租约。
- 缺口：覆盖未打标签的单 WAN，不验证带标签的 VLAN 流量、多出口调度、QoS 整形或静态路由转发。
  独立 DNS 上游仅用于检查配置引用。
