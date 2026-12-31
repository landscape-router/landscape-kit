# lkit 与 Landscape 职责边界

## 职责划分

lkit 管理宿主机上的部署、服务和故障恢复。Landscape 定义业务配置，管理账号与数据库，并按配置运行网络服务。

| 范围 | lkit | Landscape |
| --- | --- | --- |
| 部署与服务 | 校验并部署程序和前端，切换 `current`，注册和启停服务，检查进程与健康状态 | 启动业务服务，提供管理 API 和配置导出接口 |
| 管理权限与任务 | daemon 检查本机调用进程的身份，管理任务队列、互斥、进度与事务恢复 | 验证 Web 用户身份，决定用户可执行的管理操作 |
| 配置与凭据 | 采集输入，检查文件权限和凭据基本格式，写入一次性初始化文件 | 定义配置格式和密码策略，生成并校验配置，管理账号、密码哈希与会话 |
| 网络接管 | 保存宿主网络现场和本次计划，核对接管结果，处理超时及回滚 | 创建和维护网桥及其成员，管理地址、路由、防火墙、NAT、DHCP、DNS 等业务 |
| 数据与备份 | 保存安装状态和事务记录，创建与校验 `.lkb`，保留回滚所需的旧数据目录 | 导出配置，导入初始化数据，执行数据库迁移 |

Linux 上的 [daemon 本机管理接口](../service/socks/README.md#连接与权限)只接受 UID 为 0 的进程连接。
该检查只能识别本机进程。Web 用户的授权和操作确认由 Landscape 后端负责，浏览器不能直接调用 daemon。

## 跨边界接口与能力要求

| 接口 | 使用条件与处理方式 |
| --- | --- |
| [`landscape-webserver config --stdout`](../interaction/initialization-and-credentials.md#初始化配置生成) | `install` 和 `custom` 首次安装要求 Landscape ≥ `0.25.1`。符合该条件的 `reinit` 也使用此接口。生成失败或输出版本不符时中止操作。 |
| [`landscape-webserver auth reset-password --stdin`](../commands/auth.md) | lkit CLI 先探测活动程序是否支持该命令，再通过标准输入传递新密码。密码重置不经过 daemon。 |
| [`GET /api/v1/system/config/export`](../backup/lkb-and-rollback.md#配置导出) | lkit 使用目标实例的 `landscape_api_token` 在本机请求运行配置。导出失败时无法生成配置备份，能否继续部署取决于具体命令的保护备份规则。 |
| [进程、监听端口与 `GET /api/docs`](../service/runtime-and-health.md#健康检查协议) | lkit 核对监听端口归属，直连本机 HTTPS 接口检查服务。需要初始化时还检查 `landscape_init.lock` 和 `landscape.toml`。 |
| [`frontend.json`](../frontend/developer.md#可选元数据-frontendjson) | lkit 根据前端声明的 API 版本范围提示兼容风险。实际兼容性由前端和 Landscape 后端共同保证。 |

## 配置与数据所有权

**初始化。** lkit 将凭据和网络计划交给目标版本生成 `data/landscape_init.toml`，不在
`[config.auth]` 和 `[[users]]` 之间转换账号结构。Landscape 在初始化时校验版本并导入配置。
初始化完成后，lkit 不再用[保留的初始化文件](../interaction/initialization-and-credentials.md#保留与变更)判断运行配置是否变化。

**网络。** 首次接管和 `reinit` 将本次网络计划保存到事务中。用户执行 `lkit network confirm` 时，
lkit 按计划核对物理接口和管理地址。含 LAN 的计划还会核对所选接口是否已加入 `br_lan`。
这些检查读取宿主机的实际网络状态，无需查询 Landscape 数据库。事务提交后，lkit 不再按该计划持续检查或调整网络。
各阶段的检查和地址清理规则见[网络接管](../network/takeover.md#确认与回滚)。

**备份与恢复。** lkit 不直接读写数据库记录。`.lkb` 保存 Landscape 导出的配置，不包含 SQLite 文件、
API 令牌、日志或指标历史。恢复时由对应版本的 Landscape [从配置重建数据库](../backup/lkb-and-rollback.md#landscape_inittoml-与数据库重建)。
对已有安装执行 [`restore`](../commands/restore.md#恢复前检查) 或 [`reinit`](../network/reinit.md#边界) 时，
显式指定 `--allow-no-backup` 可在保护备份创建失败后继续操作。回滚使用事务保存的旧 `data/`。

**升级与切换。** 跨版本升级保留现有 `data/`，由 Landscape 启动时迁移数据库。
服务已停止且用户明确允许[无备份切换](../commands/switch.md)时，lkit 可以回滚程序和服务状态，
但无法恢复目标版本已修改的数据。

## 配置结构的直接依赖

- **空机克隆恢复。** 在执行备份中的程序前，lkit 从 `landscape_init.toml` 读取受支持的 WAN、LAN 和 DHCPv4 字段，
  核对接口引用，并依据归档中的 MAC 证据与目标机网卡生成接管计划。无法确认拓扑或物理接口映射时拒绝接管。
  解析范围见[空机首次克隆部署](../commands/restore.md#空机首次克隆部署)。
- **旧版重新初始化。** 已有部署的活动版本低于 `0.25.1` 时，lkit 使用 `LandscapeInit`
  生成旧格式配置，详见[新配置生成](../network/reinit.md#新配置生成)。
