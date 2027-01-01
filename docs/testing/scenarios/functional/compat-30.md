# 重新初始化后的 LAN 失联与自动回滚

## JNY-30

**交互式 reinit 误改 LAN 网段，确认超时后原管理入口和业务恢复**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-30.sh)、[来宾机证据和 LAN 探测](../../../../scripts/qemu/network/compat_30.py)、[交互式 PTY](../../../../scripts/qemu/network/compat_15.py)、[超时观察](../../../../scripts/qemu/network/custom_guest.py)、[业务配置和 DNS](../../../../scripts/qemu/network/journey.py)、[DHCP 报文](../../../../scripts/qemu/network/compat_25.py)、[reinit 契约](../../../commands/reinit.md)、[daemon 恢复判定](../../../network/daemon-recovery.md)
- 说明：候选 lkit 在全新虚拟机安装并确认 Landscape `0.28.3` 的网络接管。外部客户端从
  `192.168.10.2` 登录 `192.168.10.1`，写入两条 DNS 规则，将 DHCP 地址池设为
  `[192.168.10.140, 192.168.10.160)`、租期设为 1800 秒，配置 TFTP 服务器名并保存业务基线。
- 说明：来宾机独立 systemd 服务通过 PTY 执行一次 `lkit reinit`，保留原 WAN 和 LAN 网卡，
  选择新管理员，将管理地址误设为 `192.168.30.1/24`，地址池设为
  `[192.168.30.120, 192.168.30.180)`。交互确认重建、保护备份和进入确认窗口，
  随后不提交任何网络确认或回滚请求。随机口令文件仅供来宾机 CLI 使用，终端内容不进入日志。
- 说明：CLI 成功退出后，来宾机核对同一 reinit 的事务处于 `awaiting_network_confirmation`、
  操作处于 `awaiting_confirmation`、待提交状态有效、已提交状态字节不变。核对原数据移入事务目录、
  新库和初始化锁已生成、实际网桥成员和 IPv4 地址与误填计划一致。宿主收到串口阶段标记后，
  在回滚开始前从原 LAN TAP 两次探测旧地址的 SSH 和 HTTPS 端口，两者均须失联。
- 说明：日常任务使用来宾机 daemon 的 20 秒覆盖，定时任务使用默认 600 秒。
  来宾机核对原确认期限，记录事务实际进入 `rolling_back` 的时间，要求在截止时刻至其后 30 秒内。
  LAN 恢复后，验证本次启动 ID 未变、截止时间未变、没有针对该事务的人工决策记录，
  同一事务到达 `rolled_back`，原操作以 `failed` 和退出码 `5` 结束。
- 说明：回滚完成后和整机重启后，核对原安装状态、数据库和初始化锁的 inode、初始化配置摘要、
  保护备份、服务和官方资产。外部客户端用原管理员重新登录，检查首页、配置导出、DNS 实际应答及
  DHCP OFFER 和 ACK 的地址、服务器、网关、DNS 和租期。重启后须观察到不同的启动 ID。
- 缺口：只覆盖同一组物理网卡上的 IPv4 网段误配。客户端不应用租约，不改宿主路由，不测试换网卡或 IPv6 失联。
