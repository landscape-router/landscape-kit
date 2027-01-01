# 从旧版备份恢复后跨版本升级

## JNY-41

**A 备份官方 Landscape 0.28.3，B 空机恢复并确认网络后升级到 0.29.2，整机重启后复核迁移和保护备份**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[两台虚拟机的编排](../../../../scripts/qemu/network/compat-41.sh)、[恢复及升级身份核验](../../../../scripts/qemu/network/compat_41.py)、[空机部署](../../../../scripts/qemu/network/compat-27.sh)、[业务与数据库迁移](../../../../scripts/qemu/network/compat_27.py)、[版本与手动备份校验](../../../../scripts/qemu/network/journey-guest.sh)、[网络确认](../../../../scripts/qemu/network/custom_guest.py)、[保护备份引用](../../../../scripts/qemu/network/compat_18.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)
- 说明：A 在 `/srv/landscape` 安装并确认 0.28.3，按 [JNY-27](compat-27.md#jny-27) 通过 HTTPS
  写入加权出口流、目标 IP 规则、独立 DNS 上游、DNS 规则和重定向、静态路由及带选项 66 的 DHCP
  地址池。A 创建手动备份，按文件和备份 ID 分别验证，核对私有权限和两份文件的字节一致性。
- 说明：B 使用全新的系统盘和安装盘，保留相同的物理网卡名称和 MAC。宿主机只向 B 传入外部
  `.lkb`。在 600 秒网络确认窗口内，核对文件摘要、部署请求、接管计划与唯一待确认安装事务，
  此时安装状态尚未提交。核对网卡、实际桥成员、WAN 地址和默认网关，完成 LAN 业务检查后，
  使用该事务 ID 执行 `lkit network confirm`。
- 说明：待确认时和确认后，B 的初始化 TOML、后端和前端压缩包须与备份一致。后端摘要匹配
  官方 0.28.3，外部导入的验证状态为 `unverified`，前端来源为 `backup`。前端摘要取自备份
  根据 A 的在线页面重新打包的 `static.zip`。确认后记录 B 本机的安装状态、SQLite inode、
  业务行、迁移时间戳、初始化文件和锁，作为原地升级基线。
- 说明：B 执行一次 `lkit switch --version 0.29.2`，使用默认的官方摘要在线探测。检查运行程序、
  前端及安装状态的官方身份。SQLite 保留原有迁移和时间戳，两版间的 16 条迁移精确匹配。
  核对 WAN 会话、PD 默认路由、VLAN、流负载均衡模式、QoS 默认值和物理接口生命周期。
  `br_lan` 的未打标签成员、DHCP 和拆出的静态路由须引用同一 LAN UUID。
- 说明：切换事务须保留 B 已确认的状态快照，引用独立于 A 手动备份的 0.28.3 自动保护备份。
  检查权限、摘要、版本、后端验证记录、实际二进制和导出业务配置，执行 `lkit backup verify`。
  整机重启后复核启动 ID、服务、安装状态、切换事务、保护备份、数据库、迁移时间戳和 LAN、路由 UUID。
- 说明：A 写入后以及 B 待确认、确认后、升级后和重启后，外部 LAN 均使用原管理员登录，
  核对首页、API、实时 TOML 导出和 WAN 配置，查询 `upgrade27.lkit.test → 198.51.100.27`。
  每轮使用新客户端身份在独立 TAP 上获取 DHCP OFFER 和 ACK，地址须位于
  `[192.168.10.140, 192.168.10.160)`，租期为 1800 秒，网关和 DNS 均为 `192.168.10.1`。
- 缺口：仅覆盖相同网卡身份的单 WAN、未打标签的 LAN 和在线升级。独立 DNS 上游和静态路由
  只验证配置与绑定，不验证上游解析或实际转发。
