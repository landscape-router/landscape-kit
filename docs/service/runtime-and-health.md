# 服务、进程与健康检查

## 部署前检查

`install` 必须直接复用 `check` 的结构化检查函数，不执行 `lkit check` 后解析终端文本。

v1 固定检查：

- TCP/UDP `53`；
- TCP `6300`；
- TCP `6443`；
- `check.md` 定义的 root、Linux、内核、BPF、Cgroup、依赖、服务和 DNS 风险；发行版 ID
  只用于诊断，不作为门槛。

结果规则：

- `error`：停止；
- `unknown`：停止；
- `warning`：显示后允许继续；
- `pass`：继续。

`test-support` 的结构化运行时可显式设置 `preflight: skip`，只用于 fake-systemctl
功能测试或真实 systemd 的薄集成测试。该设置不是生产 CLI 参数；生产构建始终执行
本节完整预检，`allow_non_root` 也不再隐式跳过其中若干检查项。

普通安装不自动：

- 卸载或停止 NetworkManager；
- 停止、禁用或 mask `systemd-resolved`；
- 修改 `/etc/network/interfaces`；
- 修改 `/etc/resolv.conf`；
- 调整防火墙、SELinux、sysctl、Cgroup 或内核配置；
- 安装 `iproute2`、`pppd`、Docker 或 Podman。

`lkit install --takeover-network` 是停止、disable 和 mask NetworkManager、Debian
ifupdown 的 `networking.service`、firewalld 与 systemd-resolved 的唯一显式例外。它不卸载
软件包，不修改 SELinux；SELinux 已加载或配置为 enabled/permissive 时在任何变更前拒绝。接管
使用独立的持久回滚机制，见
[网络接管](../network/takeover.md)。

## 进程与旧部署识别

不能依赖 `/proc/<pid>/comm`、`ps` 短名称或 `ss` 展示名称确认 Landscape，因为 Linux 短进程名可能截断，`landscape-webserver` 本身超过常见可见长度限制。

识别流程：

1. 根据固定冲突端口发现候选 PID；
2. 读取 `/proc/<pid>/exe` 的完整执行路径；
3. 通过已打开的 `/proc/<pid>/exe` 文件计算摘要；
4. 读取 NUL 分隔的 `/proc/<pid>/cmdline` 作为辅助证据；
5. 检查参数指向的数据目录和静态目录；
6. 检查候选数据目录是否包含 Landscape 特征文件。

解析 `/proc/net/{tcp,tcp6,udp,udp6}` 时，同一端口可能同时出现监听 socket、健康探测
连接和 TIME_WAIT 条目。实现必须保留该端口的全部非零 inode，再与进程 fd 匹配；不能
用最后一个条目覆盖监听 inode。

判定当前 `lkit` 管理进程必须同时满足：

- 执行文件摘要等于状态记录；
- 执行路径位于真实 landscape 安装根目录的 `releases/<active-version>`；
- 参数中的数据和静态目录对应当前安装；
- 监听套接字属于该 PID。

即使执行文件已被删除，也应尝试通过 `/proc/<pid>/exe` 打开的文件计算摘要；readlink 结果可能带 ` (deleted)`，不能只比较字符串。

外部 Landscape 需由完整执行路径、参数和 Landscape 特征目录共同确认。仅短名称相同不能确认。

证据不足但固定端口被占用时，报告“无法确认的冲突进程”并阻断。无法读取 `/proc` 或进程在识别中变化时使用 `unknown`，不执行未知二进制的 `--version`。

未占用固定端口、也未引用当前安装目录的同名进程不作为安装冲突。

发现 `/root/.landscape-router` 等旧手工部署数据时，`install` 不迁移它，并拒绝可能覆盖或端口冲突的部署；迁移使用独立的 `lkit migrate` 流程，见
[`lkit migrate`](../commands/migrate.md)。

## 服务管理器集成

