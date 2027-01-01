# 空机恢复时的物理网卡校验

## JNY-31

**目标机网卡同名但 LAN MAC 不同，恢复有效备份时拒绝接管并保留两机现场**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[双机编排](../../../../scripts/qemu/network/compat-31.sh)、[网卡与现场检查](../../../../scripts/qemu/network/compat_31.py)、[备份与业务校验](../../../../scripts/qemu/network/journey.py)、[空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)
- 说明：源机安装并确认 Landscape `0.28.3`，LAN 客户端写入 DNS 重定向和 DHCPv4 配置。
  用 `lkit backup create` 创建手动备份，按 ID 和外部文件分别校验。核对归档中的官方程序、
  导出配置和校验和，记录整包 SHA-256，正常关闭源机。备份和业务快照只保存在私有临时目录。
- 说明：目标机使用全新的系统盘和安装盘，只安装候选 lkit 的 daemon。核对两机物理接口名相同、
  WAN MAC 相同，LAN MAC 从 `52:54:00:12:34:02` 变为 `52:54:00:12:34:31`。核对传入的原备份
  整包摘要并执行 `lkit backup verify --file`。通过 WAN SSH 执行一次
  `lkit --non-interactive --lang en restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`，
  必须返回 1，错误须指明 LAN 接口名及变更前后的 MAC。
- 说明：拒绝前后检查目标机没有 Landscape 安装目录、安装状态、服务单元、事务或 `br_lan`，
  daemon 操作记录清单和输入文件摘要不变。检查 NetworkManager 的 WAN 连接、配置文件、
  IPv4 地址和路由、解析器配置，以及 NetworkManager、firewalld、systemd-resolved 和 lkit
  服务的运行实例和启用状态，再通过 WAN 新建 SSH 连接。
- 说明：关闭目标机，使用源机原来的两块磁盘和网卡冷启动。核对启动 ID 变化、安装状态摘要、
  已提交事务、SQLite 文件 inode、程序和静态包摘要，以及原托管备份和导出副本的完整性。
  用原管理员重新登录，核对前端、DNS 与 DHCPv4 配置、配置导出和 LAN DNS 应答。
- 缺口：仅覆盖双网卡中 LAN 接口同名且 MAC 改变的空机恢复，不覆盖接口改名或 MAC 重复。
