# 单网口 WAN 接管

## NET-19

**Debian 单网口接管后通过 WAN 确认安装，重启后 SSH 和 HTTPS 管理入口仍可用**

- 测试层：QEMU/KVM、Debian systemd、官方 Landscape release
- 状态：`已覆盖`
- 证据：[网络接管规范](../../../network/takeover.md#单网口)、[QEMU 入口](../../../../scripts/test-qemu-network-takeover.sh)、[单网口流程](../../../../scripts/qemu/network/wan-only.sh)、[网卡与 HTTPS 断言](../../../../scripts/qemu/network/wan_only.py)、[官方版本与摘要](../../../../scripts/qemu/network/landscape-release.json)
- 说明：`--wan-only` 仅挂载一张 virtio 以太网卡，宿主机通过两个独立的回环随机端口转发到该 WAN 的 TCP 22 和 6443。记录 NetworkManager 获得的 IPv4、前缀、默认网关以及接口名称和 MAC。通过 WAN SSH 运行 `lkit install --takeover-network`，选择唯一接口并确认单网口限制。新建 WAN SSH 会话，核对 `wan_only` 计划与原网络一致，按待确认事务 ID 执行 `lkit network confirm`。
- 说明：确认后和整机重启后分别从宿主机新建 SSH 连接，核对同一已提交事务、安装状态、官方二进制和前端包摘要、WAN 地址及网关。重启以 boot ID 变化为准。来宾中不得存在 LAN 网桥或 UDP 67 服务端套接字。宿主机每次通过 WAN HTTPS 重新登录管理员账户并导出配置，要求版本匹配、只有一个 WAN，且没有 LAN 路由或 DHCPv4 服务。导出内容和登录令牌不写入断言日志。
- 缺口：覆盖已有 IPv4 和默认网关的静态 WAN 接管，缺少地址或网关时的 DHCP WAN 回退不在本场景内。
