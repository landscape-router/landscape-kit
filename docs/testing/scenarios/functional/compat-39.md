# 跨版本升级后的连续整机恢复

## JNY-39

**A 从 Landscape 0.28.3 升级到 0.29.2，B 空机恢复并修改 DNS 和 DHCP，C 空机从 B 的备份恢复新业务**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[三台虚拟机的编排](../../../../scripts/qemu/network/compat-39.sh)、[业务修改和跨机身份核对](../../../../scripts/qemu/network/compat_39.py)、[升级和空机恢复](../../../../scripts/qemu/network/compat-27.sh)、[迁移、导出和只读数据库断言](../../../../scripts/qemu/network/compat_27.py)、[备份和版本核验](../../../../scripts/qemu/network/journey-guest.sh)、[DNS 查询](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)
- 说明：A 按 [JNY-27](compat-27.md#jny-27) 安装并确认 0.28.3，通过真实 API 配置业务，
  直接切换到 0.29.2，核对迁移、保护备份和整机重启后的业务。宿主机记录迁移后的 LAN UUID
  和物理网卡名称。A 创建并验证手动备份，B 使用全新的系统盘和安装盘导入该文件。
- 说明：B 在待确认时和执行 `lkit network confirm` 并整机重启后，均须从外部 LAN 查到
  `upgrade27.lkit.test → 198.51.100.27`，取得地址池 `[192.168.10.140, 192.168.10.160)`
  内的 1800 秒租约。随后客户端通过 HTTPS 读取最新配置，按原重定向规则 UUID 和 LAN UUID
  分别发出一次 `PUT`，修改 A 记录、地址池和租期，保留 DHCP 选项 66。
- 说明：B 修改后，API、实时 TOML 导出和 SQLite 须包含新值，磁盘上的初始化文件仍与 A 的备份
  逐字节一致。B 创建并验证第二份手动备份。C 使用另一组全新磁盘导入 B 的备份，核对初始化文件
  与第二份备份一致，完成网络确认并整机重启。
- 说明：B 修改后、C 待确认时及确认重启后，外部 LAN 客户端查询同一域名，唯一的 IPv4 应答须为
  `198.51.100.39`。每次使用新的 DHCP 客户端身份在独立 TAP 上获取 OFFER 和 ACK，
  地址须相同且位于 `[192.168.10.170, 192.168.10.190)`，租期为 600 秒，网关和 DNS 均为
  `192.168.10.1`。
- 说明：三台机器按物理 MAC 核对 WAN 和 LAN 接口名称、实际桥成员与 SQLite 绑定。两份备份的
  `lkit-interfaces.json` 及 B、C 的接管计划须匹配实际网卡，WAN 地址和默认网关须可用。
  备份、实时导出和 SQLite 中的 LAN UUID 须与 A 一致，桥成员、DHCP 和静态路由均引用该网络。
- 缺口：仅覆盖相同网卡身份的单 WAN、未打标签的 LAN。网卡 MAC 不匹配时的恢复拒绝见
  [JNY-31](compat-31.md#jny-31)。
