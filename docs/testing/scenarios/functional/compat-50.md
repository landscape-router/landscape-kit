# 真实 Landscape 本机管理员密码重置

## JNY-50

**官方 0.29.2 拒绝不支持的命令，同版本开发构建迁移管理员后在线改密并整机重启**

- 测试层：CI Debian/systemd QEMU/KVM、候选 lkit、真实 Landscape、虚机内 HTTPS 与只读 SQLite
- 状态：`部分覆盖`
- 证据：[宿主机编排](../../../../scripts/qemu/network/compat-50.sh)、[登录、迁移和进程断言](../../../../scripts/qemu/network/compat_50.py)、[官方资产摘要](../../../../scripts/qemu/network/compat-releases.json)、[本机改密](../../../commands/auth.md)、[受管同版本替换](../../../commands/custom.md)、[上游账号迁移](https://github.com/ThisSeanZhang/landscape/blob/62760d36d23e219d5eb4f7b358e8db86ad29760b/landscape-database/src/provider.rs)、[上游会话校验](https://github.com/ThisSeanZhang/landscape/blob/62760d36d23e219d5eb4f7b358e8db86ad29760b/landscape/src/sys_service/auth_service.rs)
- 说明：虚机在安装前随机生成原密码和新密码，分别写入 root 所有的 `0600` 文件。安装并确认官方
  0.29.2 后，以 `admin` 登录并读取受保护的配置。执行
  `lkit --non-interactive auth reset-password --password-file <路径>`，须返回 `2` 并明确提示缺少
  `auth reset-password --stdin` 能力。原密码仍能登录，新密码须收到 `401 auth.invalid_credentials`，
  数据库中没有开发版账号迁移记录。
- 说明：CI 从上游提交 `62760d36d23e219d5eb4f7b358e8db86ad29760b` 构建版本号为 0.29.2 的后端和配套前端。
  开发版的 `/api/docs` 跳转到前端提供的 `/docs/`，须包含实际的 `static/docs/index.html`。
  宿主机通过 `LKIT_QEMU_AUTH_BINARY` 取得后端和同目录的 `static.zip`，用 SCP 传入虚机并分别核对 SHA-256。
  虚机用 `lkit package create` 将同一次构建的前后端打包，通过
  `lkit custom <程序包> --allow-same-version --no-probe --yes --expect-sha256 <摘要>` 部署。核对已提交的同版本
  切换事务、自动保护备份、活动进程与安装记录中的后端摘要、提交号和配套静态包摘要。开发构建的
  官方验证状态须为 `unverified`。
- 说明：原 SQLite 数据库须已应用 `m20261226_000002_auth_users_and_settings`，`auth.bootstrap`
  记录来源为 `toml`，且只有一个启用的超级管理员。原密码登录后，通过
  `/api/v1/system/config/auth/session` 确认本地账号为 `admin`。再次执行同一条改密命令，省略
  `--user`，须返回 `0`。新密码登录须得到可用的本地管理员会话，无需再次改密。原会话须收到
  `401 auth.invalid_token`，原密码须收到 `401 auth.invalid_credentials`。账号 ID 保持一致，
  `token_version` 只递增一次。
- 说明：分别比较两次改密命令前后的 Landscape、lkit 监督进程和 daemon 子进程 PID、安装状态、
  事务与操作清单。整机重启后再次核对新旧密码、管理员身份、令牌版本、迁移时间和受管部署。
  全程保留原数据库和初始化锁，初始化及持久化 TOML 内容不变。密码、令牌、配置响应和保护备份
  留在一次性虚机内，断言日志只记录检查结果。
- 缺口：成功改密仅覆盖指定的上游开发构建与单一本地管理员。未覆盖多账号选择、禁用账号、
  启动参数覆盖密码或浏览器交互。
