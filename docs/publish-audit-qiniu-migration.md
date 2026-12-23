# 正式服迁移清单：共享发布审核与七牛云对象存储

**上线前必查：测试服通过的是 MinIO + 阿里云审核，不是七牛云。** 仅切换底层存储且本站域名不变时，按现有设计无需改客户端、Java 审核逻辑或批量替换笔记链接。启用七牛不会迁移旧文件，不能直接关停 MinIO。

## 1. 确认迁移范围

- [ ] **首次上线新版发布审核**：备份 PostgreSQL、当前镜像、Java 包、管理端静态文件、反代和环境配置。按项目迁移流程确认依次应用 `20261222000000_publish_audit.sql`、`20261222000001_publish_jobs.sql`、`20261222001000_publish_assets.sql`，然后配套更新 Cloud、Java、管理端和反代。Cloud 镜像需包含 `ffprobe`。新版客户端才能使用异步轮询。已应用的迁移不要重复执行。
- [ ] **仅切换存储**：如果上述版本已经上线，不需要为七牛另改表或重发客户端。保留现有 `APPFLOWY_S3_*` 和历史存储，检查正式服实际使用的 Compose 文件及容器环境。不要照搬测试服 IP、桶或凭据。
- [ ] **同时更换本站域名**：同步核对 Cloud 的 `APPFLOWY_BASE_URL`、Java 的 `FRONTEND_DOMAIN`、HTTPS 证书及反代。两者应指向本站的公网入口，不是七牛 CDN。旧笔记可能含旧域名的绝对 `/api/file_storage/` 地址；Cloud 取件会校验来源，仅做 301 跳转不能解决重新发布。切换前验证旧链接、旧笔记重新发布及必要的域名迁移。

## 2. 七牛配置与切换

- [ ] 在正式服 Cloud 的配置来源中设置 `QINIU_ENABLED=true`，按实际空间填写 `QINIU_BUCKET`、`QINIU_REGION`、`QINIU_S3_ENDPOINT`。通过正式服密钥管理注入 `QINIU_ACCESS_KEY`、`QINIU_SECRET_KEY`，不要写入仓库、命令历史或部署日志。工作区根目录发版用的 `.env` 不是 Cloud 配置。
- [ ] 核对 `QINIU_DOMAIN`、`QINIU_BUCKET_PRIVATE`、`QINIU_USE_HTTPS`、`QINIU_URL_EXPIRE_SECONDS` 和桶实际权限。建议使用私有桶及 HTTPS；仅设置环境变量不会改变桶的访问策略。文档文件读取使用七牛 S3 兼容端点，**只改 CDN 域名不能切换存储**。
- [ ] 确保阿里云能访问本站 `/api/publish-assets/audit/`，公开页能访问 `/api/publish-assets/public/`。两条路径转发至 Cloud，保留 Range 请求，禁用缓存、代理缓冲和访问日志。审核链接有效期 2 小时，与七牛 URL 有效期独立。不要将 Java `/internal/publish-audit` 暴露到公网。
- [ ] Cloud 配置内网 `PONYNOTES_PUBLISH_AUDIT_URL`，Cloud 与 Java 使用同一独立 `PONYNOTES_PUBLISH_AUDIT_TOKEN`。Java 配置阿里云审核凭据，开通图像、语音、视频和文档审核，视频策略开启画面和语音检测。
- [ ] 等待在途审核结束，再按正式服实际 Compose 参数校验配置并重建 Cloud 容器。仅 `restart` 不会加载变更的环境变量。确认健康检查通过，且新上传的测试对象确实写入目标七牛桶，不只看开关或启动日志。

### 发布外链审核

先更新 Java 审核服务，再更新 Cloud。笔记正文（含粘贴的网址）、外链网页文字、截图和截图 OCR 仅命中普通广告或广告合规标签时允许发布；高风险、人工复审、未知标签、混合违规和审核失败仍拦截。上传附件沿用原策略。可信域名仅免审目标网页，不免审笔记内容。

浏览器由本站运行。为 Cloud 和 `publish-browser` 配置相同的独立随机密钥 `PONYNOTES_PUBLISH_BROWSER_TOKEN`（可用 `openssl rand -hex 32` 生成），不要复用 Java 审核密钥。使用部署目录的 Compose 环境配置，不要修改发版用的根目录 `.env`。在 Cloud 仓库执行 `docker compose --profile publish-audit up -d --build --wait publish-browser appflowy_cloud`，开发环境加 `-f docker-compose-dev.yml`。测试服在 `/opt/ponynotes/.env` 配置该变量后使用 `deploy-test.py` 更新，首次启用不要只更新 Cloud 镜像。

