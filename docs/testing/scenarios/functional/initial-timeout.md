# 首次安装失联后的网络恢复

## NET-17

**双网卡首次接管失联，同次启动按原期限自动回滚并允许重新安装**

- 测试层：CI Debian/systemd QEMU/KVM、真实双 virtio 网卡、候选 lkit、官方 Landscape
- 状态：`已覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/initial-timeout.sh)、[来宾机事务与外部登录](../../../../scripts/qemu/network/initial_timeout.py)、[官方资产摘要](../../../../scripts/qemu/network/landscape-release.json)、[回滚起点观察](../../../../scripts/qemu/network/custom_guest.py)、[网络接管契约](../../../network/takeover.md#确认窗口)、[操作回执判定](../../../../lkit-cli/src/daemon_operations.rs)
- 说明：`--initial-timeout` 从原 WAN SSH 启动来宾机独立服务，在空安装盘上通过交互终端执行一次
  `lkit install --takeover-network`。记录启动 ID、NetworkManager 的 WAN 连接、IPv4 地址、
  默认路由和解析器链接。核对首装事务及操作均待确认，待提交状态指向本次安装，正式状态尚未写入。
  检查运行中的官方程序和前端归档摘要、SQLite 文件、`br_lan` 成员及三个宿主服务的屏蔽和停止状态。
- 说明：从 LAN 登录 `192.168.10.1` 后通过 QMP 断开 LAN 和 WAN，两条 SSH 路径均须失联。
  来宾机在期限内观察到两块网卡均失去载波，独立记录进入 `rolling_back` 的时间。
  `LKIT_QEMU_TIMEOUT_SECS=20` 仅为来宾机 daemon 设置临时 20 秒窗口，默认窗口为 600 秒。
  回滚必须在原截止时刻至其后 30 秒内开始。期间不重启、不调整时钟或事务、不提交确认或手工回滚。
- 说明：收到回滚开始的串口标记后接回两条链路。从原 WAN SSH 登录，核对启动 ID、事务 ID
  和截止时间未变，事务为 `rolled_back`，原安装操作为 `failed`、退出码 `1`，没有人工决策回执。
  NetworkManager、firewalld、systemd-resolved 均已启用并运行，原 WAN 连接、IPv4、默认路由和
  `/etc/resolv.conf` 的 stub 链接恢复，`api.github.com` 可解析。管理地址、正式和待提交状态、
  `current`、目标版本、整个 `data/` 及 Landscape 服务定义和注册路径均已清理。
- 说明：清除短窗口覆盖，在同一台虚拟机的原目录用新口令重装。检查独立的事务和操作 ID、
  默认 600 秒期限，通过 LAN SSH 仅确认新事务一次，核对安装和确认回执、已提交状态与官方资产。
  外部 LAN 客户端用新口令登录 HTTPS 并读取首页。
