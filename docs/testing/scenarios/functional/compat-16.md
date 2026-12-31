# Landscape 跨配置生成版本升级

## JNY-16

**从 0.25.0 升级至 0.25.1，保留数据库业务配置并验证原生配置生成接口**

- 测试层：Debian/systemd QEMU、正式 lkit 与官方 Landscape、外部 LAN 客户端
- 状态：`部分覆盖`
- 证据：[升级与整机重启](../../../../scripts/qemu/network/compat-16.sh)、[LAN、SQLite、保护备份与原生命令断言](../../../../scripts/qemu/network/compat_16.py)、[switch 契约](../../../commands/switch.md)、[初始化配置生成](../../../interaction/initialization-and-credentials.md)
- 说明：lkit `v0.6.2` 在同盘的 `/srv/landscape` 安装并确认 `0.25.0`。外部客户端以原管理员登录，
  通过 API 创建 `upgrade16.lkit.test → 198.51.100.16`，修改 `br_lan` 的 DHCPv4 地址池和租期。
  这两项编辑仅在旧版执行一次。首次安装的 TOML 中没有该 DNS 规则，租期也与编辑后的 1800 秒不同。
- 说明：分别在写入后、候选 lkit 接管并修复服务后、正式 `switch` 升级后和整机重启后，
  重新登录并读取 HTTPS 首页、DNS 规则、DHCPv4 配置与运行状态、相应版本的配置导出。
  从 LAN 直接查询路由器的 DNS，核对 A 记录。虚拟机内只读检查 SQLite 业务行与数据库 inode，
  比较 `landscape_init.toml` 和 `landscape_init.lock` 的 inode、修改时间及摘要。
- 说明：核对已提交的升级事务及其自动保护备份引用、文件权限和 SHA-256，执行
  `lkit backup verify`。从该 `.lkb` 读取旧版程序和配置，验证程序摘要与升级前一致，
  `0.25.0` 配置包含通过 API 写入的 DNS 和 DHCP 设置。
- 说明：升级后在临时目录单独调用当前 `landscape-webserver config --stdout`，
  传入独立的 `--admin-user`、`--admin-pass` 和 LAN 参数。校验生成的 TOML 版本、凭据、
  网桥成员及 DHCP 服务地址，确认没有生成配置文件。输出仅在内存中解析，全程不执行 `reinit` 或导入。
- 缺口：DHCPv4 验证截至配置和服务运行状态，未验证独立客户端实际取得租约。
  原生命令验证截至生成 TOML，未覆盖通过新版 `reinit` 应用该配置。
