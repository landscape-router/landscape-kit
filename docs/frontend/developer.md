# Landscape 前端开发规范（frontend developer guide）

本文定义第三方前端（Web UI）如何打包、发布并被 `lkit` 集成。`lkit` 不限制前端是否来自
官方仓库：用户通过 [`lkit frontend`](../commands/frontend.md) 与 `[frontend]` 配置选择并
应用前端源，完整性校验来自发布元数据（或本地摘要），结构安全检查与来源无关、永远强制。

> **信任警告**：自定义前端与官方页面由同一个 Landscape webserver 以同一 TLS 证书在
> 同一源（`https://<landscape>/`）提供服务，可调用完整的 `/api/v1/*` 管理 API（含
> 认证上下文）。恶意前端等于完全接管 Landscape 的管理面。结构校验与 SHA-256 只保证
> "包未被传输途中篡改"，不保证"作者可信"。**用户选择前端源 = 自行承担信任责任**。
> 未锁定 tag 或摘要的远程源会在未来升级或 `repair static` 时持续跟随新发布版本；
> 切回官方前端后，如怀疑旧前端不可信，应同时清理浏览器 Service Worker 与站点缓存。

## 包格式

前端发布物支持 ZIP（首选）、tar、tar.gz 与 tar.zst。按文件头识别，压缩包上限 128 MiB。
tar 首个物理条目必须是普通文件 `frontend.json`（扁平）或 `static/frontend.json`（嵌套），
只允许普通文件与目录，不接受 GNU 长路径、PAX、多个压缩帧或非零尾部。ZIP 的元数据可选。
ZIP 预览与解压按同一入口目录读取元数据，扁平布局只读取根目录的 `frontend.json`。
ZIP 必须为单卷，中央目录最多 50,000 项、64 MiB，目录范围与 EOCD、ZIP64 计数必须一致。
文件尾部只能有一个可解析的 EOCD 候选，ZIP64 EOCD 的记录大小字段不得超过 64 KiB。
ZIP 解包路径最多 64 层，嵌套布局去掉外层 `static/` 后计算深度。
两者均拒绝源码标记与重复路径，支持以下布局。

### 嵌套布局（标准 `static/` 前缀）

```text
static/
├── index.html        # 必选入口
├── assets/           # 静态资源（js/css/图片等）
├── frontend.json     # 可选元数据
└── …                 # 普通静态内容
```

所有有效条目均位于 `static/` 前缀下，且包含普通文件 `static/index.html`。

### 扁平根目录布局（如 `vite build` 直接打包 `dist/`）

```text
index.html            # 必选根入口
assets/               # 静态资源
static/               # 可选普通资源子目录（不含 static/index.html）
frontend.json         # 可选元数据
…                     # 普通静态内容
```

根目录包含普通文件 `index.html`，允许同时存在普通资源子目录（含 `static/assets/`）。
同时存在 `index.html` 与 `static/index.html`，或仅有 `dist/index.html` 等非根包装目录的
归档一律拒绝。

### 强制结构安全校验（与来源无关）

- 扫描全部原始中央目录记录，**拒绝精确重复或规范化后冲突的文件名**；
- 只允许目录与普通文件：拒绝符号链接、硬链接、设备文件、FIFO 等特殊文件；
- 拒绝前导 `/`、绝对路径、`..` 穿越、`\` 分隔符、盘符前缀、空路径段与重复分隔符；
- 限制文件总数、目录深度，解压总字节数不得超过压缩包声明大小的 `20` 倍与 `1 GiB` 中较小者。

`lkit frontend apply <DIR>` 接受本地构建目录时施加同等安全规则，并额外拒绝包含典型
源码仓库特征文件（`.git/`、`.env`、`node_modules/`、`package.json`）的目录。

## 可选元数据 `frontend.json`

位于静态根目录（嵌套布局为 `static/frontend.json`，扁平布局为 `frontend.json`）：

```json
{
  "name": "社区前端",
  "version": "2.3.1",
  "api_min_version": "0.29.0",
  "api_max_version": "0.31.0",
  "description": "路由与网络面板",
  "author": "community"
}
```

- `name`：展示名，在 `lkit frontend status` 与控制台展示；
- `version`：前端自身版本号，仅信息性，不参与发布选择；
- `api_min_version` / `api_max_version`：声明兼容的后端 API 版本下限与可选上限（规范
  SemVer）；切换前端或升级后端（`update`/`switch`）时，若目标后端版本超出兼容范围，
  lkit 输出明确警告（交互升级时同时提供同步切回官方前端的选择）；
- `description` 为单行说明（最多 512 字节），`author` 与 `name` 最多 128 字节，版本字段最多 64 字节。元数据上限 64 KiB，展示字段禁止控制字符。

由于元数据位于归档内部，随包 SHA-256 一起被校验，作者的声明与资产内容绑定。

## 运行时契约

- `static/` 目录 **100% 归前端所有**，整体原子替换，不存在需要保留的后端静态资源；
- 页面入口 `index.html` 在 `https://<landscape-host>/` 根路径提供（webserver 以
  `--web <root>/current/static` 启动，TLS 证书与端口由 lkit 管理）；
