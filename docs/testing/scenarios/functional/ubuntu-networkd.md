# Ubuntu Netplan 与 systemd-networkd 整机接管

## NET-18

**Ubuntu 24.04 和 26.04 整机接管确认后重启保留屏蔽，未确认重启恢复原网络**

- 测试层：QEMU/KVM、Ubuntu LTS、真实 systemd、Netplan 和 systemd-networkd、官方 Landscape、WAN 与 LAN SSH
- 状态：`已覆盖`
- 证据：[QEMU 入口](../../../../scripts/test-qemu-network-takeover.sh)、[Ubuntu 镜像构建](../../../../scripts/qemu/network/build-ubuntu-rootfs.sh)、[场景编排](../../../../scripts/qemu/network/ubuntu-networkd.sh)、[来宾断言](../../../../scripts/qemu/network/ubuntu-networkd-guest.sh)、[整机接管规范](../../../network/takeover.md)
- 说明：`--ubuntu-2404` 使用 Noble HWE 内核，`--ubuntu-2604` 使用 Resolute 通用内核。
  每个版本从同一 Ubuntu 镜像派生两台独立虚拟机。Netplan 按 MAC 匹配两块 virtio 网卡，
  WAN 通过 DHCP 获得 `10.0.2.15/24` 和默认网关 `10.0.2.2`，LAN 使用 `192.0.2.1/24`。
  从 WAN 登录后核对 networkd 在两个接口上加载的 Netplan 生成文件，记录 YAML 摘要、
  服务状态、全局 IPv4 地址和主路由表。
- 说明：两台来宾都从 WAN 执行 `lkit install --takeover-network`，在 `br_lan` 的
  `192.168.10.1` 上通过 SSH 核对待确认安装、网桥成员、物理 LAN 地址清理和 WAN 地址。
  第一台按事务 ID 执行 `lkit network confirm`。提交后和重启后均从 LAN 核对同一事务、
  安装状态及 WAN 静态计划。来宾主路由表必须有 IPv4 默认路由，所有默认路由均经原 WAN 接口和
  网关 `10.0.2.2`。用 `ip -4 route get 198.51.100.1` 核对内核实际选择的出口、网关和源地址
  `10.0.2.15`，无需向外网发包。networkd 服务、套接字、wait-online、systemd-resolved 和
  firewalld 的持久屏蔽必须保留，可运行单元均须停止。
- 说明：第二台在待确认时重启，等待驻留 daemon 自动回滚。重新通过 WAN SSH 登录，
  核对启动 ID 已变化、原事务为 `rolled_back`、未提交的安装状态和数据目录已清理且
  `br_lan` 不存在。逐项比对 Netplan YAML、服务启用和运行状态、地址及路由，
  并验证两个接口均由 networkd 使用 Netplan 生成的配置管理。
