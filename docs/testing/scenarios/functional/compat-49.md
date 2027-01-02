# Landscape 0.29.2 同版本原地恢复

## JNY-49

**在已有的官方 0.29.2 上创建手动备份，修改 DNS 和 DHCP，再按备份 ID 恢复并确认重启**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[原地恢复和确认流程](../../../../scripts/qemu/network/compat-49.sh)、[事务、两份备份和数据库断言](../../../../scripts/qemu/network/compat_49.py)、[升级与 LAN 业务核对](../../../../scripts/qemu/network/compat_27.py)、[业务修改及物理接口核对](../../../../scripts/qemu/network/compat_39.py)、[备份和版本校验](../../../../scripts/qemu/network/journey-guest.sh)、[DNS 查询](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[恢复契约](../../../commands/restore.md)
- 说明：按 [JNY-27](compat-27.md#jny-27) 从 0.28.3 升级到 0.29.2 并整机重启。保留系统盘和安装盘，
  创建手动备份，分别按托管 ID 和导出文件校验。核对两份副本字节相同，备份中的 LAN UUID 与迁移结果一致。
- 说明：外部客户端按原规则 UUID 和 LAN UUID 修改 DNS 重定向和 DHCPv4。将 `upgrade27.lkit.test` 的
  A 记录从 `198.51.100.27` 改为 `198.51.100.39`，地址池从 `[192.168.10.140, 192.168.10.160)`
  改为 `[192.168.10.170, 192.168.10.190)`，租期从 1800 秒改为 600 秒，保留 DHCP 选项 66。
  恢复前通过 HTTPS API、实时 TOML 导出、只读 SQLite 和 LAN 报文核对修改已生效。
- 说明：执行一次 `lkit --non-interactive restore --backup <ID> --yes`。恢复事务的源版本和目标版本均为
  0.29.2，输入副本的 SHA-256 须与手动备份相同。600 秒确认窗口内，已提交状态仍指向原升级事务，
  原数据库移入事务工作目录，活动库由手动备份的初始化文件重建。独立的自动保护备份须包含修改后的
  DNS、地址池、租期及原 LAN UUID，确认并重启后仍须按 ID 通过校验。
- 说明：待确认时、按恢复事务 ID 执行 `lkit network confirm` 后及整机重启后，检查同一恢复事务、
  官方后端摘要、初始化文件、LAN UUID、实际桥成员、静态路由及 DHCP 绑定。三次均从外部 LAN 登录，
  核对 API、导出和数据库已恢复原值，查询同一域名仅得到 `198.51.100.27`。每次使用新的客户端身份，
  核对 DHCP OFFER 与 ACK 地址一致且位于原地址池，租期为 1800 秒，网关和 DNS 均为 `192.168.10.1`。
- 缺口：覆盖已升级实例按托管 ID 原地恢复和显式确认。保护备份核对归档内容及完整性，不再执行第二次恢复。
