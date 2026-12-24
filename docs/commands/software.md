# `lkit software`

安装当前主机的常用软件（常用软件助手）。受管条目分两类：常用软件与 Landscape 依赖的
基础系统包。

```text
lkit software list
lkit software install docker [--source official|aliyun|tencent|huawei|tuna|ustc] [--yes]
lkit software install base-packages [--packages ppp,iproute2,iw,hostapd,procps,ca-certificates] [--yes]
```

无参数且连接终端时进入交互选择：先列出受管条目（含安装状态）供选择，再选择安装来源
（docker）或直接确认（base-packages）。`--non-interactive` 且无参数时报参数使用错误
（退出码 `2`）。

## 软件列表与状态

`software list` 只读列出受管条目及安装状态（按 PATH 探测可执行文件，ca-certificates
按 CA 证书 bundle 文件探测，不做版本比较）：

```text
software: common software for Debian:
  - Docker (docker) [not installed]
  - pppd (ppp) [not installed]
  - ip (iproute2) [installed]
  - iw (iw) [not installed]
  - hostapd (hostapd) [not installed]
  - sysctl (procps) [installed]
  - CA certificates (ca-certificates) [installed]
```

## 基础系统包

`base-packages` 安装 Landscape 运行依赖的基础系统包：`ppp`（pppd）、`iproute2`（ip）、
`iw`、`hostapd`、`procps`（sysctl）、`ca-certificates`（CA 证书信任库）。`--packages`
限定子集（逗号分隔），缺省安装全部缺失的包；已安装的包自动跳过。包管理器按 PATH
探测的 `apt-get`、`dnf`/`yum`、`pacman`、`zypper` 或 `apk` 选择（包名按发行版映射，
如 dnf 系的 `iproute`、`procps-ng`，Alpine 的 `procps` 对应 `procps-ng`）。
`ca-certificates` 在各包管理器下同名，按常见 CA bundle 文件是否存在判定安装状态：
`/etc/ssl/certs/ca-certificates.crt`（Debian/Ubuntu/Alpine/Arch）、
`/etc/pki/tls/certs/ca-bundle.crt` 或
`/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem`（Fedora/Rocky/Alma）、
`/etc/ssl/ca-bundle.pem`（openSUSE）与 `/etc/ssl/cert.pem`。Alpine 执行
`apk add --no-cache <包名>`，未识别到支持的包管理器时报错。apt 家族会先执行
`apt-get update` 刷新包列表（精简镜像可能没有包索引），再执行安装。`--source` 仅
适用于 docker，与 `base-packages` 同时使用属于参数使用错误。

Alpine 的基础依赖映射与检测如下：

| 条目 | apk 软件包 | 完整安装判定 |
| --- | --- | --- |
| `ppp` | `ppp ppp-pppoe` | `pppd` 可执行且 `/usr/lib/pppd/` 或其版本子目录有 `pppoe.so` / `rp-pppoe.so` |
| `iproute2` | `iproute2`（依赖 `iproute2-tc`） | 原生 `ip` 与 `tc`，不接受 BusyBox applet |
| `iw` | `iw` | `iw` 可执行 |
| `hostapd` | `hostapd` | `hostapd` 可执行 |
| `procps` | `procps-ng` | 原生 `sysctl`，不接受 BusyBox applet |
| `ca-certificates` | `ca-certificates` | CA bundle 文件存在（如 `/etc/ssl/certs/ca-certificates.crt`） |

Alpine 3.22 的 `ppp` 元包依赖 `ppp-pppoe`；显式列出插件包也覆盖精简系统只安装
`ppp-daemon` 的修复路径。`software list`、控制台选中/置灰与实际安装共用完整性检测，
`lkit check` 对缺插件与不完整 iproute2 给出 apk 安装建议。其他包管理器保留按二进制
检测的语义。基础包安装不配置或启动无线热点，也不执行 PPPoE 拨号。

控制台基础包弹框默认勾选缺失的 `ppp`、`iproute2`、`procps` 与 `ca-certificates`；
当主机存在无线网卡（`/sys/class/net/*/wireless` 或 `phy80211`）时，`iw` 与 `hostapd`
也默认勾选，否则默认不勾选，用户仍可手动切换。

## 安装来源

`--source` 可选 `official`（Docker 官方仓库）、`aliyun`（阿里云镜像）、`tencent`
（腾讯云镜像）、`huawei`（华为云镜像）、`tuna`（清华 TUNA 镜像）或 `ustc`（中科大
USTC 镜像）。未指定且交互时先选择来源；`--non-interactive` 未指定来源属于参数
使用错误。

