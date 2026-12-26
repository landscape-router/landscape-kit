# 程序验证与离线包格式（`.lkp` / `tar`）

本文定义公开可分发的 Landscape 程序验证包与离线安装包格式。该类包**只包含程序资产与元数据，不包含任何机器配置、数据库或管理员凭据**，与私密机器快照 [`.lkb`](../backup/lkb-and-rollback.md) 严格分离。

`lkit` 同时接受两种输入封装，并由同一套严格载荷校验与部署管线消费：

1. **`.lkp`（`LKP1` 紧凑二进制容器）**：`lkit package create` 默认输出格式，带 32 字节固定头与文件魔数防呆，支持不启解压器读取元数据，并为未来离线签名预留扩展位；
2. **标准 `tar` / `tar.gz` / `tar.zst`**：供 CI 与开发者用系统标准 `tar` 零依赖直接打包，要求**第一个条目必须是 `manifest.json`**。

## 格式嗅探与路由规则

读取本地程序包时严格按文件头前 4 字节 magic 确定格式，**禁止依据文件扩展名绕过识别，禁止 `LKP1` 解析失败后回退尝试 `tar`**：

| 文件头魔数 | 判定 | 处理方式 |
| --- | --- | --- |
| `b"LKB1"` | `.lkb` 私密机器备份 | 立即拒绝并提示改用 `lkit restore` |
| `b"LKP1"` | LKP v1 自定义容器 | 按 `LKP1` 固定头解析 `manifest.json` 与压缩 payload |
| `0x28 0xB5 0x2F 0xFD` | zstd 压缩普通 tar | 单 zstd frame 流式解压，读取首条目 `manifest.json` |
| `0x1F 0x8B`（前 2 字节） | gzip 压缩普通 tar | 单 gzip member 流式解压，读取首条目 `manifest.json` |
| 其余 | 未压缩普通 tar | 校验标准 tar 头，读取首条目 `manifest.json` |

## 封装一：`LKP1` 紧凑二进制容器

`.lkp` 面向公开网络分发与 CI 产物存储，不采用 `.lkb` 的 1 MiB 零填充，而是紧跟头部存放元数据与压缩载荷：

```text
偏移 0:                     32 字节固定二进制 Header（Little-Endian）
偏移 32:                    manifest_len 字节 UTF-8 manifest.json
偏移 32 + manifest_len:     压缩后的严格 tar 载荷，直到 EOF（flags 启用扩展尾块时除外）
```

Header 布局：

| 偏移 | 长度 | 字段 | 规则 |
| ---: | ---: | --- | --- |
| `0` | 4 | `magic` | 固定 ASCII `LKP1` |
| `4` | 2 | `container_version` | `u16 LE`，v1 固定为 `1`；未知版本拒绝 |
| `6` | 1 | `compression` | `0 = none`，`1 = zstd`，`2 = gzip`；未知值拒绝 |
| `7` | 1 | `flags` | 标志位，v1 固定为 `0`；未知非零位拒绝 |
| `8` | 4 | `manifest_len` | `u32 LE`，范围 `1..=65536`（64 KiB 上限） |
| `12` | 4 | `reserved1` | 必须全零 |
| `16` | 16 | `reserved2` | 必须全零 |

`LKP1` 载荷 tar 只允许以下精确物理条目（不得再包含 `manifest.json`）：

```text
landscape-webserver    # 必选，普通文件，非空
static.zip             # 可选，普通文件，符合前端 zip 安全规范
```

## 封装二：标准 `tar` / `tar.gz` / `tar.zst`

标准 tar 封装要求：

1. **第一个物理条目必须是普通文件 `manifest.json`**（大小 `1..=65536` 字节），流式读取首条目即可在毫秒内获取包信息；
2. 后续条目只允许以下精确物理条目：

```text
manifest.json          # 必选，必须为第一个条目
landscape-webserver    # 必选，普通文件，非空
static.zip             # 可选，普通文件，符合前端 zip 安全规范
```

## `manifest.json` Schema v1

两种封装共享完全一致的 `manifest.json` 格式：

