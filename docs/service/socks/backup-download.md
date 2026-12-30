# 将本机备份转发给浏览器

Landscape 后端通过[备份下载](README.md#备份下载)获取文件，向浏览器流式转发。

## 开始下载

1. 校验管理员权限，通过 [`GET /v1/info` 查询下载能力](README.md#能力发现)。用户选定元数据可用的备份后，调用 `GET /v1/backups/{id}/download`。
2. 为下载建立独立连接，用同一个缓冲读取器读取响应头和正文。转发时先发送预读的正文，再继续读取，避免丢失文件开头。
3. 成功后才向浏览器发送以下 HTTP 响应头。收到 `backup_unavailable` 时刷新列表，收到 `busy` 时提示稍后重试。

| HTTP 响应头 | 取值 |
| --- | --- |
| `Content-Type` | `application/octet-stream` |
| `Content-Disposition` | `attachment; filename="<backup_id>.lkb"`，文件名取自 daemon 响应 |
| `Content-Length` | daemon 返回的原始文件字节数 |
| `Cache-Control` | `no-store` |

备份可能含管理员凭据。禁止记录正文、生成公开下载链接或将文件放入静态资源目录。

## 转发与中断

- 分块转发原始字节，按[传输限制](README.md#并发与超时)分别处理响应头等待和正文空闲超时。不要将管理请求的短超时用作整次下载的时限。
- 浏览器取消下载时立即关闭上游 socket，释放下载名额。
- 上游关闭时若转发量少于 `Content-Length`，中断 HTTP 响应流，避免浏览器将残缺文件视为下载成功。不要追加错误文本。重试时从头下载。

## 保存与校验

需要保存到磁盘时，写入私有临时文件，核对长度并完成写入后再提供给用户。写入失败或传输中断时清理临时文件。

收齐字节只能证明长度正确。需要验证归档内容时，在受信任的主机上将文件保存为 root 所有、权限 `0600`，
执行 [`lkit backup verify --file <PATH>`](../../commands/backup.md)。恢复预检还会核对主机架构和目标版本。
