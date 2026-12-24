//! Headless CLI & Docker daemon entry point for Pawchive Downloader.
//! Drives the exact same Rust `Core` engine (SQLite resume queue, SHA-256
//! verification, polite rate limiter, relay links, outside hosts, ZIP64 and
//! watchlist) without any Tauri / WebView / GTK dependencies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use pawchive_downloader_lib::core::Core;
use pawchive_downloader_lib::jobs::engine::JobAction;
use pawchive_downloader_lib::jobs::model::{
    JobOverrides, JobRequest, JobStatus, JobSummary, PostRef,
};
use pawchive_downloader_lib::logs::Level;
use pawchive_downloader_lib::net::connection;
use pawchive_downloader_lib::net::http::{validate_proxy_url, ProxyMode, ProxySettings};
use pawchive_downloader_lib::pawchive::types::FileCategory;
use pawchive_downloader_lib::pawchive::urls::{parse_page_url, PageRef, Site};
use pawchive_downloader_lib::settings::{
    ContentFormat, DownloadMode, PreviewOnlyAction, Settings, MAX_CONCURRENCY,
    MIN_REQUEST_INTERVAL_MS,
};
use pawchive_downloader_lib::store::records::watch_key;
use pawchive_downloader_lib::{install_crash_reporter, open_core};

#[path = "web/mod.rs"]
mod web;

#[derive(Parser, Debug)]
#[command(
    name = "pawchive-cli",
    version,
    about = "Headless CLI and Docker daemon for Pawchive, Kemono, and Coomer"
)]
struct Cli {
    /// Directory for SQLite library, settings, and logs
    #[arg(long, env = "PAWCHIVE_DATA_DIR", default_value = "./data")]
    data_dir: PathBuf,

    /// Target download directory (overrides stored setting when provided)
    #[arg(long, short = 'o', env = "PAWCHIVE_DOWNLOAD_DIR")]
    download_dir: Option<PathBuf>,

    /// Proxy setting: "system", "none", "tor", or URL (http://, https://, socks5://, socks5h://)
    #[arg(long, env = "PAWCHIVE_PROXY")]
    proxy: Option<String>,

    /// Concurrent file transfers (1..=5)
    #[arg(long, short = 'j', env = "PAWCHIVE_CONCURRENCY")]
    concurrency: Option<u32>,

    /// Minimum interval between new requests in milliseconds (>= 1000)
    #[arg(long, env = "PAWCHIVE_INTERVAL_MS")]
    interval_ms: Option<u32>,

    /// Maximum retries per file (0..=8)
    #[arg(long, env = "PAWCHIVE_MAX_RETRIES")]
    max_retries: Option<u32>,

    /// Global speed limit in KB/s (0 = unlimited)
    #[arg(long, env = "PAWCHIVE_SPEED_LIMIT_KBPS")]
    speed_limit_kbps: Option<u32>,

    /// Log verbosity (debug, info, warn, error; preserves saved setting when omitted)
    #[arg(long, env = "PAWCHIVE_LOG_LEVEL")]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Download one or more creator or post URLs (blocks until finished)
    Download(Box<DownloadArgs>),

    /// Resume unfinished or retry failed jobs saved in the SQLite queue
    Resume {
        /// Also retry previously failed jobs
        #[arg(long)]
        retry_failed: bool,
    },

    /// Manage creator watchlist or run the background polling daemon
    Watch {
        #[command(subcommand)]
        action: WatchCommand,
    },

    /// Show current queue, library statistics, and effective configuration
    Status,

    /// Check connectivity to Pawchive, Kemono, and Coomer through the configured proxy
    Check,

