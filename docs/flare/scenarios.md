# Landscape Terrain（flare）协议场景

`e2e-docker.sh`、`e2e-ratelimit.sh` 和旧协议帧测试验证 v5 兼容路径。连接生命周期、双重捕获及多客户端测试使用 v6。v6 发现与认证验收见 [FLR-37 至 FLR-40](../testing/scenarios/functional/flare.md#flr-37)。

## FLR-01

**握手与加密数据传输完整性**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（single-segment base transfer）、[协议规范](protocol.md)
- 说明：单条连接发送 2 MiB 随机数据后立即关闭写端，继续接收回包并[逐字节比对](testing.md#传输完整性)。

## FLR-02

**丢包链路上的传输完整（smoltcp 重传）**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[当前两端](../../scripts/flare/e2e-connections.sh)、[固定 v5 服务端](../../scripts/flare/e2e-docker.sh)、
  [单包丢失与部分确认](../testing/scenarios/functional/flare.md#flr-34)
- 说明：服务端 eth0 注入丢包并检查队列丢包数，逐字节校验 2 MiB 回包与 EOF。
  当前两端在客户端发完即半关闭时验证反向重传，固定 v5 服务端在回包收齐后半关闭。
  [传输完整性](testing.md#传输完整性)列出 PR 与完整验收的丢包率和超时。

## FLR-03

**转发白名单：未允许端口被关闭**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（whitelist 场景）

## FLR-04

**发现令牌反扫描：无令牌客户端得不到会话**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（anti-scanning 场景）

## FLR-05

**错误 psk 静默拒绝（sealed DISCOVER）**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（wrong-psk 场景）
- 说明：DISCOVER 用 psk 派生的发现前密钥密封，错误 psk 客户端在发现阶段即被拒绝，
  服务端保持静默。

## FLR-06

**teardown 后服务端立即断开会话**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（teardown 场景）

## FLR-07

**重放帧被拒绝，传输不受影响**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（replay injection 场景）
- 说明：`replay_inject.py` 捕获隧道帧后原样重放，会话反重放窗口拒绝旧序号。

## FLR-08

**服务端重启后客户端自动重连**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-docker.sh)（server restart 场景）

## FLR-09

**同段多客户端并发传输互不干扰**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-same-segment.sh)（same-segment 场景）

## FLR-10

**优雅重启后同 MAC 客户端重连**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-same-segment.sh)（same-segment 场景）

## FLR-11

**硬杀后旧会话被新握手替换**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-same-segment.sh)（same-segment 场景）

## FLR-12

**持续大流量传输（20 MiB）**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-same-segment.sh)（same-segment 场景）
- 说明：连接探针按 128 KiB/s 持续发送 20 MiB 随机数据，同时接收回包。小规模连接保留突发写入覆盖。

## FLR-13

**双网段多客户端（`--dev any` 跨接口路由回复）**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-multiclient.sh)（multiclient 场景）

## FLR-14

**teardown 隔离：一个客户端断开不影响另一个**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-multiclient.sh)（multiclient 场景）

## FLR-15

**空闲会话通过保活跨过 stale 清扫窗口，持续失联时断开**

- 测试层：flare e2e、客户端会话单测（模拟时间）
- 状态：`已覆盖`
- 证据：[多客户端脚本](../../scripts/flare/e2e-multiclient.sh)、
  [客户端会话测试](../../landscape-flare/src/client/rescue.rs)（`keepalive_`）
