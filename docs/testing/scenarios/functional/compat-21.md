# Landscape 升级后的原生重新初始化

## JNY-21

**从 0.25.0 升级到 0.25.1 后，用候选 lkit 执行交互式 reinit 并验证重启登录**

- 测试层：Debian/systemd QEMU、正式发布二进制、外部 LAN HTTPS 客户端
- 状态：`部分覆盖`
- 证据：[场景入口](../../../../scripts/qemu/network/compat-21.sh)、[共享重建流程](../../../../scripts/qemu/network/compat-15.sh)、[PTY 与事务断言](../../../../scripts/qemu/network/compat_15.py)、[升级及原生配置断言](../../../../scripts/qemu/network/compat_21.py)、[reinit 契约](../../../commands/reinit.md)、[配置生成分支](../../../../lkit-cli/src/workflows/reinit.rs)
- 说明：lkit `v0.6.2` 在系统盘的 `/srv/landscape` 安装 Landscape `0.25.0` 并确认网络接管。
  候选 lkit 执行 `self install` 和 `repair service`，再用 `switch` 升级至 `0.25.1`。
  核对已提交的升级事务、保护备份引用及当前程序的管理员参数。用原管理员登录，
  核对 `0.25.1` 实时导出的 DHCP 地址池与保留的 `0.25.0` 初始化文件一致。
- 说明：按 [JNY-15](compat-15.md#jny-15) 的方式在来宾机内屏蔽未运行的 networkd 单元，
  通过独立 systemd 服务中的 PTY 执行一次 `lkit reinit`。选择实际 WAN、LAN 接口，
  保留 `192.168.10.1/24`，设置管理员 `reinit21`、随机口令和 DHCP 地址池
  `[192.168.10.121, 192.168.10.181)`。口令文件仅保存在来宾机和宿主私有临时目录中。
- 说明：等待网络确认时，检查已提交状态保持不变，待提交状态及 daemon 操作关联本次重建，
  原数据已移入事务目录。核对本次 `.lkb` 的摘要、自动备份标记和 `0.25.1` 导出的原地址池。
  检查新初始化文件的版本、权限、凭据及网桥成员，以接口和 DHCP 服务的毫秒时间戳识别
  原生生成结果，同时核对 WAN 防火墙、NAT 关闭、DHCP 租期、持久凭据、初始化锁和新 SQLite 数据库。
- 说明：通过外部 LAN 登录新账号，确认旧凭据返回 HTTP 401，`br_lan` 的 DHCPv4 服务运行中，
  实时导出包含新地址池。执行 `lkit network confirm` 后检查事务提交和待提交文件清理，
  用 `lkit backup verify` 验证重建保护备份。整机重启后复核两组凭据、网络、安装状态和官方资产身份。
- 缺口：本场景不验证客户端实际取得 DHCP 租约、跳过保护备份或未确认超时回滚。
