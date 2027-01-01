# 空机恢复主动回滚与原地重试

## JNY-35

**用户在网络确认前主动回滚，再用同一份备份恢复到原目录并确认**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-35.sh)、[事务与回执](../../../../scripts/qemu/network/compat_35.py)、[空机恢复](../../../../scripts/qemu/network/custom.sh)、[宿主网络](../../../../scripts/qemu/network/initial_timeout.py)、[业务与 DNS](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)、[确认与回滚](../../../network/takeover.md#确认与回滚)
- 说明：源机安装并确认 Landscape，写入 DNS 重定向和 DHCPv4 配置，创建并校验私有备份。
  目标机使用全新的系统盘、安装盘和与源机相同的网卡身份。通过 WAN 将备份复制到
  `/var/lib/lkit-qemu/import.lkb`，执行
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
  核对整包 SHA-256、网卡绑定、WAN 与 LAN 业务、600 秒确认窗口和未提交的安装状态。
- 说明：归档首次恢复的 CLI 退出码。通过 LAN 在来宾机独立的 systemd 服务中执行一次
  `lkit network rollback`，经 WAN SSH 读取结果。确认截止前，首次 `install` 事务进入
  `rolled_back`，对应的 `bootstrap` 操作以 `failed` 和退出码 5 结束，主动回滚操作成功并返回 0。
- 说明：核对 NetworkManager 原 WAN 连接、IPv4 地址、默认路由、systemd-resolved 解析器、
  firewalld 和 lkit 服务。确认管理地址 `192.168.10.1` 和 `192.168.10.0/24` 路由已移除，
  允许保留无管理地址的 `br_lan`。检查正式与待提交状态、`current`、数据、版本目录、
  服务定义和启动链接均无残留，Landscape 服务未运行。
- 说明：不重启、不清理现场、不重新复制备份。在同一台目标机、同一安装盘和目录执行相同命令，
  核对新的 CLI 回执、独立的 `bootstrap` 操作和 `install` 事务，以及原备份摘要和 600 秒确认窗口。
  外部客户端验证业务后，按第二个事务 ID 执行 `lkit network confirm`。核对正式安装状态只指向
  第二个事务，首次回滚记录仍在，启动检查、服务启用状态、运行程序和网卡绑定均正确。
  再用原管理员登录，核对首页、配置导出、DNS 实际应答及 DHCP OFFER 和 ACK 的地址、网关、DNS 和租期。
- 缺口：限同次启动内的双网卡 IPv4 空机恢复，未覆盖主动回滚期间断电或替换网卡。
