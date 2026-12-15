# Alpine 换源、软件包与 OpenRC 测试

入口为 [Alpine CI](../../.github/workflows/test-qemu-alpine.yml)。同一任务构建普通 musl
生产二进制，分别在使用官方源的临时 Alpine 容器与不可访问外网的 QEMU/KVM 虚拟机中验证。
公共镜像模式只由 `ci-mirror` push 工作流复用本工作流，并显式传入
`allow_mirror_network: true`；其他触发默认 false，详见[联网策略](mirror-network-policy.md)。
不使用 `--test-runtime`，不在本地正常开发流程中运行系统级测试。

## apk 与换源容器

[`scripts/docker/alpine/run-tests.sh`](../../scripts/docker/alpine/run-tests.sh) 只允许在
显式 `LKIT_E2E=1`、root、存在 `/.dockerenv` 和 `/etc/alpine-release` 的容器运行。
CI 使用 `alpine:3.22`，只读挂载本次构建的 `lkit-x86_64` 和测试脚本，不挂载宿主系统
配置目录、不使用 host 网络或 privileged 模式。

真实执行的部分：

- 发行版检测、软件列表；公共镜像模式下还验证拒绝 Docker CE 镜像来源参数。
- 缺少 community 仓库时 apk 安装失败，且不启动服务。
- 仅公共镜像模式：官方源 → 阿里云 Alpine 源、真实 `apk update`、源文件权限、备份、
  重复换源保留备份及逐字节恢复；禁用的 edge/testing 行保持原样。之后恢复官方仓库，
  后续软件包不从阿里云下载。普通分支不执行这段流程。
- BusyBox `ip`/`sysctl` 不被判定为完整依赖；安装真正的 `iproute2`、`procps-ng`。
- 从只有 `ppp-daemon` 的状态修复 PPPoE 插件；检查命令、插件文件和包安装状态。
- 安装 `ppp ppp-pppoe iproute2 iw hostapd procps-ng` 及 Docker、OpenRC 服务脚本、Buildx、
  Compose，确认从配置的官方 apk 仓库下载且不写入 apt/dnf Docker CE 源。基础包与
  `software list` 同时覆盖 `ca-certificates` 的 CA bundle 文件检测与选择。

容器内的 `rc-update`、`rc-service` 和 `docker info` 使用记录型 shim，断言启用、启动、
最终验证的顺序，不在共享宿主内启动 Docker daemon。真实包安装与文件系统操作仅发生
在一次性容器内。申请公共镜像模式时，工作流和脚本均校验 push 事件、`ci-mirror` ref
及显式联网许可；镜像索引更新失败会使该实测失败，不跳过断言。真实包安装失败同样
使测试失败。
容器日志保存为 `alpine-artifacts/apk.log`。

## 真实 OpenRC 与 Docker daemon

[QEMU guest 脚本](../../scripts/qemu/alpine/guest-tests.sh) 在真实 Alpine/OpenRC 下检查
Docker 服务的启用、启动、停止、重启后自启动、`docker info`，以及 `docker buildx version`
和 `docker compose version`。软件包在构建 rootfs 时从 v3.22 main/community 签名仓库
安装；VM 不访问外网、不拉取容器镜像。cgroups 在 boot runlevel 挂载，Docker 的网络和
内核操作只发生在 VM 内，不接触 CI 宿主网络。

VM 同时执行 [ALP-01 至 ALP-06](scenarios/functional/alpine.md) 的 bpffs、daemon、flare
及 OpenRC 场景；保留串口、OpenRC、Docker/containerd 和进程诊断。

虚拟机检查 `init.backend` 为 OpenRC、`openrc.cgroup_boot` 的 boot 链接指向正确服务，
并验证 Cgroup v2 可写且 CPU controller 可用。移除 boot 注册但保留当前挂载时必须报告
错误；恢复注册及真实重启后检查通过。Landscape fixture 启动时要求 OpenRC 已标记
cgroups 完成启动、CPU controller 可读；bpffs 准备失败仍不作为阻断条件。服务检查还
断言未安装的 NetworkManager、systemd-resolved 和 firewalld 不因缺少 systemctl 报未知。

## 单元测试与边界

- 基础依赖检测使用临时目录模拟原生二进制、BusyBox 链接、版本化 PPPoE 插件、CA
  bundle 文件与无线网卡 sysfs 接口。
- Docker 命令计划、失败即停止、就绪重试上限及取消使用闭包替身，不生成真实进程或等待。
- repositories 重写、备份恢复及回滚只操作临时目录。

容器和 VM 定义由 CI 执行，不以本地静态检查或单元测试通过代替真实场景通过。
当前真实系统矩阵固定 Alpine 3.22/x86_64；其他版本/架构、真实 PPPoE 链路、无线驱动、
固件和 AP 模式不由这组测试证明。