Alpine 只接受 `--source official`，表示从当前配置的 apk 仓库安装，而非 Docker CE
官方仓库。控制台仅展示“当前配置的 Alpine 仓库”；切换下载镜像使用 `lkit set-mirror`。
必须在 `/etc/apk/repositories` 中启用与系统版本一致的 `community` 仓库；安装器不自动
启用仓库、不切换到 edge，也不改写 apk 仓库配置。

## 支持范围

从 `/etc/os-release` 的 `ID` 读取发行版家族（与 `set-mirror` 相同的检测），按家族
安装：

| 家族 | 软件包管理器 | 安装方式 |
| --- | --- | --- |
| Debian、Ubuntu | apt | 先校验发行版代号与 CPU 架构，确保 `/etc/apt/keyrings` 为精确 `0755`（不篡改已有 `/etc/apt/sources.list.d` 权限），原子写入 `0644` GPG key 到 `/etc/apt/keyrings/docker.gpg` 与 `/etc/apt/sources.list.d/docker.list`，以 `DEBIAN_FRONTEND=noninteractive` 执行 `apt-get update` 后安装 `docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin` |
| Fedora、Rocky、AlmaLinux | dnf | 先校验主版本号，确保 `/etc/yum.repos.d` 存在（新建时 `0755`，已有目录保持原权限），原子写入 `0644` `/etc/yum.repos.d/docker-ce.repo`（Fedora 使用 `fedora` 路径；Rocky 与 AlmaLinux 在 `official` 官方源下分别使用 `rocky` 与 `alma` 专用路径，在第三方公共镜像下统一使用 `centos` 路径及主版本号），安装同套 `docker-ce` 软件包 |
| Arch | pacman | 官方仓库直接安装 `docker docker-buildx docker-compose` |
| Alpine | apk | 当前系统仓库安装 `docker docker-openrc docker-cli-buildx docker-cli-compose`，使用 OpenRC 启用并启动 Docker |

不支持的其他发行版由发行版检测直接报错阻断；缺少 apt 代号或 dnf 主版本
号、不支持的 CPU 架构（apt 家族）在写入任何 keyring 或仓库文件前即报错阻断。写入
`docker.gpg`、`docker.list` 或 `docker-ce.repo` 前以 `O_NOFOLLOW | O_NONBLOCK` 拒绝符号
链接与 FIFO 等特殊文件，并将既有普通文件的完整内容与 `0o7777` 权限位落盘暂存备份；实际发布前
再次核验各目标自快照后未被外部创建、替换或修改，新内容在临时文件描述符上设好 `0644` 权限与
`fsync` 后再原子 `rename`（即使 `rename` 后的父目录同步失败也纳入回滚记录）。若发布中途出错、
取消或随后的软件包刷新与安装失败，仅在磁盘当前文件仍与本次发布字节一致时移除新建文件或
原子恢复暂存备份（若运行期间被管理员外部修改则保留外部修改并上报恢复失败；若恢复自身因
`ENOSPC` 等错误失败则保留同目录暂存备份文件并将回滚错误一并附上）。后台捕获模式将子进程
置于独立进程组（`setpgid(0, 0)`），为 APT 命令注入 `DEBIAN_FRONTEND=noninteractive` 与
`-o Dpkg::Use-Pty=0`（防止 `dpkg` 分配独立伪终端而脱离进程组），关闭标准输入（`/dev/null`）
并按有界批次并发排空标准输出与错误管道（错误输出保留上限 64 KiB）；取消安装时先向整个子进程组
发送 `SIGTERM` 等待包管理器及 `dpkg` 等子辅助进程释放锁文件，超时后再向进程组升级发送 `SIGKILL`。

安装完成后按当前主机运行的 init 系统启用并启动服务：`systemd` 执行
`systemctl enable --now docker`，`SysVinit` 执行 `service docker start`，`OpenRC`
（含 Alpine）执行 `rc-update add docker default` 与 `rc-service docker start`（未识别到
运行态 init 的容器环境尝试 `systemctl`，缺失时回退 `service docker start`）。随后最多探测
30 次 `docker info`（失败后间隔 500ms，轮询期间响应取消），等待后台启动的 daemon 就绪；
超时仍未就绪时报"服务未运行"错误，安装视为失败。包管理器或服务启动命令失败时立即停止，
不报告成功。

## 权限与确认

安装与启动服务需要 root 权限（非 root 报错阻断，`software list` 只读不需要 root）。
交互模式默认在 `/dev/tty` 上二次确认；`--yes` 跳过确认。
