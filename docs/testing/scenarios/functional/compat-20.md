# 候选 lkit 恢复 v0.6.2 旧备份

## JNY-20

**候选接管后修改业务配置，按原 ID 恢复无 `backend` 元数据的旧备份，重启后复核业务与资产身份**

- 测试层：Debian QEMU、真实 systemd、正式 lkit v0.6.2、当前候选、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-20.sh)、[虚拟机断言](../../../../scripts/qemu/network/compat_20.py)、[备份与异步恢复](../../../../scripts/qemu/network/journey-guest.sh)、[LAN 业务验证](../../../../scripts/qemu/network/journey.py)、[恢复契约](../../../commands/restore.md)、[旧备份身份规则](../../../deployment/backend-legality.md#与-lkb-备份及历史状态的兼容规则)
- 说明：v0.6.2 在系统盘安装 Landscape 0.28.3 并确认网络接管。LAN 客户端登录并配置 DNS
  重定向和 DHCP。旧 CLI 创建并校验手工备份，核对导出副本与托管备份一致、元数据中没有
  `backend`，记录备份 ID、整包 SHA-256 和归档内后端程序与 `static.zip` 的大小及摘要。
  备份与归档内容留在临时虚拟机内。
- 说明：候选执行 `self install` 与 `repair service`，复查原始业务，确认候选将该备份识别为
  `legacy` 且完整校验通过。LAN 客户端修改、删除和新增 DNS 规则，调整 DHCP 租期和选项，
  检查导出配置和实际 DNS 应答。按旧 ID 执行一次 `restore --backup <ID> --yes`，重连后读取回执。
- 说明：待确认时检查旧安装状态仍逐字节不变，恢复事务的输入 ID、摘要和事务副本匹配旧备份，
  恢复前的自动保护备份具有独立 ID。核对当前启动 ID 和 600 秒确认窗口。从 LAN 重新登录，
  检查前端、导出配置、DNS 应答与 DHCP 配置恢复到备份时的值，再按该事务 ID 执行 `network confirm`。
- 说明：待确认、提交后和整机重启后均核对实际运行的后端与归档一致，安装状态记录
  `official_verification.status = "unverified"`。前端来源为 `backup`，静态包身份取自旧备份内
  现场打包的 `static.zip`。提交和重启后复查同一已提交事务、服务、官方二进制摘要与 LAN 业务。
- 缺口：仅覆盖已有安装按托管 ID 同版本恢复。未覆盖外部文件、空机克隆和 DHCP 客户端实际获租。
