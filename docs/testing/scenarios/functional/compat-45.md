# 空机恢复后选择另一份历史备份

## JNY-45

**目标机从较新备份首次部署并确认，再在同一安装上恢复较旧备份**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[双机编排](../../../../scripts/qemu/network/compat-45.sh)、[备份身份、事务和资产核对](../../../../scripts/qemu/network/compat_45.py)、[备份和恢复命令](../../../../scripts/qemu/network/journey-guest.sh)、[空机确认](../../../../scripts/qemu/network/custom_guest.py)、[业务快照与 DNS](../../../../scripts/qemu/network/journey.py)、[保护备份](../../../../scripts/qemu/network/compat_18.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[恢复命令规范](../../../commands/restore.md)
- 说明：源机确认安装后，通过 HTTPS 配置 DNS 和 DHCPv4，生成较旧的手动备份。修改业务后再创建较新备份。
  每份导出文件都须与对应的受管备份逐字节一致。宿主机将两份文件分别与 `expected.json` 和
  `mutated.json` 核对，要求创建时间递增、备份 ID 和整包 SHA-256 不同、导出业务确有差异。
  备份及快照只存放在私有测试目录。
- 说明：较旧配置中，`restored-a.lkit-journey.test` 和 `restored-b.lkit-journey.test` 分别指向
  `198.51.100.41` 和 `198.51.100.42`，地址池为 `[192.168.10.140, 192.168.10.160)`，
  租期 1800 秒，包含 DHCP 选项 66。较新配置将第一条记录改为 `198.51.100.99`，删除第二条，
  创建 `later.lkit-journey.test → 198.51.100.88`，地址池改为 `[192.168.10.170, 192.168.10.190)`，
  租期 600 秒，清空自定义选项。
- 说明：目标机使用全新的系统盘和安装盘，通过 WAN 接收较新文件。执行
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
  核对 `bootstrap` 操作的文件摘要和网络计划、`install` 事务、实际网卡绑定及 WAN 默认路由。
  确认前正式安装状态文件须不存在。按事务 ID 确认并整机重启后，核对较新业务仍可用。
- 说明：保留目标机两块磁盘和较新文件，通过 LAN 传入较旧文件，在已有安装上执行
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/journey/original.lkb --yes`。
  `restore` 事务须引用较旧备份的 ID、整包摘要和事务内副本。待确认时，正式安装状态仍逐字节匹配
  首次部署的提交，运行中的业务已切换到较旧配置。目录中唯一的受管备份须是独立的自动保护备份，
  其业务导出、后端和首页匹配较新部署。确认及整机重启后，保护备份引用和摘要保持不变，按 ID 验证成功。
- 说明：两次恢复均核对 600 秒确认窗口，通过 LAN 验证后执行 `lkit network confirm --transaction <ID>`，
  检查相应操作成功、原事务提交、待提交文件清除。待确认、确认后和整机重启后三个阶段均按此次选中的
  备份核对初始化 TOML、运行中的后端、首页及备份内重新打包的 `static.zip`。外部客户端重新登录，
  核对 HTTPS 首页、实时配置导出、DNS 规则和实际 A 记录应答。每次使用新的客户端身份在隔离 TAP 上
  获取 DHCP OFFER 和 ACK，核对地址一致且在对应地址池内、租期正确、网关和 DNS 均为 `192.168.10.1`。
- 缺口：限相同网卡身份、相同 Landscape 版本的两份外部手动备份。未覆盖跨版本历史恢复或恢复过程中断电。
