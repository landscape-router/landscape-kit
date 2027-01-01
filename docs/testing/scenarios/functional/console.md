# Ratatui 管理控制台场景

## UI-01

**裸 lkit 显示固定侧栏与安装面板**

- 测试层：Clap 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：内存终端断言品牌、Navigation、Install root 和安装操作均已渲染，不要求测试进程
  连接真实终端；同时断言 Repository URL 默认隐藏、仅在选择 Custom HTTP 后显示，字段导航
  会跳过隐藏行，并验证所有安装字段都有随选择变化的说明。网络接管开关暂隐藏，不在
  表单字段中；systemd、OpenRC 和 SysVinit 均启用接管。

## UI-02

**安装表单生成与 CLI 等价的结构化请求**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：覆盖精确版本、自定义 HTTP 仓库、安装根目录、管理员、双重掩码密码和 service
  manager；断言密码不出现在 Debug 或 CLI args，并在离开控制台后进入共享命令分发与
  daemon 操作 判断。

## UI-03

**控制台退出恢复 raw mode、alternate screen 与光标**

- 测试层：PTY CLI fixture E2E
- 状态：`已覆盖`
- 证据：[控制台恢复契约](../../../interaction/console.md)、[CLI fixture E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：真实 PTY 驱动裸 `lkit`，断言第一次 Esc 只进入等待状态、第二次 Esc 才显示确认层，
  Enter 确认后离开 alternate screen；Ctrl+C 仍立即返回 130，且两条路径均保持 ECHO 启用。

## UI-04

**Esc 从 Install 面板返回侧栏，Left 与 Right 各司其职**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[控制台输入规格](../../../interaction/console.md)、[控制台按键测试](../../../../lkit-cli/src/console/)
- 说明：覆盖从侧栏进入 Install 面板后使用 Esc 返回侧栏菜单选择（退出确认只在导航层
  生效，面板内 Esc 不进入退出等待态）；Left 与 Right 在表单内切换仓库枚举且不改变焦点
  （Left 反向、Right 正向，检查汇总态保持不变）。没有左右切换语义的面板按 Left 返回
  侧栏导航、按 Right 无动作（Install 检查汇总态的 Enter/Right 是展开检查详情，Update
  非枚举字段的 Left/Right 为 no-op 不落回侧栏）；Backup 详情页内 Left 由详情视图消费，
  仅 Esc 返回列表。

## UI-05

**Install 后台运行并展开部署前检查结果**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)、[`lkit check` 规格](../../../check.md)
- 说明：覆盖检查汇总、检查与表单间的焦点移动、分组详情、非通过原因与建议，以及 Esc 收起
  详情而不触发退出确认；详情底栏同时显示 `Ctrl+C Exit` 和 `Esc Close`，明确区分退出控制台
  与收起详情；检查任务通过后台线程运行。

## UI-06

