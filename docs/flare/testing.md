# Landscape Terrain（flare）协议 e2e

flare 域验证 L2 防失联通道：`lflare` 客户端与 `lkit flare` 服务端在真实以太网
帧上的加密隧道。测试在普通 Docker 容器（bridge 网络即 L2 段）中运行，二进制从
宿主 `target/debug` 挂载，无需真实网卡；服务端防护场景需要 `NET_RAW`/`NET_ADMIN`
（tc netem、原始套接字）。

场景目录：[scenarios.md](scenarios.md) 和 [v6 选机与映射场景](../testing/scenarios/functional/flare.md#flr-37)

## 入口

| 位置 | 内容 |
| --- | --- |
| `scripts/flare/e2e-containerlab.sh` | Debian 与 Alpine 上的两个 v6 daemon、一个客户端及共用二层桥，测试同名选机、SSH 独立登录、私有发现与真实 v5 互通 |
| `scripts/flare/e2e-docker.sh` | 固定 v5 daemon 与新客户端旧版入口。 单网段全功能场景（握手/传输/丢包/白名单/令牌/错误 psk/teardown/重放/重启） |
| `scripts/flare/e2e-connections.sh` | 单映射连接生命周期（TCP/HTTP 并发、正常与 RST 回收、慢读背压、丢包时半关闭、已建立连接空闲保活） |
| [`scripts/flare/docker-fixture.sh`](../../scripts/flare/docker-fixture.sh) | Docker 场景共用的指纹读取、会话建立等待与丢包传输校验。重启前记录会话次数，重启后等待新会话。 |
| `scripts/flare/e2e-double-capture.sh` | 桥双重捕获场景（服务端容器内 eth0 挂入 br0、两者 MAC 不同，`--dev any` 双捕同一广播，握手与传输仍须完成） |
| `scripts/flare/e2e-same-segment.sh` | 同段多客户端场景（并发/优雅重启/硬杀恢复/20 MiB） |
| `scripts/flare/e2e-multiclient.sh` | 双网段多客户端场景（teardown 隔离/空闲保活） |
| `scripts/flare/e2e-ratelimit.sh` | 固定 v5 daemon 的限速与锁死场景（洪泛/伪造失败不冻结） |
| `scripts/flare/e2e-daemon.sh` | daemon 托管形态（bpffs 被只读 tmpfs 占用时记录错误并继续托管 flare，lflare 客户端建立会话，不执行隧道转发） |
| [`scripts/flare/connection_probe.py`](../../scripts/flare/connection_probe.py) | 容器内的 TCP 连接探针，`transfer` 支持随机数据突发发送、限速发送和半关闭验证 |
| `scripts/flare/Dockerfile` | Debian 13 slim 镜像，双模式运行时依赖：有 `packages/*.deb` 时离线 dpkg 安装（本地，`docker build` 无需网络），无 `.deb` 时（CI）apt 在线安装 `iproute2 python3`；内置测试服务与协议/连接探针 |
| `scripts/flare/fetch-packages.sh` | 在宿主用 apt 下载 `.deb` 到 `scripts/flare/packages/`（gitignored，仅保留 `.gitkeep`），供本地离线镜像构建使用 |
| `.github/workflows/test-flare.yml` | 原生 Linux 和 Containerlab 所需的 musl 静态版本并行编译，依赖缓存分开。v5 互通参照按固定提交、工具链和构建输入恢复，缓存未命中才编译。普通分组解包本次的 `flare-linux`。Containerlab 只从中取 v5，搭配本次的 `flare-lab-linux` 静态程序。 |

## 传输完整性

客户端在同一条 TCP 连接上并发收发随机数据，按已知字节数校验完整回包并检查对端 EOF。
截断、内容变化、多余字节和超时都使测试失败。丢包测试还要求服务端 `tc` 统计有实际丢包。

- 当前客户端和服务端使用 `--half-close-after-send`，发完 2 MiB 就关闭写端，验证仍能收齐反向响应。
  PR 在服务端出口注入 2% 丢包，完整验收注入 10%。
- 固定 v5 服务端保留旧协议栈。无丢包基线验证提前半关闭，10% 丢包互通验证收齐 2 MiB 回包再关闭写端。
  `e2e-docker.sh --loss-only` 只运行后者。
- 普通传输最多允许连续 60 秒无进展，包含按 128 KiB/s 发送的 20 MiB 持续传输。
  10% 丢包时连续重传可能跨过 60 秒退避上限，空闲窗口为 120 秒。超时按单次收发计算。

Containerlab 检查无 Landscape、root 密码锁定时 HTTP 仍可映射。SSH 使用自己的密钥，缺少密钥时必须明确拒绝。指定设备离线时客户端必须报告找不到指纹。
PR 的丢包重传由连接生命周期场景验证。
完整验收在多设备拓扑中使用 2% 丢包测试 HTTP 转发。每次请求的读取超时为 10 秒，均须返回正确标记，并且实际丢包计数须大于零。
客户端一次安装终端和 SSH 测试依赖。路由器先在没有 sshd 的环境中完成救援验证，
进入 SSH 场景才安装服务端。
固定 v5 的令牌不匹配、错误 PSK 和客户端断开均以本次动作之后的服务端新记录为准。
错误 PSK 的发现阶段拒绝由 Docker 互通场景覆盖，限速场景验证流量受限和合法会话仍可用。

[CI 选测](../testing/README.md#ci-调度与验证范围)在 PR 设置 `FLARE_E2E_MODE=quick`。
PR 的[场景分组](../../scripts/ci/plan.py)让短场景复用同一运行机上的镜像层，
各脚本仍独立创建和清理自己的网络和容器。Containerlab 单独编译静态程序并验证多路由器场景。
相关主分支推送、定时和手动执行使用默认的 `full`，覆盖 10% 丢包、持续传输和两个 50 秒保活场景。
保活分别验证同一条 TCP 连接和跨网段会话在 45 秒过期窗口之后仍能传输。

## 协议栈调度单测

[调度场景](../testing/scenarios/functional/flare.md)使用内存协议栈、模拟时间和有界 channel，
覆盖空闲无定时轮询、SYN 重传、延迟 ACK、半关闭后丢失回包与尾包的重传、FIN/TIME-WAIT、窗口恢复、通知合并与取消安全。
本地只运行对应模块；真实链路吞吐、慢读与丢包回归由 CI 的上述 e2e 入口验证。

```sh
cargo test -p landscape-terrain-proto --lib ipstack::tests
cargo test -p landscape-terrain-proto --lib relay::tests
cargo test -p lkit-cli --features test-support --bin lkit flare::server::tests
cargo test -p landscape-flare --bin lflare client::session::tests
cargo test -p landscape-flare --bin lflare client::rescue::tests::keepalive_
```

## 场景拓扑

```
client 容器 (lflare cli --dev eth0 --forward 2222:6443)
     |  Terrain 帧 (ethertype 0x88B6, broadcast + unicast)
     v
server 容器 (lkit flare serve --dev any, fake service on 127.0.0.1:6443)
```

## 断言依赖的日志契约

脚本通过容器日志断言协议行为，改动下列输出时必须同步更新场景断言：

- 客户端 `session … established`（会话建立，`wait_session`/`wait_sessions`）
- 服务端 `discover … via interface`（v6）或 `discover … from`（v5）（每捕获路径一行；双重捕获场景据此断言同一广播被处理两次）
- 服务端 `discover … ignored (cannot open)`（错误 psk 静默拒绝）
- 服务端 `token mismatch`（发现令牌不匹配）
- 服务端 `sent teardown`（优雅断开）
- 固定 v5 服务端 `rate-limited` / `auth rejected for` / `ignored (lockout)`（防护计数）
- 客户端 `captured … injected …`（replay 工具输出）

## 场景覆盖

| 场景 ID | 场景 | 位置 |
| --- | --- | --- |
| `FLR-01` 至 `FLR-18` | 见 [scenarios.md](scenarios.md) | `scripts/flare/e2e-*.sh` + `landscape-terrain-proto` 单元测试 |
| `FLR-19` 至 `FLR-26` | daemon 托管与连接生命周期；完整故障场景仍有缺口 | `scripts/flare/e2e-daemon.sh` + `scripts/flare/e2e-connections.sh` + `install_fixture_e2e/self_cmd.rs` + [scenarios.md](scenarios.md) |
