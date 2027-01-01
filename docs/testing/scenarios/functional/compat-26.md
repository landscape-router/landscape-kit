# 旧版网络接管后的重新初始化预检

## JNY-26

**lkit v0.6.2 接管后保留未屏蔽的 networkd，候选版拒绝 reinit，原路由器继续提供服务**

- 测试层：Debian/systemd QEMU/KVM、正式 lkit v0.6.2、候选 lkit、官方 Landscape 0.28.3、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[场景编排](../../../../scripts/qemu/network/compat-26.sh)、[来宾机断言](../../../../scripts/qemu/network/compat_26.py)、[LAN 业务验证](../../../../scripts/qemu/network/journey.py)、[reinit 契约](../../../commands/reinit.md)、[原生 CLI](../../../../lkit-cli/src/commands/reinit_native.rs)、[宿主服务检查](../../../../lkit-cli/src/service/host_network.rs)
- 说明：用正式 lkit `v0.6.2` 在系统盘的 `/srv/landscape` 安装 Landscape `0.28.3` 并确认网络接管。
  LAN 客户端写入两条 DNS 重定向规则，修改 DHCP 地址池、租期和自定义选项，保存业务基线。
  核对旧版直接运行的 daemon 和已提交的 schema 4 安装事务。该事务的宿主服务列表不包含 networkd。
  NetworkManager、firewalld 和 systemd-resolved 均已停止且持久屏蔽，networkd 服务和套接字已安装、
  未运行且没有屏蔽。
- 说明：原子部署候选 lkit，执行 `self install` 和 `repair service`，保留旧接管事务和宿主服务状态。
  通过 LAN SSH 在来宾机内直接执行一次 `lkit --lang en reinit`。接管检查先于凭据和网络计划收集。
  要求退出码为 `1`，标准错误明确指出 `systemd-networkd.socket` 未完全接管，并说明服务须停止且
  持久禁用激活途径。命令成功、缺少终端或口令、其他预检失败和 SSH 中断均使场景失败。
- 说明：拒绝前后核对 Landscape PID 和进程启动时间、候选 daemon 身份、安装状态、事务及备份摘要，
  确认没有新增操作、暂存口令或待提交状态。核对原数据目录和 SQLite inode，执行只读
  `PRAGMA quick_check`，比较初始化文件、初始化锁和持久配置摘要，复核 `br_lan` 成员及
  `192.168.10.1/24` 管理地址。新建 LAN SSH 连接校验官方程序和静态包摘要，用原管理员重新登录
  HTTPS，核验首页、配置导出、DNS 和 DHCP 配置及两条 LAN DNS 应答。
- 缺口：限于 Debian NetworkManager 来宾机的旧接管预检。满足持久屏蔽要求后的交互重建见
  [JNY-15](compat-15.md#jny-15) 和 [JNY-21](compat-21.md#jny-21)。