**控制台即时切换并在底栏显示切换目标语言**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台输入规格](../../../interaction/console.md)、[本地化规格](../../../interaction/i18n.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：断言英文底栏显示目标语言（`[L] Switch to 中文 (zh)`，所见即所得）、`L` 切换
  后的中文导航与中文底栏（`[L] 切换到 English (en)`），
  并验证文本编辑状态下 `l` 仍写入字段而不切换语言。中文界面的完整屏幕由
  [`UI-17`](#ui-17) 快照与 [`UI-18`](#ui-18) termlens 用例（中文屏幕文本锚点、
  切换后写回 `[ui] language`）固定。

## UI-07

**右侧面板焦点在基础终端颜色下保持可见**

- 测试层：Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台输入规格](../../../interaction/console.md)、[样式验收标准](../../../interaction/ui/README.md)、[控制台渲染测试](../../../../lkit-cli/src/console/)
- 说明：Overview 和 Install 面板标题显示 `> ` 焦点标记；Install 当前字段使用 `> ` 和基础
  Cyan 背景，不依赖 truecolor 支持。样式令牌（`FOCUS_SELECTED` 等）定义见样式验收标准。

## UI-08

**网络接管从 Install 表单进入无侧栏全屏向导,结果页可直接确认接管**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：覆盖从 Install 表单进入无侧栏网络向导、WAN 配置面板（Static/DHCP client tab、
  静态字段与底部“确认并继续”按钮）、LAN 空集合的 WAN-only 计划，以及 LAN
  列表的 Up/Down、Space、Enter 语义。systemd 的 Install 面板启用网络接管，激活
  “开始安装”进入向导；OpenRC/SysVinit 使用相同向导和 daemon 恢复契约。
  daemon 操作 的安装页在下载阶段可停止，配置阶段
  忽略停止请求，结果页等待 Ctrl+C。安装/reinit 完成且存在待确认网络接管事务时，
  结果页底栏显示确认入口（`Enter Confirm takeover`），确认层正文说明断连后果与兜底
  语句（`lkit network confirm` / `lkit network rollback`）；确认后退出全屏页内联执行
  与 CLI 相同的 `lkit network confirm`。待确认/收尾中的事务才提供入口，自动回滚中
  不提供，与阻塞屏 `takeover_confirm_allowed` 语义一致；阻塞屏仍在重连后承担兜底
  确认。

## UI-09

**环境检查门禁阻止不安全的 Install 操作**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：NotRun/Running 时焦点停留在检查汇总并提示等待；Pass 和 warning 可进入表单；
  Error、unknown 和后台线程失败通过处理弹窗阻断所有进入表单、开始安装和网络向导的路径。
  弹窗支持 Enter 查看详情、Esc 关闭、R 重跑，无强制跳过入口；进入表单后重跑变为阻断状态时，
  “开始安装”与网络向导入口激活前同样复查。

## UI-10

**网络向导预填与计划摘要确认**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)
- 说明：WAN 列表显示首个发现 IPv4 和该接口首个默认网关；选中后进入 WAN 配置面板，
  tab 以完整对预填并默认 Static，缺任一项默认 DHCP。Static/DHCP 用 Left/Right 切换，
  静态地址/CIDR 与网关同页编辑，底部“确认并继续”按钮校验并前进；选择 LAN 后在同一页
  填写管理地址与 DHCP 范围并一次性确认。计划摘要展示 WAN、LAN、LAN 配置和接管影响；
  Enter 开始安装，Esc 逐步回退，在 WAN 首页打开取消确认层。

## UI-11

**Backup 面板支持列表、创建、详情、导出与恢复**