- 说明：50 秒空闲长于服务端 45 秒 stale 窗口。模拟丢失前两次回包后，保活回显或认证数据均能恢复正常探测。
  重放、损坏和其他会话的帧不能延期，持续静默时按[协议期限](protocol.md#隧道与端口转发)断开。

## FLR-16

**DISCOVER 洪泛被限速，伪造 MAC 无法认证**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-ratelimit.sh)（ratelimit 场景）、[服务端防护](protocol.md#服务端防护)

## FLR-17

**伪造认证失败不冻结活动会话**

- 测试层：flare e2e
- 状态：`已覆盖`
- 证据：[flare e2e 脚本](../../scripts/flare/e2e-ratelimit.sh)（ratelimit 场景）
- 说明：12 次伪造 AUTH_REQ 后硬杀重连，受害 MAC 未进锁死名单。

## FLR-18

**密钥派生、握手状态机与反重放（协议级单元）**

- 测试层：Rust 单元测试
- 状态：`已覆盖`
- 证据： [crypto 测试](../../landscape-terrain-proto/src/protocol/crypto.rs)、
   [session 测试](../../landscape-terrain-proto/src/protocol/session.rs)
- 说明：scrypt 派生稳定性、方向密钥独立、握手 proof 不泄露会话密钥、错方向/篡改/
   重放/回绕窗口、伪造 RESP 拒绝、错误 psk DISCOVER 静默。

## FLR-19

**daemon 托管形态下客户端可连接（不执行隧道转发）**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[e2e-daemon.sh](../../scripts/flare/e2e-daemon.sh)
- 说明：服务端容器运行 `lkit daemon`（`LKIT_TERRITORY` + config.toml `[flare]` 段），
  先配置不存在的网卡，观察任务启动失败，再通过 `flare setup --dev eth0,missing0` 指定一张可用网卡和一张缺失网卡。
  daemon PID 保持不变，后续周期启动恢复通道并接受客户端。完整模式在容器内创建并同名重建 `missing0`，两次都从 veth 对端发现同一指纹。
  容器将只读 tmpfs 挂在 `/sys/fs/bpf`，断言 daemon 报告 bpffs 准备失败后仍托管 flare；
  `lflare` 客户端完成发现、选定目标、Noise 握手及 root 密码认证并建立会话即通过。
  保活由 [FLR-15](#flr-15) 和 [FLR-25](#flr-25) 验证。日志检查完整消费 `docker logs` 输出，在 `pipefail`
   模式下不因匹配后提前关闭管道而把成功会话误判为失败。

## FLR-20

**daemon 部署（`lkit self install`）设置私有发现密钥并写入 `[flare]` 配置段**

- 测试层：fixture e2e（`install_fixture_e2e`，CI）
- 状态：`已覆盖`
- 证据：[self_cmd.rs](../../lkit-cli/tests/install_fixture_e2e/self_cmd.rs)（`[flare]` 段断言）、
   [self.md](../commands/self.md)、[协议规范](protocol.md)
- 说明：`lkit self install --flare-psk-file`（root-only 私密文件）在 daemon 启动前把
   psk 写入地盘 config.toml 的 `[flare]` 段（0600），daemon 首启即用该 psk 托管 flare；
   未提供时保留既有 `[flare]`，新装默认允许公开发现。
   重复 `self install` 不改动已配置的 psk。

## FLR-21

**网络接管失败后经 flare 通道恢复（完整故障场景）**

- 测试层：Debian/systemd QEMU、独立 TAP 上的真实 lflare、OpenSSH
- 状态：`QEMU 验收`
- 证据：[救援流程](../../scripts/qemu/network/flare-rescue.sh)、[QEMU 作业](../../.github/workflows/test-flare-rescue-vm.yml)
- 说明：先通过原 LAN 管理地址登录，再由官方 Landscape 安装接管网络。确认原地址失联后，用控制台指纹选定设备，通过 Flare 的 root 密码和 SSH 密钥建立映射内的 SSH 会话，执行 `lkit network rollback`。验收检查同一事务在截止前显式回滚成功，并通过原地址重新登录。
- 同网段验收使用原地址 `192.168.10.99/24` 和接管地址 `192.168.10.1/24`。客户端重新登录原地址后，检查返回客户端的路由使用原管理网卡。失败时 CI 保留 SSH、路由表和事务诊断。

## FLR-22

**同一端口映射内多条 TCP 连接并发且数据相互隔离**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[连接生命周期脚本](../../scripts/flare/e2e-connections.sh)、
  [连接探针](../../scripts/flare/connection_probe.py)
- 说明：同一 `127.0.0.1:2222` 映射同时建立 32 条连接，每条发送不同的 64 KiB
  负载并校验回显，直接验证服务端监听池、连接多路复用和四元组隔离。

## FLR-23

**正常关闭与 RST 短连接持续回收后新连接仍可用**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[连接生命周期脚本](../../scripts/flare/e2e-connections.sh)、
  [连接探针](../../scripts/flare/connection_probe.py)
- 说明：并发波次完成 480 条正常关闭连接和 192 条 `SO_LINGER=0` RST 连接；随后
  新建 16 条连接验证 EOF/错误路径已清理 smoltcp socket，未留下阻塞后续请求的状态。

## FLR-24

**慢读连接产生背压时其他连接仍可建立并完成传输**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[连接生命周期脚本](../../scripts/flare/e2e-connections.sh)、
  [连接探针](../../scripts/flare/connection_probe.py)
- 说明：12 条连接各发送 256 KiB 后延迟读取回显，使接收队列和 TCP 窗口形成背压；
  同时建立一条快速连接并断言其可独立完成，随后校验全部慢连接的数据完整性。

## FLR-25

**已建立 TCP 连接跨 stale 窗口空闲后继续传输**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[连接生命周期脚本](../../scripts/flare/e2e-connections.sh)、
  [连接探针](../../scripts/flare/connection_probe.py)
- 说明：连接建立并完成首次回显后保持 50 秒空闲，超过服务端 45 秒 stale 清扫窗口，
  再次在同一 TCP 连接上传输并校验数据，覆盖挂载/长连接空闲保活。

## FLR-26

**HTTP/1.1 持久连接并发请求通过同一映射**

- 测试层：flare e2e（Docker L2 bridge 双容器）
- 状态：`已覆盖`
- 证据：[连接生命周期脚本](../../scripts/flare/e2e-connections.sh)、
  [连接探针](../../scripts/flare/connection_probe.py)
- 说明：16 条并发 HTTP keep-alive 连接各连续发送 8 个具有独立路径的请求，共 128 次
  请求；逐次校验状态码和包含请求路径的响应体，覆盖 HTTP 端口映射的多连接复用。

## FLR-27

**lflare TUI 整屏布局经 insta 快照固定**

- 测试层：Rust 单元测试（Ratatui TestBackend、insta 快照）
- 状态：`已覆盖`
- 证据：[快照测试](../../landscape-flare/src/tui/snapshots.rs)、
  [快照文件](../../landscape-flare/src/tui/snapshots/)
- 说明：32 张整屏快照把连接表单（默认/填满/校验错误/设备枚举失败/PSK 显示、
  设备选择器含溢出与高度预算收缩、60x24 边界）与会话仪表盘（Searching/
  Authenticating/AuthRejected/LinkLost/PeerClosed/Ready、映射空/多行/溢出/
  添加编辑器/拒绝错误、日志滚动/换行/顶部与底部提示、退出确认层、80x24 与
  60x24 尺寸）在 en/zh 双语下逐字符固定在 `snapshots/*.snap`。屏幕状态由直接
  构造的 `FormState`/`DashState` 经通道 + `drain()` 推进，不含时钟、接口探测
  或网络输入。有意变更布局后以
  `INSTA_UPDATE=always cargo test -p landscape-flare tui::snapshots`
  更新并逐屏审阅；快照不含颜色（insta 对 TestBackend 的输出无样式）。
  日志窗口按物理行（而非逻辑条目）自底向上装填：长日志按显示宽度词界折行、
  续行缩进两格，窗口装满时最新日志与底/顶提示行不会被裁掉（由
  `dash-log-wrap-full-60x24-en` 钉住；此前换行交给 `Paragraph::wrap` 处理，
  物理行超出预算会恰好裁掉最新一条与提示行）。

## FLR-28

**小于最小尺寸的终端渲染整屏提示而非挤压布局**

- 测试层：Rust 单元测试（insta 快照）
- 状态：`已覆盖`
- 证据：[守卫实现](../../landscape-flare/src/tui/render.rs)（`MIN_TERMINAL_*`
  常量与 `render_too_small`）、[守卫快照](../../landscape-flare/src/tui/snapshots/)
  （`too-small-71x17-en/zh`、`dash-too-small-71x17-en`）
- 说明：终端小于 60x24 时表单与会话页统一渲染「终端过小（至少需要 60x24）」
  提示屏（经 `draw_form`/`draw_dash` 共享路径，与运行期一致）；该守卫由快照
  钉住——此前 71x17 下表单字段会被布局器压成无边框内容行的退化形态。

## FLR-29

**lflare TUI 交互契约：退出确认、Esc 语义与快捷键通路**

- 测试层：Rust 单元测试（含 insta 快照）
- 状态：`已覆盖`
- 证据：[按键处理](../../landscape-flare/src/tui/session.rs)、
  [表单按键处理](../../landscape-flare/src/tui/form.rs)、
  [确认层快照](../../landscape-flare/src/tui/snapshots/)（`dash-exit-confirm-en/zh`）
- 说明：与 console 的交互语言对齐——(1) 会话页 `q`/`Esc` 打开「断开连接」
  确认层，Enter 确认、Esc 取消、其余键不穿透；`Ctrl-C` 是硬出口，在确认层与
  映射编辑器中都立即退出（编辑器此前会吞掉 Ctrl-C）。(2) 表单页 `Esc` 不再
  退出程序，只收起/取消设备选择器；退出统一 `Ctrl-Q`/`Ctrl-C`，与提示行一致。
  (3) 设备选择器打开时快照当前值，`Esc` 取消回滚，Enter/导航离开按提交处理。
  (4) 编辑字段自动清除上一轮校验错误；未完成握手按 `d` 给出与 `a` 一致的
  提示。(5) 日志 Home 滚动夹到「窗口恰好贴顶」并显示顶部指示行（此前会越过
  贴顶位置只剩最旧一行日志）。(6) 语言切换用 `F3`，表单任意字段（含文本
  输入中）、会话页与映射编辑器中一致生效；功能键不与文本输入冲突，`l`
  在任何字段都是普通输入。

## FLR-30

**客户端硬错误回到连接表单并保留字段值**

- 测试层：Rust 单元测试
- 状态：`已覆盖`
- 证据：[去向判定](../../landscape-flare/src/tui/mod.rs)
  （`client_outcome_phase`、`DashState::resume_form`）、
  [单元测试](../../landscape-flare/src/tui/mod.rs)（`client_failure_returns_to_form`）
- 说明：连接时保留表单快照，客户端任务以硬错误结束（设备消失、链路打开失败、
  任务 panic 等）时不再把用户踢出 TUI 打印终端错误，而是回到表单、在错误行
  显示原因、字段值原样保留，修正后可直接重连。正常断开（服务端 teardown、
  用户确认退出）仍走会话结束路径；断连重连（keepalive 超时）由客户端内部
  循环处理，不触发该路径。

## FLR-31

**认证被明确拒绝后停止重试**

- 测试层：容器 e2e（间接）
- 状态：`部分覆盖`
- 证据：[拒绝处理](../../landscape-flare/src/client/mod.rs)（`handshake` 中
  `ClientPhase::Rejected` → 返回错误）、
  [错误 psk 静默路径 e2e](../../scripts/flare/e2e-ratelimit.sh)
- 缺口：lflare 收到 AUTH_NACK 的直接路径需要容器内伪造服务端应答才能驱动，
  暂无自动化用例；当前由代码审读与错误 psk 静默路径的 e2e 间接保证。
- 说明：只有持有正确 psk 的客户端会走到 AUTH 阶段（错误 psk 的 DISCOVER 被
  服务端静默丢弃），因此明确拒绝意味着凭据被服务器拒绝，同类凭据重试必然
  再被拒且每次失败都计入服务端「60s 内 5 次失败即冻结」的计数器。收到明确
  拒绝时 `handshake` 立即返回错误：cli 模式报错退出，TUI 回到表单并显示原因
  （复用 `resume_form` 机制）。服务端静默/超时（未启动、psk/token 不匹配、
  锁定冻结期间被忽略）仍由外层循环按固定间隔照常重试，不受影响。

## FLR-32

**同一 DISCOVER 被多接口重复捕获时握手仍能完成**

- 测试层：Rust 单元、容器 e2e
- 状态：`已覆盖`
- 证据：[幂等 begin_discover 测试](../../landscape-terrain-proto/src/protocol/session.rs)
  （`duplicate_discover_reuses_the_standing_nonce`、
  `pending_discover_id_tracks_the_attempt`、
  `rediscover_with_a_new_id_replaces_the_nonce`）、
  [客户端任意源 ACK 测试](../../landscape-flare/src/client/mod.rs)
  （`sealed_ack_is_accepted_from_a_different_interface_mac`）、
  [双重捕获 e2e](../../scripts/flare/e2e-double-capture.sh)
  （服务端容器内把 eth0 挂入 br0、br0 使用与 eth0 不同的 MAC）、
  [协议规范·握手流程](protocol.md)
- 说明：daemon 托管的 flare 默认 `--dev any`，路由器上 Landscape 的 `br_lan` 桥
  会让同一广播被物理口与桥各捕获一次。服务端按 `discover_id` 幂等处理重复捕获：
  重发以同一服务端 nonce 密封的 RESP（字节相同，无 nonce 重用风险），不换 nonce——
  客户端已采纳先前 RESP 的 AUTH_REQ 仍可验证。回复接口同样按尝试固定：重复捕获
  复用首次捕获的接口，AUTH_ACK/NACK 从该接口发出，因此一次握手的 RESP/ACK 源 MAC
  一致；客户端也接受任意源 MAC 的密封 AUTH 帧（明文锁定 NACK 仍要求 RESP 源 MAC），
  覆盖 `br_lan` 与物理口 MAC 不同的路由器。修复前表现为 discover 永远成功、AUTH
  永远超时的死循环（服务端日志 `unauthentic auth frame ... bad handshake frame`，
  或服务端已 `authenticated` 但 ACK 源 MAC 不匹配被客户端丢弃）。e2e 断言服务端
  日志出现成对的 `discover from` 行（确认双捕真实发生，非空转通过）且恰好一次认证，
  随后 2 MiB 隧道传输完整。不同 `discover_id` 仍换新 nonce。
