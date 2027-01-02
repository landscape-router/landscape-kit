# Landscape Terrain 协议栈调度

协议与真实链路场景 `FLR-01` 至 `FLR-32` 见 [flare 场景](../../../flare/scenarios.md)。

## FLR-33

**空闲协议栈没有周期性轮询定时器**

- 测试层：纯内存单元测试、Tokio 模拟时间
- 状态：`已覆盖`
- 证据：[协议栈](../../../../landscape-terrain-proto/src/ipstack.rs)
  （`idle_and_listening_stacks_have_no_deadline`）、
  [调度等待](../../../../landscape-terrain-proto/src/relay.rs)
  （`idle_has_no_protocol_timer`、`waits_for_the_exact_deadline`）、
  [服务端](../../../../lkit-cli/src/flare/server.rs)
  （`deadlines_select_only_due_peers_and_teardown_clears_them`）。
- 说明：覆盖无连接、只有监听 socket、已建立但无数据的 TCP 连接。keepalive 与 stale
  清扫保持独立，不属于协议栈轮询定时器。

## FLR-34

**无新入站数据时 TCP 定时任务仍能推进**

- 测试层：纯内存协议栈、显式推进单调时间
- 状态：`已覆盖`
- 证据：[协议栈](../../../../landscape-terrain-proto/src/ipstack.rs)
  （`lost_syn_retransmits_at_deadline_without_ingress`、
  `retransmission_timeout_limits_burst_until_ack`、
  `peer_fin_preserves_retransmission_of_lost_response`、
  `partial_ack_after_peer_fin_preserves_lost_tail`、
  `data_delayed_ack_and_fin_advance_using_only_deadlines`）、
  [调度规范](../../../flare/protocol.md#隧道与端口转发)。
- 说明：仅按下一截止时间和待处理入站数据推进，验证丢失 SYN 后重传、延迟 ACK、FIN
  和 TIME-WAIT 到期。连续报文整批丢失时，两端在重传超时后先重发一个报文段，
  确认后再继续传输。反向响应丢失时，对端 FIN 及随后只确认部分数据的 ACK 都不能取消重传。
  限制同一时间点的推进次数以检测零延迟忙循环。

## FLR-35

**慢消费者恢复容量或退出时唤醒协议栈，旧连接通知不影响新连接**

- 测试层：有界 channel 与内存 TCP 栈单元测试
- 状态：`已覆盖`
- 证据：[容量通知](../../../../landscape-terrain-proto/src/relay.rs)
  （`capacity_and_receiver_drop_wake_without_data_channel_space`、
  `wakes_coalesce_and_keep_connection_generations_distinct`、
  `cancelled_wait_does_not_lose_later_progress`）、
  [TCP 窗口恢复](../../../../landscape-terrain-proto/src/ipstack.rs)
  （`slow_reader_reopens_tcp_window_without_periodic_ticks`）、
  [服务端代号过滤](../../../../lkit-cli/src/flare/server.rs)
  （`capacity_wakes_ignore_stale_connections_and_coalesce_peers`）。
- 说明：通知独立于有容量上限的数据路径，消费者读取后、执行可能阻塞的 socket 写入前
  通知；退出时先关闭接收端再通知。多次通知按连接合并，取消等待不会丢失后续通知。

## FLR-36

**会话销毁取消本地转发任务，正常 TCP 半关闭仍保留反向响应**

- 测试层：Rust 隔离单元、临时 loopback 端口
- 状态：`已覆盖`
- 证据：[转发任务生命周期](../../../../lkit-cli/src/flare/server.rs)
  （`disappearing_relay_channel_closes_the_local_socket`、
  `session_teardown_cancels_half_closed_relays`）、
  [转发规范](../../../flare/protocol.md#隧道与端口转发)。
- 说明：本地服务保持连接且不主动关闭时，channel 消失、会话销毁和服务端退出均使
  转发任务退出。显式 `PeerEof` 只关闭写方向，仍能转发本地服务的响应；之后销毁会话
  也能取消已经半关闭的任务，避免 Flare 重载后遗留 socket。

## FLR-37

**同一网段的两台同名设备可以分别选中**

- 测试层：containerlab e2e（CI）
- 状态：`已覆盖`
- 证据：[三节点场景](../../../../scripts/flare/e2e-containerlab.sh)、[拓扑](../../../../scripts/flare/containerlab/rescue.clab.yml)
- 说明：延迟一侧响应，按两个指纹分别建立映射，HTTP 响应标记 A/B。扫描不建立会话。

## FLR-38

**端口映射和目标服务登录独立**

- 测试层：containerlab e2e（CI）
- 状态：`已覆盖`
- 证据：[三节点场景](../../../../scripts/flare/e2e-containerlab.sh)、[拓扑](../../../../scripts/flare/containerlab/rescue.clab.yml)
- 说明：没有安装 Landscape、root 密码锁定且未运行 sshd 时，HTTP 仍可映射。SSH 映射内验证无密钥拒绝、持正确密钥成功。

## FLR-39

**Landscape 停机时重新建立 SSH 映射**

- 测试层：Debian QEMU 和真实 Landscape
- 状态：`QEMU 验收`
- 证据：[在线与离线映射](../../../../scripts/qemu/network/flare-rescue.sh)、[救援作业](../../../../.github/workflows/test-flare-rescue-vm.yml)
- 说明：先部署 daemon，再安装 Landscape。分别在 Web 服务运行和停机时通过设备指纹创建映射，使用 SSH 密钥登录，并确认 daemon 实例未更换。

## FLR-40

**私有发现与旧版互通**

- 测试层：containerlab e2e（CI）
- 状态：`已覆盖`
- 证据：[三节点场景](../../../../scripts/flare/e2e-containerlab.sh)、[拓扑](../../../../scripts/flare/containerlab/rescue.clab.yml)
- 说明：未持正确 PSK 的客户端发现不了私有设备。目标离线时连接失败。新客户端使用旧恢复码与固定版本的真实 v5 daemon 完成 HTTP 转发并提示升级。

## FLR-41

**取消设备确认后返回选择列表，重新连接需再次确认**

- 测试层：containerlab 内的真实 TUI、伪终端和隔离网卡，另有 Noise 内存单测
- 状态：`已覆盖`
- 证据：[TUI 验收](../../../../scripts/flare/containerlab/tui-confirmation.py)、[Noise 握手](../../../../landscape-terrain-proto/src/protocol/v6.rs)
- 说明：连续两次取消完整指纹确认，验证界面返回设备列表且没有发出 `OPEN`。第三次确认后，验证能够观察到 `OPEN`并进入已连接界面。握手对端密钥与所选设备不匹配时，客户端无法取得传输通道。

## FLR-42

**Windows 上的 Npcap 客户端按指纹选择两台设备**

- 测试层：Windows、已安装的 Npcap、隔离以太网
- 状态：`待实机验证`
- 证据：[PowerShell 7 验收脚本](../../../../scripts/flare/windows-npcap-smoke.ps1)、[Windows QEMU 场景](../../../../scripts/flare/windows-qemu.sh)、[CI 镜像约定](../../../flare/windows-ci.md)
- 说明：两台测试路由器启用公开发现，各自的本地 HTTP 服务在允许映射的端口上返回单独一行 A 或 B（默认端口 6443）。从路由器控制台取各自完整指纹。Windows 测试机上按以下方式运行，脚本在每次读取 HTTP 标记后关闭对应客户端。

```powershell
./scripts/flare/windows-npcap-smoke.ps1 -Executable .\lflare.exe `
  -Interface '\Device\NPF_{测试网卡GUID}' `
  -FingerprintA $routerA `
  -FingerprintB $routerB
```

## FLR-43

**按网卡限制恢复通道并动态应用配置**

- 测试层：lkit 单元测试、Docker 和 Containerlab 隔离网络
- 状态：`部分覆盖`
- 证据：[配置读写](../../../../lkit-cli/src/deployment/config.rs)、[控制台](../../../../lkit-cli/src/console/tests/daemon.rs)、[绑定选择](../../../../lkit-cli/src/flare/server.rs)、[daemon 热加载](../../../../lkit-cli/src/daemon.rs)、[缺失网卡](../../../../scripts/flare/e2e-daemon.sh)、[同网段发现](../../../../scripts/flare/e2e-containerlab.sh)
- 说明：验证空列表简写、显式包含和排除、停用与重新启用、保留缺失的网卡以及同名接口索引变化。排除 B 的内网接口 `eth1` 后，客户端在该网段只能发现 A。扫描前后均核对 B 的排除配置、`Running` 状态及实际监听列表，列表中只能有管理接口 `eth0`。重新指定 `eth1` 并配置私有发现后可使用密钥连接 B，daemon PID 不变。
- 缺口：完整模式通过容器内的 veth 验证热插拔和同名重建，物理网卡仍待实机验证。

## FLR-44

**Landscape 异常退出并留下 WAN TC 过滤器时，通过 LAN 上的 Flare 回滚待确认安装并重启**

- 测试层：Debian 双网卡 KVM、systemd、真实 Landscape、lflare 和 OpenSSH
- 状态：`QEMU 验收`
- 证据：[救援作业](../../../../.github/workflows/test-flare-rescue-vm.yml)、[客户端编排](../../../../scripts/qemu/network/flare-rescue.sh)、[来宾观察和回滚](../../../../scripts/qemu/network/flare_crash.py)
- 说明：首次安装等待接管确认时，临时关闭服务自动重启并发送 SIGKILL。核对 WAN 双向 BPF 程序 ID 保持不变、普通 WAN SSH 失联。通过独立 LAN TAP 重新发现设备、按指纹建立映射并使用 SSH 密钥登录，核对原 daemon 实例。
- 说明：通过映射提交一次来宾任务，按事务 ID 执行 `lkit network rollback`。必须在确认截止前核对同一事务及显式回滚成功记录，随后重启虚拟机。测试不手动清理 TC。核对启动 ID 已变、原 LAN 与 WAN SSH 可用、原网络连接和默认路由恢复、DNS 可解析且无接管网桥和物理口 clsact 残留。
- 缺口：仅验证待确认安装且 daemon 和 SSH 服务可用的场景，不覆盖已确认安装或 LAN 二层不可达。