- 所有资源必须使用**相对路径**（`./assets/app.js`），不得依赖绝对 URL；
- 管理 API 走 `/api/v1/*`，OpenAPI 规范由后端在 `GET /api/openapi.json` 与
  `GET /api/openapi.yaml` 提供，前端可按需自行渲染 API 文档；
- `/api/docs`（重定向至 `/docs/`）是后端健康检查入口，前端不得阻断根 SPA 入口响应；
- 前端只允许普通静态内容，不允许 zip 内含服务端可执行逻辑。

## 发布协议（前端源）

前端源支持 GitHub Releases 与 HTTP protocol v1，且只提供静态资产（不要求 webserver
二进制）。

### GitHub 形式

支持输入以下位置（均归一化为 GitHub 源 `owner/repo`，严格校验 `https://github.com`，
拒绝 userinfo、非标端口、query、fragment 及不支持的 GitHub 路径）：

- `owner/repo`
- `https://github.com/<owner>/<repo>[.git][/]`
- `https://github.com/<owner>/<repo>/releases/tag/<tag>`（锁定具体 tag）

Release 选择规则：

1. **固定 `tag`**：调用 `GET /repos/{owner}/{repo}/releases/tags/{tag}`（`tag` 独立路径编码，
   返回的 `tag_name` 必须与请求精确一致；允许该 tag 为 prerelease，禁止 draft）；与
   `prerelease` 开关互斥；
2. **默认（`prerelease = false` 且无 `tag`）**：调用 `GET /repos/{owner}/{repo}/releases/latest`
   （仅正式非 draft、非 prerelease）；
3. **显式启用 `prerelease = true`**：有界分页查询 `GET /repos/{owner}/{repo}/releases`
   （最多 3 页 × 30 条），选择最新发布的非 draft release（含正式版与预发布版）；
4. 仓库尚无可用 Release 时报错并提示本地构建后使用 `lkit frontend apply <dist-dir>`，
   不在路由器上自动构建源码。

资产选择与完整性校验规则：

1. **资产匹配顺序**：
   - 若源配置了显式 `asset` 名称，精确匹配该上传资产；
   - 否则优先精确匹配 `static.zip`；
   - 不存在 `static.zip` 且 release 中**恰好只有一个**上传的 ZIP 或 tar 系列资产时，选中该资产
     （绝不选择 GitHub 自动生成的源码 zipball）；
   - 存在多个候选归档且无 `static.zip` 时报错并列出候选名，要求显式指定 `--asset`。
2. **SHA-256 校验（严格两级回退）**：
   - 同时检查同 release 的 `SHASUM256sum.txt`（若存在）与 GitHub Release API 资产对象
     的原生 `digest` 字段（要求 `state == "uploaded"` 且格式为 `sha256:<64位小写hex>`）：
     - 两者均存在且一致 → 接受；
     - 两者均存在但**冲突** → **拒绝**；
     - 仅 `SHASUM256sum.txt` 存在 → 必须完整下载并严格解析出所选资产的摘要（下载失败、
       损坏或缺失条目均**拒绝**，不得静默降级）；
     - `SHASUM256sum.txt` 资产不存在且 GitHub API `digest` 有效 → 回退使用 `digest`；
     - 两者均缺失 → **拒绝**。
