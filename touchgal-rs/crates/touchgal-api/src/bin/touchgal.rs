//! `touchgal` — command line client for the reconstructed TouchGal chain.
//!
//! Designed for both interactive terminal use (`--format text`) and scripts or
//! agents (`--format json`, the default, or `--compact`).
//!
//! ```text
//! touchgal search 千恋万花
//! touchgal search 千恋万花 --format text
//! touchgal suggest 千恋 Yuzusoft
//! touchgal patch a555829b
//! touchgal resources 637 --official-only
//! touchgal resources a555829b --storage touchgal
//! touchgal pan 5yqBTE --recursive
//! touchgal pan https://pan.touchgal.net/s/5yqBTE --urls
//! touchgal download 5yqBTE --path /file.rar --raw
//! touchgal chain 千恋万花 --official --urls
//! touchgal --proxy http://127.0.0.1:7897 chain a555829b --official --urls
//! ```

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;
use touchgal_api::{aria2, tui};
use touchgal_core::{
    auth, chain, models, pan, patch, resource, search, ClientConfig, TouchgalClient,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Pretty-printed JSON (default; easy to read and pipe to jq).
    Json,
    /// Single-line compact JSON.
    Compact,
    /// Concise human-readable summary for terminal use.
    Text,
}

#[derive(Debug, Parser)]
#[command(
    name = "touchgal",
    version,
    about = "TouchGal (touchgal.ink) search, resource & pan download chain CLI"
)]
struct Cli {
    /// Output format.
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Json)]
    format: OutputFormat,
    /// Shorthand for `--format compact`.
    #[arg(long, global = true, conflicts_with = "format")]
    compact: bool,
    /// Shorthand for `--format text`.
    #[arg(long, global = true, conflicts_with = "format")]
    text: bool,
    /// Optional HTTP/HTTPS/SOCKS proxy URL (e.g. `http://127.0.0.1:7897`).
    #[arg(long, global = true, env = "TOUCHGAL_PROXY")]
    proxy: Option<String>,
    /// Site base URL (mirror domain support).
    #[arg(
        long,
        global = true,
        env = "TOUCHGAL_SITE_BASE",
        default_value = touchgal_core::client::SITE_BASE
    )]
    site_base: String,
    /// Official pan base URL.
    #[arg(
        long,
        global = true,
        env = "TOUCHGAL_PAN_BASE",
        default_value = touchgal_core::client::PAN_BASE
    )]
    pan_base: String,
    /// Request timeout in seconds.
    #[arg(long, global = true, env = "TOUCHGAL_TIMEOUT", default_value_t = 30)]
    timeout: u64,
    /// Optional `cf_clearance` cookie.
    #[arg(long, global = true, env = "TOUCHGAL_CF_CLEARANCE")]
    cf_clearance: Option<String>,
    /// Optional session cookie (`kun-galgame-patch-moe-token`) for NSFW visibility.
    #[arg(long, global = true, env = "TOUCHGAL_SESSION_TOKEN")]
    session_token: Option<String>,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn output_format(&self) -> OutputFormat {
        if self.compact {
            OutputFormat::Compact
        } else if self.text {
            OutputFormat::Text
        } else {
            self.format
        }
    }
}

