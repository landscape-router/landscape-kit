# Backup 面板样式验收标准

- 来源:侧栏面板;非 root 或安装状态不可读时只显示原因提示，未安装时展示保留的托管备份（支持查看、校验、导出与重新部署）
- 对应实现:`console/backup/render.rs`、`console/backup/keys.rs`

## 不可用状态

- RootRequired:黄字"需要 root 权限" + 灰字提示;
- Unavailable:黄字安装状态错误原因 + 灰字提示。

## 备份列表

- 已安装时顶部显示"创建备份"动作行:选中 `FOCUS_SELECTED` 反色 + `> ` 标记;
  未选中 `ACTION_HINT` 绿字 + 加粗;
- 未安装时顶部显示黄字说明（保留的备份可查看、校验、导出或重新部署），隐藏创建与删除入口，列表条目从第 0 行起;
- 表头(灰字):创建时间 / 大小 / 备份 ID / Landscape 版本 / 后端状态 / 备注,列宽与
  数据取较大者,表头与各行逐列对齐;
- 条目列依次为 **创建时间(本地时间 `%Y-%m-%d %H:%M`)、文件大小(人类可读
  单位,如 `1.5 MiB`)、ID 随机后缀(完整 ID 进详情页)、Landscape 版本、后端状态
  (`official` / `custom` / `drifted` / `legacy`)、备注**:
  - 选中 `FOCUS_SELECTED` + `> ` 标记;未选中默认色;
  - **单行展示:备注恒排最后,为空时留空白、不影响其他列对齐,超宽按剩余
    长度截断为省略号(不换行)**,完整备注进详情页;
  - invalid 条目红字 + invalid 徽标;
- 加载中灰字、失败红字、无备份灰字。

## 详情页(Enter 打开)

- 标题加粗 + panel_block 焦点边框,Up/Down 滚动,可换行;
- 字段顺序:**后端状态第一**，其后备注 / backup_id / 创建时间 / 文件大小(人类可读
  单位)/ Landscape 版本 / 后端详细身份(`binary_sha256`、`official_sha256`、
  `drifted_at_backup`) / lkit 版本 / 架构 / 主机名 / 是否自动 / scope / contents;
- 底部按键提示行（已安装时 V 校验、E 导出、R 恢复、D 删除；未安装时 V 校验、E 导出、R 重新部署）;
- 校验行为:
  - 进入详情即**自动**在后台执行完整校验(读文件 + `verify_lkb` + 解包),
    结果写底栏,不阻塞查看;V 键保留,可随时手动重校验;
  - 校验失败(备份损坏)时,R 键打开损坏提示弹框,不进入恢复确认层。

## 导出备份

- 在列表选中有有效元数据的备份，或进入详情页，按 `E` 打开导出框。弹框显示完整备份 ID 和目标文件路径。
- 输入或粘贴单行路径，退格删除末尾字符，`Ctrl+U` 清空输入。长路径优先显示文件名和光标。
- `Enter` 开始[下载副本](../../commands/backup.md#backup-export)。下载期间显示状态，重复按键不会重复提交。`Esc` 关闭输入框或取消当前下载。
- 成功后回到原列表或详情页，底栏显示备份 ID 和保存路径。失败时弹框显示错误并保留输入，修改路径后可以重试。

## 损坏提示弹框

- 居中带边框标题 `Backup corrupt`;
- 灰字说明(完整校验未通过,无法恢复);
- Enter/Esc 关闭,不触发任何动作。

## 恢复与重新部署确认层

- 已安装时：居中带边框标题 `Confirm restore`；计划行、minimal scope 提示、`B` 切换跳过保护备份失败选项、网络确认提示与末行灰色按键提示行（与底栏提示同源）；
- 未安装时：居中带边框标题 `Confirm redeploy`（高 13 行，带左右 1 列清屏边距防止底屏宽字符干扰）；展示备份 ID、版本、目标安装根目录、后端状态、原配置导入范围、WAN/LAN 接口与 MAC 映射、WAN IPv4 与管理地址、网络确认提示及末行提示；若尚未校验则打开确认层时立即触发后台校验并显示加载提示；
- 行为:Enter 前校验必须通过且与当前安装状态一致(未校验先启动校验并提示"校验中",
  校验失败弹损坏框，资格不满足则关闭确认层并显示原因),通过才提交带 `--console-confirmed` 的 `Restore` 请求;

## 创建对话框(备注输入)

- 居中带边框标题 `Create backup`;minimal scope 说明行(含备注可留空);
- 备注行:标签加粗、输入值下划线样式 + 光标 `_`,最多 256 字符;
- 末行灰色按键提示行(与底栏提示同源);

## 创建进度弹窗

- 居中带边框标题;阶段文案(导出配置 / 归档 N/M / 落盘校验)+ 青色 Gauge，底部状态栏显示创建进行中提示。

## 删除确认层

- 同恢复确认层布局(标题 `Confirm delete`,展示备份 ID 与版本、
  "将永久删除"提示)。按 Esc 取消，按 Enter 向 daemon 提交删除任务。
  等待期间显示删除提示并阻止重复提交，任务成功后自动刷新列表。

## 证据

- 列表与详情:`console/backup/render.rs`;
- 校验与按键:`console/backup/keys.rs`、`console/backup/mod.rs`;
- 测试:`console/tests/backup.rs`(`opening_details_starts_automatic_verify`、
  `restore_enter_verifies_before_submitting`、
  `restore_enter_rejects_when_verify_failed_and_dialog_closes` 等)。