    /// Start the embedded lightweight WebUI & background engine (includes Watchlist scheduler)
    Web {
        /// Bind address for the HTTP server
        #[arg(long, env = "PAWCHIVE_WEB_HOST", default_value = "0.0.0.0")]
        host: String,

        /// Port for the HTTP server
        #[arg(long, env = "PAWCHIVE_WEB_PORT", default_value_t = 8080)]
        port: u16,

        /// Optional access token (Authorization: Bearer <token> or X-Auth-Token)
        #[arg(long, env = "PAWCHIVE_WEB_TOKEN")]
        token: Option<String>,
    },
}

#[derive(Args, Debug)]
struct DownloadArgs {
    /// Creator or post URLs (pawchive.pw, kemono.cr, coomer.st)
    urls: Vec<String>,

    /// Read additional URLs from a text file (one URL per line, # comments ignored)
    #[arg(long, short = 'f')]
    file: Option<PathBuf>,

    /// Output format
    #[arg(long, value_enum)]
    mode: Option<CliMode>,

    /// How to handle preview-only files on Pawchive
    #[arg(long, value_enum)]
    preview_only: Option<CliPreviewOnly>,

    /// Fall back to saving thumbnail when original media server keeps failing
    #[arg(long)]
    thumbnail_fallback: Option<bool>,

    /// Download files from outside hosts linked in posts (Mega, Drive, Dropbox, GoFile, etc.)
    #[arg(long)]
    outside_links: Option<bool>,

    /// Unpack downloaded ZIP archives (off, keep, delete)
    #[arg(long, value_enum)]
    extract: Option<CliExtract>,

    /// Save post text content format
    #[arg(long, value_enum)]
    content: Option<CliContent>,

    /// Save post metadata JSON
    #[arg(long)]
    metadata: Option<bool>,

    /// Save post comments
    #[arg(long)]
    comments: Option<bool>,

    /// Save creator announcements
    #[arg(long)]
    announcements: Option<bool>,

    /// Restrict to specific file categories (comma-separated: image,video,audio,archive,document,text,other)
    #[arg(long, value_delimiter = ',')]
    categories: Option<Vec<CliCategory>>,

    /// Only download files with these extensions (comma-separated, e.g. png,jpg)
    #[arg(long, value_delimiter = ',')]
    ext: Vec<String>,

    /// Skip files with these extensions (comma-separated, e.g. psd,zip)
    #[arg(long, value_delimiter = ',')]
    skip_ext: Vec<String>,

    /// Only include posts matching at least one keyword or /regex/
    #[arg(long)]
    keyword: Vec<String>,

    /// Skip posts matching any keyword or /regex/
    #[arg(long)]
    skip_word: Vec<String>,

    /// Maximum number of newest posts to scan per creator (0 = unlimited)
    #[arg(long)]
    max_posts: Option<u32>,

    /// Only posts published on/after this ISO date (e.g. 2025-01-01)
    #[arg(long)]
    since: Option<String>,

    /// Only posts published on/before this ISO date (e.g. 2026-12-31)
    #[arg(long)]
    until: Option<String>,

    /// Force re-download even if files were previously downloaded
    #[arg(long)]
    redownload: bool,

    /// Disable SHA-256 content hash verification
    #[arg(long)]
    no_verify_hash: bool,
}

#[derive(Subcommand, Debug)]
enum WatchCommand {
    /// Add one or more creator URLs to the watchlist
    Add {
        /// Creator URLs (e.g. https://pawchive.pw/fanbox/user/6738645)
        urls: Vec<String>,
        /// Automatically queue new posts for download (default: true)
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        auto_download: bool,
    },

    /// List all watched creators
    List,

    /// Remove a creator from the watchlist by URL or key (e.g. fanbox:6738645)
    Remove { target: String },

    /// Run a single watchlist check immediately (and finish queued downloads)
    Check {
        /// Queue found new posts even for entries with auto_download disabled
        #[arg(long)]
        download: bool,
    },