`lkit` 通过 [`ServiceManager` trait](manager.md) 操作 init 系统。已实现后端:
`systemd`(默认)、`openrc`、`sysvinit`(简单实现)。后端只改变定义渲染与
生命周期操作的实现,不改变工作流语义。生产运行时按
[探测顺序](manager.md#后端探测顺序)选择可用后端;探测不到任何后端时,
所有需要运行态管理的命令明确失败(退出码 `2`,参数使用错误),不留下任何
安装或事务文件。

### daemon 启动与 bpffs

daemon 启动时检查 `/sys/fs/bpf`；未挂载时创建目录并通过 `mount(2)` 挂载 bpffs，
不依赖外部 `mount` 命令。已挂载的 bpffs 不重复挂载；只读或被其他文件系统占用时不
重挂载、不覆盖。任何检查或挂载失败只记录日志，daemon 和 flare 继续启动，Landscape
也不因该结果被阻断。不修改 `/etc/fstab`，停止或卸载 lkit 时不卸载 bpffs。

Landscape 服务定义使用弱依赖和启动顺序：systemd 使用 `After=`/`Wants=lkit.service`，
OpenRC 使用 `use`/`after lkit.service`，SysVinit 使用 `Should-Start`/`Should-Stop: lkit`。
对 daemon 只声明启动顺序，不增加 readiness 等待、重试或 bpffs 挂载成功条件，也不将
其故障传播为 Landscape 的硬依赖失败。OpenRC 下 Landscape 对 `cgroups` 另有
`need cgroups` 硬依赖，与相对 daemon 的弱依赖分开；daemon 自身不要求 cgroups。
Landscape 启动入口执行 `lkit network startup-check`，跨主机启动或已经到期的未确认网络接管
和回滚中的目标配置必须先完成恢复。该检查不把 daemon 的普通重启传播为 Landscape 停服，
见[网络恢复契约](../network/daemon-recovery.md)。
已有受管服务定义仍遵循下述用户变更与原件更新规则。

`test-support` fixture 运行时禁用宿主 bpffs 准备，挂载策略单测使用注入操作，
不触碰宿主 `/sys` 或执行真实挂载。

daemon 的 init 入口为 `lkit daemon --supervise`，三个后端使用相同的子进程退避策略，
见[监管与停止语义](../network/daemon-recovery.md#启动与生命周期)。业务 daemon 的 PID
及恢复能力以 lkit 地盘中的标识为准，不能用 init 的监管进程 PID 代替。

### 可用性判断

- systemd 同时满足:`/run/systemd/system` 存在、PID 1 确认为 systemd、
  `systemctl` 存在且可执行、`systemctl show --property=Version` 能连接
  systemd manager;
- OpenRC:`/etc/init.d` 存在、`rc-service`/`rc-update` 可执行且可应答
  (`rc-update --version`),且 PID 1 不是 systemd;
- sysvinit:`/etc/init.d` 存在、`update-rc.d` 可执行,且 PID 1 不是 systemd。

处理规则:

- 全部后端不可用时,`lkit` 不支持在该主机上部署,所有需要运行态管理的命令明确
  失败(退出码 `2`,参数使用错误),不留下任何安装或事务文件;
- 看似使用某 init 系统,但对应工具缺失、无法连接或权限异常:环境损坏,安装失败;
- systemd 为 degraded 不直接阻断,只要 manager 可通信且 Landscape unit 可启动。

`lkit` 明确依赖发行版自启服务,不再提供 `none`(不托管运行态)部署模式。
各后端由 `ServiceManager` trait 定义统一的注册、启停与状态语义,工作流行为不变。

### 命令会话隔离

业务修改由常驻 daemon 领取结构化请求后直接执行。CLI/TUI 在提交前完成确认，
提交后读取持久化操作记录；前端断线只停止观察。daemon 不启动 lkit worker，不打开
前端终端。生命周期、查询及恢复规则见[事务与中断恢复](../deployment/transactions-and-recovery.md#daemon-原生执行)。

### unit 路径与内容

Landscape 受管 unit 原件（systemd 后端）：

```text
<landscape-root>/service/landscape-router.service
```

systemd 启动副本与注册链接：

```text
/etc/systemd/lkit-managed/<sha256-of-absolute-origin>/landscape-router.service
/etc/systemd/system/landscape-router.service -> 上述启动副本
```

副本位于 PID 1 启动时即可读取的系统目录，安装根可以位于单独挂载的文件系统。
版本化头部绑定逻辑原件路径与正文摘要；后端验证副本归属、内容及挂载要求后，对
工作流返回原件的逻辑路径。安装状态与事务仍记录原件，副本不接受独立编辑。

lkit 常驻 daemon 的 unit 原件与注册为全局（见 [`lkit self`](../commands/self.md)）：

```text
/usr/local/lib/lkit/lkit.service
/etc/systemd/system/lkit.service
```

OpenRC/sysvinit 后端使用同名定义原件,注册为 `/etc/init.d/landscape-router.service`
软链接,内容为 init 脚本(见 [manager.md](manager.md))。

systemd 的 Landscape 注册链接必须能证明属于受管原件及其启动副本；已知归属的
直接原件链接可迁移，迁移保留持久和运行时的启动成员关系及启用、运行状态。
lkit daemon 和 OpenRC／SysVinit 的注册链接直接指向各自原件。普通文件、外部目标、
损坏副本或无法证明归属的内容均属于冲突，拒绝覆盖。

unit 至少包含：

- `ExecStart=<canonical-landscape-root>/current/landscape-webserver --config-dir <canonical-landscape-root>/data --web <canonical-landscape-root>/current/static`；
- `User=root`；
- `Restart=always`；
- `LimitMEMLOCK=infinity`；
- `RequiresMountsFor="<canonical-landscape-root>"`；
- `ExecStartPre=/usr/local/bin/lkit network startup-check`；
- `WantedBy=multi-user.target`。

v1 不传端口参数。不得在 `ExecStart`、`Environment=` 或普通环境文件中保存管理员密码。

安装时先发布并验证启动副本与注册链接，再执行 `daemon-reload`、enable 和 start。
systemd 集成或启动失败时安装失败并回滚。原件刷新与回滚同步副本后才重新加载管理器；
已提交安装的开机启动由 systemd 处理，不依赖 daemon 在启动后另行拉起 Landscape。

### unit 用户变更

状态记录 unit 原件相对路径和 SHA-256。

原件摘要变化时：

- 先解析 unit，确认它仍启动当前 landscape 安装根目录下的 `current/landscape-webserver`，仍使用当前 `data` 和 `current/static`，并保持 `User=root` 与 `LimitMEMLOCK=infinity`；
- unit 无法解析、改变受管可执行文件或数据目录、加入凭据，或破坏上述安全不变量时阻断，不能通过普通确认接受；
- 仅包含其他可兼容用户修改时，交互模式展示变化并要求确认；
- 非交互模式必须使用 `--accept-service-change`；
- 确认后保留用户内容并更新状态摘要。

系统注册链接不能映射到该受管原件，或启动副本的身份与内容校验失败时，属于
所有权冲突，普通确认不可绕过。接受原件变更时必须同步并校验其启动副本。

`lkit` 自身需要升级 unit 格式时，应生成目标内容并展示差异后更新受管原件。

## 不支持的平台

`lkit` 要求主机由受支持的 init 系统管理(见[可用性判断](#可用性判断))。
探测不到任何后端的环境(如容器运行时、无 init 的 chroot)当前**不支持**:

- 探测不到可用服务管理器时,安装、切换、更新、修复、恢复、卸载等命令明确失败并返回
  退出码 `2`(参数使用错误),不创建事务、不写文件;
- 已安装环境(状态记录 `service.manager` 为受支持后端)中对应 init 系统暂时不可用时,
  需要运行态管理的命令同样明确失败,不自动降级为前台进程管理;
- 未来接入其他 init 系统时,由 `ServiceManager` trait 定义统一的注册、启停与状态语义,
  工作流行为不变。

## `/etc/resolv.conf` 主机状态备份

每个需要启动或重启 Landscape 的事务，在对应事务备份目录记录安装前的 `/etc/resolv.conf`：

```text
/root/.lkit/backups/<transaction-id>/host/resolv.conf/
├── metadata.json
└── content
```

`metadata.json` 示例：

```json
{
  "schema_version": 1,
  "path": "/etc/resolv.conf",
  "file_type": "symlink",
  "symlink_target": "../run/systemd/resolve/stub-resolv.conf",
  "mode": 511,
  "uid": 0,
  "gid": 0,
  "content_saved": false,
  "captured_at": "2026-08-01T16:20:00Z"
}
```

`file_type` 只允许：

- `regular`：内容保存为 `content`；
- `symlink`：只保存链接目标；
- `missing`：表示原本不存在。

目录、设备文件或无法识别类型应在启动 Landscape 前失败。

恢复时：

- 普通文件恢复内容、权限和所有者；
- 软链接恢复原始链接目标；
- 原本不存在时删除本次产生的文件；
- 使用临时文件或临时链接加原子替换。

同版本纯验证且不重启服务时不创建该备份。v1 永久保留，由未来 cleanup 管理。

## 健康检查协议

### 启动等待

本节健康检查只适用于由 `lkit` 通过 systemd 启动的 Landscape。

从 `systemctl start` 成功返回后开始，最长等待 `180` 秒，每秒检查一次。
启动阶段的 HTTPS 探测和下一次轮询等待都受剩余时间限制。

进程提前退出或 systemd unit 明确进入 `failed` 时立即失败，不等待超时。

全部成功条件：

- TCP `6300` 正常监听；
- TCP `6443` 正常监听；
- UDP `53` 正常监听；当前 Landscape 的普通 DNS listener 不监听 TCP `53`；
- 监听套接字属于目标 Landscape PID；
- `https://127.0.0.1:6443/api/docs` 返回 `2xx` 或 `3xx`；
- HTTPS 检查允许 Landscape 自签名证书；
- 健康探测恒为直连，不读取任何代理环境变量（见[网络出口与代理语义](../network/proxy.md)）。

`/api/docs` 是 v1 固定且稳定的健康检查路径。

首次安装或 `.lkb` 恢复额外要求：

- `landscape_init.lock` 已生成；
- `landscape.toml` 已生成；
- 初始化日志中没有可识别的致命错误。

### 稳定观察

首次达到全部条件后继续观察 `10` 秒：

- PID 不退出或更换；
- systemd unit 不进入 restarting 或 failed；
- 固定端口监听不消失；
- 到达观察期限时再次检查 unit、进程和监听端口，再请求 `/api/docs` 并获得 `2xx` 或 `3xx`。

任一条件失败即判定目标版本启动失败。
