# 保留数据卸载与同机重新部署

## JNY-32

**卸载时保留原数据，拒绝覆盖原目录，使用卸载保护备份在新目录恢复业务**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[虚机编排](../../../../scripts/qemu/network/redeploy.sh)、[卸载与重新部署核验](../../../../scripts/qemu/network/redeploy_guest.py)、[业务基线](../../../../scripts/qemu/network/journey.py)、[DHCPv4 客户端](../../../../scripts/qemu/network/compat_25.py)、[卸载约定](../../../commands/uninstall.md)、[首次克隆部署](../../../commands/restore.md#空机首次克隆部署)
- 说明：在独立安装盘的 `/srv/landscape` 安装并确认 Landscape `0.28.3`。LAN 客户端以管理员登录，
  写入两条 DNS 重定向，调整 DHCPv4 地址池、租期和自定义选项，保存 API 和配置导出基线，
  查询 DNS 并完成 DHCPv4 租约交互。
- 说明：通过 `systemd-run` 在虚机内依次执行卸载、原根恢复和新根恢复。宿主机从串口读取
  命令退出码和阶段标记，即使 SSH 中断也不重复提交。`lkit --non-interactive uninstall --keep-data --yes`
  成功后核对卸载事务、安装状态清理、服务注销和启动副本移除。lkit daemon 保持运行，
  NetworkManager、firewalld 和 systemd-resolved 仍被屏蔽且处于停止状态。
- 说明：比对原数据目录和 SQLite 文件的 inode、初始化配置与锁文件摘要，执行 SQLite 一致性检查，
  只读查询 DNS 与 DHCPv4 记录。停服后记录数据库摘要。按卸载事务的 `backup` 引用核对
  CLI 回执、自动备份标记、版本、文件权限与整包 SHA-256，执行 `lkit backup verify --backup <ID>`，
  核对归档中的官方程序和业务导出。
- 说明：用同一个 ID 执行 `lkit --non-interactive restore --backup <ID> --yes --accept-network-config --install-dir <目录>`。
  指向原目录时必须返回 1 并指出 `data` 已存在，操作、事务和备份清单保持不变。改用不存在的
  `/srv/landscape-redeployed`，核对 daemon 操作使用的备份路径和摘要，首次安装事务进入
  600 秒网络确认窗口，正式安装状态尚未写入。
- 说明：在确认前、按事务 ID 执行 `lkit network confirm` 后和整机重启后，均用原管理员从 LAN
  重新登录，检查前端、API 和导出配置、两条 DNS 应答及 DHCPv4 OFFER/ACK。核对新根的
  systemd 启动副本、运行程序、静态包、初始化配置和独立 SQLite 数据库，检查网桥成员、
  管理地址。原数据、卸载回执及保护备份须保持完整。
- 说明：确认前和真实重启后必须有原 WAN IPv4 与默认网关。备份含静态 `wan_links`，
  但首次克隆的接管计划可能缺少 `wan_ipv4`。此时[确认流程](../../../network/takeover.md#确认与回滚)
  会清理继承的 IPv4。仅在这种计划下，确认后 45 秒仍无 IPv4 和默认路由时，CI 报告警告并继续验证
  整机重启恢复。错误的地址或网关、重启后 WAN 未恢复均判失败。
- 缺口：仅覆盖同机、同版本、双网卡、按托管备份 ID 重新部署。未覆盖跨机迁移或外部文件导入。
