# 账号管理

## AUTH-01

**按当前 Landscape 的命令能力重置本机密码**

- 测试层：Rust 单元、隔离 root Fixture E2E（CLI、PTY）
- 状态：`部分覆盖`
- 证据：[命令与单元测试](../../../../lkit-cli/src/commands/auth.rs)、[`auth_reset_password_rejects_invalid_input_and_retries`](../../../../lkit-cli/tests/install_fixture_e2e/console_screen.rs)、[Landscape 测试替身](../../../../lkit-cli/src/bin/lkit-landscape-fixture.rs)、[重置密码](../../../commands/auth.md)
- 说明：单元测试检查拒绝明文密码参数。隔离环境中的 `lkit` 使用受管安装的测试替身。
  模拟旧版本的帮助只列出 `--stdin-file` 时，CLI 提示缺少 `--stdin` 支持，在询问密码前退出（`2`）。
  用户名含前导空格（`1`）、非交互模式缺少密码文件（`2`）、文件权限为 `0640`（`1`）或终端两次输入不一致（`1`）时，CLI 拒绝提交。
  将权限改为 `0600` 后指定用户重试，或省略用户名重新执行并在终端两次输入相同内容，均返回 `0`。
  测试检查终端隐藏输入和命令输出，替身核对受管 `data` 目录、用户名选项及标准输入中的单行测试值，只记录调用类型。
- 缺口：替身不读写账号。正式版能力检测和支持重置的真实开发版登录验证见 [JNY-50](compat-50.md)。
