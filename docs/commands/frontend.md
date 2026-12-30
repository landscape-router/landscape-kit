# `lkit frontend`

管理 Landscape 的自定义前端源，并支持直接从第三方 GitHub Release、HTTP 仓库或本地构建产物一键切换前端静态页面。完整包格式、放宽后的发布协议与安全红线见[前端开发规范](../frontend/developer.md)。

`static/` 目录 100% 归前端所有；Landscape 后端通过 `/api/openapi.json` 与 `/api/openapi.yaml` 提供接口规范，前端按需自行渲染文档。切换前端不修改 `data/`、不停止或重启 Landscape 服务。

```text
lkit frontend use <GITHUB_URL | OWNER/REPO | SOURCE_ID | official>
                  [--id <ID>] [--name <NAME>] [--asset <NAME>]
                  [--prerelease] [--pin-sha256 <HEX>] [--yes]

lkit frontend inspect <SOURCE_ID | URL | LOCAL_ARCHIVE>
lkit frontend apply <LOCAL_ARCHIVE_OR_DIR> [--yes]

lkit frontend add <ID> <LOCATION> [--name <NAME>] [--asset <NAME>]
                  [--prerelease] [--pin-sha256 <HEX>] [--activate]
lkit frontend select <ID | official>
lkit frontend remove <ID>
lkit frontend list
lkit frontend status
```

## 元数据预览

`inspect` 读取 ZIP 中央目录索引或 tar 首条目，展示名称、版本、说明、作者与兼容范围，不解包完整载荷。
远程源先下载并核对归档摘要。支持 ZIP、tar、tar.gz 和 tar.zst。`use` 和 `apply`
在授权前显示预览与兼容警告，daemon 拒绝与预览摘要不一致的远程资产。

## 位置解析与归一化

`<LOCATION>` 支持以下形态（按顺序严格解析，绝不把非法 GitHub 路径误降级为 HTTP v1）：

| 输入形态 | 解析结果 | 默认 `id`（`use` 省略 `--id` 时） |
| --- | --- | --- |
| `https://github.com/<owner>/<repo>[.git][/]` | GitHub 源 `owner/repo` | 清洗后的 `<repo>`（如 `landscape-vista`） |
| `https://github.com/<owner>/<repo>/releases/tag/<tag>` | GitHub 源 `owner/repo` + 固定 `tag` | 清洗后的 `<repo>` |
| `https://github.com/...`（其他路径、含 userinfo/非标端口/query/fragment） | 参数错误（退出码 `2`） | N/A |
| `<owner>/<repo>` | GitHub 源 `owner/repo` | `<repo>` |
| 其他 `https://...`（及回环测试 `http://`） | HTTP protocol v1 仓库 | 需 `--id` |
| 本地文件路径或目录 | `apply` 接受文件与目录，`inspect` 接受文件 | N/A |

规则：

- `official` 为保留标识，配置与 CLI 均禁止注册为自定义源 ID；
- `use` 省略 `--id` 时先按类型和归一化位置匹配已登记源。匹配一个时沿用其 ID，匹配多个时需用 `--id <ID>` 指定。没有匹配时按上表推导新 ID，若 ID 已被其他位置占用则报错；
- URL、`owner/repo` 或源 ID 命中同一已登记源时保留名称、标签、预发布策略、资产名及摘要锁定，仅覆盖显式指定的选项；
- 固定 `tag` 与 `--prerelease` 互斥；`tag` 按独立路径段编码，且接口返回的 `tag_name` 必须与请求精确一致。

`frontend select` 只改配置。`frontend status` 和控制台按来源类型、ID、地址、
指定的标签与固定摘要比对上次落盘记录。查询不联网追踪远端最新版本。
试跑期间会显示正式构建、试跑构建、截止时间和确认或回滚入口，页面身份取自候选状态。
无法核实运行中的试跑服务时，只提供回滚入口。试跑已过期或主机重启时提示等待回滚。

## `frontend use`（一步生效）

将目标前端源一步应用到当前已安装实例，并在成功替换 `static/` 后条件更新 `config.toml` 的 `[frontend]` 段：

