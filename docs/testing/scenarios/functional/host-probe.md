# 整机接管与独立恢复实验

[网络接管工作流](../../../../.github/workflows/test-qemu-network-takeover.yml) 手动选择
`probe=true`。Debian trixie（NetworkManager）、Ubuntu 24.04 和 26.04（Netplan/networkd）
各用两台独立的 KVM 虚拟机，分别执行正常停服和 SIGKILL。每台虚拟机先观察接管，再尝试恢复。
当前实验只在一次性系统中运行，不改变 lkit 的安装、接管或回滚实现。

## NET-20

**整机接管后不读取 init 或 lkit 网络计划，尝试在线恢复宿主网络**

- 测试层：手动 CI、双网卡 KVM、systemd
- 状态：`低频 smoke`
- 证据：[宿主编排](../../../../scripts/qemu/network/host-probe.sh)、[来宾实验](../../../../scripts/qemu/network/host_probe.py)
- 说明：从来宾中的独立 systemd 进程记录原始接口、网桥、地址、IPv4 主路由表、解析器链接、
  服务状态和 NetworkManager 活动连接。停服后先仅恢复解析器与原有服务，观察 25 秒内是否连续三次匹配。
  `SERVICES_ONLY` 记录这一步的结果。若仍有差异，仅在隔离实验中尝试删除运行期新增且接口索引一致的网桥、
  重启管理器，并在 Debian 重新激活原连接。额外步骤单独记录为 `AFTER_CLEANUP`。
- 说明：两张物理网卡起初均无 `clsact`。分别采集运行、停服和恢复原连接后的 TC 过滤器。
  `WAN_BEFORE_TC` 记录清理 TC 之前能否通过新建 WAN SSH 写入标记。仅当物理口名称和索引匹配、
  剩余过滤器均为运行期观测到的 BPF 过滤器时，才在一次性虚拟机内移除新增的 `clsact`。
  `HOST_STATE_MATCHED` 只表示来宾内部状态匹配，外部 SSH 和 DNS 都通过才能判定恢复成功。
- 说明：最终必须匹配原始接口归属、桥、IPv4 地址、指定 LAN IPv6 前缀下的地址、IPv4 路由与 metric、
  服务及连接状态和解析器链接。验证同一 boot ID、新建 WAN SSH 会话并刷新缓存后查询 DNS。
  实验通过只表示最终恢复成功，不能据此认定仅恢复服务即可。
- 缺口：单一网络变更来源，不验证并发管理、已有网桥、跨启动恢复或动态 IPv6 租约一致性。
  实验中的差异比较不足以授权在真实宿主机删除网桥或 TC 队列。

## NET-21

**观察官方 Landscape 接手已有 IPv4 和 IPv6 的 LAN 后如何管理地址和网桥**

- 测试层：手动 CI、双网卡 KVM、官方 Landscape
- 状态：`低频 smoke`
- 证据：[版本及摘要](../../../../scripts/qemu/network/landscape-release.json)、[部署准备](../../../../scripts/qemu/network/migrate_guest.py)、[网络采样](../../../../scripts/qemu/network/host_probe.py)
- 说明：使用正式程序的 config 命令生成配置。原 LAN 持有 `192.0.2.1/24` 和 `2001:db8:1::1/64`，
  停止并临时屏蔽整机网络管理服务后不执行 lkit 的地址清理。对比 `BASELINE`、`INHERITED`、
  `RUNNING` 和 `STOPPED`，观察哪些地址及网桥被保留。串口和观察日志随对应任务上传。
- 说明：启动后必须形成带一个物理成员的管理桥并通过 LAN 完成 HTTPS 登录、首页访问和 SSH。
  关闭自动重启，核对正常退出或 SIGKILL 后的进程状态，再执行 NET-20。
- 缺口：覆盖单个固定版本的静态 WAN、单成员 LAN。地址残留属于实验观测，不代表生产允许保留残留地址。