仅 Cloud 经内网调用 `http://publish-browser:8080/render`，不映射宿主端口、不接入公网反代。Linux 主机须支持 Docker 内嵌 DNS、网络命名空间防火墙和 Chromium 用户命名空间沙箱；随附的 [Playwright seccomp 配置](https://github.com/microsoft/playwright/blob/v1.56.1/utils/docker/seccomp_profile.json) 用于启动沙箱。启动失败请查容器日志，不要禁用沙箱。每实例同时处理一个页面，繁忙或失联时本次发布失败。定期重建镜像更新 Chromium。网页可见文字、分屏截图仍交由现有阿里云审核。截图取件复用本站 `/api/publish-assets/audit/`，Redis 临时保存，取审完成删除，异常时 120 秒过期。

在后台 MySQL 执行 `PonyNotes-Web-Desktop/sql/publishLinkDomains.sql`，在「系统 → 参数设置」搜索 `publish.links.`。`trusted` 分组仅免审完整主机名，`blocked` 分组同时拦截子域且优先。用空格或逗号分隔，清空一组填 `-`。保存后下次发布生效，不改变已发布版本。可信站点上的用户内容和后续跳转可能违规，不要加入短链或公共托管域名。免审链接仍经过离站提示，网页嵌入只显示普通链接。

每批最多 100 个不同的 HTTP(S) 公网域名链接，仅默认端口，其中最多 10 个需浏览器审核。每页最多 8 屏、96 KB 文字，分段送审。目标站点要求登录、安全验证、返回 404 或导航超时等情况只保留普通链接，离站时提示风险。管理员在「文档 → 共享链接」筛选「外链未验证」查看受限域名，必要时撤回。可信域名主动免审不计入访问失败。黑名单、明确违规、空白或超限、浏览器或审核服务故障仍阻止发布。只审发布时可见内容，不保证覆盖登录后、交互后或日后替换的内容。

## 3. 放量前验收

| 场景 | 通过条件 |
|---|---|
| 新上传并发布 | 通过客户端上传图片、有声及无声 MP4、音频、文档；确认新对象在七牛，`af_publish_asset.source->>'backend'` 为 `qiniu`，审核结果和任务记录符合预期。不要输出完整 `source`、临时链接或凭据。 |
| 混合附件 | 单篇超过 2 个附件、合计超过 8 MiB 仍可发布。ZIP、EXE 等其他文件不送内容审核，不显示审核状态，网页只提示“文件风险未知，请谨慎下载。” |
| 预览与下载 | 核对下载内容与原件一致；视频拖动正常，Range 请求返回 `206` 及正确的 `Content-Range`。在隔离测试对象上验证 ETag 和 `If-Match`：替换原件后旧链接不能返回新内容。 |
| 历史文件 | 已发布 MinIO 附件仍能下载；对只在 MinIO 存在的旧文件重新发布，确认七牛缺失对象能被识别并回退。鉴权失败、超时等错误不能视为对象不存在。 |
| 更新与撤回 | 更新失败时旧版本仍可访问；撤回后公开附件链接返回 `404`。清理测试笔记、附件和回执。 |

## 4. 回滚与旧桶退役

已发布的新版附件按存储来源、对象键及版本读取，不在公开快照中保存整份附件。**新文件已写入七牛后，直接关闭七牛会让这些引用不可用。** 出现问题先暂停新增发布，保留两边对象和访问配置，核清切换后新增文件及引用，再决定回滚。不要为回滚直接删除迁移表或覆盖数据库。

旧桶退役应单独安排：盘点仍被笔记、公开快照及可恢复版本引用的对象，迁移并核对内容、对象键及版本标识。跨存储复制后 ETag 不一定相同，需重新验证并更新引用或重新发布。确认不再依赖 MinIO 后才能下线。

## 已有验证基线

2026-12-22 测试服 `47.94.42.183`：`QINIU_ENABLED=false`。MinIO 上 7 个附件合计 9,163,803 字节，真实阿里云审核通过有声和无声 MP4、WAV、PNG、TXT；ZIP 和无害 EXE 后缀样本直接放行。已验证下载一致性、视频分段读取、失败更新保留旧版本和撤回后 404。**七牛 S3 兼容性仍需按上表实测。**

参考：[Cloud Compose 配置](../docker-compose.yml) · [测试服部署说明](../deploy/47.94.42.183/README.md) · [发布取件与版本校验](../src/biz/workspace/publish/audit/media.rs)
