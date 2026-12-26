# Landscape Terrain（flare）协议 e2e

flare 域验证 L2 防失联通道：`lflare` 客户端与 `lkit flare` 服务端在真实以太网
帧上的加密隧道。测试在普通 Docker 容器（bridge 网络即 L2 段）中运行，二进制从
宿主 `target/debug` 挂载，无需真实网卡；服务端防护场景需要 `NET_RAW`/`NET_ADMIN`
（tc netem、原始套接字）。

场景目录：[scenarios.md](scenarios.md) 和 [v6 选机与认证场景](../testing/scenarios/functional/flare.md#flr-37)

## 入口

| 位置 | 内容 |
| --- | --- |
| `scripts/flare/e2e-containerlab.sh` | Debian 与 Alpine 上的两个 v6 daemon、一个客户端及共用二层桥，测试同名选机、不同密码来源、私有发现与真实 v5 互通 |
| `scripts/flare/e2e-docker.sh` | 固定 v5 daemon 与新客户端旧版入口。 单网段全功能场景（握手/传输/丢包/白名单/令牌/错误 psk/teardown/重放/重启） |
| `scripts/flare/e2e-connections.sh` | 单映射连接生命周期（TCP/HTTP 并发、正常与 RST 回收、慢读背压、已建立连接空闲保活） |
| `scripts/flare/e2e-double-capture.sh` | 桥双重捕获场景（服务端容器内 eth0 挂入 br0、两者 MAC 不同，`--dev any` 双捕同一广播，握手与传输仍须完成） |
| `scripts/flare/e2e-same-segment.sh` | 同段多客户端场景（并发/优雅重启/硬杀恢复/20 MiB） |
| `scripts/flare/e2e-multiclient.sh` | 双网段多客户端场景（teardown 隔离/空闲保活） |
| `scripts/flare/e2e-ratelimit.sh` | 固定 v5 daemon 的限速与锁死场景（洪泛/伪造失败不冻结） |
| `scripts/flare/e2e-daemon.sh` | daemon 托管形态（bpffs 被只读 tmpfs 占用时记录错误并继续托管 flare，lflare 客户端建立会话，不执行隧道转发） |
| [`scripts/flare/connection_probe.py`](../../scripts/flare/connection_probe.py) | 容器内的 TCP 连接探针，`transfer` 支持随机数据突发发送、限速发送和半关闭验证 |
| `scripts/flare/Dockerfile` | Debian 13 slim 镜像，双模式运行时依赖：有 `packages/*.deb` 时离线 dpkg 安装（本地，`docker build` 无需网络），无 `.deb` 时（CI）apt 在线安装 `iproute2 python3`；内置测试服务与协议/连接探针 |
| `scripts/flare/fetch-packages.sh` | 在宿主用 apt 下载 `.deb` 到 `scripts/flare/packages/`（gitignored，仅保留 `.gitkeep`），供本地离线镜像构建使用 |
| `.github/workflows/test-flare.yml` | Linux 准备作业编译当前提交，需要 v5 互通时按固定提交、工具链和构建输入恢复参照 daemon，缓存未命中才编译。各场景从本次运行保留一天的 `flare-linux` 构件解包可执行文件。containerlab 另编译供 Alpine 和 Debian 共用的静态版本。 |

## 传输完整性

客户端在同一条 TCP 连接上并发收发随机数据，按已知字节数校验完整回包，再关闭写端并检查对端 EOF。
无丢包基线使用 `--half-close-after-send`，发完即关闭写端，验证仍能收齐反向响应。
丢包场景单独验证重传与数据完整性，记录服务端队列丢包统计。`e2e-docker.sh --loss-only` 只运行丢包传输。
截断、内容变化、多余字节和超时都使测试失败。普通传输的空闲超时为 60 秒，20 MiB 持续传输为 600 秒。
持续传输按 128 KiB/s 发送，双网段的空闲保活场景单独等待 50 秒以跨过会话过期时间。

## 协议栈调度单测

[调度场景](../testing/scenarios/functional/flare.md)使用内存协议栈、模拟时间和有界 channel，
覆盖空闲无定时轮询、SYN 重传、延迟 ACK、FIN/TIME-WAIT、窗口恢复、通知合并与取消安全。
本地只运行对应模块；真实链路吞吐、慢读与丢包回归由 CI 的上述 e2e 入口验证。

```sh
cargo test -p landscape-terrain-proto --lib ipstack::tests
cargo test -p landscape-terrain-proto --lib relay::tests
cargo test -p lkit-cli --features test-support --bin lkit flare::server::tests
cargo test -p landscape-flare --bin lflare client::session::tests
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
- 服务端 `rate-limited` / `auth rejected for` / `ignored (lockout)`（防护计数）
- 客户端 `captured … injected …`（replay 工具输出）

## 场景覆盖

| 场景 ID | 场景 | 位置 |
| --- | --- | --- |
| `FLR-01` 至 `FLR-18` | 见 [scenarios.md](scenarios.md) | `scripts/flare/e2e-*.sh` + `landscape-terrain-proto` 单元测试 |
| `FLR-19` 至 `FLR-26` | daemon 托管与连接生命周期；完整故障场景仍有缺口 | `scripts/flare/e2e-daemon.sh` + `scripts/flare/e2e-connections.sh` + `install_fixture_e2e/self_cmd.rs` + [scenarios.md](scenarios.md) |
