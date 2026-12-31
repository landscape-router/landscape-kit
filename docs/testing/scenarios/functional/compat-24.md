# Landscape 跨版本 DHCPv4 获租和续租

## JNY-24

**外部 LAN 客户端在升级和保护备份恢复前后实际获取并续租 IPv4 地址**

- 测试层：CI 真实 Debian/systemd QEMU、生产构建的 lkit、官方 Landscape、独立 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-24.sh)、[DHCPv4 客户端](../../../../scripts/qemu/network/compat_24.py)、[业务配置](../../../../scripts/qemu/network/journey.py)、[保护备份断言](../../../../scripts/qemu/network/compat_18.py)、[恢复契约](../../../commands/restore.md)
- 说明：在 0.28.2 配置 `br_lan`，升级至 0.28.3，核对两阶段下发的租期均为 1800 秒，
  选项 66 为 `boot.lkit-journey.test`。随后通过 API 将租期改为 600 秒并清空自定义选项，
  再次获租和续租，验证短租期生效，选项 66 消失。
- 说明：从已提交的升级事务定位并校验 0.28.2 自动保护备份，按 ID 恢复，核对恢复事务引用的
  备份 ID 和 SHA-256。待确认时先验证原始配置、1800 秒租期和选项 66，按事务 ID 执行
  `network confirm`。确认提交和官方 0.28.2 运行身份后，再次获租和续租。
- 说明：每个阶段从同一独立客户端 MAC 广播 DISCOVER，按 OFFER 指定地址和服务器发出 REQUEST，
  收到 ACK 后换用新事务 ID，以租得地址作为源地址和 `ciaddr` 向服务器单播 REQUEST，
  省略选项 50 和 54，要求单播 ACK 保留原地址。核对每个 OFFER 和 ACK 的事务 ID、客户端 MAC、
  地址池（192.168.10.140 至 192.168.10.159）、掩码（/24）、服务器、网关和 DNS（均为
  192.168.10.1）、租期和选项 66。NAK、超时或字段不符均失败。
- 说明：客户端只绑定本次 QEMU 的独立 TAP `lkitlan0`，在链路层应答来宾对租得地址的 ARP
  查询。宿主机不配置租得地址，不改默认路由、DNS 或物理网卡。日志只记录阶段和获租摘要。
- 缺口：仅覆盖该版本对的 IPv4 动态租约。客户端主动提前续租，未等待 T1、T2 或租约到期，
  也未验证跨版本保留在用租约。
