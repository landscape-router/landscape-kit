# Update 面板样式验收标准

- 来源:侧栏面板;仅已安装时可用(否则置灰被导航跳过)
- 对应实现:`console/update.rs`

## 不可用状态(未安装)

- 黄字 "Landscape 未安装" + 灰字 "更新需要已安装 Landscape"。

## 字段与信息

- 顶部当前版本行（绿字）:
  - `[Landscape] 当前版本  <已安装版本>`；
  - `[Landscape-kit] 当前版本  <当前 lkit 版本>`；
- 目标为 Landscape 且 config.toml 损坏:红字错误行,不提供"当前来源"选项;
- 字段(与 Install 表单同款):
  - 当前项:`FOCUS_SELECTED` 反色 + `> ` 标记 + 整行青色背景,
    编辑中 `_` 光标;
  - 标签:未选中灰;值:白字;
  - 更新目标:Up/Down 选择，Left/Right 或 Enter 在 `Landscape` 与 `Landscape-kit` 间切换；
    切换目标时预填该目标的默认仓库 URL；
  - 版本:默认 `latest`，可编辑；
  - 仓库:Landscape 目标显示当前来源/官方 GitHub/默认镜像/自定义 HTTP；
    Landscape-kit 目标显示 GitHub 仓库；
  - 仓库 URL:所有来源和目标下都显示并可编辑；Landscape 目标切换来源时预填该来源的
    默认地址（当前来源地址、官方 GitHub URL、默认 HTTP 镜像或自定义仓库 URL）；
    Landscape-kit 目标默认官方 GitHub 仓库 URL，允许填写其他 GitHub 仓库 URL；
    GitHub URL 支持在其前面添加 HTTPS 反代前缀;
  - "开始更新"动作项:未选中 `ACTION_HINT` 绿字 + 加粗；
- 解析中:底部青色"正在解析目标版本…",按键忽略。

## 解析分支(面板内提示,不退出控制台)

- 已是最新:面板内提示;降级:面板内错误;解析失败:面板内错误,可修改重试;
- 升级才打开居中确认层。

## 升级确认层

- 居中带边框标题 `Confirm update`;
- `当前 X → 目标 Y` 计划行、具体仓库地址行、说明行；
  Landscape 说明复用 switch 流水线，Landscape-kit 说明校验 SHA-256、版本自检、
  原子替换 `/usr/local/bin/lkit` 并在已注册且运行时重启 lkit daemon；
  末行灰色按键提示行(与底栏提示同源);
- Enter 确认、Esc 关闭;Landscape 确认后委托的全屏页见
  [operation-update.md](operation-update.md)；Landscape-kit 确认后以精确版本和仓库 URL
  委托 `lkit self upgrade`。

## 证据

- `console/update.rs` `render_update`、`render_update_confirmation`;
- 测试:`console/tests/update.rs`。
