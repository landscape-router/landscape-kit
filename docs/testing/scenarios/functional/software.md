# 常用软件安装场景

`lkit software` 安装当前主机的常用软件：检测发行版与安装状态，按家族配置 Docker 官方
或国内镜像仓库并安装 `docker-ce`，Arch/Alpine 使用系统仓库包，启用并启动服务后验证 daemon。控制台 Software
面板与命令共享同一安装流程。

## SFT-01

**Docker 官方源安装：apt 源文件、GPG keyring、dnf 仓库文件与异常清理**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[`software::docker` 测试](../../../../lkit-cli/src/software/docker.rs)
- 说明：`test-support` 下注入临时路径，断言 apt 在运行包管理器与写入文件前先校验代号与架构，
  `docker.list` 按
  `deb [arch=amd64 signed-by=<keyrings>/docker.gpg] <base>/linux/<family> <codename> stable`
  以 `0644` 原子写入官方 URL（Debian bookworm / Ubuntu jammy），GPG dearmor 将
  `/etc/apt/keyrings` 精确校正为 `0755`（同时收紧 `0777` 与放宽 `0700`，且不篡改已有共享仓库目录
  权限）并原子写入 `0644` keyring，dnf 的 `docker-ce.repo` 在官方源下按 Fedora 使用 `fedora`、
  Rocky 使用 `rocky`、AlmaLinux 使用 `alma` 生成 `<base>/linux/<slug>/<主版本>/$basearch/stable`
  与 `gpgkey=<base>/linux/<slug>/gpg`；快照与实际发布前均以 `O_NOFOLLOW | O_NONBLOCK` 拒绝符号链接与
  FIFO 并保护 GPG 下载期间的管理员并发修改；发布中途（含 `rename` 后父目录同步失败）或包安装失败、
  取消时一并移除新建的 `docker.gpg`、`docker.list` / `docker-ce.repo`
  或原子恢复既有文件的原内容与 `0o7777` 权限位，保留管理员并发外部修改，并在 `ENOSPC` 等恢复失败
  时保留磁盘暂存备份且在错误中附带回滚失败原因；后台 APT 参数自动附加 `-o Dpkg::Use-Pty=0`；
  服务启动按 `host_kind()` 分派并复用
  `wait_for_docker` 轮询等待 `dockerd` 就绪（探测期间置位取消时即使探测返回成功也不吞掉取消）；
  独立子进程测试（带 `Drop` 取消回收守卫，不进入纯单元清单）覆盖独立进程组（`-pgid`）连同子辅助进程
  `SIGTERM`→`SIGKILL` 取消、>128 KiB 双管道排空、有界 64 KiB stderr 截断、持续输出子进程不饿死
  `SIGKILL` 升级、空 stderr 退出码/信号上报、`/dev/null` stdin 与 `DEBIAN_FRONTEND=noninteractive`。

## SFT-02

**镜像源安装：apt/dnf 仓库文件指向所选镜像**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[`software::docker` 测试](../../../../lkit-cli/src/software/docker.rs)
- 说明：TUNA（Ubuntu jammy）、腾讯云与华为云（Ubuntu noble）以及阿里云、腾讯云、华为云、TUNA、
  USTC（Rocky/AlmaLinux 在第三方公共镜像下统一映射到 `centos` 路径，主版本号从 `8.10`/`9.4` 取主版本）
  写入的仓库文件 URL 指向对应镜像主机，其余字段不变。

## SFT-03

**已安装状态检测与重复安装提示**

- 测试层：Rust 单元 + Rust 控制台测试
- 状态：`已覆盖`
- 证据：[`software::docker::docker_installed_detects_existing_binary` 测试](../../../../lkit-cli/src/software/docker.rs)、
  [`console::tests::software`](../../../../lkit-cli/src/console/tests/software.rs)
- 说明：`Software::installed` 检测常见安装路径下的 `docker` 可执行文件（注入临时
  路径验证存在/删除切换）；控制台对已安装软件按 Enter 只提示“已安装”并拒绝打开
  确认层；`lkit software install docker` 对已安装软件直接提示并失败退出。

## SFT-04

**发行版检测失败与非 root 阻断**

- 测试层：Rust 控制台测试
- 状态：`已覆盖`
- 证据：[`console::tests::software`](../../../../lkit-cli/src/console/tests/software.rs)
- 说明：面板检测失败时显示错误且确认 Enter 不启动安装（无后台线程产生）；非 root
  （注入 `MockSoftwareOps::manual(false)`，不依赖测试进程 UID）确认 Enter 报权限错误、不启动安装；
  基础包确认在模拟授权时核对安装请求中的实际包列表，在拒绝时检查没有提交任何请求。
  面板渲染显示发行版摘要与软件行。CLI 非 root 安装报错阻断、
  `--non-interactive` 无参数报参数使用错误。

## SFT-05

**控制台 Software 面板交互**

- 测试层：Rust 控制台测试
- 状态：`已覆盖`
- 证据：[`console::tests::software`](../../../../lkit-cli/src/console/tests/software.rs)
- 说明：菜单导航（未安装/已安装均可到达 Software）、面板渲染（主机摘要、Docker 行与
  状态）、行选择边界（单行钳制）、确认层打开/关闭、来源循环切换（Space/Right 前进、
  Left 后退，Official→阿里云→腾讯云→华为云→TUNA→USTC 闭环）、确认层渲染（来源行
  高亮与切换提示文案）与安装进度弹窗渲染（阶段文案与 Gauge）。CLI 解析测试覆盖
  `software list`、`software install docker [--source ...]`、未知软件与非法来源拒绝、
  裸命令交互模式。

