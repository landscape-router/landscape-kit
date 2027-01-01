# lkit 已发布版本间的自升级

## JNY-29

**验证 v0.6.2 拒绝 rc4 标签后的原安装，使用 v0.7.1-rc2 自升级至 rc4，再由候选接管并重启**

- 测试层：CI Debian QEMU/KVM、真实 systemd、GitHub Releases、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-29.sh)、[升级与持久性断言](../../../../scripts/qemu/network/compat_29.py)、[发布包固定值](../../../../scripts/qemu/network/lkit-upgrade-releases.json)、[v0.6.2 的版本解析](https://github.com/landscape-router/landscape-kit/blob/v0.6.2/lkit-cli/src/commands/self.rs#L593-L617)、[rc2 的自升级实现](https://github.com/landscape-router/landscape-kit/blob/v0.7.1-rc2/lkit-cli/src/commands/self.rs)
- 说明：用 v0.6.2 在系统盘的 `/srv/landscape` 安装 Landscape 0.28.3 并确认网络接管。
  LAN 客户端写入两条 DNS 记录、DHCP 地址池、租期和自定义选项。旧 CLI 创建手工备份，
  核对托管副本与导出文件一致，确认 LKB1 标明 v0.6.2 且没有 `backend` 字段。
- 说明：v0.6.2 实际执行 `lkit self upgrade --version v0.7.1-rc4`。它先获取公开发布信息，
  再要求预发布标识的最后一段全为数字。场景要求退出码 2 及对应的标签错误，网络故障会使场景失败。
  拒绝后复核 CLI 的版本、大小、摘要和 inode，以及原 daemon 的 PID、启动时刻和运行文件。
- 说明：宿主按固定摘要准备 v0.7.1-rc2。虚拟机校验后单独原子安装该版本并执行 `self install`。
  由 rc2 再次执行同一条 `self upgrade` 命令，从公开仓库获取发布信息、校验清单和 rc4 二进制。
  要求命令成功、CLI inode 改变、daemon 重启，运行文件与固定大小、SHA-256 和版本的 rc4 一致。
  这三个阶段均核对两项服务的注册与定义、安装状态、事务和备份清单保持原样。
- 说明：单独原子部署当前候选，执行 `self install` 与 `repair service`，检查 supervisor、daemon 子进程、
  管理接口、已提交的修复事务和 systemd 启动副本。整机重启后要求 boot ID 与 daemon 实例 ID
  改变，候选摘要与修复事务保持不变，`network startup-check` 成功。
- 说明：整机重启前 Landscape 的 PID 和启动时刻保持不变。每阶段均检查两项服务运行且永久启用，
  核对 lkit 与 Landscape 配置、原备份的私有权限和摘要，按原 ID 执行 `backup verify`。
  从 LAN 重新登录，检查 HTTPS 首页、配置导出、DNS 查询与 DHCP 设置。凭据和备份留在临时环境内。
- 缺口：v0.6.2 无法直接自升级到该 rc4 标签。此场景不执行旧备份恢复，恢复验证见 [JNY-20](compat-20.md#jny-20)。
