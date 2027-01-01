# 宿主网络适配场景

[CI 选测](../../README.md#ci-调度与验证范围)将本页、[适配器设计](../../../network/hostnet.md)
和 `lkit-hostnet` 的变更关联到以下检查。[Rust 检查](../../../../.github/workflows/test-rust.yml)
执行库单测。[Debian 容器](../../../../.github/workflows/test-hostnet-ifupdown.yml)先用
`ifupdown_flow` 验证临时配置的编辑与回滚，再显式运行默认忽略的 `ifupdown_real`，
用真实的 `ifup` 和 `ifquery` 校验临时配置。库源码改动还会运行 CLI 检查、网络 fixture 和
[三网卡 QEMU 验收](network-takeover.md#net-17)。

## HNET-01

**递归收集 ifupdown 主文件、source 与 source-directory 文件**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[文件收集测试](../../../../crates/lkit-hostnet/src/ifupdown/collect.rs)、[hostnet 设计](../../../network/hostnet.md)
- 说明：覆盖相对路径、多路径段 glob、字符类、source-directory 文件名过滤、排序和 canonical 去重。

## HNET-02

**解析 Debian ifupdown 常用合法语法且保守拒绝不安全展开**

- 测试层：Rust 单元、Debian 容器
- 状态：`已覆盖`
- 证据：[解析器测试](../../../../crates/lkit-hostnet/src/ifupdown/parse.rs)、[真实 ifupdown 测试](../../../../crates/lkit-hostnet/tests/ifupdown_real.rs)
- 说明：覆盖非缩进选项、续行、CRLF 行尾、inherits、allow-*、mapping、rename、source-directory；不执行 shell 变量或命令替换。

## HNET-03

**选中接口改为 manual 并退出 ifupdown 自动选择**

- 测试层：Rust 单元、Rust 集成
- 状态：`已覆盖`
- 证据：[编辑测试](../../../../crates/lkit-hostnet/src/ifupdown/edit.rs)、[全流程测试](../../../../crates/lkit-hostnet/tests/ifupdown_flow.rs)
- 说明：删除选中 stanza 的 inherits 与全部选项，并从 auto、allow-*、no-auto-down、no-scripts 中删除选中接口；无关内容保持原样。

## HNET-04

**不安全文件类型和接口依赖在任何写入前阻断**

- 测试层：Rust 单元、Rust 集成
- 状态：`已覆盖`
- 证据：[收集安全测试](../../../../crates/lkit-hostnet/src/ifupdown/collect.rs)、[编辑 preflight](../../../../crates/lkit-hostnet/src/ifupdown/edit.rs)
- 说明：覆盖配置符号链接、PPP、mapping/rename 模式、inherits 反向依赖、bridge_ports、bond-slaves 和相对入口路径。

## HNET-05

**备份与恢复逐字保留内容及 mode、uid、gid**

- 测试层：Rust 单元、Rust 集成
- 状态：`已覆盖`
- 证据：[备份恢复测试](../../../../crates/lkit-hostnet/src/ifupdown/backup.rs)、[全流程测试](../../../../crates/lkit-hostnet/tests/ifupdown_flow.rs)
- 说明：备份文件和 manifest 使用私有权限；恢复幂等；ACL/xattr 不在当前范围。

## HNET-06

**计划生成后的内容或元数据漂移不会被覆盖，安全文件仍会回滚**

- 测试层：Rust 单元
- 状态：`已覆盖`
- 证据：[并发修改测试](../../../../crates/lkit-hostnet/src/ifupdown/edit.rs)、[备份安全测试](../../../../crates/lkit-hostnet/src/ifupdown/backup.rs)
- 说明：外部漂移文件保持原样，同时回滚仍处于本次编辑结果的文件。

## HNET-07

**高层事务入口在应用或校验失败后自动恢复**

- 测试层：Rust 单元、Rust 集成
- 状态：`已覆盖`
- 证据：[适配器事务测试](../../../../crates/lkit-hostnet/src/adapter.rs)、[失败恢复全流程](../../../../crates/lkit-hostnet/tests/ifupdown_flow.rs)、[模拟 ifup](../../../../crates/lkit-hostnet/tests/support/ifup)
- 说明：单测和流程测试共用固定的模拟程序，各用例在临时目录中通过链接名指定退出码。模拟程序核对 dry-run 参数和本用例的配置路径。校验失败时检查具体退出码和原始文件内容，恢复也失败时保留两次错误，外部漂移文件保持原样。

## HNET-08

**真实 Debian ifupdown 接受改写后的临时配置**

- 测试层：Debian 容器 CI
- 状态：`已覆盖`
- 证据：[真实 ifupdown 测试](../../../../crates/lkit-hostnet/tests/ifupdown_real.rs)、[容器 workflow](../../../../.github/workflows/test-hostnet-ifupdown.yml)
- 说明：容器不挂载宿主 `/etc`，ifup 始终通过 `--interfaces=<临时文件>` 读取 fixture。