    /// Run continuously as a headless daemon checking the watchlist on a schedule
    Daemon {
        /// Check interval in minutes (supported values or positive integer, default 60)
        #[arg(long, env = "PAWCHIVE_WATCH_INTERVAL_MINUTES", default_value_t = 60)]
        interval_minutes: u32,
        /// Trigger an immediate watchlist check on startup before sleeping
        #[arg(long, env = "PAWCHIVE_WATCH_CHECK_ON_START", default_value_t = true, action = clap::ArgAction::Set)]
        check_on_start: bool,
    },
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliMode {
    Individual,
    Zip,
    Thumbnails,
}

impl From<CliMode> for DownloadMode {
    fn from(v: CliMode) -> Self {
        match v {
            CliMode::Individual => DownloadMode::Individual,
            CliMode::Zip => DownloadMode::Zip,
            CliMode::Thumbnails => DownloadMode::Thumbnails,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliPreviewOnly {
    Relay,
    Thumbnail,
    Skip,
}

impl From<CliPreviewOnly> for PreviewOnlyAction {
    fn from(v: CliPreviewOnly) -> Self {
        match v {
            CliPreviewOnly::Relay => PreviewOnlyAction::Relay,
            CliPreviewOnly::Thumbnail => PreviewOnlyAction::Thumbnail,
            CliPreviewOnly::Skip => PreviewOnlyAction::Skip,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliContent {
    None,
    Txt,
    Html,
    Both,
}

impl From<CliContent> for ContentFormat {
    fn from(v: CliContent) -> Self {
        match v {
            CliContent::None => ContentFormat::None,
            CliContent::Txt => ContentFormat::Txt,
            CliContent::Html => ContentFormat::Html,
            CliContent::Both => ContentFormat::Both,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliExtract {
    Off,
    Keep,
    Delete,
}

impl CliExtract {
    fn as_str(self) -> &'static str {
        match self {
            CliExtract::Off => "off",
            CliExtract::Keep => "keep",
            CliExtract::Delete => "delete",
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliCategory {
    Image,
    Video,
    Audio,
    Archive,
    Document,
    Text,
    Other,
}

impl From<CliCategory> for FileCategory {
    fn from(v: CliCategory) -> Self {
        match v {
            CliCategory::Image => FileCategory::Image,
            CliCategory::Video => FileCategory::Video,
            CliCategory::Audio => FileCategory::Audio,
            CliCategory::Archive => FileCategory::Archive,
            CliCategory::Document => FileCategory::Document,
            CliCategory::Text => FileCategory::Text,
            CliCategory::Other => FileCategory::Other,
        }
    }
}

fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("failed to read cwd: {e}"))?;
    Ok(cwd.join(path))
}

fn parse_proxy_arg(raw: &str) -> Result<ProxySettings, String> {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "system" => Ok(ProxySettings {
            mode: ProxyMode::System,
            url: String::new(),
        }),
        "none" | "direct" | "off" => Ok(ProxySettings {
            mode: ProxyMode::None,
            url: String::new(),
        }),
        "tor" => Ok(ProxySettings {
            mode: ProxyMode::Tor,
            url: String::new(),
        }),
        _ => {
            validate_proxy_url(trimmed)
                .map_err(|reason| format!("invalid proxy URL '{trimmed}' ({reason})"))?;
            Ok(ProxySettings {
                mode: ProxyMode::Custom,
                url: trimmed.to_string(),
            })
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 || val >= 100.0 {
        format!("{val:.0} {}", UNITS[idx])
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn apply_global_settings(core: &Core, cli: &Cli) -> Result<Settings, String> {
    let mut s = core.settings();
    s.keep_awake = false;
    s.bridge_enabled = false;
    s.check_updates = false;
    s.notifications = "none".into();
    if let Some(level) = &cli.log_level {
        let normalized = level.trim().to_ascii_lowercase();
        if matches!(normalized.as_str(), "debug" | "info" | "warn" | "error") {
            s.log_level = normalized;
        }
    }

    if let Some(dir) = cli
        .download_dir
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        let abs = absolutize(dir)?;
        std::fs::create_dir_all(&abs)
            .map_err(|e| format!("failed to create download dir {}: {e}", abs.display()))?;
        s.download_dir = abs.to_string_lossy().into_owned();
    } else {
        // Ensure existing configured download directory exists
        let current = PathBuf::from(&s.download_dir);
        let abs = absolutize(&current)?;
        let _ = std::fs::create_dir_all(&abs);
        s.download_dir = abs.to_string_lossy().into_owned();
    }

    if let Some(proxy_str) = cli
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        s.proxy = parse_proxy_arg(proxy_str)?;
    }
    if let Some(c) = cli.concurrency {
        s.concurrency = c.clamp(1, MAX_CONCURRENCY);
    }
    if let Some(ms) = cli.interval_ms {
        s.request_interval_ms = ms.max(MIN_REQUEST_INTERVAL_MS);
    }
    if let Some(r) = cli.max_retries {
        s.max_retries = r.min(8);
    }
    if let Some(kbps) = cli.speed_limit_kbps {
        s.speed_limit_kbps = kbps;
    }

    core.apply_settings(s)
}

fn attach_console_logger(core: &Core) {
    core.log.set_sink(Arc::new(|entry| {
        let ts = chrono::DateTime::from_timestamp_millis(entry.at)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        let lvl = match entry.level {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        };
        if let Some(detail) = &entry.detail {
            eprintln!("[{ts}] [{lvl}] {} — {detail}", entry.message);
        } else {
            eprintln!("[{ts}] [{lvl}] {}", entry.message);
        }
    }));
}

fn print_job_line(j: &JobSummary) {
    let st = &j.stats;
    let status = format!("{:?}", j.status).to_lowercase();
    let scan_part = match j.scan {
        Some(sc) if j.status == JobStatus::Resolving => {
            format!(" scan:{}p/{}posts", sc.pages, sc.posts)
        }
        _ => String::new(),
    };
    let speed = if j.speed > 0.0 {
        format!(" {}/s", format_bytes(j.speed as u64))
    } else {
        String::new()
    };
    println!(
        "[{status}{scan_part}] {} | {}/{} done, {} skipped, {} failed | {}{speed}",
        j.title,
        st.done,
        st.total,
        st.skipped,
        st.failed,
        format_bytes(st.bytes)
    );
}

async fn wait_for_jobs(core: &Arc<Core>, watched_ids: Option<&[String]>) -> Result<bool, String> {
    let mut last_snapshot: BTreeMap<String, String> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(2));

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                eprintln!("\nReceived shutdown signal, saving queue state gracefully...");
                core.shutdown();
                return Ok(true);
            }
            _ = tick.tick() => {
                let summaries = core.engine.summaries();
                let relevant: Vec<&JobSummary> = summaries
                    .iter()
                    .filter(|s| watched_ids.is_none_or(|ids| ids.contains(&s.id)))
                    .collect();

                for s in &relevant {
                    let sig = format!(
                        "{:?}:{}/{}/{}/{}/{}:{}",
                        s.status,
                        s.stats.done,
                        s.stats.total,
                        s.stats.skipped,
                        s.stats.failed,
                        s.stats.bytes / (256 * 1024),
                        s.scan.map(|sc| sc.posts).unwrap_or(0)
                    );
                    if last_snapshot.get(&s.id).map(String::as_str) != Some(sig.as_str()) {
                        print_job_line(s);
                        last_snapshot.insert(s.id.clone(), sig);
                    }
                }

                let all_done = match watched_ids {
                    Some(ids) => ids.iter().all(|id| {
                        summaries
                            .iter()
                            .find(|s| &s.id == id)
                            .is_none_or(|s| s.status.finished())
                    }),
                    None => !core.engine.has_unfinished(),
                };
                if all_done {
                    return Ok(false);
                }
            }
        }
    }
}

fn collect_urls(args: &DownloadArgs) -> Result<Vec<String>, String> {
    let mut urls = args.urls.clone();
    if let Some(path) = &args.file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read URL file {}: {e}", path.display()))?;
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                urls.push(trimmed.to_string());
            }
        }
    }
    if urls.is_empty() {
        return Err("no URLs provided (pass URLs as arguments or via --file)".into());
    }
    Ok(urls)
}

fn build_requests(
    urls: &[String],
    args: &DownloadArgs,
    base_settings: &Settings,
) -> Result<Vec<JobRequest>, String> {
    let mut filter = base_settings.filter.clone();
    if !args.ext.is_empty() {
        filter.extensions = args.ext.clone();
    }
    if !args.skip_ext.is_empty() {
        filter.skip_extensions = args.skip_ext.clone();
    }
    if !args.keyword.is_empty() {
        filter.keywords = args.keyword.clone();
    }
    if !args.skip_word.is_empty() {
        filter.skip_words = args.skip_word.clone();
    }
    if let Some(max_posts) = args.max_posts {
        filter.max_posts = max_posts;
    }

    let overrides = JobOverrides {
        mode: args.mode.map(Into::into),
        categories: args
            .categories
            .as_ref()
            .map(|list| list.iter().copied().map(Into::into).collect()),
        save_content: args.content.map(Into::into),
        save_metadata: args.metadata,
        save_comments: args.comments,
        save_announcements: args.announcements,
        download_links: args.outside_links,
        preview_only: args.preview_only.map(Into::into),
        skip_downloaded: args.redownload.then_some(false),
        download_dir: None,
        filter: Some(filter.cleaned()),
        apply_post_filter: Some(
            !args.keyword.is_empty() || !args.skip_word.is_empty() || args.max_posts.is_some(),
        ),
    };

    let mut requests = Vec::new();
    let mut grouped_posts: BTreeMap<(String, String), Vec<PostRef>> = BTreeMap::new();

    for raw in urls {
        match parse_page_url(raw) {
            PageRef::Creator {
                service,
                creator_id,
                query,
                ..
            } => {
                requests.push(JobRequest::Creator {
                    service,
                    creator_id,
                    query,
                    post_ids: None,
                    since: args.since.clone(),
                    until: args.until.clone(),
                    options: overrides.clone(),
                });
            }
            PageRef::Post {
                service,
                creator_id,
                post_id,
            } => {
                grouped_posts
                    .entry((service.clone(), creator_id.clone()))
                    .or_default()
                    .push(PostRef {
                        service,
                        creator_id,
                        post_id,
                    });
            }
            PageRef::Listing { .. } | PageRef::Other => {
                return Err(format!(
                    "unsupported URL '{raw}' (expected a creator or post URL on pawchive.pw, kemono.cr, or coomer.st)"
                ));
            }
        }
    }

    for ((service, creator_id), refs) in grouped_posts {
        let title = if refs.len() == 1 {
            Some(format!("{service}/{creator_id}/post/{}", refs[0].post_id))
        } else {
            Some(format!("{service}/{creator_id} ({} posts)", refs.len()))
        };
        requests.push(JobRequest::Refs {
            title,
            creator: None,
            refs,
            options: overrides.clone(),
        });
    }

    Ok(requests)
}

async fn run_cli(cli: Cli) -> Result<ExitCode, String> {
    let data_dir = absolutize(&cli.data_dir)?;
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("failed to create data dir {}: {e}", data_dir.display()))?;
    install_crash_reporter(log_dir.clone());

    let origin = std::env::var("PAWCHIVE_TEST_ORIGIN").ok();
    let core = open_core(data_dir, &log_dir, origin)?;
    attach_console_logger(&core);
    let mut settings = apply_global_settings(&core, &cli)?;

    match &cli.command {
        Command::Check => {
            let sites: Vec<(&'static str, String)> = Site::ALL
                .iter()
                .map(|s| (s.id(), format!("{}/posts", s.api_base())))
                .collect();
            let results = connection::check(&settings.proxy, &sites).await;
            let mut any_err = false;
            for r in results {
                match r.problem {
                    None => println!("[OK]   {:10} {} ms", r.site, r.ms),
                    Some(p) => {
                        any_err = true;
                        println!("[FAIL] {:10} {} ms ({p:?})", r.site, r.ms);
                    }
                }
            }
            Ok(if any_err {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Status => {
            core.engine.restore();
            let counts = core.store.counts();
            let watched = core.watcher.list();
            let jobs = core.engine.summaries();
            println!("Data dir:     {}", core.data_dir.display());
            println!("Download dir: {}", settings.download_dir);
            println!(
                "Proxy:        {:?} {}",
                settings.proxy.mode, settings.proxy.url
            );
            println!(
                "Library:      {} known files, {} history entries, {} watched creators",
                counts.files,
                counts.history,
                watched.len()
            );
            println!("Active jobs:  {}", jobs.len());
            for j in &jobs {
                print_job_line(j);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Download(args) => {
            let mut changed = false;
            if let Some(fb) = args.thumbnail_fallback {
                settings.thumbnail_fallback = fb;
                changed = true;
            }
            if let Some(ext_mode) = args.extract {
                settings.extract_archives = ext_mode.as_str().into();
                changed = true;
            }
            if args.no_verify_hash {
                settings.verify_hashes = false;
                changed = true;
            }
            if changed {
                settings = core.apply_settings(settings)?;
            }

            let urls = collect_urls(args)?;
            let requests = build_requests(&urls, args, &settings)?;
            core.start();

            let created = core.engine.create_all(requests);
            let job_ids: Vec<String> = created.into_iter().map(|(id, _)| id).collect();
            println!(
                "Queued {} job(s) into {}",
                job_ids.len(),
                settings.download_dir
            );

            let interrupted = wait_for_jobs(&core, Some(&job_ids)).await?;
            if interrupted {
                return Ok(ExitCode::from(130));
            }

            let summaries = core.engine.summaries();
            let mut failed_any = false;
            for id in &job_ids {
                if let Some(s) = summaries.iter().find(|j| &j.id == id) {
                    if s.status == JobStatus::Failed || s.stats.failed > 0 {
                        failed_any = true;
                    }
                }
            }
            core.shutdown();
            Ok(if failed_any {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Resume { retry_failed } => {
            core.start();
            let summaries = core.engine.summaries();
            let mut resumed = 0usize;
            for j in &summaries {
                match j.status {
                    JobStatus::Paused => {
                        core.engine.act(&j.id, JobAction::Resume);
                        resumed += 1;
                    }
                    JobStatus::Failed if *retry_failed => {
                        core.engine.act(&j.id, JobAction::Retry);
                        resumed += 1;
                    }
                    JobStatus::Queued | JobStatus::Running | JobStatus::Resolving => {
                        resumed += 1;
                    }
                    _ => {}
                }
            }
            if resumed == 0 && !core.engine.has_unfinished() {
                println!("No unfinished jobs to resume.");
                core.shutdown();
                return Ok(ExitCode::SUCCESS);
            }
            println!("Resuming queue ({resumed} job(s))...");
            let interrupted = wait_for_jobs(&core, None).await?;
            if interrupted {
                return Ok(ExitCode::from(130));
            }
            let any_failed = core
                .engine
                .summaries()
                .iter()
                .any(|j| j.status == JobStatus::Failed || j.stats.failed > 0);
            core.shutdown();
            Ok(if any_failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Watch { action } => match action {
            WatchCommand::Add {
                urls,
                auto_download,
            } => {
                if urls.is_empty() {
                    return Err("provide at least one creator URL to watch".into());
                }
                let cancel = core.cancel.child_token();
                for raw in urls {
                    let (service, creator_id) = match parse_page_url(raw) {
                        PageRef::Creator {
                            service,
                            creator_id,
                            ..
                        }
                        | PageRef::Post {
                            service,
                            creator_id,
                            ..
                        } => (service, creator_id),
                        _ => return Err(format!("not a valid creator URL: {raw}")),
                    };
                    let name = core
                        .client
                        .get_creator(&service, &creator_id, &cancel)
                        .await
                        .map(|c| c.name)
                        .unwrap_or_else(|_| creator_id.clone());
                    let added = core.watcher.add(&service, &creator_id, &name)?;
                    let key = watch_key(&service, &creator_id);
                    core.watcher.update(|entries| {
                        if let Some(e) = entries.iter_mut().find(|e| e.key == key) {
                            e.auto_download = *auto_download;
                        }
                    })?;
                    println!(
                        "{} watchlist entry: {} ({}) [auto_download={}]",
                        if added { "Added" } else { "Updated" },
                        name,
                        key,
                        auto_download
                    );
                }
                Ok(ExitCode::SUCCESS)
            }
            WatchCommand::List => {
                let list = core.watcher.list();
                if list.is_empty() {
                    println!("Watchlist is empty.");
                } else {
                    for e in list {
                        println!(
                            "{:<24} {:<24} auto={:<5} new={:<3} err={}",
                            e.key,
                            e.name,
                            e.auto_download,
                            e.new_posts.len(),
                            e.error.as_deref().unwrap_or("-")
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            WatchCommand::Remove { target } => {
                let key = match parse_page_url(target) {
                    PageRef::Creator {
                        service,
                        creator_id,
                        ..
                    }
                    | PageRef::Post {
                        service,
                        creator_id,
                        ..
                    } => watch_key(&service, &creator_id),
                    _ => target.trim().to_string(),
                };
                let removed = core.watcher.update(|entries| {
                    let before = entries.len();
                    entries.retain(|e| e.key != key);
                    before - entries.len()
                })?;
                if removed > 0 {
                    println!("Removed watchlist entry: {key}");
                } else {
                    println!("Watchlist entry not found: {key}");
                }
                Ok(ExitCode::SUCCESS)
            }
            WatchCommand::Check { download } => {
                core.start();
                let cancel = core.cancel.child_token();
                let report = core.watcher.check(None, &cancel).await;
                println!(
                    "Watch check finished: checked={}, found={}, failed={}",
                    report.checked, report.found, report.failed
                );
                if *download {
                    let entries = core.watcher.list();
                    for entry in entries {
                        let ids: Vec<String> =
                            entry.new_posts.iter().map(|p| p.id.clone()).collect();
                        if !ids.is_empty() {
                            core.watcher.queue(&entry, ids.clone());
                            let key = entry.key.clone();
                            let _ = core.watcher.update(|list| {
                                if let Some(e) = list.iter_mut().find(|x| x.key == key) {
                                    e.mark_seen(Some(&ids));
                                }
                            });
                        }
                    }
                }
                if core.engine.has_unfinished() {
                    println!("Waiting for queued downloads to finish...");
                    let interrupted = wait_for_jobs(&core, None).await?;
                    if interrupted {
                        return Ok(ExitCode::from(130));
                    }
                }
                core.shutdown();
                Ok(ExitCode::SUCCESS)
            }
            WatchCommand::Daemon {
                interval_minutes,
                check_on_start,
            } => {
                settings.watch_interval_minutes = (*interval_minutes).max(1);
                core.apply_settings(settings)?;
                core.start();
                println!(
                    "Pawchive headless daemon started (interval={} min, data={}, downloads={})",
                    interval_minutes,
                    core.data_dir.display(),
                    core.settings().download_dir
                );
                if *check_on_start {
                    let watcher = Arc::clone(&core.watcher);
                    let cancel = core.cancel.child_token();
                    tokio::spawn(async move {
                        let report = watcher.check(None, &cancel).await;
                        eprintln!(
                            "[daemon] startup watch check: checked={}, found={}, failed={}",
                            report.checked, report.found, report.failed
                        );
                    });
                }
                let mut tick = tokio::time::interval(Duration::from_secs(10));
                let mut last_busy = 0usize;
                loop {
                    tokio::select! {
                        _ = shutdown_signal() => {
                            eprintln!("\nDaemon shutting down gracefully...");
                            core.shutdown();
                            return Ok(ExitCode::SUCCESS);
                        }
                        _ = tick.tick() => {
                            let busy = core.engine.busy_count();
                            if busy > 0 || last_busy > 0 {
                                for s in core.engine.summaries().iter().filter(|j| !j.status.finished()) {
                                    print_job_line(s);
                                }
                            }
                            last_busy = busy;
                        }
                    }
                }
            }
        },
        Command::Web { host, port, token } => {
            core.start();
            let normalized_token = token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let auth_note = if normalized_token.is_some() {
                "token-protected"
            } else {
                "open (no PAWCHIVE_WEB_TOKEN set)"
            };
            println!(
                "Pawchive WebUI starting ({auth_note}, data={}, downloads={})",
                core.data_dir.display(),
                core.settings().download_dir
            );
            let serve_res = web::serve(
                Arc::clone(&core),
                host,
                *port,
                normalized_token,
                shutdown_signal(),
            )
            .await;
            eprintln!("\nWebUI shutting down gracefully...");
            core.shutdown();
            serve_res?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proxy_modes_correctly() {
        assert_eq!(parse_proxy_arg("none").unwrap().mode, ProxyMode::None);
        assert_eq!(parse_proxy_arg("system").unwrap().mode, ProxyMode::System);
        assert_eq!(parse_proxy_arg("tor").unwrap().mode, ProxyMode::Tor);
        let custom = parse_proxy_arg("http://127.0.0.1:10808").unwrap();
        assert_eq!(custom.mode, ProxyMode::Custom);
        assert_eq!(custom.url, "http://127.0.0.1:10808");
        assert!(parse_proxy_arg("ftp://invalid").is_err());
    }

    #[test]
    fn build_requests_handles_creator_and_post_urls() {
        let cli = Cli::parse_from([
            "pawchive-cli",
            "download",
            "https://pawchive.pw/fanbox/user/6738645",
            "https://pawchive.pw/fanbox/user/6738645/post/11907670",
            "--mode",
            "zip",
            "--preview-only",
            "skip",
            "--max-posts",
            "5",
        ]);
        let Command::Download(args) = cli.command else {
            panic!("expected download");
        };
        let reqs = build_requests(&args.urls, &args, &Settings::default()).unwrap();
        assert_eq!(reqs.len(), 2);
        match &reqs[0] {
            JobRequest::Creator {
                service,
                creator_id,
                options,
                ..
            } => {
                assert_eq!(service, "fanbox");
                assert_eq!(creator_id, "6738645");
                assert_eq!(options.mode, Some(DownloadMode::Zip));
                assert_eq!(options.preview_only, Some(PreviewOnlyAction::Skip));
                assert_eq!(options.filter.as_ref().unwrap().max_posts, 5);
            }
            _ => panic!("expected Creator request"),
        }
        assert!(matches!(reqs[1], JobRequest::Refs { .. }));
    }

    #[test]
    fn parses_web_subcommand_args() {
        let cli = Cli::parse_from([
            "pawchive-cli",
            "web",
            "--host",
            "127.0.0.1",
            "--port",
            "9090",
            "--token",
            "secret",
        ]);
        match cli.command {
            Command::Web { host, port, token } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 9090);
                assert_eq!(token.as_deref(), Some("secret"));
            }
            _ => panic!("expected web command"),
        }
    }
}
