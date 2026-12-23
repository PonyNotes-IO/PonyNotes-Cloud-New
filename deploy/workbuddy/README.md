# 小马笔记 WorkBuddy 连接器

Cloud 的 `POST /api/mcp` 提供 Streamable HTTP，支持列出工作区、搜索笔记、读取正文。搜索沿用 Cloud 的索引和 Embedding 配置。

## 部署与自测

1. 将 `APPFLOWY_BASE_URL` 设为 Cloud 公网 HTTPS 源，例如 `https://api.xiaomabiji.com`。部署此版本的 Cloud 并运行数据库迁移。公网入口应转发 `/api/mcp`、`/api/mcp/oauth/*`、`/.well-known/oauth-protected-resource` 及其 `/api/mcp` 后缀、`/.well-known/oauth-authorization-server`、同源 `/gotrue/token`、`/gotrue/otp` 和 `/gotrue/verify`。
2. 在 WorkBuddy 的 `ponynotes` 连接器草稿上传 `ponynotes-workbuddy-1.1.0.zip`。平台从 MCP URL 发现授权服务、生成回调并动态注册。授权服务允许 `WorkBuddy Connector` 和 `CodeBuddy` 注册，校验平台回调域名并把完整 URI 与客户端、授权码绑定。私有部署请同步修改两个 JSON 文件中的公网地址后重新打包。
3. 在开放平台点击「连接自测」，用小马笔记账号登录并同意只读权限。平台通过 PKCE S256 换票并托管令牌。授权码有效 5 分钟，访问令牌有效 1 小时，刷新令牌有效 30 天且每次刷新轮换。用户可在同域 `/api/mcp/oauth/connections` 登录撤销。
4. 自测通过后，检查工具并提交审核。重新打包时，将 `ponynotes/` 内的文件放在压缩包根目录。
