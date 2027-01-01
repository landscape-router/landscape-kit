# 宿主网络适配（hostnet）

## 职责与边界

`lkit-hostnet` 负责按接口交接、持久排除、状态复核和原管理器恢复。CLI 负责网络向导、事务和整机服务。
整机模式见[网络接管](takeover.md)。接口模式要求 systemd 上只有一个受支持的活动网络管理器，
使用简单独立的有线物理口，拒绝现有上下层依赖、克隆 MAC 和要复用的同名网桥。
网卡菜单会跳过 `/sys/class/net` 下的 `bonding_masters` 等普通属性文件。加载 Bond 模块后仍可选择独立物理口，选中已有 Bond 的成员口会在接管前被拒绝。
配置生成工具如 Netplan 以其实际运行的后端为准。若后端或配置不受支持，安装停止，不自动扩大接管范围。

| 运行中的管理器 | 交接与恢复 |
| --- | --- |
| NetworkManager 1.46+ | 使用 nmcli 断开原连接并退出管理，按 MAC 和桥名设置 udev 规则。要求活动连接有唯一、持久且绑定设备的以太网 profile。恢复时按 UUID 激活。依赖 busctl、udevadm。 |
| systemd-networkd | 需要 networkctl 支持包含接口、地址和路由信息的 JSON 输出。逐口 down，通过独立的 Unmanaged 配置排除选中接口，重载后核对旧地址和默认路由。恢复时先放下选中接口、撤销该文件并重载，仅对尚未恢复的接口重新配置。 |
| Debian ifupdown 0.8 | 使用 ifquery、ifdown 和 ifup，仅改写主配置和 interfaces.d 直接子文件中的选中口。核对原始备份和改写后摘要，恢复时保留未选中口的运行状态。 |

DNS 和防火墙属于整机变更。已安装的 systemd-resolved 和 firewalld 会停止并持久屏蔽。
NetworkManager 通过独立的 `dns=none` 配置停止全机 DNS 更新，包括未选中接口。
`lkit` 不编辑现有 NetworkManager profile 或 networkd 的原有配置文件。

Ubuntu 24.04 的 networkd 可能在恢复 DHCP 后仍将旧的 IPv4 默认路由报告为 `configured,removing`。
恢复检查只对来源为 `foreign`、协议为 `boot`、度量值为 0 的这类路由核对内核路由表。
只有所选接口的主路由表中仅剩与 networkd 一致的 DHCP 默认路由时，才忽略这条过期记录。首次接管仍要求地址和路由已经配置完成。

## 事务与恢复

按接口安装使用 daemon 能力 `install-interfaces-v1.pid`、操作记录 v15 和安装事务 v17。
`interface_lease` 保存原事务 ID、接口名与 MAC、管理器快照和交接阶段。
`prepared` 尚未改动网络，`applying` 可恢复部分交接，`acquired` 表示已核实原管理器释放接口。
确认时再次检查原管理器、排除规则和整机服务。回滚先停止 Landscape，再清理已交接的链路，
恢复原 DNS、服务与连接。清理完成标记防止恢复重试删除原管理器已重新获取的地址。

按接口重配使用事务 v18，沿用首次接管的恢复快照与 WAN/LAN 选择。
重配回滚恢复之前的 Landscape 配置。卸载按首次接管记录交还接口。
更新和修复会核验按接口接管状态。采用 NetworkManager 的安装只豁免该管理器运行中的检查，其他冲突仍会阻止操作。
卸载在停服前检查 DNS 备份与后端恢复条件。若 ifupdown 同一文件的其他网卡配置被编辑，卸载会保留现有服务和文件并报告冲突。
首次接管的 `backups/<id>/host/` 目录用于恢复，安装期间应保留。

## ifupdown 文件编辑层


```text
lkit-hostnet
├── lib.rs          crate 根、错误类型、公共 trait
├── ifupdown/       ifupdown 适配器（阶段一实现）
│   ├── collect.rs  文件清单收集（主文件 + source）
│   ├── parse.rs    保守解析器（ifupdown(5) 语义）
│   ├── edit.rs     改写计划与应用（原子写回）
│   ├── backup.rs   逐字备份 + manifest.json
│   └── validate.rs ifup dry-run 校验
├── nm/             NetworkManager 适配器（后续迭代）
└── networkd/       systemd-networkd 适配器（后续迭代）
```

适配器实现统一的 trait（阶段一仅实现 ifupdown 分支）。调用方应优先使用
`execute_unmanage`；分步方法保留给适配器专项测试和后续适配器实现：