- 测试层：Rust 单元、Ratatui TestBackend、终端夹具 E2E
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[备份命令](../../../commands/backup.md)、[面板测试](../../../../lkit-cli/src/console/tests/backup.rs)、[多终端备份夹具](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：列表和详情页按 E 导出已有备份，覆盖路径粘贴、长路径、取消、重试、避免重复提交和延迟刷新。
  终端夹具 `daemon_backup_survives_console_exit_and_other_terminal_observes_one_result` 在导出时输入已有文件名，
  核对改名提示、保留的路径与备份 ID。用退格键修改文件名后重试，原文件内容不变，新副本与 CLI 导出一致且通过完整校验，备份列表与任务记录不变。
  非 root 或安装状态不可读时面板只显示原因提示。已安装与未安装状态下均由 daemon 提供元数据列表（带表头，列依次为创建时间、大小、ID 后缀、版本、后端状态与备注，备注为空
  不影响列对齐），Enter 打开 metadata 详情（**后端状态排第一，其后备注**,含文件大小,进入详情自动后台
  `verify` 并写底栏，V 可手动重校验，R 打开恢复或重新部署确认层但校验失败时弹损坏框）。
  已安装时可在顶部创建备份并编辑备注，在列表或详情按 D 确认删除。
- 说明：终端夹具 `console_restore_rejects_stale_confirmations_then_retries` 在已安装实例中创建带备注的备份，另一终端打开详情，等待自动校验成功后按 R。
  停在确认层时分别删除目标、换入另一份同版本备份，或通过 `repair static` 改变安装状态。
  按 Enter 后全屏页显示失败原因，关闭后重新选择并校验，恢复成功进入网络确认窗口，按两次 Enter 完成确认。现场和事务断言见 [RST-13](backup-and-restore.md#rst-13) 和 [RST-16](backup-and-restore.md#rst-16)。
- 说明：未安装时隐藏创建与删除入口，按 R 打开重新部署确认层并展示目标目录、物理接口与 MAC 映射、备份定义管理地址的说明和确认窗口。
  终端夹具 `console_redeploy_from_retained_backup_after_uninstall` 验证目标目录已有 `data/` 时按 Enter 拒绝部署，保留用户文件。
  移走目录后按 V 重新校验，查看网络计划后按 Esc 返回同一备份的详情页，
  核对任务记录不变、安装状态文件与 `current` 均未创建。再次按 R 查看计划并确认后提交 `bootstrap`，在全屏恢复页完成网络确认。
  列表行单行展示、备注恒排最后且按剩余长度截断，完整备注进详情页。恢复与重新部署确认层 Enter 前必须通过校验且与当前安装状态一致
  （未校验先启动并提示校验中，失败弹损坏框），通过才提交；`--yes` 与 `--accept-network-config` 由控制台确认层覆盖。
- 缺口：损坏条目标记仅通过注入元数据覆盖。

## UI-12

**Update 面板：字段、后台解析分支、确认层与结构化请求**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`部分覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[`lkit update`](../../../commands/update.md)、[控制台测试](../../../../lkit-cli/src/console/)、[CLI fixture E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：[PTY fixture](../../../../lkit-cli/tests/install_fixture_e2e/console.rs) 的 `console_update_submits_once_and_obeys_detach_and_cancellation_boundaries` 验证真实控制台单次提交、断开观察与下载取消边界；确认上下文和观察页按键另有隔离单元覆盖。
- 说明：已安装时 Update 菜单可选，未安装/非 root/状态不可读时置灰且导航跳过。面板顶部
  显示当前版本，字段为目标版本（默认 latest，`TargetVersion` 校验）、仓库来源（config.toml
  有效时首项为“当前来源”，损坏时显示错误且只留显式选项）与自定义 URL。激活“开始更新”后
  在后台线程解析目标版本：解析中忽略按键；已是最新与降级在面板内提示且不退出；解析失败
  显示错误；升级才显示确认层（`当前 <X> → 目标 <Y>`，Y 为解析出的真实版本），Enter 构建
  携带精确版本、具体来源、原活动版本和状态摘要的已确认请求，Esc 取消。
  确认标记不替代上下文；字段变化使确认失效，分发与 daemon 不重新解析 latest。
- 缺口：真实公网仓库与异常网络下的完整 TUI 更新链路；fixture 使用本地仓库。

## UI-13

**待确认网络接管进入 TUI 时显示阻塞屏，不进入菜单**

- 测试层：Rust 单元、Ratatui TestBackend、PTY CLI fixture E2E
- 状态：`部分覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[控制台测试](../../../../lkit-cli/src/console/)、[CLI fixture E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：安装根存在未完成网络接管（`awaiting_network_confirmation`、`finalizing`、
  `rolling_back`）时，快照进入 `AwaitingNetworkConfirmation`，TUI 启动即渲染阻塞屏而非
  菜单：显示事务 ID、阶段、管理地址（DHCP 租约时显示占位）、确认截止时间与回滚提示。
  “稍后”（默认，Enter/Esc/Ctrl+C）退出 TUI 回 shell；↑/↓ 或 Tab 选择“确认执行”后 Enter
  返回与 CLI 等价的结构化 `Network confirm` 请求，退出 TUI 后按现状命令行语义内联执行
  （不限制 SSH 会话来源）。`rolling_back` 阶段“确认执行”不可用，只留“稍后”。
- 缺口：PTY E2E 在非 root 环境跳过（快照显示 RootRequired），阻塞屏的完整端到端路径
  只在 root 环境验证（本地可经 [`UI-18`](#ui-18) 的 docker 隔离脚本以 root 运行）；
  确认执行的原生操作全屏路径与 QEMU 现场未自动化。

## UI-14

**daemon 进程与管理接口诊断、部署入口和断线恢复**

- 测试层：Rust 单元、Ratatui TestBackend、隔离 root 终端 E2E
- 状态：`部分覆盖`
- 证据：[检查逻辑](../../../../lkit-cli/src/check/daemon.rs)、[协议探测](../../../../lkit-cli/src/daemon_client/readiness.rs)、[概览和任务面板](../../../../lkit-cli/src/console/tests/tasks.rs)、[终端重连](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)
- 说明：进程未运行时提供部署入口。进程存活但接口不可用、协议或能力不兼容时显示排障提示。终端在 socket 路径恢复、daemon 退出与重新启动后自动更新状态。
- 缺口：`delegation_blocked` 的 root 分支依赖真实 euid，标准单测环境（非 root）只
  覆盖 `daemon_is_running` 的 pidfile 语义、检查函数分支与部署后台线程的失败路径
  （非 root 得到 root 权限错误）；root 环境的真实 systemd 部署与 TUI 现场（含部署
  成功后预检自动重跑）待补充。

## UI-15

**开始安装与网络向导提交前复查 daemon**

- 测试层：隔离 Rust 单元测试
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[安装表单测试](../../../../lkit-cli/src/console/tests/install.rs)、[daemon 能力校验](../../../../lkit-cli/src/daemon.rs)
- 说明：daemon 未运行时留在控制台提示部署；正式提交校验对应能力标记。检查不依赖可执行文件能否启动子进程。表单直接构造类型化参数，密码不进入 Debug 输出或命令行。

## UI-16

**底栏状态消息按级别染色（就绪/信息/成功/失败）**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[控制台规格](../../../interaction/console.md)、[样式验收标准](../../../interaction/ui/README.md)、
  `console::notice` 单元测试与
  `console::tests::app::notice_levels_render_with_distinct_colors`
- 说明：底栏 notice 为 `console::notice::Notice` 枚举（`Ready`/`Info`/`Success`/
  `Error`），渲染时分别以灰/黄/绿/红着色，取代旧的 `"Ready"` 哨兵字符串与
  "非 Ready 一律红字"约定；多行结果（换源/恢复的追加行）经 `push_line` 拼接并
  保持首行级别染色；`Ready` 文案在渲染时按当前语言惰性翻译，语言切换后底栏
  就绪文案即时更新。

## UI-17

**整屏布局经 insta 快照与宽度扫描不变量固定**

- 测试层：Ratatui TestBackend、insta 快照
- 状态：`已覆盖`
- 证据：[快照测试](../../../../lkit-cli/src/console/tests/snapshots.rs)、
  [快照文件](../../../../lkit-cli/src/console/tests/snapshots/)、
  [布局不变量](../../../../lkit-cli/src/console/tests/invariants.rs)、
  [insta 快照配方](https://ratatui.rs/recipes/testing/snapshots)
- 说明：CI 按整个快照模块验收。中英文整屏快照（各面板、72×18 边界屏、71×17 too-small 屏、Overview
  窄屏堆叠回退、长中文通知底栏折行、退出确认层、预检弹窗）把
  完整布局逐字符固定在 `snapshots/*.snap`；备份时间列在断言前规范化为
  `<DATE>`，快照与运行环境时区无关；Overview 显示的 lkit 版本号在渲染前固定
  为 `<VERSION>`（版本长度会改变右栏折行，事后过滤无法覆盖），快照不随
  release 版本提交漂移。`console::tests::gallery`（env 门控，
  `LKIT_CONSOLE_GALLERY` 指向输出目录才运行）把同一批屏的 Buffer 渲染成
  彩色 `gallery.html` 与逐屏 txt，供人工审阅实际视觉效果；由
  `scripts/console-layout-gallery.sh` 在 docker 内两阶段驱动（有网编译、断网
  产出）。布局不变量测试补充结构性质：
  72×18 边界两侧 too-small 提示恰好出现/消失；宽度 40..=120 × 高度
  {18, 24, 40} 全扫描下底栏提示逐行完整可见、长通知结尾词不被预留高度截断
  （048fa3b、c786c61 的 bug 类）；100×28 规范尺寸下 header 底边、侧栏 24 列、
  面板起点、底栏分隔线与语言指示右对齐的几何坐标。有意变更布局时用
  `INSTA_UPDATE=always`（或 `cargo insta review`）更新快照并逐屏审阅。
- 缺口：快照不含颜色（insta 对 `TestBackend` 的 Display 不输出样式），色彩
  断言仍由既有的 cell 前景色测试承担。

## UI-18

**屏幕级 e2e（termlens 真 PTY + VT 解码）与 docker 隔离运行入口**

- 测试层：termlens PTY E2E、docker 隔离脚本
- 状态：`已覆盖`
- 证据：[termlens 用例](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、
  [docker 隔离脚本](../../../../scripts/test-docker-console.sh)、
  [termlens](https://github.com/vyncint/termlens)
- 说明：`console_screen` 模块用 termlens 在真 PTY 中驱动裸 `lkit`，断言对象是
  VT 解码后的屏幕网格而非原始字节流，中文锚点（`导航`、`切换到 English`）
  直接可用——ratatui 增量 diff 字节流中全角字符不连续的旧限制不复存在；等待
  一律使用有界 `wait_until`，替代旧测试的固定 sleep。覆盖：中文会话语言切换
  与 `[ui] language` 写回、alternate screen 进入/退出、SIGWINCH 缩放到
  60×14 进入 too-small 提示屏再放大恢复完整布局、面板走查
  （`walks_all_panels_and_dumps_real_screens`：Esc/Down/Right 每步以屏幕锚点
  确认上一个键被处理——Esc 必须独立送达，crossterm 会把紧跟的转义序列并入
  同一次解析；Install 面板进入时自动运行的环境检查层会先消费一次 Esc，测试
  对此自适应补发。未安装世界里 Update/Reinit 菜单不可选，由快照覆盖其布局；
  可达面板每屏 dump 到 `$LKIT_CONSOLE_GALLERY/real-*.txt`，与 gallery 单测
  互补——这里证明真实 crossterm/PTY 路径下用户实际看到的屏幕）。导航状态机
  本身（菜单门控、焦点切换）不依赖终端，由进程内单测
  （`console::tests::invariants::navigation_walks_reachable_panels_in_process`
  直接驱动 `handle_key`）固化，e2e 只保留真 PTY 字节流语义。本地运行一律通过
  `scripts/test-docker-console.sh`：容器内编译后以 `--network none` 运行
  （仅剩 loopback，物理上不可能触碰宿主机网络），并以 root 身份执行，使
  [`UI-13`](#ui-13) 这类 root-only 场景在本地也可验证；CI 侧由 fixture e2e
  workflow 的 `console` 域（同时匹配 `console::` 与 `console_screen::`）覆盖。
- 缺口：termlens 断言不含 termios 层的 ECHO 恢复，退出恢复契约的 ECHO 部分
  仍由 [`UI-03`](#ui-03) 的 libc PTY 测试承担。

## UI-19

**面板后台操作抽象为 per-panel ops trait：进程内 mock 流程测试与流程驱动快照**

- 测试层：Rust 单元（进程内流程测试 + insta 快照）
- 状态：`已覆盖`
- 证据：[ops 流程测试](../../../../lkit-cli/src/console/tests/ops.rs)、
  [快照测试](../../../../lkit-cli/src/console/tests/snapshots.rs)、
  [快照文件](../../../../lkit-cli/src/console/tests/snapshots/)
- 说明：6 个面板（software、mirror、backup 列表/创建/校验、update、preflight、
  daemon 部署）各自在面板文件内定义 `XOps` trait——签名即原先 start 函数的
  spawn 部分（后台线程 + `Receiver` 返回），真实实现 `Real*Ops` 原样搬入，
  面板持有 `Arc<dyn XOps>` 字段。软件面板根据注入的权限、主机和包状态决定能否安装。
  `#[cfg(test)] Mock*Ops` 把通道发送端保存在 `Mutex` 中，测试通过发送端或模拟安装请求
  直接注入消息（drop sender 即模拟后台线程
  退出后的 `Disconnected`）。两层测试建立在这条接缝上：
  （1）`console::tests::ops` 的 9 个流程测试驱动完整状态机——安装确认层→
  Phase 推进→取消层→`Done(Err)` 清理→重装 `Done(Ok)`、非 root 拒绝、备份
  列表 成功/失败/断流 三态、创建进度与校验、预检回填、基础包、换源探测+刷新、
  更新解析升级/同版本分支、daemon 部署；（2）流程和夹具驱动的快照与
  [`UI-17`](#ui-17) 的静态屏共同把「进行中/成功瞬间」与全部
  对话框逐字符钉进 `snapshots/*.snap`——后台线程 推进中才出现的瞬态：安装
  确认层与进度（Installing packages + Gauge）、基础包进度、换源探测结果
  回填（含 unavailable/unknown 标注）、备份创建进度（0% Gauge）与校验后的
  详情页（底栏 verified）、更新确认层（1.2.3 → 1.3.0）、daemon 部署确认
  与部署中、预检详情展开；纯对话框态：换源确认层（checkbox 组）、基础包
  选择弹窗、reinit 确认层、Show psk 与 flare 弹窗、备份 恢复/删除/损坏
  三种确认层（删除层需设 `delete_target` 才会渲染）、安装中与基础包安装中
  的取消确认层；整屏态：takeover 阻塞屏、网络向导 WAN 选择/WAN 配置/最终
  确认三步（确认步的 `address`/`gateway` 是独立字段，向导夹具的 routes
  不回填它们）。瞬态屏直接摆字段摆不出，驱动方式与流程测试一致（注入
  mock → 按键/start → 通道注入 → poll → 渲染）。注意 mock sender 必须
  绑定变量活过 `poll`：临时值语句尾即 drop，`poll` 下一条消息就是
  `Disconnected`，会提前清理运行状态并改变待验证的画面。
- 缺口：快照不含颜色（沿 [`UI-17`](#ui-17)，色彩断言由 cell 前景色测试承担）；
  瞬态的持续时间与节奏不在静态快照的表达能力内。

## UI-21

**受支持后端启用网络接管，显式普通安装请求不进入向导**

- 测试层：Rust 单元、Ratatui TestBackend
- 状态：`已覆盖`
- 证据：[安装表单测试](../../../../lkit-cli/src/console/tests/install.rs)、[网络命令测试](../../../../lkit-cli/src/network/discovery.rs)、[控制台规格](../../../interaction/console.md)
- 说明：systemd、OpenRC/SysVinit 表单启用接管；显式设置普通安装时按 Enter 直接分发安装请求且不打开向导。未知后端保留普通安装文案，但仍受环境检查阻断。

## UI-20

**面板门禁负向交互：门禁态下动作键不得穿透（Overview/Backup/Update）**

- 测试层：Rust 单元（键处理状态机）
- 状态：`已覆盖`
- 证据：[门禁测试](../../../../lkit-cli/src/console/tests/gates.rs)、
  [备份键处理](../../../../lkit-cli/src/console/backup/keys.rs)、
  [更新键处理](../../../../lkit-cli/src/console/update.rs)
- 说明：Backup 面板在非 root（`Snapshot::RootRequired`）或安装状态不可读（`Snapshot::Unavailable`）时只画门禁提示、不画列表；未安装（`Snapshot::NotInstalled`）时允许查看、校验、导出与重新部署，但禁用创建与删除。Update 面板在非 root 或未安装时只画门禁提示、不画表单。键处理层与渲染层使用同一谓词，两层门禁永远一致；门禁返回 `None` 而非吞键，Esc/Tab/Left 返回侧栏导航的语义不受门禁影响（由不变量测试 `navigation_walks_reachable_panels_in_process` 锁定）。测试把 app 直接摆进门禁态——含残留列表行（列表曾成功后现场翻转）
  与会话中途状态刷新两种现场——逐键断言「什么都没发生」：Enter 不打开
  备份详情/创建弹窗、不进入版本编辑、不启动解析 后台线程，R/D 不打开恢复/
  删除确认层。Overview 的部署/查看 psk/flare 三个弹窗都读写仅 root 可
  访问的地盘配置，RootRequired 世界（左栏已在提示需要 root）动作键不
  打开弹窗，直接给 root 错误提示（键处理见 `handle_overview_key`）。
  另有备份创建进行中的排他用例：进度弹层期间底层列表键全部无效。门禁分支位于各对话框分支之后，已打开的对话框在状态翻转后仍可
  Esc 关闭，不会卡死。Reinit/Update/Uninstall 的面板入口本身由
  `menu_available` 挡在导航层（未安装不可进入）。
- 缺口：Uninstall 键处理不在 `Menu::ALL` 中（侧栏隐藏的死路径），无键盘
  通路，未为它单独设门禁测试。

## UI-22

**控制台 Frontend 面板、Overview 统一身份卡片与备份后端状态列**

- 测试层：TUI 组件
- 状态：`部分覆盖`
- 证据：`frontend_and_overview_reload_on_reentry`、[`console/tests/frontend.rs`](../../../../lkit-cli/src/console/tests/frontend.rs)、[Frontend 面板](../../../interaction/ui/frontend.md)、[Overview 面板](../../../interaction/ui/overview.md)、[Backup 面板](../../../interaction/ui/backup.md)
- 说明：Overview 左栏展示后端合法性状态、可选 `build_id`/`commit` 与实际落盘前端身份；Frontend 面板支持输入 GitHub URL 一步切换（含同源安全确认）、源管理与一键切回官方；Backup 列表与详情展示 `official`/`custom`/`drifted`/`legacy` 后端状态。

## UI-23

**控制台 Update 面板非官方后端替换确认与前端兼容告警**

- 测试层：TUI 组件
- 状态：`部分覆盖`
- 证据：[`console/tests/frontend.rs`](../../../../lkit-cli/src/console/tests/frontend.rs)、[Update 面板](../../../interaction/ui/update.md)
- 说明：按需探测后仍为非官方后端时在 Update 确认层明确要求后端替换确认；激活第三方前端不兼容目标后端版本时显示警告并支持同步切回官方前端。
