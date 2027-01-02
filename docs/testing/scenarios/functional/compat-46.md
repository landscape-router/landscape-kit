# 官方 Landscape 0.29.2 空机安装

## JNY-46

**在 Debian 空机直接安装 0.29.2，从 LAN 确认接管并验证整机重启后的 DNS 和 DHCP**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[虚机编排](../../../../scripts/qemu/network/compat-46.sh)、[安装、数据库和业务断言](../../../../scripts/qemu/network/compat_46.py)、[交互接管和重启](../../../../scripts/test-qemu-network-takeover.sh)、[官方版本摘要](../../../../scripts/qemu/network/compat-releases.json)、[进程身份](../../../../scripts/qemu/network/journey-guest.sh)、[数据库迁移清单](../../../../scripts/qemu/network/compat_27.py)、[LAN 登录和 DNS](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)
- 说明：使用全新系统盘和独立的 `/srv` 安装盘。确认安装目录和正式安装状态均不存在后，
  通过 WAN 执行 [`lkit install`](../../../commands/install.md)，指定
  `--version 0.29.2 --install-dir /srv/landscape --takeover-network`、管理员和密码文件。
  在 600 秒确认窗口内核对唯一安装事务、daemon 操作、待提交状态和实际网络计划。
  核验运行中的后端、官方验证记录、前端压缩包摘要和 `current` 目标。
- 说明：检查权限为 `0600` 的 `landscape_init.toml` 中的管理员凭据、物理接口生命周期、
  静态 WAN 会话、防火墙与 NAT 设置。对照 LAN 上的实时导出、服务 API 和只读 SQLite，
  核对 WAN UUID、`br_lan` 的 LAN UUID、未打标签的物理成员和 DHCP 绑定。检查数据库完整性、
  0.29.2 迁移记录、真实桥成员、管理地址 `192.168.10.1/24`、WAN 地址和默认路由。
- 说明：确认前从外部 LAN 用安装凭据登录 HTTPS，访问首页，验证默认地址池
  `[192.168.10.100, 192.168.10.255)` 和 43200 秒租期。按该事务 ID 执行
  `lkit network confirm`，核对安装及确认操作成功、正式状态提交、待提交文件清除。
  通过 HTTPS 创建 `fresh46.lkit.test → 198.51.100.46`，按 LAN UUID 更新 DHCP 地址池为
  `[192.168.10.160, 192.168.10.180)`，租期为 900 秒。
- 说明：写入后和整机重启后均重新核对 API、实时导出、SQLite 和外部 DNS A 应答。
  三个阶段分别用新的客户端身份在隔离 TAP 上验证 DHCP OFFER 和 ACK 的地址、网关、DNS 及租期。
  重启后核对启动 ID 变化、两个 systemd 服务自启、接管服务屏蔽状态和 `lkit network startup-check`，
  比对初始 TOML 摘要、初始化锁和数据库 inode、迁移时间戳。重启后不重发业务写入。
- 缺口：仅覆盖双网卡、单 WAN、未打标签 LAN 的在线安装。DNS 使用本地重定向，未验证上游解析或公网转发。
