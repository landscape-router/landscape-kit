# 空机恢复后的 systemd 服务修复

## JNY-43

**用户确认空机恢复后修复直接指向安装盘的服务链接，整机重启后继续使用原有 LAN 业务**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-43.sh)、[服务偏差和修复断言](../../../../scripts/qemu/network/compat_43.py)、[空机恢复](../../../../scripts/qemu/network/custom.sh)、[启动副本与进程](../../../../scripts/qemu/network/upgrade-guest.py)、[SQLite 和租约](../../../../scripts/qemu/network/redeploy_guest.py)、[LAN 业务](../../../../scripts/qemu/network/journey.py)、[服务定义修复](../../../commands/repair.md#服务定义修复)
- 说明：源机配置两条 DNS 重定向和 DHCPv4 地址池，创建并验证备份。目标机使用全新的系统盘和
  安装盘恢复至 `/srv/landscape`，通过 LAN 执行 `lkit network confirm`，核对源机业务。
- 说明：将 `landscape-router.service` 的 systemd 注册链接和 `multi-user.target.wants` 启动链接
  改为直接指向安装盘上的受管原件。执行 `systemctl daemon-reload`，核对 PID 1 加载的文件路径。
  保留原件、安装状态和接管事务，执行一次 `lkit repair service`。要求产生独立且已提交的
  `repair_service` 事务，安装状态指向它，原接管事务保持不变。修复期间 Landscape 的 PID、
  进程启动时间、运行和启用状态均须保持不变。
- 说明：修复后和整机重启后，注册与启动链接均须指向系统盘上的受管副本。核对副本来源、摘要、
  挂载依赖和启动检查，确认 systemd 已加载该副本，lkit 与 Landscape 均已启用并运行。
  核对原后端、恢复时记录的前端归档摘要、首页、配置文件、初始化文件和 SQLite 业务数据。
- 说明：两次检查均核对原网卡绑定、WAN 地址和默认路由、`br_lan` 成员与管理地址、宿主网络服务
  屏蔽状态。外部客户端用原凭据登录并核对页面、配置导出和两条 DNS 应答，使用新的 DHCP 客户端身份
  获取 OFFER 和 ACK，核对地址池、网关、DNS 和 1800 秒租期。
- 缺口：仅覆盖链接指向本安装受管原件的可修复偏差。原件被篡改或注册链接指向外部文件时的拒绝路径不在本场景内。
