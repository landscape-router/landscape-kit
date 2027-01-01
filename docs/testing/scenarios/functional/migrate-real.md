# 真实手工部署迁移

## JNY-33

**手工部署迁往只读安装盘时自动恢复旧服务，修复挂载后重试并保留最新业务数据**

- 测试层：CI Debian/systemd QEMU/KVM、生产 lkit、官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[迁移规格](../../../commands/migrate.md)、[QEMU 入口](../../../../scripts/test-qemu-network-takeover.sh)、[场景编排](../../../../scripts/qemu/network/migrate.sh)、[来宾部署与断言](../../../../scripts/qemu/network/migrate_guest.py)、[官方版本与摘要](../../../../scripts/qemu/network/landscape-release.json)、[LAN 与备份验证](../../../../scripts/qemu/network/journey.py)
- 说明：`--migrate` 在空白来宾中下载并校验官方 0.28.3 后端与静态包，使用官方
  `config` 子命令生成初始配置。手写普通文件 `/etc/systemd/system/landscape-router.service`，
  从系统盘 `/opt/landscape` 运行旧实例，数据目录为 `/root/.landscape-router`。
  来宾停用并屏蔽竞争的网络管理、DNS 与防火墙服务，旧实例独立管理 WAN 和
  `br_lan`。LAN 客户端登录并创建两条 DNS 重定向，修改 DHCP 地址池、租期及自定义选项。
  核对实际 SQLite 记录和导出内容后安装 lkit daemon。
- 说明：将独立的 `/dev/vdb` 挂载点 `/srv` 重新挂载为只读。执行
  `lkit --non-interactive migrate --from /root/.landscape-router --install-dir /srv/landscape --no-probe --yes`，
  要求旧实例停止后目标重建遇到 `EROFS`，CLI 退出 5，事务为 `rolled_back`。
  在安装盘仍只读时核对原件摘要、开机链接、服务启用状态、新 PID、旧可执行文件和数据库身份。
  目标目录为空，尚无安装状态。通过 LAN 重新登录、访问前端、比对导出配置并查询 DNS。
- 说明：在恢复的旧服务中修改、删除和新增 DNS 记录，再次修改 DHCP 租期及自定义选项。
  将同一安装盘恢复为可写后重试相同命令，要求退出 0、新事务提交、原回滚事务及备份保留。
  两次迁移分别核对 daemon 回执、备份摘要、`lkit backup verify`、归档内官方二进制和当次导出配置。
  受管 unit 应接替原注册路径，原件保存在成功事务目录。核对运行二进制、静态页面、安装状态、
  `current`、旧数据库和独立新数据库中的最新业务记录。真实重启后再次核对服务、数据库、
  LAN 登录、配置导出、前端和 DNS 应答。
- 缺口：覆盖显式指定配置目录、与受管服务同名的普通文件 unit 和同版本迁移。
  未覆盖无参数启动时的 cgroup 反查、前台进程或官方在线对照。
