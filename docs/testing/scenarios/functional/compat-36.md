# 空机恢复时的 Landscape 启动失败

## JNY-36

**在管理地址生效后的稳定性观察期停止 Landscape，验证自动回滚、宿主网络和重启后的恢复重试**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[虚机编排](../../../../scripts/qemu/network/compat-36.sh)、[故障窗口和回滚检查](../../../../scripts/qemu/network/compat_36.py)、[空机首次克隆部署](../../../commands/restore.md#空机首次克隆部署)、[接管确认与回滚](../../../network/takeover.md#确认与回滚)
- 说明：源机确认安装后写入 DNS 重定向和 DHCPv4 配置，导出并校验私有备份。目标机使用相同的物理网卡身份、新系统盘和新安装盘。
  记录目标机宿主网络并确认没有安装或 `br_lan`。在虚机内用独立的 systemd 临时单元发起一次
  `lkit --non-interactive --lang en restore --file /var/lib/lkit-qemu/import.lkb --install-dir /srv/landscape --yes --accept-network-config`。
- 说明：核对 `bootstrap` 操作和 `install` 事务、备份摘要、官方进程和宿主服务接管状态。要求事务处于 `verifying`，
  操作时间线处于 `observing_stability`，且 `br_lan` 已有物理 LAN 成员和 `192.168.10.1/24`。
  在这 10 秒稳定性观察期内执行 `systemctl stop landscape-router.service`。错过窗口即失败。
- 说明：要求原进程退出。直接回滚时 CLI 返回 5 并报告观察期健康检查失败。停服过程中如果进程尚未退出，
  lkit 可暂缓清理并返回 6。此时仅观察原操作，限时等待 daemon 自动重试，禁止补交恢复或回滚请求。
  两条路径均要求原操作最终为 `failed`、退出码为 5。事务从 `verifying` 经一次或多次 `rolling_back`
  进入 `rolled_back`，不得进入待确认或提交阶段。重启前从 WAN 新建 SSH 连接，核对安装状态、待确认文件、
  当前版本、数据和服务注册已清理，lkit 仍在运行，NetworkManager、firewalld 和 systemd-resolved 已恢复运行并启用。
  验证原 WAN 连接、IPv4 地址、默认网关、解析器和外部域名解析。
- 说明：串口日志记录停服前、自动回滚完成后、WAN 重连时和重启后的桥索引、成员、IPv4 地址及管理地址所在接口。
  按接管规则，若事务尚未记录 `backup_bridge`，原桥可能仍有该管理地址。出现时明确记录 `JNY-36 RESIDUE`。
  地址移到其他接口、地址或前缀变化、已记录的管理地址残留都判失败。测试不手工修改网桥或地址。
- 说明：原盘重启后要求启动 ID 改变，桥和管理地址均消失，宿主服务和 WAN 再次可用。用同一文件、同一安装目录重试，
  核对独立的新操作、事务和默认 600 秒确认窗口。通过 LAN 按新事务 ID 确认，核对旧回滚记录及备份摘要不变，
  确认前后均用原管理员验证登录、前端、配置导出、DNS 和 DHCPv4 配置及 LAN DNS 应答。
- 说明：同次开机直接重试由 [JNY-40](compat-40.md) 覆盖。
- 缺口：覆盖用户在启动稳定性观察期主动停服，不覆盖异常信号退出。
