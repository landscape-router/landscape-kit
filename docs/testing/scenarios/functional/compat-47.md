# Landscape 0.29.2 交互式重新初始化

## JNY-47

**已确认的双网卡安装更换管理员和 DHCPv4 地址池，按新 LAN UUID 验证服务并确认重启**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape 0.29.2、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[虚拟机编排](../../../../scripts/qemu/network/compat-47.sh)、[配置、事务和 LAN 断言](../../../../scripts/qemu/network/compat_47.py)、[交互式 PTY](../../../../scripts/qemu/network/compat_15.py)、[保护备份](../../../../scripts/qemu/network/compat_18.py)、[真实 DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[重新初始化规范](../../../commands/reinit.md)
- 说明：候选 lkit 直接安装并确认接管 0.29.2。外部客户端用原管理员登录，通过 LAN UUID 修改 DHCPv4
  服务，将地址池设为 `[192.168.10.140, 192.168.10.160)`，租期 1800 秒。核对实时导出和实际租约，
  使保护备份中的运行配置可与首次安装的初始化文件区分。
- 说明：客户机的 systemd 临时服务在 PTY 内执行一次 `lkit --lang en reinit --admin-user reinit47 --password-file <私有文件>`。
  使用随机新密码，交互选择原 WAN、LAN 物理网卡，保留 `192.168.10.1/24`，输入新地址池
  `[192.168.10.50, 192.168.10.80)`，逐项确认重建、备份和网络确认要求。SSH 断开时只查询执行状态。
- 说明：核对 daemon 操作与事务 ID、600 秒确认窗口和未变的正式安装状态。唯一的受管 `.lkb` 须为私有
  自动保护备份，版本、ID 和整包摘要与事务一致，包内配置保留原管理员、原 LAN UUID 和修改过的地址池及租期。
  旧数据保留在事务目录，重建后的初始化文件摘要、初始化锁和 SQLite 文件身份均与旧数据不同。
- 说明：核对权限为 `0600` 的 `landscape_init.toml`、持久化凭据、物理网卡、WAN 会话、防火墙和真实网桥。
  新 LAN UUID 必须与原值不同。生成配置、SQLite 和 HTTPS 导出中，`br_lan`、未打标签的 LAN 成员和 DHCPv4
  服务须关联同一个新 UUID，无孤立 LAN 服务。按 UUID 读取 DHCPv4 配置和运行状态。
- 说明：待确认时先从 LAN 验证业务，再执行 `lkit network confirm --transaction <ID>`。核对确认和重初始化操作
  均成功、原事务提交、待提交状态清除，按 ID 验证保护备份。确认后和整机重启后复核启动检查、备份摘要和部署身份。
  三个阶段均核对官方后端与静态包、重建数据和新 LAN UUID，验证新管理员登录成功、原凭据返回 HTTP 401、
  HTTPS 首页可用。隔离 TAP 上每次使用新的客户端身份，要求 DHCP OFFER 和 ACK 地址一致且位于新池内，
  租期 43200 秒，网关和 DNS 均为 `192.168.10.1`。
- 缺口：限保留管理地址和物理网卡的双网卡确认路径，未覆盖变更网段、VLAN 或确认前回滚。
