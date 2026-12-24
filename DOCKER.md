# Pawchive Downloader — Headless CLI, WebUI & Docker

本 Fork 在完整保留上游桌面端与全部 Rust 核心引擎（SQLite 队列断点续传、SHA-256 校验、429 全站礼貌冷却、预览图临时中继链接 `relay`、Mega/Drive/Dropbox 等外链抓取、ZIP64 打包、Watchlist 自动追更）的基础上，将 Tauri 设为可选特性 `gui`，新增了零 GUI 依赖的无头二进制 **`pawchive-cli`**（内置零外部依赖单页 **WebUI**）与超轻量多阶段 **`Dockerfile`**（仅 ~45 MB）。

## 1. WebUI 快速启动（NAS / VPS / Docker 推荐）

WebUI 模式下，单进程会同时运行 **Axum HTTP 控制面板**、**SQLite 断点续传下载引擎** 与 **Watchlist 定时追更调度器**，打开浏览器即可管理队列、历史记录、追更列表、代理与全部设置，所有修改持久化保存在 `/data/library.db`。

### 方式 A：使用 Docker Compose（推荐用 `.env` 管理口令）

```bash
cp .env.example .env
# 按需编辑 .env 设置 PAWCHIVE_WEB_TOKEN（口令）与 PAWCHIVE_HOST_PORT（宿主机端口）
docker compose up -d
```

启动后浏览器访问 `http://<你的IP>:8080` 即可：
- 默认数据卷：`./docker-data` → `/data`（SQLite 库、设置、日志）
- 默认下载卷：`./docker-downloads` → `/downloads`（下载的作品文件）
- `.env` 已加入 `.gitignore` 与 `.dockerignore`，不会误提交或打进镜像；留空 `PAWCHIVE_WEB_TOKEN` 则不启用鉴权。

### 方式 B：直接 `docker run` 拉取预构建镜像（linux/amd64）

```bash
cp .env.example .env
# 在 .env 中填入 PAWCHIVE_WEB_TOKEN=你的访问口令
docker run -d --name pawchive-webui \
  --restart unless-stopped \
  -p 8080:8080 \
  --env-file .env \
  -v $(pwd)/docker-data:/data \
  -v $(pwd)/docker-downloads:/downloads \
  ghcr.io/exynos967/pawchivedownloader:latest
```

### 方式 C：本地直接运行二进制（Windows / Linux x86_64）

```bash
pawchive-cli --data-dir ./data --download-dir ./downloads web --host 127.0.0.1 --port 8080
```

## 2. 纯命令行（CLI）模式

容器的 `ENTRYPOINT` 为 `pawchive-cli`，除默认 `web` 外仍可直接执行任意 CLI 子命令：

### 一次性下载整个创作者或单篇作品

```bash
docker run --rm -it \
  -v $(pwd)/docker-data:/data \
  -v $(pwd)/docker-downloads:/downloads \
  -e PAWCHIVE_PROXY=http://127.0.0.1:10808 \
  ghcr.io/exynos967/pawchivedownloader:latest \
  download https://pawchive.pw/fanbox/user/6738645
```

常用下载参数：
- `--mode individual|zip|thumbnails`：按文件目录、每帖 ZIP64 或仅缩略图下载
- `--preview-only relay|thumbnail|skip`：遇到 Pawchive 仅预览作品时的处理方式（默认 `relay`，自动抓页面临时中继链拉取原图）
- `--outside-links true`：顺带下载正文里分享的 Mega / Google Drive / Dropbox / GoFile / Pixeldrain / MediaFire 外链
- `--extract keep|delete`：自动使用正文密码解压下载到的 ZIP
- `--ext png,jpg` / `--skip-ext psd,zip` / `--max-posts 20` / `--since 2025-01-01`
- `--file /data/urls.txt`：批量从文本读取多个创作者或帖子链接

### 断点续传与失败重试

支持随时 `Ctrl+C` 或 `docker stop` 优雅保存 SQLite 队列与 `.part` 分片，恢复只需执行：

```bash
docker run --rm -it \
  -v $(pwd)/docker-data:/data \
  -v $(pwd)/docker-downloads:/downloads \
  ghcr.io/exynos967/pawchivedownloader:latest resume --retry-failed
```

### 纯后台追更守护进程（无 WebUI）

```bash
docker compose run --rm pawchive watch add https://pawchive.pw/fanbox/user/6738645
docker compose run --rm pawchive watch list
docker compose run --rm pawchive status
docker compose run --rm pawchive check
```

## 3. 本机无头编译（无需安装 GTK / WebKitGTK / Node.js）

```bash
cd src-tauri
cargo build --release --no-default-features --features cli --bin pawchive-cli
```

（原版桌面端编译方式保持完全不变：`pnpm install && pnpm tauri build`。）
