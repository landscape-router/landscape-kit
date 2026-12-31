# Landscape 旧格式重新初始化

## JNY-15

**候选 lkit 对已有的 Landscape 0.25.0 接管部署执行交互式 reinit**

- 测试层：Debian/systemd QEMU、正式发布二进制、外部 LAN HTTPS 客户端
- 状态：`部分覆盖`
- 证据：[QEMU 入口](../../../../scripts/test-qemu-network-takeover.sh)、[场景编排](../../../../scripts/qemu/network/compat-15.sh)、[交互与断言](../../../../scripts/qemu/network/compat_15.py)、[reinit 契约](../../../commands/reinit.md)、[配置生成分支](../../../../lkit-cli/src/workflows/reinit.rs)
- 说明：在全新虚拟机中用 lkit `v0.6.2` 将正式 Landscape `0.25.0` 安装到系统盘
  `/srv/landscape` 并确认网络接管。部署候选 lkit，执行 `self install` 和 `repair service`。
  旧 CLI 仅检查 networkd 未运行。场景在来宾机内持久屏蔽已安装且未运行的 networkd
  服务、套接字及 wait-online 单元，满足候选版的接管检查，保留真实安装状态和接管事务。
- 说明：核实正式程序的 `config --help` 支持 `--stdout` 且缺少管理员凭据参数。
  在来宾机的独立 systemd 服务中通过 PTY 选择 WAN 和 LAN，保留 `192.168.10.1/24`，
  改用新管理员、随机口令和 DHCP 地址池 `[192.168.10.121, 192.168.10.181)`，确认重建、
  保护备份和网络确认窗口。LAN SSH 断开后只重连查询结果，避免重复提交。
- 说明：在 `awaiting_network_confirmation` 阶段检查原安装状态字节不变、待提交状态关联本次事务、
  原数据移入事务目录、保护备份的摘要及旧版本导出的原 DHCP 配置。核对新初始化文件的
  版本、凭据、接口零时间戳和网桥成员，以及持久配置、初始化锁和新 SQLite 数据库。
  口令文件保留在虚拟机和宿主私有临时目录内，断言日志不包含终端原文、令牌或配置正文。
- 说明：外部 LAN 客户端用新凭据登录并从运行中的正式 API 导出配置，核对新地址池后执行
  `lkit network confirm`。检查事务已提交、待提交文件已清理。整机重启后重新登录并导出，
  复核服务、安装状态、网桥和官方二进制及静态资源身份。
- 缺口：本场景限于 systemd 上已确认接管的 `0.25.0` 部署，不覆盖旧版本首次安装门槛、
  无保护备份重建或未确认回滚。
