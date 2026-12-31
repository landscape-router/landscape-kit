# lkit-cli Landscape 管理规格

`lkit` 裸命令提供 Ratatui 管理控制台，同时将首次安装、版本更新与切换、修复、状态协调和
服务管理器迁移暴露为独立子命令。控制台和命令层只负责输入与输出，具体行为由共享领域模块
和 workflow 实现。Landscape 依赖 Linux 内核独有的 eBPF 能力，因此 `lkit` 仅支持 Linux，
不支持其他操作系统。

## 交互控制台

- [Ratatui 管理控制台](interaction/console.md)：侧栏、安装表单、命令模式边界和终端恢复。
- [控制台样式验收标准](interaction/ui/README.md)：布局骨架、样式令牌、各页面样式标准。
- [命令行本地化](interaction/i18n.md)：`en`/`zh` 选择、优先级和稳定机器契约。

## 命令

- [`auth reset-password`](commands/auth.md)：通过本机 Landscape 重置用户密码。
- [`install`](commands/install.md)：首次安装（单实例；landscape 根经 `--install-dir` 指定）。
- [`migrate`](commands/migrate.md)：把手工部署（非 lkit 安装格式）迁移为受管安装。
- [`update`](commands/update.md)：交互式更新到最新或指定 stable 版本。
- [`switch`](commands/switch.md)：切换到指定 stable 版本。
- [`custom` / `package`](commands/custom.md)：打包、查看、离线抓取和受控部署 `.lkp` / `tar` 程序包。
- [`frontend`](commands/frontend.md)：管理自定义前端源并一步应用 GitHub Release、HTTP 仓库或本地前端产物。
- [`backup`](commands/backup.md)：创建、查看和验证 `.lkb` minimal 备份。
- [`restore`](commands/restore.md)：从 `.lkb` 恢复已有安装或执行空机首次克隆部署。
- [`uninstall`](commands/uninstall.md)：卸载已安装的 Landscape 并清理其安装根（lkit 地盘保留）。
- [`self`](commands/self.md)：管理 lkit 自身——`self install` / `self upgrade` / `self remove`。
- [`reinit`](commands/reinit.md)：备份并重建已安装配置,按新网络计划与凭据重新初始化。
- [`service`](commands/service.md) 用于查询和重启受管的 Landscape 服务。
- [`repair`](commands/repair.md) 用于修复静态页面、后端二进制或服务注册。
- [`reconcile`](commands/reconcile.md)：协调初始化完成状态、service unit 或仓库来源变化。
- [`set-mirror`](commands/mirror.md)：切换主机软件包源到国内镜像或官方源。
- [`software`](commands/software.md)：安装常用软件（Docker 等），可选择官方仓库或国内镜像。
- [`operation` 与 `status`](commands/operation.md)：断线后找回任务、查询进度和继续处理。全局 `status` 需要 Linux 系统。
- [`network`](commands/network.md)：确认或回滚待定的网络接管。
- [`check`](check.md)：主机环境检查。

## lkit daemon

- [本机管理协议（Unix 域 socket）](service/socks/README.md)说明连接权限、请求与响应格式、管理方法和备份下载规则。
- [操作管理](service/daemon.md)说明任务队列、执行流程、进度与恢复。
- [网络接管恢复](network/daemon-recovery.md)说明网络确认和回滚。

## 设计

- [lkit 自发布与安装入口](release/lkit.md)
- [安装布局与状态](deployment/layout-and-state.md)
- [lkit 与 Landscape 职责边界](deployment/landscape-boundary.md)
- [后端合法性与官方对照](deployment/backend-legality.md)
- [程序验证与离线包格式（`.lkp` / `tar`）](deployment/package-format.md)
- [配置文件（`config.toml`）](deployment/config.md)
- [事务与中断恢复](deployment/transactions-and-recovery.md)
- [初始化与凭据](interaction/initialization-and-credentials.md)
- [服务、进程与健康检查](service/runtime-and-health.md)
- [并发任务与线程命名](deployment/concurrency.md)
- [网络接管](network/takeover.md)
- [宿主网络适配（hostnet）](network/hostnet.md)
- [网络重配置(reinit)](network/reinit.md)
- [网络出口与代理语义](network/proxy.md)：出站请求的代理遵循与回环直连规则。
- [`.lkb` 备份与回滚](backup/lkb-and-rollback.md)
- [发布仓库协议](repository.md)
- [前端开发规范](frontend/developer.md)：自定义前端的打包、发布与集成协议。
- [Landscape Terrain（flare）防失联通道](flare/README.md)
- [生命周期流程](workflows/lifecycle.md)
- [验收标准](acceptance.md)
- [测试体系](testing/README.md)
