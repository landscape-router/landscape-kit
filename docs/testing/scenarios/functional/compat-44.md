# 空机恢复后在原机全新安装

## JNY-44

**确认 0.28.3 空机恢复，默认卸载后在同一目录从官方仓库安装，确认并重启验证新业务**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[虚机编排](../../../../scripts/qemu/network/compat-44.sh)、[卸载、安装和业务断言](../../../../scripts/qemu/network/compat_44.py)、[空机恢复](../../../../scripts/qemu/network/custom.sh)、[交互安装](../../../../scripts/qemu/network/initial_timeout.py)、[保护备份内容](../../../../scripts/qemu/network/compat_17.py)、[LAN API 和 DNS](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)
- 说明：源机安装并确认官方 0.28.3，配置两条 DNS 重定向、DHCPv4 地址池、租期和选项 66，
  创建并导出手动备份。目标机用全新系统盘和安装盘从文件恢复，确认接管，再从 LAN 核对原业务。
  后续操作保留目标机的两块磁盘和 `/srv/landscape` 安装路径。
- 说明：虚机内的 systemd 临时单元执行一次 `lkit --non-interactive uninstall --yes`，核对安装状态、
  程序、服务注册和整个数据目录已清除，daemon 仍运行。按卸载回执验证自动保护备份的 ID、
  权限、版本和 SHA-256，执行 `lkit backup verify --backup <ID>`，比对程序、前端入口及卸载前的 DNS 和 DHCP 导出。
- 说明：[卸载](../../../commands/uninstall.md#卸载前检查)保留宿主网络接管，NetworkManager、firewalld
  和 systemd-resolved 仍被屏蔽并停止。为从官方仓库下载，模拟用户在本机控制台按此虚机的
  QEMU 用户模式网络配置 WAN `10.0.2.15/24`、网关 `10.0.2.2` 和 DNS `10.0.2.3`，
  验证可解析 `api.github.com`。这些地址仅适用于此隔离环境。LAN 由 Landscape 配置。
- 说明：同一临时单元在独立 PTY 中运行 [`lkit install`](../../../commands/install.md)，指定
  `--version 0.28.3 --install-dir /srv/landscape --takeover-network` 和新的管理员密码文件。
  宿主机从串口等待结果，断线不重发。核对独立的 `install` 操作、官方二进制和静态包、
  路由式 LAN 计划、600 秒确认窗口和正式状态缺失。LAN 客户端用新密码登录，验证前端、
  默认地址池 `[192.168.10.100, 192.168.10.255)` 和实际租约，确认旧 DNS 规则与 DHCP 自定义选项均未继承。
- 说明：从 LAN 按新事务 ID 执行 `lkit network confirm`，通过 HTTPS 写入
  `fresh44.lkit.test → 198.51.100.44`、地址池 `[192.168.10.170, 192.168.10.190)` 和 600 秒租期。
  写入后和整机重启后核对 API、实时 TOML、只读 SQLite、外部 DNS 应答和 DHCP OFFER/ACK，
  检查 WAN、桥成员及服务自启动。重启后按 ID 再次验证卸载保护备份，按文件验证原导入备份，
  并用源机配置基线核对宿主机保存的原始文件。
- 缺口：仅覆盖双网卡、同版本、同目录的默认卸载和在线安装。保留数据并从保护备份部署到新目录见
  [JNY-32](redeploy.md#jny-32)。
