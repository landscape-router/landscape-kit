# Frontend 面板样式验收标准

- 来源：侧栏面板；已安装时可管理并立即应用，未安装时仅允许预配置源或提示需要已安装实例
- 对应命令：[`lkit frontend`](../../commands/frontend.md)

## 顶部状态摘要

重新进入面板时刷新配置与落盘身份，Esc 取消预览会中止后台下载。展示两行清晰分离的只读信息（不隐式发起网络请求）：

- **当前落盘前端**：来源类别（`official` / `github` / `http` / `local` / `package` / `backup` / `unknown`）、展示名、解析 tag / 版本与短摘要；与配置意图不一致时黄字标出“与配置源不同步”；
- **配置意图**：`config.toml` 中 `[frontend].active`（`official` 或具体源 ID）；`config.toml` 损坏时红字报错。

## 源列表与动作行

- 顶部动作行（`FOCUS_SELECTED` 反色 / `ACTION_HINT` 绿字加粗）：
  - `> [ 输入 GitHub 地址 / URL 切换 ]`：打开输入弹窗，支持粘贴 `https://github.com/<owner>/<repo>`（含 `/releases/tag/<tag>`）、`owner/repo` 或 HTTP v1 URL，Tab 切换输入字段，F2 控制“允许 prerelease”开关（固定 tag 时禁用）与可选资产名/SHA-256 锁定；
  - `> [ 切回官方前端 ]`；
- 下方为已登记源列表：`*` 标记当前配置激活项，显示 `id`、展示名、类型（`github`/`http`）、位置与锁定策略（`latest` / `prerelease` / `tag:...`）；
- 在输入框按 F3 仅登记来源，支持填写显示名。GitHub 地址可推导 ID，HTTP 仓库需填写 ID。安装前也能登记。
- 在来源行或官方前端行按 S 确认设为默认，后续部署按此选择。按 D 确认删除，默认来源须先切换。两项操作均不修改当前页面。
- 已安装时按 Enter 预览并确认立即应用。F5 重新读取配置和落盘身份，输入框中的未提交内容保留。其他终端先保存时，旧版本提交会提示冲突。

## 同源安全确认层

切换到任何非官方前端前弹出居中确认层（标题 `Confirm custom frontend`）：

- 展示归一化目标来源、版本策略（明确说明是否会在未来 `update`/`switch` 时持续跟随新发布版本）及同源信任警告（自定义前端可调用完整 `/api/v1/*` 管理 API）；
- 预览名称、作者、版本、描述和 API 兼容范围，↑/↓ 可滚动长文本；
- Enter 提交结构化前端应用请求（绑定当前来源、安装状态摘要与 `[frontend]` 配置版本）由 daemon 执行，Esc 取消且不修改 `config.toml` 或 `static/`。

## 切回官方提示

切回官方前端完成后，结果提示同时说明已恢复服务器端官方静态文件，若怀疑原前端不可信应清理浏览器站点数据 / Service Worker 并检查登录凭据。