#[derive(Debug, Args)]
struct FilterArgs {
    #[arg(long, default_value_t = 12)]
    limit: u32,
    #[arg(long, default_value_t = 1)]
    page: u32,
    #[arg(long)]
    platform: Option<String>,
    #[arg(long = "type")]
    kind: Option<String>,
    #[arg(long)]
    language: Option<String>,
    #[arg(long, default_value = "resource_update_time")]
    sort_field: String,
    #[arg(long, default_value = "desc")]
    sort_order: String,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Search Galgame by keyword, tags, or companies.
    Search {
        /// Free-text keyword(s). Omit when filtering only by --tag/--company.
        keywords: Vec<String>,
        #[command(flatten)]
        filter: FilterArgs,
        /// Include tag chip(s) in the query (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        tag: Vec<String>,
        /// Include company chip(s) in the query (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        company: Vec<String>,
        /// Exclude keyword(s) (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        exclude: Vec<String>,
        /// Exclude tag(s) (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        exclude_tag: Vec<String>,
        /// Exclude company/companies (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        exclude_company: Vec<String>,
        /// Filter by release year(s), comma-separated (e.g. `2024,2025`).
        #[arg(long, value_delimiter = ',')]
        years: Vec<String>,
        /// Filter by release month(s), comma-separated (e.g. `01,06`).
        #[arg(long, value_delimiter = ',')]
        months: Vec<String>,
        /// Minimum rating count (effective when `--sort-field rating`).
        #[arg(long, default_value_t = 0)]
        min_rating_count: u32,
        /// Also match keywords in introduction text.
        #[arg(long)]
        search_in_introduction: bool,
        /// Also match keywords in tag names.
        #[arg(long)]
        search_in_tag: bool,
        /// Disable alias matching (enabled by default on TouchGal).
        #[arg(long)]
        no_alias: bool,
    },
    /// Typeahead suggestions (tags + companies).
    Suggest {
        #[arg(required = true, num_args = 1..=10)]
        keywords: Vec<String>,
    },
    /// Browse the galgame list with filters only.
    Browse {
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Patch detail by 8-char uniqueId (or a TouchGal URL containing it).
    Patch { id: String },
    /// Resource list of a patch (accepts numeric patch_id, uniqueId, or URL).
    Resources {
        target: String,
        /// Only return resources with at least one official `touchgal` pan link.
        #[arg(long)]
        official_only: bool,
        /// Filter links to one storage kind: `touchgal`, `s3`, or `user`.
        #[arg(long)]
        storage: Option<String>,
    },
    /// Pan share metadata + file listing (accepts share key or full pan URL).
    Pan {
        key: String,
        /// Directory path inside the share (defaults to share root).
        #[arg(long)]
        path: Option<String>,
        /// Recursively walk subdirectories to list all downloadable files.
        #[arg(short, long)]
        recursive: bool,
        /// Maximum recursion depth for `--recursive`.
        #[arg(long, default_value_t = 4)]
        max_depth: usize,
        /// Also resolve presigned download URLs for each listed file.
        #[arg(long)]
        urls: bool,
    },
    /// Presigned download URL for one pan file (accepts share key or full pan URL).
    Download {
        key: String,
        /// File path inside a folder share (omit for single-file shares).
        #[arg(long)]
        path: Option<String>,
        /// Print only the bare presigned URL (convenient for piping to curl/aria2c).
        #[arg(long)]
        raw: bool,
    },
    /// Resolve the whole download chain in one command.
    Chain {
        /// Optional target: numeric patch_id, 8-char uniqueId, site URL, or keyword.
        target: Option<String>,
        #[arg(long)]
        keyword: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        patch_id: Option<i64>,
        /// Only keep resources with official `touchgal` pan links.
        #[arg(long)]
        official: bool,
        /// Fetch presigned S3 download URLs for every official pan file.
        #[arg(long)]
        urls: bool,
        /// Fire the anonymous download counter PUT for each link.
        #[arg(long)]
        count: bool,
        /// Maximum recursion depth when walking folder shares.
        #[arg(long, default_value_t = 4)]
        max_depth: usize,
    },
    /// Log in (captcha PoW solved locally + JWT cookie) and print the session.
    Login {
        name: String,
        /// Password (omit and pass `--password-stdin` or `TOUCHGAL_PASSWORD` to avoid shell history).
        password: Option<String>,
        /// Read password from stdin.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Interactive lightweight TUI (auto-falls back to plain CLI): search -> pick official resource -> platform submenu -> aria2 resumable download.
    #[command(visible_aliases = ["ui", "dl", "pick"])]
    Tui {
        /// Optional initial game keyword to search immediately.
        query: Option<String>,
        /// Download destination directory.
        #[arg(long, env = "TOUCHGAL_DOWNLOAD_DIR", default_value = "downloads")]
        dir: PathBuf,
        /// Persistent download state JSON file.
        #[arg(long, env = "TOUCHGAL_STATE_FILE")]
        state: Option<PathBuf>,
        /// Optional aria2 JSON-RPC URL (e.g. `http://127.0.0.1:6800/jsonrpc`).
        #[arg(long, env = "TOUCHGAL_ARIA2_RPC")]
        rpc_url: Option<String>,
        /// Optional aria2 JSON-RPC secret token.
        #[arg(long, env = "TOUCHGAL_ARIA2_SECRET")]
        rpc_secret: Option<String>,
        /// aria2 split count per file.
        #[arg(long, default_value_t = 4)]
        split: u32,
        /// aria2 max connections per server.
        #[arg(long, default_value_t = 4)]
        max_conn: u32,
        /// aria2 disk cache size (e.g. `16M`, `32M`).
        #[arg(long, default_value = "16M")]
        disk_cache: String,
        /// aria2 file allocation mode (`none`, `falloc`, `prealloc`).
        #[arg(long, default_value = "none")]
        file_allocation: String,
        /// Refresh presigned URL if older than this many seconds (URL expires at 3600s).
        #[arg(long, default_value_t = aria2::DEFAULT_AUTO_REFRESH_SECS)]
        auto_refresh_secs: u64,
        /// Force plain numbered CLI menu instead of raw-mode ANSI TUI.
        #[arg(long)]
        plain: bool,
        /// Show all storage types instead of filtering to official `touchgal` resources only.
        #[arg(long)]
        all_storage: bool,
    },
    /// Resume all incomplete aria2 downloads (automatically refreshes expired presigned URLs).
    Resume {
        /// Persistent download state JSON file.
        #[arg(long, env = "TOUCHGAL_STATE_FILE")]
        state: Option<PathBuf>,
        /// Optional aria2 JSON-RPC URL.
        #[arg(long, env = "TOUCHGAL_ARIA2_RPC")]
        rpc_url: Option<String>,
        /// Optional aria2 JSON-RPC secret token.
        #[arg(long, env = "TOUCHGAL_ARIA2_SECRET")]
        rpc_secret: Option<String>,
        /// aria2 split count per file.
        #[arg(long, default_value_t = 4)]
        split: u32,
        /// aria2 max connections per server.
        #[arg(long, default_value_t = 4)]
        max_conn: u32,
        /// aria2 disk cache size.
        #[arg(long, default_value = "16M")]
        disk_cache: String,
        /// aria2 file allocation mode.
        #[arg(long, default_value = "none")]
        file_allocation: String,
        /// Refresh presigned URL if older than this many seconds.
        #[arg(long, default_value_t = aria2::DEFAULT_AUTO_REFRESH_SECS)]
        auto_refresh_secs: u64,
        /// Keep watching and retrying failed/pending tasks (suitable for LaunchDaemon).
        #[arg(long)]
        watch: bool,
    },
    /// Show tracked aria2 download jobs and on-disk progress.
    Jobs {
        /// Persistent download state JSON file.
        #[arg(long, env = "TOUCHGAL_STATE_FILE")]
        state: Option<PathBuf>,
    },
}

enum ChainTarget {
    PatchId(i64),
    UniqueId(String),
    Keyword(String),
}

fn classify_target(raw: &str) -> ChainTarget {
    let trimmed = raw.trim();
    if let Ok(patch_id) = trimmed.parse::<i64>() {
        if patch_id > 0 {
            return ChainTarget::PatchId(patch_id);
        }
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if let Some(uid) = patch::unique_id_from_url(trimmed) {
            return ChainTarget::UniqueId(uid);
        }
    }
    if trimmed.len() == 8 && trimmed.chars().all(|c| c.is_ascii_alphanumeric()) {
        return ChainTarget::UniqueId(trimmed.to_string());
    }
    ChainTarget::Keyword(trimmed.to_string())
}

fn require_pan_key(input: &str) -> anyhow::Result<String> {
    pan::share_key_from_input(input).ok_or_else(|| {
        anyhow::anyhow!("invalid pan share key or URL (expected key or https://pan.touchgal.net/s/<key>): {input}")
    })
}

fn parse_sort_field(raw: &str) -> search::SortField {
    match raw {
        "created" => search::SortField::Created,
        "rating" => search::SortField::Rating,
        "view" => search::SortField::View,
        "download" => search::SortField::Download,
        "favorite" => search::SortField::Favorite,
        _ => search::SortField::ResourceUpdateTime,
    }
}

fn parse_order(raw: &str) -> search::SortOrder {
    match raw {
        "asc" => search::SortOrder::Asc,
        _ => search::SortOrder::Desc,
    }
}

fn format_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.2} {}", UNITS[unit])
    }
}