```rust
pub trait HostNetworkAdapter {
    fn collect(&self, sources: &FileSources) -> Result<FileSet, HostNetError>;
    fn plan_unmanage(
        &self,
        file_set: &FileSet,
        selected: &[String],
    ) -> Result<EditPlan, HostNetError>;
    fn apply(&self, plan: &EditPlan) -> Result<EditOutcome, HostNetError>;
    fn backup(&self, plan: &EditPlan, dest: &Path) -> Result<Manifest, HostNetError>;
    fn restore(&self, manifest: &Manifest) -> Result<(), HostNetError>;
    fn restore_if_unchanged(
        &self,
        manifest: &Manifest,
        plan: &EditPlan,
    ) -> Result<(), HostNetError>;
    fn validate(&self, file_set: &FileSet, tools: &ToolPaths) -> Result<Validation, HostNetError>;
    fn execute_unmanage(
        &self,
        sources: &FileSources,
        selected: &[String],
        backup_dir: &Path,
        tools: &ToolPaths,
    ) -> Result<UnmanageOutcome, HostNetError>;
}
```

`execute_unmanage` 固定执行 收集 → 改写计划 → `backup` → `apply` → `validate`。
backup 成功后的 apply 错误、validate 错误或 dry-run 非零退出都会自动执行
`restore_if_unchanged`：逐个检查清单中的所有文件，仍处于本次编辑结果的文件全部尽量恢复，
仍是原始快照的文件跳过；单个文件发生缺失、路径不安全或外部内容/元数据漂移时不中断其余可安全
恢复的文件，并在全部尝试完成后返回 `RecoveryFailed`。显式调用
`restore` 仍按 manifest 无条件恢复。工具缺失返回 `Validation::Unavailable`，视为
warning 性质的成功结果。`FileSet` 为空或计划为空时不创建备份目录。

`FileSources`、backup 目录和 manifest 中的路径必须是绝对路径。配置入口和 source 最终
文件必须是普通非符号链接文件；符号链接会在任何写入前以 `PathSafety` 阻断。

## ifupdown 适配器

### 文件范围

- 主文件 `/etc/network/interfaces`（路径注入，默认即该路径）；
- 主文件中 `source <glob>` 和 `source-directory <glob>` 指令展开的匹配文件（Debian
  默认 `source /etc/network/interfaces.d/*`）；`source-directory` 只收集文件名符合
  `[A-Za-z0-9_-]+` 的普通文件，跳过普通子目录，同时拒绝符号链接及其他非普通文件；
- 文件中不包含选中接口 stanza 时视为"该接口不由 ifupdown 管理"：不修改任何文件。

### 解析规则（ifupdown 0.8 常用语法）

- 行首 `#` 为注释，空行与空白行原样保留；顶层关键字允许前导空白；支持 LF/CRLF 行尾，解析时去掉行尾
  `\r` 但改写仍保留未修改物理行的原始字节；
- `auto <iface...>`、`allow-* <iface...>` 声明接口的自动选择组；接管时从这些行中
  删除已选接口，空行整体删除；
- `iface <iface> <family> <method>` 开启一个接口块，可带 `inherits <template>`；
  其后跟随的选项可以缩进，也可以不缩进；下一个标准顶层关键字
  （`iface`、`auto`、`allow-*`、`mapping`、`rename`、`source`、`source-directory`、
  `no-auto-down`、`no-scripts`）结束当前块；空行和注释不结束当前块；
- 非注释行末尾的反斜杠会与下一物理行合并，注释行（前导空白后以 `#` 开头）末尾的反斜杠不
  触发续行；无法结束的续行、未知顶层语句和畸形 stanza 返回解析错误，不修改任何文件；
- 同一接口可同时存在 `inet` 与 `inet6` 块，分别改写；
- 同一接口在多个文件中（主文件与 interfaces.d）存在重复块：全部改写并全部备份；
- 无法归类的行、畸形块结构、`source` 展开失败：返回解析错误，不修改任何文件。

### 改写规则

对每个选中接口（WAN + 全部选中 LAN）的每个 `iface` 块：

1. `method` 改写为 `manual`（如 `iface eth0 inet static` → `iface eth0 inet manual`）；
2. 删除 `inherits` 和该块的所有选项物理行；
3. 从 `auto`、所有 `allow-*`、`no-auto-down`、`no-scripts` 行删除选中接口，避免
   networking.service 或 ifupdown hook 再次处理这些接口；剩余接口和顺序保留。

已处于 `manual`、无 inherits 且无选项的块跳过改写，多次接管幂等；选中接口使用
`ppp` 或 `loopback` 方法时拒绝改写。mapping、rename 模式，以及未选中接口通过
VLAN 子接口名（含多层 `<iface>.<vid>`）、旧式别名（`<iface>:<alias>`）、`inherits`，
或 `vlan-raw-device`/`bond-master`/`bond-slaves`/`slaves`/`bridge_ports`
（选项名按 ifupdown 规则大小写不敏感且 `-`/`_` 等价，含 `bridge_ports regex` 及
VLAN/别名端口名）依赖选中接口时拒绝改写；选中接口列表为空时返回空计划。改写与恢复均为独占临时文件 +
rename 原子写回，恢复 mode/uid/gid；ACL/xattr 不在当前范围。