```json
{
  "schema_version": 1,
  "version": "0.20.0-dev.42",
  "build_id": "ci-1234",
  "commit": "abc1234",
  "arch": "x86_64",
  "assets": {
    "webserver": {
      "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      "size": 18452312
    },
    "static": {
      "sha256": "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      "size": 2134901
    }
  },
  "note": "verify nftables nat rule reload"
}
```

字段规则：

| 字段 | 类型 | 规则 |
| --- | --- | --- |
| `schema_version` | integer | 必填，固定为 `1` |
| `version` | string | 必填，符合 `DeployVersion`（规范 SemVer，允许 prerelease，禁止 build metadata，长度 ≤ 64 字节）；**必须与 `landscape-webserver` 实际运行与配置导出 API 使用的版本一致** |
| `build_id` | string | 可选，单行构建编号或标签（无控制字符，≤ 64 字节），用于区分同版本的不同构建 |
| `commit` | string | 可选，源码提交摘要（无控制字符，≤ 64 字节），不进入 SemVer prerelease 排序 |
| `arch` | string | 必填，`x86_64`、`aarch64`、`riscv64` 或 `loongarch64`（与仓库架构枚举一致） |
| `assets.webserver` | object | 必填，含 `sha256`（64 位小写 hex）与 `size`（`1..=u64::MAX`） |
| `assets.static` | object | 可选；声明了则包内必须存在 `static.zip` 且大小与 SHA-256 精确匹配；未声明则包内不得出现 `static.zip` |
| `note` | string | 可选，单行说明（无控制字符，≤ 256 字节） |

解析时严格拒绝重复 JSON 字段、未知关键类型错误与超限字符串；未知可选字段允许忽略。

## 严格解析与资源安全契约

所有程序包输入必须满足以下硬约束，任一违规在修改任何运行现场前拒绝：

| 层次 | 硬约束 |
| --- | --- |
| 输入文件 | 必须为普通文件（拒绝符号链接、FIFO、设备文件），受最大压缩体积上限约束（默认 `512 MiB`） |
| 压缩流（gzip） | 仅允许**单个 gzip member**，必须完整消费并验证尾部 CRC32/ISIZE，**拒绝多 member 拼接与任何尾随非零数据** |
| 压缩流（zstd） | 仅允许**单个 zstd frame**，限制解压窗口与最大输出字节数，**拒绝多 frame 拼接与尾随数据** |
| tar 结构 | 仅接受上述精确普通文件条目（原始字节名匹配，拒绝 `./` 歧义与路径穿越），**拒绝 GNU 长文件名、PAX 扩展头、稀疏文件、目录、软硬链接、设备文件、重复条目与未知多余条目**；仅允许标准 tar 尾部全零对齐填充，拒绝截断结束块与非零尾随数据 |
| 解压配额 | 单 `landscape-webserver` 解压上限 `1 GiB`，内层 `static.zip` 独立受压缩大小、文件总数、目录深度与解压膨胀上限（`min(20x, 1 GiB)`）约束，并执行原始中央目录重复条目检测（见[前端开发规范](../frontend/developer.md#包格式)） |
| ELF 校验 | 校验 `landscape-webserver` 为完整 ELF64 可执行文件或 PIE，验证字节序、`e_machine` 与 `manifest.arch` 一致、程序头表边界合法；`package create` / `inspect` 允许跨架构，**部署时必须匹配当前主机架构** |
| 零执行原则 | `package inspect` 与预校验阶段**绝不执行包内二进制** |

ELF 校验用于尽早阻断错架构或损坏文件，不能替代运行期对动态库、内核、eBPF 能力及导出 API 版本契约的验证。

## 签名扩展预留

`LKP1` 头部的 `flags` 字段为离线官方签名预留扩展位（例如 `flags & 0x01` 表示文件尾部附加固定长度的 Ed25519 签名尾块，携带 `key_id` 与覆盖 `Header + manifest.json` 的 64 字节签名）：

- 密钥按发布仓库权限隔离：`landscape` 仓库受保护的 Release 环境持有官方发布私钥，`lkit` 源码内置支持多 `key_id` 轮换的官方公钥列表；
- 未来引入签名后，携带有效官方签名的 `.lkp` 可在**完全断网的机器上直接离线认定为 `official`**；无签名 `.lkp` 仍完全向后兼容，按默认按需探测或 `unverified` 流程处理。
