# Landscape 跨版本升级与保护备份恢复

## JNY-18

**从 0.28.2 升级到 0.28.3，修改业务配置后用升级保护备份恢复 0.28.2**

- 测试层：CI 真实 Debian/systemd QEMU、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-18.sh)、[虚拟机断言](../../../../scripts/qemu/network/compat_18.py)、[异步恢复与提交检查](../../../../scripts/qemu/network/journey-guest.sh)、[切换契约](../../../commands/switch.md)、[恢复契约](../../../commands/restore.md)
- 说明：在独立磁盘的 `/srv/landscape` 安装并确认 0.28.2。LAN 客户端登录后创建 DNS
  重定向和 DHCP 配置，保存业务基线。用 `lkit switch` 升级到 0.28.3，复核原始配置和
  LAN DNS 答案，再修改 DNS、DHCP 并验证修改生效。
- 说明：按已提交升级事务的 `backup` 引用定位 0.28.2 自动保护备份，核对 ID、版本、
  整文件 SHA-256 并执行 `backup verify`。直接执行 `switch --version 0.28.2` 必须明确提示
  不支持降级并返回 2。安装状态字节、`current` 指向、服务主进程 PID、事务和备份清单均保持不变。
- 说明：虚拟机异步执行一次 `restore --backup <ID> --yes`，管理链路断开后重连读取回执。
  事务的 `restore_backup` 必须匹配升级保护备份的 ID 和摘要，`backup` 则指向恢复前
  0.28.3 的独立保护备份。检查 600 秒确认窗口、启动 ID 和待提交状态。此时运行的是
  0.28.2，已提交的安装状态仍保持 0.28.3。LAN 客户端验证 DNS、DHCP 恢复到最初业务值及
  DNS 应答正确后，按本次恢复事务 ID 执行 `network confirm`。
- 说明：检查事务提交、服务状态和官方 0.28.2 二进制摘要，恢复生成的 `static.zip` 允许重新打包。
  确认后和整机重启后分别登录并复查原始业务配置与 LAN DNS，验证升级后的修改未再次出现。
- 缺口：仅覆盖该版本对和 Debian/systemd 环境。DHCP 校验限于业务配置，未验证客户端实际获租。
