# lkit v0.6.2 老用户升级

## JNY-14

**升级 lkit 后保留运行中的 Landscape、用户配置和旧备份，整机重启后仍能管理**

- 测试层：Debian QEMU、真实 systemd、正式 lkit v0.6.2、当前候选、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-14.sh)、[虚拟机断言](../../../../scripts/qemu/network/compat_14.py)、[QEMU 入口](../../../../scripts/test-qemu-network-takeover.sh)
- 说明：在全新虚拟机内用 v0.6.2 安装 Landscape 并确认网络接管。`/srv/landscape` 与
  `/root/.lkit` 始终位于系统盘。LAN 客户端登录并写入 DNS、DHCP 配置。确认旧 daemon
  由 systemd 直接启动，Landscape 注册链接指向安装目录原件，安装状态关联已提交的
  schema 4 接管事务。用旧 CLI 创建并按 ID 完整校验一份不含 `backend` 元数据的手工备份。
- 说明：部署候选，执行 `self install` 和 `repair service`。核对候选 supervisor 与 daemon
  子进程、已提交的服务修复事务和启动检查。各阶段两项服务均须永久启用且处于运行状态。
  同一次开机内，Landscape 的 PID 和进程启动时刻必须保持不变。升级后及重启后核对
  安装路径、初始化状态、官方二进制与原版静态包、`landscape.toml` 和含 Flare 预共享密钥的
  `config.toml`，复查原备份的权限和摘要，用候选按原 ID 完整校验，在 LAN 重新登录并比对 DNS、DHCP 配置。
- 说明：整机重启后要求 boot ID 和 daemon 实例 ID 均改变，候选二进制和服务修复事务保持不变。
  通过 `status --json` 和 `network startup-check` 检查管理通道与启动条件。由候选创建并校验
  新备份，比对后端摘要和归档内 `lkit-interfaces.json`，确认候选能从旧接管记录中读取
  WAN、LAN 接口名称及 MAC。配置摘要、网卡快照与备份均留在临时虚拟机内。
- 缺口：不覆盖旧 CLI 从发布仓库直接下载候选、还原旧备份或跨盘迁移。已发布版本间的
  自升级和独立安装盘迁移见 [JNY-05](real-install-recovery.md#jny-05)。
