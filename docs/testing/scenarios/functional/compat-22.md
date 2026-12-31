# Landscape 升级下载中途断网

## JNY-22

**从 0.28.2 升级到 0.28.3 时断开 WAN，验证原服务并在恢复联网后重试**

- 测试层：CI Debian/systemd QEMU、生产 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-22.sh)、[下载与清理断言](../../../../scripts/qemu/network/compat_22.py)、[QMP 与 LAN 业务检查](../../../../scripts/qemu/network/journey.py)、[版本切换契约](../../../commands/switch.md)
- 说明：在独立安装盘安装并确认 0.28.2，LAN 客户端登录后写入 DNS 和 DHCP 配置并保存基线。
  确认没有缓存的目标版本，执行一次 `lkit --non-interactive switch --version 0.28.3`。
  来宾将 `preparing` 事务中的 `webserver.download` 与 daemon 的 `downloading_binary` 步骤关联。
  已落盘字节数大于零且小于官方资产总大小时，宿主通过 QMP 仅断开虚拟 WAN。
  来宾在这次握手期间短暂停住 lkit daemon，观察到 WAN 载波消失后立即恢复，等待上限为
  10 秒。Landscape 和 LAN 管理链路保持运行。未捕获下载窗口时场景失败。
- 说明：核对 CLI 和同一操作的退出码均为 1，错误为仓库请求失败或网络传输超时，
  事务以 `failed` 结束。检查两块盘上的事务工作区和候选版本目录均不存在，未创建保护备份，
  安装状态字节、`current`、服务和 daemon 的 PID 均未改变。WAN 仍断开且官方仓库不可达时，
  核对 0.28.2 运行进程和官方资产摘要，从 LAN 重新登录，检查前端、导出配置和真实 DNS 应答。
- 说明：通过 QMP 恢复 WAN，等待来宾能再次访问 GitHub 后重新提交升级。核对独立的切换事务
  带有保护备份且已提交，运行中的 0.28.3 和静态资源符合官方摘要，LAN 业务与原基线一致。
- 缺口：故障点限定为后端资产下载，未覆盖静态资源传输中断。DHCP 检查限于导出配置。
