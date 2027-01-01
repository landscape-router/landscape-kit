# 跨版本升级后的配置恢复

## JNY-28

**从 0.25.0 直升 0.28.3 并修改业务，再用本次升级的自动保护备份恢复 0.25.0**

- 测试层：CI Debian/systemd QEMU/KVM、正式 lkit 与候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[恢复和确认流程](../../../../scripts/qemu/network/compat-28.sh)、[备份来源、数据库与 LAN 断言](../../../../scripts/qemu/network/compat_28.py)、[JNY-25 直接升级](compat-25.md)、[恢复契约](../../../commands/restore.md)
- 说明：复用 JNY-25，由正式 lkit `v0.6.2` 安装并确认 Landscape `0.25.0`，通过 API 配置 DNS 重定向和 DHCPv4。
  候选 lkit 接管、修复服务并直升 `0.28.3`。核对原库迁移、旧业务、实际运行版本和本次 `switch` 的保护备份。
- 说明：在 `0.28.3` 将 `upgrade16.lkit.test` 的 A 记录从 `198.51.100.16` 改为 `198.51.100.28`，
  将 `br_lan` 地址池从 `[192.168.10.140, 192.168.10.160)` 改为 `[192.168.10.170, 192.168.10.190)`，
  租期从 1800 秒改为 600 秒。先通过 SQLite、API、配置导出和 LAN 报文验证改动已生效。
- 说明：从已提交的升级事务读取自动保护备份 ID，执行一次 `lkit --non-interactive restore --backup <ID> --yes`。
  核对恢复事务中的目标 ID、SHA-256、实际输入副本和独立的 `0.28.3` 保护备份。
  在 600 秒网络确认窗口内，已提交状态仍指向升级事务，待提交状态和运行进程对应 `0.25.0`。
- 说明：检查已迁移的数据库被移入事务目录，活动库由备份中的初始化配置重建。
  只读检查 SQLite 一致性、原版迁移集合、旧 WAN 模式、默认路由、防火墙及 DNS、DHCP 业务行。
  确认库中没有 `wan_links` 表和 `ddns_jobs.max_ips_per_record` 列。核对备份内的程序、静态压缩包和初始化 TOML 摘要。
- 说明：确认前用原管理员从 LAN 重新登录，检查 HTTPS 首页、API、配置导出、DNS 应答和 DHCP OFFER/ACK 的地址、
  网关、DNS 与租期均符合原业务。按恢复事务 ID 执行 `lkit network confirm --transaction <ID>`。
  提交后及整机重启后复查同一事务、服务、重建的数据库、初始化锁和 LAN 业务。
- 缺口：`.lkb` 恢复配置，场景不要求还原原始 SQLite 文件字节、原迁移时间戳、日志或历史租约。客户端不把租约应用到宿主管理接口。