fn print_json<T: serde::Serialize>(value: &T, format: OutputFormat) -> anyhow::Result<()> {
    let text = match format {
        OutputFormat::Compact => serde_json::to_string(value)?,
        OutputFormat::Json | OutputFormat::Text => serde_json::to_string_pretty(value)?,
    };
    println!("{text}");
    Ok(())
}

fn print_galgame_list_text(list: &models::GalgameList) {
    println!("total: {} (showing {})", list.total, list.galgames.len());
    for g in &list.galgames {
        let rating = g
            .average_rating
            .map(|r| format!("{r:.1}"))
            .unwrap_or_else(|| "-".into());
        println!(
            "{:<8}  id={:<6}  rating={:<4}  res={:<3}  dl={:<7}  {}",
            g.unique_id, g.id, rating, g.count.resource, g.download, g.name
        );
    }
}

fn print_resources_text(resources: &[models::PatchResource]) {
    println!("resources: {}", resources.len());
    for r in resources {
        println!(
            "[{}] {}  ({})  dl={}",
            r.id,
            r.name,
            r.platform.join(","),
            r.download
        );
        for l in &r.links {
            let size = if l.size.is_empty() {
                "-".into()
            } else {
                l.size.clone()
            };
            let code = if l.code.is_empty() {
                String::new()
            } else {
                format!(" code={}", l.code)
            };
            let pwd = if l.password.is_empty() {
                String::new()
            } else {
                format!(" pwd={}", l.password)
            };
            println!(
                "  - link={} [{}] size={} {}{}{} -> {}",
                l.id, l.storage, size, code, pwd, "", l.content
            );
        }
    }
}