3. 若源配置了 `pin_sha256`，最终资产 SHA-256 必须与锁定值完全一致。

### HTTP 形式

源位置为 protocol v1 仓库 base URL。规范要求该仓库提供：

```text
<base>/repository.json
<base>/channels/stable.json
<base>/releases/<version>/manifest.json
```

其中 `manifest.json` 的 `webserver` 为空对象，只声明 `assets.static`：

```json
{
  "protocol_version": 1,
  "version": "2.3.1",
  "assets": {
    "webserver": {},
    "static": { "url": "static.zip", "sha256": "<64 hex>", "size": 12345 }
  }
}
```

`lkit` 解析流程：`repository.json`（协议校验）→ `channels/stable.json`（stable 版本指针）→
`releases/<version>/manifest.json` → 按 `assets.static` 的 `sha256` + `size` 校验下载。

## 校验与身份模型

| 层 | 内容 | 来源 |
| --- | --- | --- |
| 完整性 | 包 SHA-256 + 大小（可选 `pin_sha256`） | `SHASUM256sum.txt` / GitHub 资产 `digest` / `manifest.json` / 本地包摘要 |
| 结构安全 | 原始中央目录防重复、路径、条目类型、解压上限 | lkit 代码内强制，与来源无关 |
| 兼容性 | `api_min_version` / `api_max_version` 警告 | 归档内 `frontend.json`，随包校验，不阻断 |
| 落盘身份 | `origin` / `source_id` / `resolved_tag` / `asset_sha256` / `tree_sha256` / `applied_at` | 记录于 `install-state.json` 的 `frontend` 对象，与配置意图和官方基线 ZIP 分离 |

## 与 lkit 的集成行为

用户通过 [`lkit frontend`](../commands/frontend.md) 与 `config.toml` 的 `[frontend]` 段管理
前端源（见[配置文件](../deployment/config.md#自定义前端frontend)）。不配置或激活 `official`
等价官方页面。

| 场景 | 行为 |
| --- | --- |
| `frontend use` | 确认信任后由 daemon 直接下载校验并原子替换 `current/static/`（不查询后端官方 Release），成功后条件更新 `[frontend]` 配置与实际落盘身份 |
| `frontend apply` | 本地一次性离线应用（不改 `[frontend]` 配置、不改官方基线 `static.zip`、不访问外网） |
| `install` / `update` / `switch` | 准备版本目录后按激活源解析并替换 `static/`；选择官方前端时确保 `static/` 来自已验证官方 `static.zip`，禁止缓存复用复活旧第三方页面；源不可达时整个命令阻断并提示逃生路径 |
| `repair static` | 激活源非官方时直接拉取该前端源（不查询后端官方 Release）；否则或携带 `--official` 恢复官方页面 |
| `custom`（验证包） | 包内含 `static.zip` 时默认应用包内前端（`--keep-frontend` 保留当前实际页面）；不含时沿用当前实际静态树快照并打包为非官方基线 |
| `backup` / `restore` | 备份从 `current/static/` 现场打包 `static.zip` 入 `.lkb`；恢复如实还原备份静态树并记录 `origin = "backup"` |
| `reconcile --repository` | 配置了自定义前端时跳过 static 身份核对（只核对后端二进制） |
| 版本目录 `static.zip` | 始终作为该版本基线保留，独立于 `current/static/` 的第三方替换 |

## 发布指引（前端作者）

1. 构建前端静态产物（标准 `static/index.html` 或扁平根目录 `index.html`），按需放入
   `frontend.json` 声明 `name`、`version` 与兼容后端版本范围；
2. 打包为 `.zip`（推荐命名为 `static.zip`；若仅上传单个 `.zip` 资产也可被自动识别）；
3. **GitHub 形式**：创建 GitHub Release 上传 zip 资产（推荐同时上传 `SHASUM256sum.txt`，
   无清单时 lkit 使用 GitHub Release API 原生资产 `digest` 校验）；正式发布设为 latest，
   预览版本可标记为 prerelease 或提供具体 tag 链接；
4. **HTTP 形式**：按[发布仓库协议](../repository.md)发布 `manifest.json` 与 `static.zip`，
   并更新 `channels/stable.json` 指向该版本。
