# 单网卡 WAN-only 备份与空机恢复

## JNY-38

**从单网卡源机生成备份，在新磁盘上恢复，通过 WAN 验证并确认，整机重启后重新登录**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、宿主机 WAN SSH 与 HTTPS 客户端
- 状态：`部分覆盖`
- 证据：[双机编排](../../../../scripts/qemu/network/compat-38.sh)、[恢复断言](../../../../scripts/qemu/network/compat_38.py)、[单网卡安装与重启](../../../../scripts/qemu/network/wan-only.sh)、[WAN 现场检查](../../../../scripts/qemu/network/wan_only.py)、[空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)
- 说明：源机和目标机各有一块物理以太网卡，MAC 为 `52:54:00:12:34:01`。宿主机只通过
  QEMU 的 WAN 端口转发访问 SSH 和 HTTPS 6443。源机交互安装并确认 Landscape `0.28.3`，
  管理员登录后写入 DNS 重定向规则 `restored-a.lkit-journey.test → 198.51.100.41`。
  用 `lkit backup create` 导出手动备份，按托管 ID 和外部文件分别校验，核对归档校验和、
  官方程序摘要及备份时导出的网络和 DNS 配置。备份与配置快照保存在私有临时目录。
- 说明：停止源机，用全新系统盘和独立安装盘启动目标机。核对启动 ID、网卡身份和 WAN 配置，
  检查无安装目录、安装状态、路由服务单元、事务或托管备份。比对传入文件与源机归档的
  SHA-256，执行 `lkit backup verify --file`。通过 WAN SSH 提交一次
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
- 说明：恢复命令返回 0 后，唯一的 `install` 事务应在 `awaiting_network_confirmation` 阶段，
  确认窗口为 600 秒，`backup` 计划只绑定原 WAN，待提交状态关联本次事务，正式安装状态尚未写入。
  宿主机用原管理员登录并检查业务，再经 WAN SSH 执行 `lkit network confirm --transaction <ID>`。
  确认后及 `systemctl reboot` 引起启动 ID 变化后，核对同一已提交事务、服务自启、
  运行程序、前端、SQLite 和外部备份来源。
- 说明：待确认、已确认、重启后三个阶段分别新建 HTTPS 会话，检查首页、DNS 规则和配置导出，
  核对唯一 WAN 的接口名、MAC、IPv4 地址、前缀和默认网关。现场无 `br_lan`、其他网桥或
  UDP 67 监听，导出配置无 LAN 路由或 DHCPv4 服务。
- 缺口：仅覆盖接口名与 MAC 匹配的单网卡恢复。DNS 规则通过管理 API 与配置导出验证，未从 WAN 发起 DNS 查询。