## SFT-07

**Alpine 基础包与 Docker 安装计划使用 apk 和 OpenRC**

- 测试层：Rust 单元 + Rust 控制台测试 + Alpine Docker/QEMU CI
- 状态：`已覆盖`
- 证据：[`software::base` 映射测试](../../../../lkit-cli/src/software/base.rs)、
  [`Docker apk 命令替身测试`](../../../../lkit-cli/src/software/docker/apk_tests.rs)、
  [`Alpine 控制台测试`](../../../../lkit-cli/src/console/tests/software.rs)、
  [软件安装规范](../../../commands/software.md)、
  [真实 Alpine 测试入口](../../../testing/alpine.md)、
  [成功运行记录](https://github.com/landscape-router/landscape-kit/actions/runs/41371564446)
- 说明：基础包使用 `apk add --no-cache`，PPP 包集合为 `ppp ppp-pppoe`，`procps` 映射为
  `procps-ng`，`ca-certificates` 同名映射；PPPoE 插件缺失、BusyBox ip/sysctl 及缺 tc
  不视为完整安装。Docker 安装 `docker docker-openrc docker-cli-buildx docker-cli-compose`，
  依次启用、启动、探测 daemon；命令替身覆盖调用顺序、每一步失败即停止、就绪重试和取消，
  不运行真实包管理器或服务。Alpine 仅接受 `--source official`（当前 apk 仓库）；控制台
  不提供 CE 镜像切换。CI 容器覆盖真实包下载、缺 community 失败、pppd-only 修复、状态
  刷新及 OpenRC 调用契约；真实服务启动与重启由 [ALP-06](alpine.md#alp-06) 验证。
- 缺口：非 x86_64、其他 Alpine 版本、实际 PPPoE/无线链路未纳入矩阵。

## SFT-08

**ca-certificates 安装检查与选择**

- 测试层：Rust 单元 + Rust 控制台测试
- 状态：`已覆盖`
- 证据：[`software::base` 测试](../../../../lkit-cli/src/software/base.rs)、
  [`Alpine 基础包测试`](../../../../lkit-cli/src/software/base/alpine_tests.rs)、
  [`console::tests::software`](../../../../lkit-cli/src/console/tests/software.rs)、
  [`commands::software` 解析测试](../../../../lkit-cli/src/commands/software.rs)
- 说明：基础包列表包含 `ca-certificates`，各包管理器包名均为 `ca-certificates`；
  安装状态按候选 CA bundle 文件是否存在判定（单元测试在临时目录注入文件路径），
  `--packages ca-certificates` 可解析选中；控制台基础包弹框显示并默认勾选该行，
  可切换勾选，已安装时置灰不可切换。`software list` 与安装流程共用同一检测。

## SFT-09

**基础包弹框按无线网卡探测决定 iw/hostapd 默认勾选**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[`software::base` 测试](../../../../lkit-cli/src/software/base.rs)、
  [`software::detect` 测试](../../../../lkit-cli/src/software/detect.rs)、
  [基础包界面验收文档](../../../interaction/ui/software.md)
- 说明：探测 `/sys/class/net` 下是否存在带 `wireless` 或 `phy80211` 的接口（测试在
  临时目录模拟 lo/eth0/wlan0）；不存在无线网卡时 `iw`、`hostapd` 默认不勾选，存在时
  默认勾选，其余基础包始终默认勾选。

## SFT-06

**真实发行版容器内的 Docker 安装 E2E**

- 测试层：Docker E2E
- 状态：`已覆盖`
- 证据：[`scripts/test-docker-software.sh`](../../../../scripts/test-docker-software.sh)、
  [`run-distro.sh`](../../../../scripts/docker/software/run-distro.sh)、
  [测试说明](../../../testing/docker-software.md)
- 说明：用 rust:bookworm 构建生产二进制，经 docker 命名卷挂载进
  `debian:bookworm`/`ubuntu:24.04`/`fedora:44`/`archlinux:latest` 容器（root，无需
  test-support）执行 `lkit software install docker --yes`，每个发行版覆盖一个来源
  （所有发行版均为 official，不从公共镜像站下载包；镜像 URL 映射由离线单测覆盖）：
  断言 apt `docker.list` 按真实 `VERSION_CODENAME` 与架构写入官方/镜像 URL、
  `docker.gpg` 为有效 keyring、dnf `docker-ce.repo` 按真实 `VERSION_ID` 主版本生成
  baseurl 与 gpgkey 指向官方仓库、pacman 真实安装；安装后断言真实
  `/usr/bin/docker` 存在、`software list` 状态刷新为已安装；容器内无法运行
  dockerd，`systemctl enable --now docker` 与 `docker info` 用记录型 shim
  验证调用契约；安装前验证 `--non-interactive` 无 `--source` 报用法错误。CI 在
  x86_64 与 aarch64 runner 上运行，aarch64 自动覆盖 arm64 仓库架构分支。
- 缺口：TUNA 的 docker-ce 仓库存在地域/UA 过滤（非 CN 流量 403）、USTC 只同步
  apt 家族（fedora 404），未纳入真实安装矩阵（URL 映射由单元测试覆盖）；
  Rocky、AlmaLinux 尚未纳入容器矩阵；真实 dockerd 启动由宿主
  验收负责；Fedora 主版本固定为上游 Docker CE 已发布的 44，不对未发布的 45 仓库
  回退使用旧版本软件包。
