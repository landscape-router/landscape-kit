# Landscape 跨版本直接升级

## JNY-25

**从 0.25.0 直接升级到 0.28.3，验证原库迁移、保护备份和重启后的 LAN 业务**

- 测试层：CI Debian/systemd QEMU/KVM、正式 lkit 与候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[升级与重启](../../../../scripts/qemu/network/compat-25.sh)、[数据库迁移与 DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[业务与保护备份断言](../../../../scripts/qemu/network/compat_16.py)、[版本切换](../../../commands/switch.md)
- 说明：正式 lkit `v0.6.2` 在系统盘的 `/srv/landscape` 安装并确认 Landscape `0.25.0`。
  LAN 客户端通过 API 写入 `upgrade16.lkit.test → 198.51.100.16`，将 `br_lan` 的 DHCPv4
  地址池设为 `[192.168.10.140, 192.168.10.160)`，租期设为 1800 秒。候选 lkit 接管并修复服务后，
  保持原版运行，直接执行一次 `lkit switch --version 0.28.3`，全程只安装这两个版本。
- 说明：在旧版写入后、候选接管后、升级完成后和整机重启后，核对实际运行程序及静态资源摘要，
  用原管理员重新登录，读取 HTTPS 首页、业务 API、DHCP 服务状态和配置导出，查询 LAN DNS 的 A 记录。
  客户端在 QEMU 的 LAN TAP 上以新的客户端身份发送 DHCPDISCOVER 和 DHCPREQUEST，
  OFFER 的地址须在池内，ACK 须确认同一地址。两份报文的服务器标识、网关和 DNS 均须为
  `192.168.10.1`，租期均须为 1800 秒。
- 说明：只读检查 SQLite 的 DNS、DHCP 业务行和数据库 inode，核对初始 TOML 与初始化锁保持原样。
  检查 `seaql_migrations` 保留原记录及时间戳，精确匹配两版间的四条迁移。
  核对旧 WAN 接口的 IPv4 模式、默认路由与防火墙设置迁入 `wan_links`，检查链 ID、
  健康检查字段和 `ddns_jobs.max_ips_per_record`。整机重启后再次比较迁移记录和 WAN 链路标识。
- 说明：安装状态须指向唯一已提交的 `switch`，旧状态快照与接管后的安装状态一致。
  校验事务引用的自动保护备份权限和 SHA-256，执行 `lkit backup verify`，从备份中读取并核对
  原版程序摘要和包含业务编辑的 `0.25.0` 配置。重启后复核同一事务、安装状态和保护备份。
- 缺口：客户端不把租约应用到宿主管理接口，不验证续租。该场景不执行备份恢复。