fn print_chain_text(c: &chain::DownloadChain) {
    println!(
        "{} (unique_id={}, patch_id={}, content_limit={}, official_resources={}/{})",
        c.name,
        c.unique_id,
        c.patch_id,
        c.content_limit,
        c.official_resource_count,
        c.resources.len()
    );
    for r in &c.resources {
        println!(
            "\n[resource {}] {}  platform=[{}] lang=[{}] dl={}",
            r.id,
            r.name,
            r.platform.join(","),
            r.language.join(","),
            r.download
        );
        for l in &r.links {
            println!(
                "  link {} [{}] size={} {}",
                l.link_id, l.storage, l.size, l.content
            );
            if let Some(err) = &l.error {
                println!("    ERROR: {err}");
            }
            for f in &l.files {
                println!(
                    "    * {} ({})  path={}",
                    f.name,
                    format_bytes(f.size),
                    f.path
                );
                if let Some(url) = &f.download_url {
                    println!("      url: {url}");
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let format = cli.output_format();
    let config = ClientConfig {
        site_base: cli.site_base.clone(),
        pan_base: cli.pan_base.clone(),
        timeout: Duration::from_secs(cli.timeout.max(1)),
        cf_clearance: cli.cf_clearance.clone(),
        session_token: cli.session_token.clone(),
        proxy: cli.proxy.clone(),
    };
    let mut client = TouchgalClient::new(config)?;

    match cli.command {
        Command::Search {
            keywords,
            filter,
            tag,
            company,
            exclude,
            exclude_tag,
            exclude_company,
            years,
            months,
            min_rating_count,
            search_in_introduction,
            search_in_tag,
            no_alias,
        } => {
            let mut suggestions = Vec::new();
            for kw in keywords {
                let kw = kw.trim();
                if !kw.is_empty() {
                    suggestions.push(search::Suggestion::keyword(kw));
                }
            }
            for t in tag {
                suggestions.push(search::Suggestion::tag(t, None));
            }
            for c in company {
                suggestions.push(search::Suggestion::company(c, None));
            }
            for kw in exclude {
                suggestions.push(search::Suggestion::keyword(kw).exclude());
            }
            for t in exclude_tag {
                suggestions.push(search::Suggestion::tag(t, None).exclude());
            }
            for c in exclude_company {
                suggestions.push(search::Suggestion::company(c, None).exclude());
            }
            if suggestions.is_empty() {
                anyhow::bail!("provide at least one keyword or --tag/--company filter");
            }
            let mut query = search::SearchQuery::default()
                .with_suggestions(suggestions)
                .with_limit(filter.limit)
                .with_page(filter.page)
                .with_sort(
                    parse_sort_field(&filter.sort_field),
                    parse_order(&filter.sort_order),
                )
                .with_min_rating_count(min_rating_count);
            query.options.search_in_alias = !no_alias;
            query.options.search_in_introduction = search_in_introduction;
            query.options.search_in_tag = search_in_tag;
            if let Some(platform) = filter.platform {
                query = query.with_platform(platform);
            }
            if let Some(kind) = filter.kind {
                query = query.with_type(kind);
            }
            if let Some(language) = filter.language {
                query = query.with_language(language);
            }
            if !years.is_empty() {
                query = query.with_years(years);
            }
            if !months.is_empty() {
                query.selected_months = months;
            }
            let result = search::search(&client, &query).await?;
            if format == OutputFormat::Text {
                print_galgame_list_text(&result);
            } else {
                print_json(&result, format)?;
            }
        }
        Command::Suggest { keywords } => {
            let result = search::suggest(&client, &keywords).await?;
            if format == OutputFormat::Text {
                for s in &result {
                    let id = s.id.map(|v| format!(" id={v}")).unwrap_or_default();
                    println!("[{}]{} {}", s.r#type, id, s.name);
                }
            } else {
                print_json(&result, format)?;
            }
        }
        Command::Browse { filter } => {
            let query = search::BrowseQuery {
                page: filter.page,
                limit: filter.limit,
                sort_field: parse_sort_field(&filter.sort_field),
                sort_order: parse_order(&filter.sort_order),
                selected_type: filter.kind.unwrap_or_else(|| "all".into()),
                selected_language: filter.language.unwrap_or_else(|| "all".into()),
                selected_platform: filter.platform.unwrap_or_else(|| "all".into()),
            };
            let result = search::browse(&client, &query).await?;
            if format == OutputFormat::Text {
                print_galgame_list_text(&result);
            } else {
                print_json(&result, format)?;
            }
        }
        Command::Patch { id } => {
            let unique_id = patch::unique_id_from_url(&id)
                .ok_or_else(|| anyhow::anyhow!("no 8-character uniqueId in {id}"))?;
            let detail = patch::get(&client, &unique_id).await?;
            if format == OutputFormat::Text {
                println!(
                    "{} (unique_id={}, patch_id={}, content_limit={})",
                    detail.name, detail.unique_id, detail.id, detail.content_limit
                );
                if !detail.alias.is_empty() {
                    println!("alias: {}", detail.alias.join(" / "));
                }
                if !detail.tags.is_empty() {
                    println!("tags: {}", detail.tags.join(", "));
                }
                if let Some(r) = &detail.rating_summary {
                    println!("rating: {:.2} ({} votes)", r.average, r.count);
                }
                println!(
                    "platform: [{}]  lang: [{}]  resources: {}  views: {}  dl: {}",
                    detail.platform.join(","),
                    detail.language.join(","),
                    detail.count.resource,
                    detail.view,
                    detail.download
                );
                if !detail.introduction.is_empty() {
                    let intro: String = detail.introduction.chars().take(400).collect();
                    println!("\n{intro}");
                }
            } else {
                print_json(&detail, format)?;
            }
        }
        Command::Resources {
            target,
            official_only,
            storage,
        } => {
            let patch_id = match classify_target(&target) {
                ChainTarget::PatchId(id) => id,
                ChainTarget::UniqueId(uid) => patch::get(&client, &uid).await?.id,
                ChainTarget::Keyword(_) => {
                    anyhow::bail!(
                        "expected numeric patch_id, 8-char uniqueId, or TouchGal URL: {target}"
                    )
                }
            };
            let mut resources = resource::list(&client, patch_id).await?;
            if official_only {
                resources = resource::official_resources(&resources);
            }
            if let Some(storage_filter) = storage {
                resources = resources
                    .into_iter()
                    .filter_map(|mut r| {
                        r.links.retain(|l| l.storage == storage_filter);
                        if r.links.is_empty() {
                            None
                        } else {
                            Some(r)
                        }
                    })
                    .collect();
            }
            if format == OutputFormat::Text {
                print_resources_text(&resources);
            } else {
                print_json(&resources, format)?;
            }
        }
        Command::Pan {
            key,
            path,
            recursive,
            max_depth,
            urls,
        } => {
            let key = require_pan_key(&key)?;
            let info = pan::share_info(&client, &key).await?;
            let objects = if info.is_dir {
                if recursive {
                    pan::list_files_recursive(&client, &key, max_depth).await?
                } else {
                    pan::list(&client, &key, path.as_deref()).await?.objects
                }
            } else {
                Vec::new()
            };
            let mut files_json = Vec::new();
            let mut single_url = None;
            if urls {
                if info.is_dir {
                    for obj in &objects {
                        if !obj.is_dir() {
                            let full = obj.full_path();
                            let dl = pan::download_url(&client, &key, Some(&full)).await?;
                            files_json.push(serde_json::json!({
                                "object": obj,
                                "path": full,
                                "download_url": dl,
                            }));
                        }
                    }
                } else {
                    single_url = Some(pan::download_url(&client, &key, path.as_deref()).await?);
                }
            }
            if format == OutputFormat::Text {
                let name = info
                    .source
                    .as_ref()
                    .map(|s| s.name.as_str())
                    .unwrap_or("(unknown)");
                println!(
                    "share {}  is_dir={}  locked={}  views={}  dl={}  name={}",
                    info.key, info.is_dir, info.locked, info.views, info.downloads, name
                );
                if let Some(url) = &single_url {
                    println!("download_url: {url}");
                } else if urls {
                    for item in &files_json {
                        let obj = &item["object"];
                        let size = obj["size"].as_i64().unwrap_or(0);
                        println!(
                            "  * {} ({})  path={}",
                            obj["name"].as_str().unwrap_or(""),
                            format_bytes(size),
                            item["path"].as_str().unwrap_or("")
                        );
                        println!("    url: {}", item["download_url"].as_str().unwrap_or(""));
                    }
                } else {
                    for obj in &objects {
                        let kind = if obj.is_dir() { "dir " } else { "file" };
                        println!(
                            "  [{}] {} ({})  path={}",
                            kind,
                            obj.name,
                            format_bytes(obj.size),
                            obj.full_path()
                        );
                    }
                }
            } else if urls {
                if info.is_dir {
                    print_json(
                        &serde_json::json!({ "info": info, "objects": objects, "files": files_json }),
                        format,
                    )?;
                } else {
                    print_json(
                        &serde_json::json!({ "info": info, "objects": objects, "download_url": single_url }),
                        format,
                    )?;
                }
            } else {
                print_json(
                    &serde_json::json!({ "info": info, "objects": objects }),
                    format,
                )?;
            }
        }
        Command::Download { key, path, raw } => {
            let key = require_pan_key(&key)?;
            let url = pan::download_url(&client, &key, path.as_deref()).await?;
            if raw || format == OutputFormat::Text {
                println!("{url}");
            } else {
                print_json(&serde_json::json!({ "url": url }), format)?;
            }
        }
        Command::Chain {
            target,
            keyword,
            id,
            patch_id,
            official,
            urls,
            count,
            max_depth,
        } => {
            let mut options = if official {
                chain::ResolveOptions::official()
            } else {
                chain::ResolveOptions::default()
            };
            options.fetch_urls = urls;
            options.count_downloads = count;
            options.max_depth = max_depth;
            let result = if let Some(keyword) = keyword {
                chain::resolve_by_keyword(&client, &keyword, options).await?
            } else if let Some(id) = id {
                let unique_id = patch::unique_id_from_url(&id)
                    .ok_or_else(|| anyhow::anyhow!("no 8-character uniqueId in {id}"))?;
                chain::resolve_by_unique_id(&client, &unique_id, options).await?
            } else if let Some(patch_id) = patch_id {
                chain::resolve_download(&client, patch_id, options).await?
            } else if let Some(target) = target {
                match classify_target(&target) {
                    ChainTarget::PatchId(pid) => {
                        chain::resolve_download(&client, pid, options).await?
                    }
                    ChainTarget::UniqueId(uid) => {
                        chain::resolve_by_unique_id(&client, &uid, options).await?
                    }
                    ChainTarget::Keyword(kw) => {
                        chain::resolve_by_keyword(&client, &kw, options).await?
                    }
                }
            } else {
                anyhow::bail!("provide a positional target or one of --keyword, --id, --patch-id");
            };
            if format == OutputFormat::Text {
                print_chain_text(&result);
            } else {
                print_json(&result, format)?;
            }
        }
        Command::Login {
            name,
            password,
            password_stdin,
        } => {
            let password = if password_stdin {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                let trimmed = buf.trim_end_matches(['\r', '\n']).to_string();
                if trimmed.is_empty() {
                    anyhow::bail!("empty password from stdin");
                }
                trimmed
            } else if let Some(pwd) = password {
                pwd
            } else if let Ok(pwd) = std::env::var("TOUCHGAL_PASSWORD") {
                if pwd.is_empty() {
                    anyhow::bail!("TOUCHGAL_PASSWORD is empty");
                }
                pwd
            } else {
                anyhow::bail!(
                    "password required (pass positional arg, --password-stdin, or TOUCHGAL_PASSWORD)"
                );
            };
            let session = auth::login(&mut client, &name, &password).await?;
            if format == OutputFormat::Text {
                println!(
                    "logged in as {} (uid={}, role={}, moemoepoint={})",
                    session.name, session.uid, session.role, session.moemoepoint
                );
            } else {
                print_json(&session, format)?;
            }
        }
        Command::Tui {
            query,
            dir,
            state,
            rpc_url,
            rpc_secret,
            split,
            max_conn,
            disk_cache,
            file_allocation,
            auto_refresh_secs,
            plain,
            all_storage,
        } => {
            let mut cfg = aria2::Aria2Config::default();
            cfg.out_dir = dir;
            if let Some(s) = state {
                cfg.state_file = s;
            }
            cfg.rpc_url = rpc_url;
            cfg.rpc_secret = rpc_secret;
            cfg.split = split;
            cfg.max_conn = max_conn;
            cfg.disk_cache = disk_cache;
            cfg.file_allocation = file_allocation;
            cfg.auto_refresh_secs = auto_refresh_secs;
            tui::run_interactive_flow(&client, &cfg, query, plain, !all_storage).await?;
        }
        Command::Resume {
            state,
            rpc_url,
            rpc_secret,
            split,
            max_conn,
            disk_cache,
            file_allocation,
            auto_refresh_secs,
            watch,
        } => {
            let mut cfg = aria2::Aria2Config::default();
            if let Some(s) = state {
                cfg.state_file = s;
            }
            cfg.rpc_url = rpc_url;
            cfg.rpc_secret = rpc_secret;
            cfg.split = split;
            cfg.max_conn = max_conn;
            cfg.disk_cache = disk_cache;
            cfg.file_allocation = file_allocation;
            cfg.auto_refresh_secs = auto_refresh_secs;
            aria2::resume_all(&client, &cfg, watch).await?;
        }
        Command::Jobs { state } => {
            let cfg = aria2::Aria2Config::default();
            let state_path = state.unwrap_or(cfg.state_file);
            let loaded = aria2::DownloadState::load(&state_path)?;
            if format == OutputFormat::Text {
                if loaded.jobs.is_empty() {
                    println!("无下载记录 ({})", state_path.display());
                } else {
                    println!("任务数: {}  ({})", loaded.jobs.len(), state_path.display());
                    for j in &loaded.jobs {
                        let local = j.local_size();
                        let pct = if j.expected_size > 0 {
                            format!("{:.1}%", (local as f64 / j.expected_size as f64) * 100.0)
                        } else {
                            "-".to_string()
                        };
                        let ctrl = if j.control_path().exists() { " [.aria2]" } else { "" };
                        println!(
                            "[{}] {}  {} ({}/{})  plat={}  key={}  {}{}",
                            j.status,
                            j.file_name,
                            pct,
                            format_bytes(local as i64),
                            format_bytes(j.expected_size),
                            j.platform,
                            j.share_key,
                            j.out_dir,
                            ctrl
                        );
                        if let Some(err) = &j.last_error {
                            println!("    last_error: {err}");
                        }
                    }
                }
            } else {
                print_json(&loaded, format)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_targets() {
        assert!(matches!(classify_target("637"), ChainTarget::PatchId(637)));
        assert!(matches!(
            classify_target("a555829b"),
            ChainTarget::UniqueId(ref s) if s == "a555829b"
        ));
        assert!(matches!(
            classify_target("https://www.touchgal.ink/a555829b?tab=resources"),
            ChainTarget::UniqueId(ref s) if s == "a555829b"
        ));
        assert!(matches!(
            classify_target("千恋万花"),
            ChainTarget::Keyword(ref s) if s == "千恋万花"
        ));
    }

    #[test]
    fn formats_bytes_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(2_097_152_000), "1.95 GB");
    }

    #[test]
    fn accepts_pan_key_or_url() {
        assert_eq!(require_pan_key("5yqBTE").unwrap(), "5yqBTE");
        assert_eq!(
            require_pan_key("https://pan.touchgal.net/s/5yqBTE").unwrap(),
            "5yqBTE"
        );
        assert!(require_pan_key("https://pan.quark.cn/s/abc").is_err());
    }
}
