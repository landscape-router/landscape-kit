# 空机恢复后重新初始化

## JNY-42

**从 Landscape 0.28.3 备份恢复并确认网络后，交互式重建配置并验证整机重启后的业务**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-42.sh)、[事务、备份和业务断言](../../../../scripts/qemu/network/compat_42.py)、[空机恢复](../../../../scripts/qemu/network/custom.sh)、[交互式 PTY](../../../../scripts/qemu/network/compat_15.py)、[源机业务基线与 DNS](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[reinit 契约](../../../commands/reinit.md)
- 说明：源机配置两条 DNS 重定向、DHCP 地址池 `[192.168.10.140, 192.168.10.160)`、1800 秒租期和
  TFTP 服务器名。目标机用全新的系统盘和安装盘恢复源机的手动备份，确认接管并从 LAN 核对原业务。
  记录恢复后的资产身份与 `static.zip` 摘要，后续各阶段均据此验证前端，后端按官方发布摘要验证。
- 说明：目标机通过独立 systemd 服务中的 PTY 执行一次 `lkit reinit`，保留物理网卡与
  `192.168.10.1/24`，设置管理员 `reinit42`、随机口令和地址池 `[192.168.10.180, 192.168.10.220)`。
  宿主仅等待这次提交的结果。口令、配置导出和备份均留在私有目录。
- 说明：600 秒确认窗口内，核对已提交状态字节不变，待提交状态和 daemon 操作关联本次重建。
  原数据保留在事务目录，新初始化文件、锁和 SQLite 均已重建。核对自动保护备份的权限、版本、
  标识与摘要，按源机导出基线比较备份中的网络、DNS 和 DHCP 配置。
- 说明：确认前，LAN 客户端须能用新账号登录，原凭据须被拒绝。SQLite、API 和实时导出均须清除
  源机 DNS 重定向并使用新地址池。按事务 ID 执行 `lkit network confirm`，核对重建与确认操作成功、
  待提交文件清理，并用 `lkit backup verify` 验证该保护备份。
- 说明：确认后用新账号写入一条 DNS 规则，整机重启后核对启动 ID 已变、事务已提交、保护备份和
  重建数据仍在。确认后和重启后均须从 LAN 查到 `reinit42.lkit-journey.test → 198.51.100.142`。
  待确认、确认后和重启后三个阶段均检查 HTTPS 首页、新账号登录、WAN 地址和默认路由、网桥成员、
  DHCP 配置中不再含原 TFTP 选项，以及实际 OFFER 和 ACK 的地址、网关、DNS 与 43200 秒租期。
- 缺口：仅覆盖原网卡与管理地址不变的确认路径。改错网段后超时回滚见 [JNY-30](compat-30.md#jny-30)。
