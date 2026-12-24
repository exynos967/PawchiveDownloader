# Pawchive Downloader — Headless CLI & Docker

本 Fork 在完整保留上游桌面端与全部 Rust 核心引擎（SQLite 队列断点续传、SHA-256 校验、429 全站礼貌冷却、预览图临时中继链接 `relay`、Mega/Drive/Dropbox 等外链抓取、ZIP64 打包、Watchlist 自动追更）的基础上，将 Tauri 设为可选特性 `gui`，新增了零 GUI 依赖的无头二进制 **`pawchive-cli`** 与超轻量多阶段 **`Dockerfile`**（仅 ~45 MB）。

## 1. Docker 快速使用

### 方式 A：直接拉取 GitHub Actions 自动构建的镜像（amd64 / arm64）

```bash
docker pull ghcr.io/exynos967/pawchivedownloader:latest
```

### 方式 B：在仓库根目录本地构建

```bash
docker build -t pawchive-cli .
```

### 一次性下载整个创作者或单篇作品

```bash
docker run --rm -it \
  -v $(pwd)/data:/data \
  -v $(pwd)/downloads:/downloads \
  -e PAWCHIVE_PROXY=http://127.0.0.1:10808 \
  pawchive-cli download https://pawchive.pw/fanbox/user/6738645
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
  -v $(pwd)/data:/data \
  -v $(pwd)/downloads:/downloads \
  pawchive-cli resume --retry-failed
```

### 追更守护进程（NAS / VPS 推荐）

1. 添加关注的创作者到追更列表：
   ```bash
   docker compose run --rm pawchive watch add https://pawchive.pw/fanbox/user/6738645
   ```
2. 启动后台定时追更容器（按 `PAWCHIVE_WATCH_INTERVAL_MINUTES` 自动检测并下载新作）：
   ```bash
   docker compose up -d
   ```
3. 查看追更列表 / 队列统计 / 站点连通性：
   ```bash
   docker compose run --rm pawchive watch list
   docker compose run --rm pawchive status
   docker compose run --rm pawchive check
   ```

## 2. 本机无头编译（无需安装 GTK / WebKitGTK / Node.js）

```bash
cd src-tauri
cargo build --release --no-default-features --features cli --bin pawchive-cli
```

（原版桌面端编译方式保持完全不变：`pnpm install && pnpm tauri build`。）
