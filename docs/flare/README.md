# Landscape Terrain（Flare）救援通道

在管理 IP 不可达时，将救援电脑直接接到路由器所在的二层网络，运行 `lflare`。选择网卡并发现设备，再从列表选择目标。设备可以同名。每次连接时与设备控制台核对完整指纹，确认后在会话页添加端口映射。Flare 不收集账号密码。

脚本可先列出设备，再用本次确认的完整指纹建立映射。两端需同时支持 `OPEN` 和 `READY`。使用密码登录的 v6 客户端和服务端需要配套升级。

```sh
lflare discover --dev eth0 --json
lflare cli --dev eth0 --target "$FINGERPRINT" --forward 8443:6443
lflare cli --dev eth0 --target "$FINGERPRINT" --forward 2222:22
```

通过第三条命令访问 SSH 时，另开终端运行 `ssh -p 2222 root@127.0.0.1` 并完成 SSH 自己的认证。Flare 客户端不保存信任记录。设备本机可运行 `lkit flare setup` 核对指纹。私有发现需要在扫描和连接时提供同一个发现 PSK。连接旧版 daemon 可在 TUI 按 F5，或使用 `lflare cli --legacy --psk "$OLD_CODE" --dev eth0 --forward 8443:6443`。

路由器默认监听全部可用以太网接口。公开模式下，同一二层网络上的设备可直接访问白名单端口，默认是 22 和 6443。请勿映射信任本机来源、缺少独立鉴权的管理服务。只允许内网连接时可运行 `lkit flare setup --dev br_lan,eth1`，也可在 lkit 控制台概览按 `f`、`d` 选择网卡。详见[恢复通道配置](../deployment/config.md#flare-恢复通道)。

- [协议规范](protocol.md)
- [CI 测试与拓扑](testing.md)
- [链路测试目录](scenarios.md)
- [设备选择与映射验收场景](../testing/scenarios/functional/flare.md#flr-37)
