# 首次安装场景

## INS-01

**从 HTTP/RustFS 仓库安装显式版本**

- 测试层：CLI fixture E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[首次安装场景](../lifecycle.md#首次安装)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)

## INS-02

**不指定版本时解析 stable 并安装 latest**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[latest 场景](../extended.md#s7-latest-通道安装)

## INS-03

**从默认 GitHub provider 完成首次安装**

- 测试层：Rust repository 测试
- 状态：`部分覆盖`
- 说明：provider（latest/release 解析、URL 校验）与下载逻辑分别覆盖；完整 CLI 首装
  始终使用 HTTP fixture 仓库，默认 GitHub provider 链路无 CLI 层测试；见
  [`lkit install`](../../../commands/install.md)。

## INS-04

**首次安装后初始化、启动并验证服务**

- 测试层：CLI fixture E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[首次安装断言](../lifecycle.md#首次安装)

## INS-05

**systemd 不可用时安装明确失败，不写任何文件**

- 测试层：Rust workflow
- 状态：`已覆盖`
- 证据：`first_install_fails_without_available_systemd`
  （lkit-cli/src/workflows/install/first_install_tests.rs）；无 systemd 平台为
  unsupported，见[首次安装语义](../../../commands/install.md)。

## INS-07

**x86_64 和 aarch64 选择并启动各自发布资产**

- 测试层：双架构 Docker E2E
- 状态：`已覆盖`
- 证据：[Docker CI 边界](../../docker-lifecycle.md#本地运行)

## INS-08

**密码、初始化文件和 API token 满足输入校验与文件权限要求**

- 测试层：Rust 单元、CLI fixture E2E、Docker E2E
- 状态：`已覆盖`
- 证据：[初始化与凭据](../../../interaction/initialization-and-credentials.md)、[首次安装场景](../lifecycle.md#首次安装)、[密码文件纠错与重试](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)
- 说明：首次安装时，密码文件缺失、权限过宽、为空、粘贴多行或密码过短均在下载和提交任务前失败。标准输出和错误输出不回显密码，修正同一路径的文件后只产生一次成功安装。
- 边界：Ratatui 掩码、确认和 Debug 脱敏由控制台单元测试覆盖；端到端保密扫描单列在
  `SEC-02`。

## INS-09

**下载、压缩包校验或启动健康检查失败时清理首次安装现场**

- 测试层：Rust workflow、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[首次安装失败](../../../workflows/lifecycle.md#首次安装失败)、[失败清理 E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：Rust workflow 分别注入资产 404、损坏后端 zstd 和非法 static zip，并断言发布
  临时目录、目标 release、current、初始化文件和成功 state 均不存在且事务终结；CLI
  fixture E2E 另行验证启动健康检查失败后的服务、unit 与 resolv.conf 恢复。

## INS-10

**相对路径、含未知内容的目录、危险软链接、已有不可信 release 或 foreign unit 阻断安装**

- 测试层：Rust 单元与 workflow、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[验收标准](../../../acceptance.md#安装状态与路径)、[安装目录纠错与重试](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)
- 说明：误选存放路由器备份的目录或输入相对路径时，CLI 分别提示目录含未知内容或需要绝对路径。
  两次失败均未请求仓库、提交任务或创建安装事务和状态。改用空闲的绝对路径后，安装状态记录正确的根目录，服务通过验证，原备份目录仍只有原文件且内容不变。

## INS-11

**可复用的可信 release 不重复下载或覆盖**

- 测试层：Rust workflow、Docker E2E
- 状态：`已覆盖`
- 证据：[下载与发布目录](../../../repository.md#下载与发布目录)、[`release/artifacts.rs`](../../../../lkit-cli/src/release/artifacts.rs)、[Docker E2E S14](../../docker-lifecycle.md#场景)
- 说明：仅复用文件结构完整、后端 ELF 架构与落盘摘要匹配、`static.zip` 大小及摘要匹配的目录。缺少解压后摘要的 Zstd 包重新下载。摘要冲突或目录结构异常时保留原目录并报错。Docker S14 使用 `--test-runtime` 的进程内切换路径验证已有目录复用。

## INS-12

**首次安装在提交前中断，下次调用清理未提交现场**

- 测试层：Rust 事务测试
- 状态：`已覆盖`
- 证据：[事务恢复](../../../deployment/transactions-and-recovery.md)

## INS-13

**交互安装显示有序提示和下载进度，非交互安装保持纯文本输出**

- 测试层：Rust Ratatui TestBackend、PTY 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[安装输出规则](../../../commands/install.md)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：Ratatui 视图通过内存 TestBackend 验证，不要求测试进程连接真实终端；CLI fixture
  使用 `--password-file` 和捕获输出运行，并断言 stdout/stderr 不含 ANSI 转义序列。

## INS-14

**显式非交互参数禁止 TTY 提示和动态输出**

- 测试层：Clap 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[安装输出规则](../../../commands/install.md)、[完整 CLI E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：`--non-interactive` 在子命令前后均可解析；完整安装使用密码文件并断言输出不含
  ANSI 控制序列。额外 PTY 场景证明终端可用时该参数仍禁止密码提示并要求密码文件。

## INS-15

**Ctrl+C 恢复终端；提交后只停止观察**

- 测试层：PTY CLI fixture E2E、原生安装 fixture E2E
- 状态：`已覆盖`
- 证据：[输出与退出码](../../../commands/output-and-exit-codes.md)、[安装 fixture](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)、[终端 fixture](../../../../lkit-cli/tests/install_fixture_e2e/console.rs)
- 说明：输入密码期间 SIGINT 返回 `130` 并恢复 ECHO；提交后退出前端不取消 daemon 操作，可按原操作 ID 查询结果。显式取消仅在排队或下载窗口接受。

## INS-16

**`config.toml` 是用户维护配置：仓库来源永不写回，安装不创建该文件**

- 测试层：CLI fixture E2E
- 状态：`已覆盖`
- 证据：[配置文件](../../../deployment/config.md)、[CLI fixture E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：首次安装完成后断言 `install-state.json` 不包含 `repository` 字段且 lkit 地盘顶层
  不存在 `config.toml`。不带 `--repository` 首装时，若用户在配置中粘贴了带查询参数的
  HTTP 仓库地址，CLI 指明配置文件与地址错误，不请求仓库、不创建安装事务或状态。
  去掉查询参数后重试同一命令，从该仓库下载指定版本。失败和成功时均按字节核对配置未被改写，
  见[预置仓库配置纠错](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)。网络接管 confirm 前后均不创建配置文件。
  `config.toml` 只由显式的偏好/通道配置动作写回（`[ui] language` 切换、`lkit self
  install --flare-psk-file`/daemon 管理的 `[flare]`、`lkit flare setup`）。
- 缺口：缺省官方 GitHub 的首次安装只在配置缺失路径被隐含覆盖，未单独断言请求打到官方
  仓库（E2E 避免真实网络）。

## INS-17

**来源解析优先级与损坏配置的按需阻断**

- 测试层：CLI fixture E2E、单元测试
- 状态：`已覆盖`
- 证据：[配置文件](../../../deployment/config.md)、[CLI fixture E2E](../../../../lkit-cli/tests/install_fixture_e2e/)
- 说明：解析优先级为 显式 CLI > `config.toml` > 官方 GitHub。`--repository` 支持精确小写值
  `github`；显式来源完全绕过配置（损坏配置下 reconcile/repair 仍成功，且原文件字节不变，
   预设的配置来源服务器收不到请求）。损坏配置只阻断需要仓库的命令（switch/repair/update
   无显式来源时报错并提示修复或删除），   普通 reconcile、check、restore、backup 和 network 子命令不受影响；删除文件后命令恢复。同版本显式来源诊断
   成功或失败都不修改配置。

## INS-18

**首次安装完成提示 flare 恢复通道就绪（psK 由 daemon 侧管理）**

- 测试层：CLI fixture E2E、单元测试
- 状态：`已覆盖`
- 证据：[flare 部署形态](../../../flare/protocol.md#配置入口)、[SS-10](self.md#ss-10)
- 说明：daemon 管理发现模式。首次安装成功时提示恢复通道可用，引导用 `lkit flare setup` 查看设备指纹与发现设置。daemon 先于 install 部署（委托模型），网络接管发生前 L2 恢复通道已在线。完整故障
  场景（接管失败→经 lflare 恢复）见 [FLR-21](../../../flare/scenarios.md)。

## INS-19

**端口被受管实例占用不阻断安装与切换，判定与 `lkit check` 一致**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`部分覆盖`
- 证据：`service::process::is_managed` / `is_managed_relaxed` 单元测试；`check::ports` 受管/摘要漂移/外部分支单元测试（见 [ENV-04](security-and-environment.md#env-04)）。
- 缺口：完整「安装或切换时旧受管实例仍在监听端口」的 CLI 端到端现场（含摘要漂移组合）尚无直接断言；`service::preflight::managed_occupancy_ok` 无独立单元测试，由 fixture E2E 与低频验收承担。

## INS-20

**原生首次安装无需已有状态，崩溃恢复与下载取消保留正确结果**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`已覆盖`
- 证据：[操作队列](../../../../lkit-cli/src/daemon_operations/tests.rs)、[安装快照](../../../../lkit-cli/src/workflows/install/native.rs)、[首次安装 fixture](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)
- 说明：验证安装根安全、目录权限及缓存快照、损坏快照拒绝恢复、首次安装前置拦截残留
  OpenRC／SysVinit 启动链接（悬空、仅 `K` 链接与外部目标链接）、首次安装注册与启用
  后的回滚注销顺序与外部注册／无匹配注册活动服务保护、宿主网络／DNS 恢复、下载取消
  仅清理暂存、密码文件清理、前端断开后继续执行。CI 在激活、安装状态写入、提交结果
  写入前及网络确认窗口中强杀 daemon，检查原操作 ID、回滚前数据和最终事务结果。
- 缺口：原生首次安装的真实 TUI 端到端和 OpenRC／SysVinit 进程级 daemon 故障注入尚未单独覆盖。

- 说明：release 发布前／发布后与服务启动前的强杀，以及返回错误的恢复验证见[故障矩阵](../../reliability.md#事务故障矩阵)。

## INS-21

**安装步骤时间线与诊断输出**

- 测试层：Rust 单元、CLI fixture E2E、TUI fixture E2E
- 状态：`已覆盖`
- 证据：[时间线单元测试](../../../../lkit-cli/src/daemon_operations/timeline.rs)、[安装 fixture](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)、[TUI fixture](../../../../lkit-cli/tests/install_fixture_e2e/console.rs)、[输出约定](../../../commands/output-and-exit-codes.md)
- 说明：时间线保留最近 128 条类型化步骤，文件权限为 0600；日志损坏不改变操作结果。安装前端退出后，`operation status --debug` 仍显示下载、健康检查和提交步骤，标准输出保持 JSON，诊断不包含密码。TUI 更新场景验证共用观察器实时显示后端下载详情。
- 缺口：首次安装向导的完整 TUI 场景尚未单独覆盖。

## INS-22

**首次安装的版本下限与无网络配置生成**

- 测试层：Rust 单元、CLI fixture E2E
- 状态：`部分覆盖`
- 证据：[版本选择](../../../../lkit-cli/src/deployment/plan.rs)、[参数与边界](../../../../lkit-cli/src/network/config_cli.rs)、[输出校验](../../../../lkit-cli/src/workflows/install/init_config.rs)、[旧版重建](../../../../lkit-cli/src/workflows/reinit.rs)、[首次安装](../../../../lkit-cli/tests/install_fixture_e2e/install.rs)
- 说明：首次安装最低版本为 `0.25.1`。指定 `0.25.0` 时，CLI 返回退出码 `2`，提示请求版本与最低版本，
  不请求仓库、不提交任务、不创建安装事务或状态。改用受支持版本后只产生一次成功安装，状态记录该版本。
  只传入凭据时不设置网络参数。生成结果必须包含目标版本，账号结构由目标程序决定。
- 缺口：真实版本生成的 `[[users]]` 配置与首次登录尚需联调。
