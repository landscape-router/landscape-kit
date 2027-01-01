# 空机恢复待确认期间断电

## JNY-34

**从真实备份首次部署后强制断电，原盘冷启动自动回滚并恢复目标机 WAN**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[断电与原盘启动](../../../../scripts/qemu/network/compat-34.sh)、[断电前后断言](../../../../scripts/qemu/network/compat_34.py)、[源机备份和空机恢复](../../../../scripts/qemu/network/custom.sh)、[宿主网络断言](../../../../scripts/qemu/network/initial_timeout.py)、[空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)、[启动恢复判定](../../../../lkit-cli/src/network/recovery.rs)
- 说明：源机安装并确认官方 Landscape，外部 LAN 客户端写入 DNS 与 DHCPv4 业务配置。
  创建并校验真实备份，保留私有副本 `original.lkb`。目标机使用全新的系统盘和独立的
  `/srv` 安装盘，沿用相同物理网卡身份。安装 lkit daemon 后执行一次
  `lkit --non-interactive restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
- 说明：核对源备份、目标输入和 `bootstrap` 操作的 SHA-256 一致。首次安装事务处于
  `awaiting_network_confirmation`，确认窗口为 600 秒，操作处于 `awaiting_confirmation`
  且退出码为 0。检查待提交状态、正式状态缺失、原 WAN 连接快照、宿主网络服务已停止并屏蔽、
  备份网桥和运行中的官方程序。外部 LAN 客户端登录验证恢复的业务配置与 DNS 应答。
- 说明：在原期限内由宿主向目标 QEMU 进程发送 `SIGKILL`，不执行来宾机关机、全盘同步、
  网络确认或手工回滚。重用两块磁盘冷启动，核对磁盘设备号与 inode，要求启动 ID 变化。
  通过原 WAN SSH 检查同一事务在原截止时间前进入 `rolled_back`，原操作以 `failed`、
  `finished` 和退出码 `5` 结束，daemon socket 报告 `rolled_back`，没有人工网络决策回执。
- 说明：检查正式与待提交状态、`current`、数据目录、目标版本、发布临时目录、服务定义、
  注册与自启链接和启动副本均已清理，Landscape 未运行，`br_lan` 和 `192.168.10.1` 消失。
  lkit daemon 可用，NetworkManager、firewalld、systemd-resolved 均已启用并运行。
  原 WAN 配置在对应网卡激活，IPv4 地址为 `10.0.2.15/24`，默认网关为 `10.0.2.2`，
  系统解析器指向 resolved stub，能够解析 `api.github.com`。
- 缺口：只覆盖首次部署进入待确认窗口后的单次断电，不覆盖发布过程中断电或回滚期间再次断电。