1. 解析目标为归一化来源（已登记 `SOURCE_ID`、新 GitHub URL、`owner/repo` 或 `official`）；
2. 切换到非官方前端前展示明确同源信任确认：
   - 说明自定义前端与官方管理面同源，拥有完整 `/api/v1/*` 访问能力；
   - 明确授权范围：未锁定 `tag`/`--pin-sha256` 时，后续 `update`/`switch` 与 `repair static` 将持续跟随该仓库的新发布版本；
   - 交互模式确认，非交互模式须提供 `--yes`；
3. 提交结构化前端应用请求给 daemon，请求绑定**确认时的精确来源配置**、当前安装状态摘要与 `config.toml` 中 `[frontend]` 段的乐观锁版本——**不在 CLI 侧提前写入 `config.toml`**，防止并发修改替换用户确认的来源，也防止下载失败后留下损坏的持续配置阻断后续升级；
4. daemon 下载、校验并解压前端包（**不查询后端官方 Release**），通过同文件系统 `RENAME_EXCHANGE`（不支持时走带恢复标记的事务替换）原子替换 `current/static/`，记录实际落盘前端身份到 `install-state.json`，随后条件写回 `[frontend]` 段（保留并发修改的 `[proxy]`、`[ui]`、`[flare]` 等其他段）；
5. 切回 `official` 仅信任默认 GitHub 仓库及内置官方镜像。配置的后端仓库为第三方时使用内置官方镜像，显式指定的第三方仓库会被拒绝。恢复当前版本已验证的官方静态资产，并提示清理可能残留的浏览器 Service Worker 与站点缓存。

事务在激活前保存页面、基线归档、安装状态与前端配置快照。配置写入完成后才提交，写入失败或提交前中断时恢复快照，保留其他配置段与并发用户编辑。

若仓库尚未发布任何 Release 资产（例如早期开发中的仓库），明确报错并提示使用本地构建产物执行 `lkit frontend apply <dist-dir>`；`lkit` 不在路由器上执行第三方源码构建。

## `frontend apply`（本地一次性调试）

将本地 ZIP、tar 系列归档或前端构建目录一次性应用到当前 `current/static/`：

- 仅针对当前具体内容授权，**不修改 `config.toml` 中的 `[frontend]` 远端配置**，也不覆盖 `releases/<version>/static.zip` 官方基线；
- 本地目录拒绝包含源码仓库特征（`.git/`、`.env`、`node_modules/`、`package.json`）及符号链接、设备文件等非法条目；
- CLI 将本地文件复制或打包到私有临时目录，提交用户核对的 SHA-256、大小及路径。daemon 将归档暂存到 `run/operations/<operation-id>.pkg`（`0600`），核对摘要和大小后入队，执行时再次校验并原子替换。
- **完全离线可用**，不访问后端官方仓库或任何外网；
- `install-state.json` 的实际前端身份记录为 `origin = "local"` 与目录树摘要；下次 `lkit repair static`、`update` 或 `switch` 可恢复为配置源或官方页面。

## 配置管理命令（仅修改 `config.toml`）

已部署 daemon 的 Linux 主机上，CLI 与控制台通过[前端配置接口](../service/socks/config.md#自定义前端源)
读取、登记、选择和删除来源。未部署 daemon 时可以本机预配置。托管服务不可达时不会改写本地文件。
配置操作不下载页面。保存基于读取时的前端段版本，遇到冲突时先核对其他终端的修改。

- `frontend add`：向 `config.toml` 登记前端源（支持 `--activate` 同时设为激活项），不立即修改运行中的 `static/`；
- `frontend select <ID | official>`：切换 `[frontend].active`，在下次 `install`/`update`/`switch` 或 `lkit repair static` 生效；
- `frontend remove <ID>`：移除未激活的前端源（当前激活源须先切换到其他源或 `official`）；
- `frontend list`：列出已登记前端源及激活标记；
- `frontend status`：同时展示**配置意图**（`config.toml` 的 `[frontend]`）、**上次落盘前端身份**（`install-state.json` 的 `frontend` 对象，含来源、`resolved_tag`、`asset_sha256`、`tree_sha256`、`applied_at`）以及现场一致性提示；配置意图与落盘内容不一致时提示运行 `lkit repair static` 或 `lkit frontend use` 同步。

## 控制台管理

Ratatui 管理控制台在侧栏提供「Frontend」面板（见 [Frontend 面板样式验收标准](../interaction/ui/frontend.md)），支持查看当前实际前端身份、管理已登记源、粘贴 GitHub 地址一步切换及一键切回官方页面。
