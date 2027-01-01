# 旧版外部备份的空机恢复

## JNY-37

**根据 v0.6.2 原始归档的物理网卡身份，验证候选 lkit 在空机上导入 Landscape 0.28.3 或在接管前拒绝**

- 测试层：CI Debian/systemd QEMU/KVM、正式 lkit v0.6.2、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[双机编排](../../../../scripts/qemu/network/compat-37.sh)、[归档判定与恢复断言](../../../../scripts/qemu/network/compat_37.py)、[旧版资产身份](../../../../scripts/qemu/network/compat_20.py)、[目标网络与源机现场](../../../../scripts/qemu/network/compat_31.py)、[LAN 业务与归档校验](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)
- 说明：源机使用正式 v0.6.2 安装并确认 Landscape 0.28.3。LAN 客户端写入两条 DNS 重定向和
  DHCPv4 地址池、租期及自定义选项。旧 CLI 创建手工备份并分别按 ID 和外部文件校验。
  核对两份文件逐字节相同、元数据中没有 `backend`、归档校验和、官方程序、静态包和业务导出。
  备份和现场快照仅保存在私有临时目录。
- 说明：目标机启动前，从外部副本读取 `lkit-interfaces.json` 和 `landscape_init.toml`。
  检查 `ifaces` 中 `create_dev_type` 为 `no_need_to_create` 的物理接口，识别字符串和
  `{ t = "no_need_to_create" }` 两种形式，接受 `mac`、`mac_addr` 或 `mac_address`。
  重复或冲突的身份记录使场景失败。仅当归档证据完整匹配源机已确认的 WAN、LAN 名称和 MAC
  时预期导入，缺少身份时预期拒绝。源机安装计划只供比对，不能补全归档。记录证据数量和唯一预期。
- 说明：正常关闭源机。目标机使用全新系统盘和安装盘，保留相同的两块虚拟网卡身份。
  核对候选 CLI 和 daemon、空机状态、外部副本 SHA-256、旧备份 ID 和 `backend_status: legacy`，
  执行 `backup verify --file`。只提交一次
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
- 说明：预期导入时，核对引导操作的输入路径、摘要及网卡计划，唯一首次安装事务须进入
  600 秒网络确认窗口，正式安装状态尚未写入。通过 LAN 验证业务后按事务 ID 确认。
  待确认、提交后和重启后核对 WAN 地址和网关、LAN 桥成员、初始化文件原始字节、运行程序、
  后端 `unverified` 身份和来源为 `backup` 的静态包。三次均用原管理员登录，检查 HTTPS 前端、
  业务配置导出、两条 DNS 应答和 DHCP OFFER/ACK 的地址、网关、DNS 及 1800 秒租期。
- 说明：预期拒绝时，必须返回 1 且标准错误包含 `cannot verify physical interface identities in this backup`。
  核对输入文件和 daemon 操作记录清单不变，没有安装目录、正式状态、事务、路由服务或 `br_lan`。
  比较 NetworkManager 的连接配置、活动 WAN、IPv4 地址、路由、解析器及各宿主服务的运行实例和
  启用状态，通过 WAN 重新建立 SSH 连接。
- 说明：两种预期均须关闭目标机并从源机原盘冷启动。检查 v0.6.2、已提交安装、网卡、SQLite
  文件身份、原备份和官方资产，复查原管理员登录、前端、配置导出、LAN DNS 与 DHCP 获租。
- 缺口：每次只覆盖真实旧归档决定的路径。未改写归档来强制触发另一条路径，也未覆盖目标网卡改名。
