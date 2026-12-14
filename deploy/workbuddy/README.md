# 小马笔记 WorkBuddy 连接器

Cloud 的 `POST /api/mcp` 提供 Streamable HTTP。首版开放工作区列表、笔记搜索、文档正文读取。搜索沿用 Cloud 的索引和 Embedding 配置。

## 部署与注册

1. 部署带此迁移的 Cloud。对外域名应通过 HTTPS 提供 `/api/mcp`、`/api/mcp/oauth/*`、同源 `/gotrue/token`、`/gotrue/otp` 和 `/gotrue/verify`。生产包使用 `https://api.xiaomabiji.com`。私有部署请同步调整两个 JSON 文件里的域名与 Cloud 的 `APPFLOWY_BASE_URL`。
2. 在 WorkBuddy 创建 source 为 `ponynotes` 的预注册 OAuth 连接器。平台根据 source 生成回调地址并随授权请求发送。Cloud 校验平台允许的 HTTPS 域名并将完整 URI 与授权码绑定，换票时必须完全一致。
3. 在 Cloud 和 WorkBuddy 服务端登记同一 `PONYNOTES_MCP_CLIENT_ID`、`PONYNOTES_MCP_CLIENT_SECRET`。包模板的 ID 为 `ponynotes-workbuddy`，密钥占位需在 WorkBuddy 的服务端授权配置中替换。用独立随机密钥，与小马笔记调用 WorkBuddy Open API 的凭据分开保存。变更环境变量后重启 Cloud。
4. 校验 `notes.read`、PKCE S256、表单换票、refresh rotation；WorkBuddy 消费新的 refresh_token。授权码有效 5 分钟，访问令牌 1 小时，刷新有效期为 30 天。用户可在同域 `/api/mcp/oauth/connections` 登录撤销。
5. 用真实 WorkBuddy 安装测试和两个权限不同的账号验证搜索、读页、撤权。提交 `ponynotes/` 中的元信息、MCP 配置、图标和技能。通过审核后在开放平台点击发布。