### 备份与恢复格式

`backup(plan, dest)` 要求 `dest` 是不存在的绝对路径，把每个待改写文件逐字复制到
`dest/<序号>/<源文件名>`，并写 `manifest.json`（`backup` 字段为绝对路径）。清单还
记录源文件的 mode、uid、gid；备份文件和 manifest 使用 `0600`：

```json
{
  "schema_version": 1,
  "files": [
    {
      "original": "/etc/network/interfaces",
      "backup": "/var/lib/.../backups/0/interfaces",
      "metadata": { "mode": 420, "uid": 0, "gid": 0 }
    }
  ]
}
```

`restore(manifest)` 先完整读取并验证所有备份，再按 `original` 路径逐字覆盖恢复每个
文件，覆盖前不要求文件仍处于改写状态（幂等），用于显式回滚/卸载。事务失败使用
`restore_if_unchanged`，先校验 manifest 与改写计划一致，再尽量恢复所有仍处于本次编辑结果
的文件；单个文件缺失、被替换为符号链接或发生外部漂移时保留现场并继续恢复其余未漂移的已改写
文件，最后返回首个错误。
恢复后接口是否立即重新配置（如 `systemctl restart networking.service` 重新执行
`ifup -a`）由调用方决定，本 crate 不执行。

### 原子写回

改写与恢复均采用带进程 ID 和原子序号的独占临时文件（`create_new`），写入后精确
设置权限/所有者，执行 `sync_all`、rename 和父目录 fsync；失败不跟随临时文件符号链接。

### 校验

- `validate` 调用注入的 `ifup --no-act --interfaces=<主文件> --all` 对编辑后的文件集合
  做 dry-run；
- 工具路径缺失或不可执行：返回 `Validation::Unavailable`（warning 性质），
  不阻断调用方；
- 分步调用时，dry-run 非零退出返回 `Validation::Failed(stderr)`；事务入口会自动恢复
  备份并返回 `ValidationFailed`；
- 真实 Debian 容器测试使用 `ifup --no-act --interfaces=<path> --all` 验证改写后的文件；
  fake ifup 测试同时断言参数契约。

## 错误模型

独立 `HostNetError`（thiserror），至少包含：

- `UnreadableFile(path, io)`——读取/写入失败；
- `UnsupportedSyntax(path, line, reason)`——解析失败；
- `UnsupportedMethod(path, iface, method)`——`ppp`、`loopback` 等不支持的方法；
- `SourceExpansionFailed(path, source)`——`source` 展开失败；
- `AtomicWriteFailed(path, io)`——tmp/rename 失败；
- `ValidationFailed(exit, stderr)`——dry-run 校验失败并已成功恢复；
- `ConcurrentModification(path)`——plan/backup/apply 之间文件内容或元数据发生变化；
- `RecoveryFailed(operation, recovery)`——操作失败且恢复也失败；
- `PathSafety(path)`——路径不是绝对路径、目标已存在或文件类型不安全等。

## 测试策略

- **单元测试**（crate 内，`std::env::temp_dir()` 建临时目录，不新增 dev-dependencies）：
  - 解析矩阵：注释（含行尾反斜杠）、空行、缩进/非缩进选项、续行、`auto`/`allow-*`、
    `mapping`、`rename`、`inherits`、interfaces.d `source`、`source-directory`
    （跳过普通子目录、拒绝符号链接）、重复 stanza、`inet`+`inet6` 双块、损坏文件、
    畸形块和不安全 shell 展开拒绝；
  - 改写：`static`/`dhcp`/`manual` 等 method 到 `manual`、删除自动选择项和选项物理
    行、注释与无关接口逐字节保留、已 manual 的幂等、`ppp`/`loopback`/mapping/rename/
    VLAN/alias/`vlan-raw-device`/`bond-master`/`slaves`/`bridge_ports regex`/bridge/bond
    拒绝、内容漂移拒绝、mode/uid/gid 保留；
  - 备份/恢复：逐字一致、私有备份、幂等恢复、guarded rollback 保留外部修改并在单文件
    缺失/符号链接/漂移时继续恢复其余文件、manifest 元数据往返、schema/符号链接拒绝；
  - 原子写回：独占临时文件、旧临时符号链接不跟随、失败路径不留残留。
- **集成测试**（crate `tests/`）：收集 → 备份 → 改写 → 校验 → 恢复 全流程；
  fixture 提供假 `ifup` 脚本验证校验分支（成功/失败/缺失三种）。
