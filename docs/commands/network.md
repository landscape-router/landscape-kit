# `lkit network`

网络子命令处理首次接管、reinit 和 restore 的网络确认事务：

```text
lkit network status
lkit network confirm [--transaction <ID>]
lkit network rollback [--transaction <ID>]
```

- `status` 查询待确认事务时显示事务 ID、阶段与确认截止时间。查询需要取得安装锁，
  锁被占用时会失败。首次接管和 `reinit` 显示计划中的管理入口。
  空机克隆和已有安装恢复提示使用备份中的管理地址。
- `confirm` 在用户验证应用后的网络可达后执行。首次接管和 `reinit` 按
  [本次网络计划](../network/takeover.md#确认与回滚)复检接口 MAC、地址及适用的网桥成员，
  并检查 Landscape PID 和健康状态。空机克隆复核物理接口名称和 MAC、Landscape PID 和健康状态，
  管理地址和实际连通性由用户验证。已有安装恢复复核待提交安装身份、活动
  二进制、服务后端、PID 和健康。期限及主机启动标识复核通过后，进入 `finalizing`
  并提交状态。restore 的 `--yes` 和本机健康检查均不能代替这一步。
- `rollback` 恢复未确认变更之前的配置与服务状态；首次接管和空机克隆清理未提交的安装数据。
  `reinit` 恢复原 Landscape 数据和状态，已有安装恢复回滚到原 release、data、state、服务及
  DNS 文件。首次安装接管新建的 `br_lan` 时，同次开机回滚会移除接管配置的管理 IPv4 地址，让内核撤销对应的直连路由。
  空机克隆仅在同次开机且新建网桥的接口索引、成员及唯一 IPv4 地址与启动后记录一致时移除该地址。
  失败保留 `rolling_back`，由 daemon 重试。排除故障后也可以执行 `lkit network rollback` 继续回滚。
- `--transaction` 接受 `network status` 显示的事务 ID，格式为带连字符的小写 UUID。
  格式错误时 CLI 在解析参数时以 `2` 退出，不向 daemon 提交请求。
  提交新决定时，目标必须与当前事务匹配，否则提示事务已变更或不再等待确认并返回 `2`。
  确认要求 `awaiting_network_confirmation`，回滚还允许 `rolling_back`。省略 ID 时选择命令执行时的当前事务。
  在其他窗口继续操作时建议指定 ID，避免处理刚出现的另一笔事务。
- 手工确认与回滚由 daemon 执行。CLI 输出操作 ID 后观察结果。SSH 断开或 Ctrl+C 只退出观察。
  Linux 上通过 [任务操作接口](../service/socks/events.md#任务操作)
  提交事务 ID。指定 ID 重试同一决定时，若已有未结束或成功的决定，返回已有操作的结果。
  相反决定会提示冲突及已有操作 ID。
- 请求仅排队时可取消。领取后与自动恢复共用安装锁；网络操作优先于等待中的普通修改
  请求，不能隐式确认其他事务。事务已变更时拒绝旧请求。
- `lkit operation status <id>` 查询持久化结果。确认以事务提交为成功依据，回滚以
  `rolled_back` 为成功依据。确认未获接受时失败或中断，不自动重放用户确认；已进入
  `finalizing` 或 `rolling_back` 时由 daemon 继续恢复并更新结果。
- daemon 在确认期限到达或检测到主机重启时自动回滚；daemon 自身重启继续原期限。
  已接受确认的事务继续提交，不自动撤销确认。

服务定义使用内部 `network startup-check` 检查启动条件。待确认事务过期或跨主机
启动时，目标配置被阻止再次启动；回滚只在原配置恢复完成并取得当前启动的放行凭据后
启动原服务。该检查不替用户确认网络可用。

完整契约见 [daemon 网络确认与恢复](../network/daemon-recovery.md)。
