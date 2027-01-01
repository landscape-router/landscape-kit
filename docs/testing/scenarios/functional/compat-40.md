# 空机恢复启动失败后的同次开机重试

## JNY-40

**Landscape 在稳定性观察期停服并自动回滚，保留网桥现场，直接在原盘原目录重试并确认**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-40.sh)、[原机重试与网络检查](../../../../scripts/qemu/network/compat_40.py)、[共享故障编排](../../../../scripts/qemu/network/compat-36.sh)、[观察期停服和回滚](../../../../scripts/qemu/network/compat_36.py)、[确认回执](../../../../scripts/qemu/network/compat_35.py)、[业务与 DNS](../../../../scripts/qemu/network/journey.py)、[DHCP 租约](../../../../scripts/qemu/network/compat_25.py)、[空机恢复](../../../commands/restore.md#空机首次克隆部署)、[确认与回滚](../../../network/takeover.md#确认与回滚)
- 说明：源机确认安装并写入 DNS 重定向与 DHCPv4 配置，创建并校验私有备份。目标机使用全新的系统盘和独立安装盘，
  物理网卡身份与源机一致。通过 WAN 复制一次归档并核对 SHA-256。两次恢复都使用
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
- 说明：复用 [JNY-36](compat-36.md#jny-36) 的故障窗口。首次安装处于 `verifying` 和 `observing_stability`，
  官方进程运行，`br_lan` 已接入物理 LAN 并持有 `192.168.10.1/24` 时执行 `systemctl stop landscape-router.service`。
  CLI 直接返回 5，或返回 6 后由 daemon 对原操作重试清理。要求首次操作最终为 `failed`、退出码 5，
  事务从验证阶段自动回滚至 `rolled_back`，不进入待确认阶段，不发起人工回滚。
- 说明：通过 WAN 重连，检查安装状态、数据、版本和服务注册已清理，宿主服务、原连接、解析器和外部 DNS 恢复。
  不重启、不换盘、不清理地址、网桥或路由。若首次事务尚未记录 `backup_bridge`，允许原桥保留原管理地址，
  串口记录 `JNY-40 RESIDUE`。重试前核对桥索引和地址与回滚结束时一致，管理地址存在时要求
  `192.168.10.0/24` 仅经 `br_lan` 直连，地址已移除时不得残留该路由。
- 说明：通过 WAN 仅提交一次重试。即使残留地址已能响应 LAN SSH，也要等第二次 CLI 的独立成功回执。
  核对从首次恢复前到确认后启动 ID、系统盘与安装盘设备号、归档 inode 和摘要一致。新 `bootstrap` 操作和
  `install` 事务独立，原操作保持失败和退出码 5，回滚事务文件摘要不变。以重试前的实际桥状态核对
  `management_bridge_was_absent`，已有桥不得记作新建，若新建则核对记录的桥索引、成员和地址。
- 说明：在默认 600 秒窗口内按新事务 ID 执行 `lkit network confirm`，检查确认操作、正式状态、待提交文件清理、
  启动检查和运行服务。确认前后核对物理网卡名称与 MAC、唯一 WAN 地址 `10.0.2.15/24`、默认网关 `10.0.2.2`、
  唯一 LAN 成员、管理地址和直连路由。回滚后要求恢复原有的单条 DHCP 默认路由，源地址和 metric 须与首次接管前一致。重试后静态默认路由须优先，
  仅允许保留一条同网卡、同网关、同源地址且 metric 更高的 DHCP 默认路由。三个阶段都通过
  `ip route get` 核对内核实际选择的出口、网关和源地址。确认前后都从外部 LAN 使用原管理员登录，核对首页、配置导出和两条 DNS 实际应答，
  用新客户端身份完成 DHCP DISCOVER、OFFER、REQUEST、ACK，核对地址池、服务器、网关、DNS 和租期。
- 缺口：限双网卡 IPv4 和观察期内主动停服。是否出现未跟踪的管理地址由真实回滚结果决定，场景不人工制造残留。
