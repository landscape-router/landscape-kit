# Landscape 升级时安装盘空间不足

## JNY-23

**0.28.2 升级到 0.28.3 时安装盘写满，原服务继续运行，释放空间后重试成功**

- 测试层：CI Debian/systemd QEMU、生产 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-23.sh)、[磁盘与事务断言](../../../../scripts/qemu/network/compat_23.py)、[LAN 业务检查](../../../../scripts/qemu/network/journey.py)、[切换事务规则](../../../deployment/transactions-and-recovery.md#daemon-switch-事务)
- 说明：在一次性来宾的 `/srv/landscape` 安装并确认 0.28.2。LAN 客户端写入 DNS 重定向
  和 DHCP 配置，保存业务基线。通过 lkit 创建并校验手动备份，记录备份 ID 和整包 SHA-256。
- 说明：核对来宾标记、主机名和设备号，确保根文件系统和 lkit 状态位于 `/dev/vda`，
  安装目录、版本目录和数据库位于独立挂载到 `/srv` 的 4 GiB `/dev/vdb`。仅在该安装盘上
  独占创建占位文件，用 `posix_fallocate` 预留实际磁盘块，扣除 ext4 内部保留簇后
  给 root 留出约 8 MiB。执行 `lkit switch --version 0.28.3`，要求退出码为 1、错误包含
  `ENOSPC` 对应的 `os error 28`，系统盘仍有充足空间。
- 说明：核对切换事务从 `preparing` 直接进入 `failed`、安装盘工作区已清理、目标版本未发布。
  安装状态、`current` 和服务主进程 PID 保持不变。占位文件仍在时核验官方 0.28.2 后端和
  静态包，从 LAN 登录、访问前端、比对配置与导出内容并查询 DNS。
- 说明：核对占位文件 inode 后删除该文件，确认空间回收并重试升级。原事务保持失败，
  新事务提交 0.28.3，产生独立且可校验的 0.28.2 自动保护备份。核验官方版本和同一 LAN
  业务基线。失败和重试成功后均检查 SQLite 文件 inode、只读 `PRAGMA quick_check`、
  旧手动备份摘要及 `lkit backup verify` 结果。
- 缺口：仅覆盖独立安装盘在准备候选版本时空间不足。系统盘和备份所在文件系统不注入故障。
