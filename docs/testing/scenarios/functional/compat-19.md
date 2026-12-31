# Landscape 升级中断与重试

## JNY-19

**0.28.2 升级到 0.28.3 时断电，原盘冷启动后自动回滚并重试升级**

- 测试层：CI Debian/systemd QEMU、生产 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[升级与断电编排](../../../../scripts/qemu/network/compat-19.sh)、[虚拟机内事务与进程断言](../../../../scripts/qemu/network/compat_19.py)、[QEMU 冷启动](../../../../scripts/test-qemu-network-takeover.sh)、[版本切换恢复规则](../../../deployment/transactions-and-recovery.md#daemon-switch-事务)
- 说明：在独立安装盘 `/srv/landscape` 安装并确认 0.28.2，LAN 客户端登录后写入 DNS
  和 DHCP 配置，记录业务基线。通过临时 systemd 服务提交一次正式的
  `lkit switch --version 0.28.3`。仅本次启动有效的 `/run` 下的 `ExecStartPost`
  让候选进程运行并恢复 LAN，同时保持服务启动任务未完成。核对候选 API 版本、运行中
  的官方二进制摘要、`current`、systemd 控制进程、保护备份以及 `verifying` 事务后，
  宿主强制终止 QEMU，使用原系统盘和安装盘冷启动。SSH 断开时只重试观察。
- 说明：核对 boot ID 已改变、临时配置已消失，等待同一事务进入 `rolled_back`。
  通过 inode 确认断电前的数据目录已移至事务工作区的 `failed-data`，恢复后的 `data`
  使用新目录。确认安装状态指向原提交、候选目录已清理、0.28.2 官方后端和服务恢复。允许恢复时
  重新打包静态资源。通过 LAN 重新登录并比对 DNS、DHCP 配置和真实 DNS 应答后，
  再次升级到 0.28.3，核对独立的新事务已提交、安装身份正确，重新验证同一业务基线。
- 缺口：故障点限定在候选服务启动期间，未覆盖下载中断或提交决定持久化后的断电。
