//! Persistent `aria2` download & resumable queue manager for TouchGal official pan files.
//!
//! Why a wrapper instead of passing bare URLs to `aria2c -c`:
//! * Cloudreve (`pan.touchgal.net`) presigned S3 URLs (`*.touchgaldownload.xyz`)
//!   expire after **1 hour** (`X-Amz-Expires=3600`).
//! * A large multi-GB game download that pauses, loses Wi-Fi, or runs slowly
//!   will eventually get HTTP `403` on the stale URL.
//! * This module persists `(share_key, pan_path, dir, file_name, expected_size,
//!   download_url, url_fetched_at, aria2_gid, status)` atomically in a JSON
//!   state file. When resuming (or after a 403 / stale URL), it calls
//!   `pan::download_url` for a fresh presigned URL and continues downloading
//!   the **same** output file + `.aria2` control file.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use touchgal_core::models::PatchResource;
use touchgal_core::pan::{self, PanObject};
use touchgal_core::resource::{self, LinkTarget};
use touchgal_core::TouchgalClient;

/// Default presigned URL refresh threshold: 45 min (URL expires at 60 min).
pub const DEFAULT_AUTO_REFRESH_SECS: u64 = 2700;
/// Default browser-like UA for CDN downloads (curl/aria2 compatibility).
pub const DEFAULT_ARIA2_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct Aria2Config {
    pub out_dir: PathBuf,
    pub state_file: PathBuf,
    pub session_file: PathBuf,
    pub rpc_url: Option<String>,
    pub rpc_secret: Option<String>,
    pub split: u32,
    pub max_conn: u32,
    pub disk_cache: String,
    pub file_allocation: String,
    pub auto_refresh_secs: u64,
    pub max_retries: u32,
    pub retry_wait_secs: u64,
    pub user_agent: String,
    pub aria2_bin: String,
}

impl Default for Aria2Config {
    fn default() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let state_dir = PathBuf::from(&home).join(".touchgal");
        Self {
            out_dir: PathBuf::from("downloads"),
            state_file: state_dir.join("downloads.json"),
            session_file: state_dir.join("aria2.session"),
            rpc_url: None,
            rpc_secret: None,
            split: 4,
            max_conn: 4,
            disk_cache: "16M".to_string(),
            file_allocation: "none".to_string(),
            auto_refresh_secs: DEFAULT_AUTO_REFRESH_SECS,
            max_retries: 5,
            retry_wait_secs: 5,
            user_agent: DEFAULT_ARIA2_UA.to_string(),
            aria2_bin: "aria2c".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobStatus::Pending => write!(f, "pending"),
            JobStatus::Downloading => write!(f, "downloading"),
            JobStatus::Paused => write!(f, "paused"),
            JobStatus::Completed => write!(f, "completed"),
            JobStatus::Failed => write!(f, "failed"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub id: String,
    pub game_name: String,
    pub unique_id: String,
    pub patch_id: i64,
    pub resource_id: i64,
    pub resource_name: String,
    pub platform: String,
    pub share_key: String,
    pub pan_path: String,
    pub file_name: String,
    pub expected_size: i64,
    pub out_dir: String,
    #[serde(default)]
    pub download_url: String,
    #[serde(default)]
    pub url_fetched_at: u64,
    pub status: JobStatus,
    #[serde(default)]
    pub aria2_gid: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    pub updated_at: u64,
}

impl DownloadJob {
    pub fn local_path(&self) -> PathBuf {
        PathBuf::from(&self.out_dir).join(&self.file_name)
    }

    pub fn control_path(&self) -> PathBuf {
        let mut s = self.local_path().into_os_string();
        s.push(".aria2");
        PathBuf::from(s)
    }

    pub fn local_size(&self) -> u64 {
        std::fs::metadata(self.local_path())
            .map(|m| m.len())
            .unwrap_or(0)
    }

    pub fn is_complete_on_disk(&self) -> bool {
        let path = self.local_path();
        if !path.is_file() {
            return false;
        }
        if self.control_path().exists() {
            return false;
        }
        let size = self.local_size();
        if self.expected_size > 0 {
            size >= self.expected_size as u64
        } else {
            size > 0
        }
    }

    pub fn needs_url_refresh(&self, auto_refresh_secs: u64, now: u64) -> bool {
        if self.download_url.is_empty() || self.url_fetched_at == 0 {
            return true;
        }
        if now.saturating_sub(self.url_fetched_at) >= auto_refresh_secs {
            return true;
        }
        if let Some(err) = &self.last_error {
            let lower = err.to_ascii_lowercase();
            if lower.contains("403")
                || lower.contains("410")
                || lower.contains("expired")
                || lower.contains("forbidden")
            {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadState {
    #[serde(default = "state_version")]
    pub version: u32,
    #[serde(default)]
    pub jobs: Vec<DownloadJob>,
}

fn state_version() -> u32 {
    1
}

impl DownloadState {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let state: Self = serde_json::from_str(&text)?;
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Inserts a new job or returns the index of the existing matching job.
    pub fn upsert_job(&mut self, job: DownloadJob) -> usize {
        if let Some(idx) = self.jobs.iter().position(|j| j.id == job.id) {
            let existing = &mut self.jobs[idx];
            if existing.status == JobStatus::Completed && existing.is_complete_on_disk() {
                return idx;
            }
            existing.expected_size = if job.expected_size > 0 {
                job.expected_size
            } else {
                existing.expected_size
            };
            existing.game_name = job.game_name;
            existing.resource_name = job.resource_name;
            existing.platform = job.platform;
            existing.updated_at = unix_now();
            if !existing.is_complete_on_disk() && existing.status == JobStatus::Completed {
                existing.status = JobStatus::Pending;
            }
            return idx;
        }
        self.jobs.push(job);
        self.jobs.len() - 1
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut DownloadJob> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn make_job_id(share_key: &str, pan_path: &str, out_dir: &str, file_name: &str) -> String {
    let mut hasher = DefaultHasher::new();
    share_key.hash(&mut hasher);
    pan_path.hash(&mut hasher);
    out_dir.hash(&mut hasher);
    file_name.hash(&mut hasher);
    format!("{share_key}-{:012x}", hasher.finish() & 0xffff_ffff_ffff)
}

/// Sanitizes a remote filename so it cannot escape `out_dir`.
pub fn sanitize_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_matches('\0');
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' => '_',
            _ => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

/// Sanitizes a directory component (game title / platform).
pub fn sanitize_dirname(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "game".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPanFile {
    pub share_key: String,
    pub pan_path: String,
    pub file_name: String,
    pub size: i64,
}

/// Expands all official `touchgal` pan links in a resource into concrete downloadable files.
pub async fn resolve_resource_pan_files(
    client: &TouchgalClient,
    resource: &PatchResource,
    max_depth: usize,
) -> anyhow::Result<Vec<ResolvedPanFile>> {
    let mut files = Vec::new();
    let mut errors = Vec::new();

    for link in &resource.links {
        if link.storage != resource::STORAGE_TOUCHGAL {
            continue;
        }
        let target = resource::resolve_link(&link.content, false, &[], 0);
        let key = match target {
            LinkTarget::PanShare { key, .. } => key,
            _ => {
                if let Some(k) = pan::share_key_from_input(&link.content) {
                    k
                } else {
                    continue;
                }
            }
        };
        let info = match pan::share_info(client, &key).await {
            Ok(i) => i,
            Err(e) => {
                errors.push(format!("share {key}: {e}"));
                continue;
            }
        };
        if info.locked {
            errors.push(format!("share {key}: locked (requires share password)"));
            continue;
        }
        if info.is_dir {
            match pan::list_files_recursive(client, &key, max_depth).await {
                Ok(objs) => {
                    for obj in objs {
                        push_pan_object(&mut files, &key, obj);
                    }
                }
                Err(e) => errors.push(format!("list {key}: {e}")),
            }
        } else {
            let (name, size) = info
                .source
                .as_ref()
                .map(|s| (s.name.clone(), s.size))
                .unwrap_or_else(|| (format!("{key}.bin"), 0));
            files.push(ResolvedPanFile {
                share_key: key,
                pan_path: "/".to_string(),
                file_name: sanitize_filename(&name),
                size,
            });
        }
    }

    if files.is_empty() {
        if errors.is_empty() {
            anyhow::bail!("该资源未包含可解析的官方 pan.touchgal.net 文件");
        } else {
            anyhow::bail!("官方网盘解析失败: {}", errors.join("; "));
        }
    }
    Ok(files)
}

fn push_pan_object(out: &mut Vec<ResolvedPanFile>, key: &str, obj: PanObject) {
    if obj.is_dir() {
        return;
    }
    let full = obj.full_path();
    out.push(ResolvedPanFile {
        share_key: key.to_string(),
        pan_path: full,
        file_name: sanitize_filename(&obj.name),
        size: obj.size,
    });
}

/// Checks if `aria2c` executable is available.
pub fn check_aria2_installed(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Checks whether an `aria2` JSON-RPC server is reachable (HTTP only, localhost/LAN).
pub async fn probe_rpc(rpc_url: &str, secret: Option<&str>) -> bool {
    let params = match secret.filter(|s| !s.is_empty()) {
        Some(sec) => serde_json::json!([format!("token:{sec}")]),
        None => serde_json::json!([]),
    };
    rpc_call(rpc_url, "aria2.getVersion", params).await.is_ok()
}

/// Minimal HTTP/1.1 POST JSON-RPC helper over `TcpStream` (bypasses proxy/TLS emulation).
pub async fn rpc_call(
    rpc_url: &str,
    method: &str,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let parsed = url::Url::parse(rpc_url)?;
    if parsed.scheme() != "http" {
        anyhow::bail!("aria2 RPC only supports http:// URLs in direct mode: {rpc_url}");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing host in rpc_url: {rpc_url}"))?;
    let port = parsed.port().unwrap_or(6800);
    let path = if parsed.path().is_empty() {
        "/jsonrpc"
    } else {
        parsed.path()
    };

    let body = serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": "touchgal",
        "method": method,
        "params": params,
    }))?;

    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );

    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect((host, port)),
    )
    .await??;
    stream.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw)).await??;
    let text = String::from_utf8_lossy(&raw);
    let (headers, resp_body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("invalid HTTP response from aria2 RPC"))?;
    let status_line = headers.lines().next().unwrap_or("");
    let json_val: serde_json::Value = serde_json::from_str(resp_body.trim())
        .map_err(|e| anyhow::anyhow!("aria2 RPC JSON error ({status_line}): {e}"))?;
    if let Some(err) = json_val.get("error") {
        anyhow::bail!("aria2 RPC error: {err}");
    }
    Ok(json_val["result"].clone())
}

pub async fn refresh_job_url(client: &TouchgalClient, job: &mut DownloadJob) -> anyhow::Result<()> {
    let pan_path = if job.pan_path.is_empty() || job.pan_path == "/" {
        None
    } else {
        Some(job.pan_path.as_str())
    };
    let fresh = pan::download_url(client, &job.share_key, pan_path).await?;
    job.download_url = fresh;
    job.url_fetched_at = unix_now();
    job.last_error = None;
    job.updated_at = job.url_fetched_at;
    Ok(())
}

/// Submits a job to a running `aria2c --enable-rpc` daemon (returns gid).
async fn submit_job_rpc(
    client: &TouchgalClient,
    state: &mut DownloadState,
    idx: usize,
    cfg: &Aria2Config,
    rpc_url: &str,
) -> anyhow::Result<String> {
    let now = unix_now();
    if state.jobs[idx].needs_url_refresh(cfg.auto_refresh_secs, now) {
        eprintln!("  ↻ 刷新直链: {}", state.jobs[idx].file_name);
        refresh_job_url(client, &mut state.jobs[idx]).await?;
        state.save(&cfg.state_file)?;
    }

    let job = &state.jobs[idx];
    std::fs::create_dir_all(&job.out_dir)?;
    let token_prefix = cfg
        .rpc_secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("token:{s}"));

    // If we already have a gid, try updating URI & unpausing first.
    if let Some(existing_gid) = job.aria2_gid.clone() {
        let mut status_params = Vec::new();
        if let Some(tok) = &token_prefix {
            status_params.push(serde_json::json!(tok));
        }
        status_params.push(serde_json::json!(existing_gid));
        status_params.push(serde_json::json!(["status"]));
        if let Ok(st) = rpc_call(rpc_url, "aria2.tellStatus", serde_json::Value::Array(status_params)).await {
            let status_str = st["status"].as_str().unwrap_or("");
            if status_str == "active" || status_str == "waiting" {
                return Ok(existing_gid);
            }
            if status_str == "paused" {
                let mut ch_params = Vec::new();
                if let Some(tok) = &token_prefix {
                    ch_params.push(serde_json::json!(tok));
                }
                ch_params.push(serde_json::json!(existing_gid));
                ch_params.push(serde_json::json!(1));
                ch_params.push(serde_json::json!([]));
                ch_params.push(serde_json::json!([job.download_url]));
                let _ = rpc_call(rpc_url, "aria2.changeUri", serde_json::Value::Array(ch_params)).await;
                let mut up_params = Vec::new();
                if let Some(tok) = &token_prefix {
                    up_params.push(serde_json::json!(tok));
                }
                up_params.push(serde_json::json!(existing_gid));
                let _ = rpc_call(rpc_url, "aria2.unpause", serde_json::Value::Array(up_params)).await;
                return Ok(existing_gid);
            }
        }
    }

    let options = serde_json::json!({
        "dir": job.out_dir,
        "out": job.file_name,
        "continue": "true",
        "auto-file-renaming": "false",
        "allow-overwrite": "false",
        "file-allocation": cfg.file_allocation,
        "disk-cache": cfg.disk_cache,
        "split": cfg.split.to_string(),
        "max-connection-per-server": cfg.max_conn.to_string(),
        "retry-wait": cfg.retry_wait_secs.to_string(),
        "max-tries": "5",
        "user-agent": cfg.user_agent,
    });

    let mut params = Vec::new();
    if let Some(tok) = &token_prefix {
        params.push(serde_json::json!(tok));
    }
    params.push(serde_json::json!([job.download_url]));
    params.push(options);

    let result = rpc_call(rpc_url, "aria2.addUri", serde_json::Value::Array(params)).await?;
    let gid = result
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("aria2.addUri returned unexpected gid: {result}"))?
        .to_string();

    state.jobs[idx].aria2_gid = Some(gid.clone());
    state.jobs[idx].status = JobStatus::Downloading;
    state.jobs[idx].attempts += 1;
    state.jobs[idx].updated_at = unix_now();
    state.save(&cfg.state_file)?;
    Ok(gid)
}

/// Runs a single job to completion via `aria2c` subprocess (or submits to RPC if reachable).
/// Returns `Ok(true)` if interrupted by Ctrl+C so caller can stop gracefully.
pub async fn execute_job(
    client: &TouchgalClient,
    state: &mut DownloadState,
    idx: usize,
    cfg: &Aria2Config,
) -> anyhow::Result<bool> {
    if state.jobs[idx].is_complete_on_disk() {
        state.jobs[idx].status = JobStatus::Completed;
        state.jobs[idx].last_error = None;
        state.jobs[idx].updated_at = unix_now();
        state.save(&cfg.state_file)?;
        eprintln!("  ✓ 已完成，跳过: {}", state.jobs[idx].file_name);
        return Ok(false);
    }

    // Prefer RPC daemon when configured and reachable.
    if let Some(rpc_url) = cfg.rpc_url.as_deref() {
        if probe_rpc(rpc_url, cfg.rpc_secret.as_deref()).await {
            let gid = submit_job_rpc(client, state, idx, cfg, rpc_url).await?;
            eprintln!(
                "  → 已提交到 aria2 RPC (gid={gid}): {}",
                state.jobs[idx].file_name
            );
            return Ok(false);
        }
        eprintln!("  ! aria2 RPC 不可达 ({rpc_url})，回退到直接调用 aria2c");
    }

    if !check_aria2_installed(&cfg.aria2_bin) {
        anyhow::bail!(
            "未找到 `{}`，请先安装 aria2（iPhone: `apt install aria2`，Linux: `apt install aria2`）",
            cfg.aria2_bin
        );
    }

    if let Some(parent) = cfg.session_file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::create_dir_all(&state.jobs[idx].out_dir)?;

    let mut last_err = String::new();
    for attempt in 1..=cfg.max_retries.max(1) {
        let now = unix_now();
        if attempt > 1 || state.jobs[idx].needs_url_refresh(cfg.auto_refresh_secs, now) {
            eprintln!(
                "  ↻ 获取/刷新预签名直链 (第 {attempt} 次): {}",
                state.jobs[idx].file_name
            );
            if let Err(e) = refresh_job_url(client, &mut state.jobs[idx]).await {
                last_err = format!("refresh url failed: {e}");
                state.jobs[idx].last_error = Some(last_err.clone());
                state.jobs[idx].status = JobStatus::Failed;
                state.jobs[idx].updated_at = unix_now();
                state.save(&cfg.state_file)?;
                if attempt < cfg.max_retries {
                    tokio::time::sleep(Duration::from_secs(cfg.retry_wait_secs)).await;
                    continue;
                }
                break;
            }
        }

        state.jobs[idx].status = JobStatus::Downloading;
        state.jobs[idx].attempts += 1;
        state.jobs[idx].updated_at = unix_now();
        state.save(&cfg.state_file)?;

        let job = state.jobs[idx].clone();
        eprintln!(
            "  ↓ 开始/续传下载: {}  ->  {}",
            job.file_name,
            job.local_path().display()
        );

        let mut cmd = Command::new(&cfg.aria2_bin);
        cmd.arg("--continue=true")
            .arg("--auto-file-renaming=false")
            .arg("--allow-overwrite=false")
            .arg(format!("--file-allocation={}", cfg.file_allocation))
            .arg(format!("--disk-cache={}", cfg.disk_cache))
            .arg(format!("--split={}", cfg.split.max(1)))
            .arg(format!("--max-connection-per-server={}", cfg.max_conn.max(1)))
            .arg(format!("--retry-wait={}", cfg.retry_wait_secs))
            .arg("--max-tries=5")
            .arg("--summary-interval=2")
            .arg("--console-log-level=notice")
            .arg(format!("--user-agent={}", cfg.user_agent))
            .arg(format!("--save-session={}", cfg.session_file.display()))
            .arg("--save-session-interval=15")
            .arg(format!("--dir={}", job.out_dir))
            .arg(format!("--out={}", job.file_name))
            .arg(&job.download_url)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        let mut child = cmd.spawn()?;
        let interrupted;
        let status = tokio::select! {
            res = child.wait() => {
                interrupted = false;
                res?
            }
            _ = tokio::signal::ctrl_c() => {
                interrupted = true;
                let _ = child.kill().await;
                let _ = child.wait().await;
                std::process::ExitStatus::default()
            }
        };

        if interrupted {
            state.jobs[idx].status = JobStatus::Paused;
            state.jobs[idx].last_error = Some("interrupted by Ctrl+C (resumable)".to_string());
            state.jobs[idx].updated_at = unix_now();
            state.save(&cfg.state_file)?;
            eprintln!(
                "\n  ⏸ 已暂停并保存进度。稍后运行 `touchgal resume` 即可自动刷新直链并断点续传。"
            );
            return Ok(true);
        }

        if status.success() || state.jobs[idx].is_complete_on_disk() {
            state.jobs[idx].status = JobStatus::Completed;
            state.jobs[idx].last_error = None;
            state.jobs[idx].updated_at = unix_now();
            state.save(&cfg.state_file)?;
            eprintln!("  ✓ 下载完成: {}", state.jobs[idx].local_path().display());
            return Ok(false);
        }

        let code = status.code().unwrap_or(-1);
        last_err = format!("aria2c exited with code {code}");
        state.jobs[idx].last_error = Some(last_err.clone());
        state.jobs[idx].status = JobStatus::Failed;
        state.jobs[idx].updated_at = unix_now();
        state.save(&cfg.state_file)?;
        eprintln!(
            "  ! {last_err}，将在 {}s 后刷新直链并尝试断点续传 ({attempt}/{})...",
            cfg.retry_wait_secs, cfg.max_retries
        );
        if attempt < cfg.max_retries {
            tokio::time::sleep(Duration::from_secs(cfg.retry_wait_secs)).await;
        }
    }

    anyhow::bail!("下载失败 ({}): {}", state.jobs[idx].file_name, last_err);
}

/// Resumes all incomplete jobs in the state file sequentially.
pub async fn resume_all(
    client: &TouchgalClient,
    cfg: &Aria2Config,
    watch: bool,
) -> anyhow::Result<()> {
    loop {
        let mut state = DownloadState::load(&cfg.state_file)?;
        let pending_indices: Vec<usize> = state
            .jobs
            .iter()
            .enumerate()
            .filter_map(|(idx, job)| {
                if job.status == JobStatus::Completed && job.is_complete_on_disk() {
                    None
                } else {
                    Some(idx)
                }
            })
            .collect();

        if pending_indices.is_empty() {
            if watch {
                eprintln!("暂无待续传任务，30s 后复查...");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(30)) => continue,
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                }
            }
            println!("没有待续传的任务（状态文件: {}）", cfg.state_file.display());
            return Ok(());
        }

        eprintln!("待处理/续传任务: {} 个", pending_indices.len());
        let mut any_failed = false;
        for idx in pending_indices {
            match execute_job(client, &mut state, idx, cfg).await {
                Ok(true) => return Ok(()), // Ctrl+C
                Ok(false) => {}
                Err(e) => {
                    any_failed = true;
                    eprintln!("  ✗ {e}");
                }
            }
        }

        if !watch || !any_failed {
            return if any_failed {
                anyhow::bail!("部分任务未完成，可再次运行 `touchgal resume` 继续断点续传")
            } else {
                Ok(())
            };
        }

        eprintln!("存在失败任务，60s 后自动重试...");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_paths_safely() {
        assert_eq!(sanitize_filename("../evil/a:b.rar"), "a_b.rar");
        assert_eq!(sanitize_filename(".."), "download.bin");
        assert_eq!(sanitize_filename("千恋＊万花.part1.rar"), "千恋＊万花.part1.rar");
        assert_eq!(sanitize_dirname("Game/A:B?*"), "Game_A_B__");
    }

    #[test]
    fn job_id_is_stable_and_distinct() {
        let a = make_job_id("5yqBTE", "/a.rar", "/dl", "a.rar");
        let b = make_job_id("5yqBTE", "/a.rar", "/dl", "a.rar");
        let c = make_job_id("5yqBTE", "/b.rar", "/dl", "b.rar");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn detects_url_refresh_needs() {
        let mut job = DownloadJob {
            id: "x".into(),
            game_name: "g".into(),
            unique_id: "12345678".into(),
            patch_id: 1,
            resource_id: 1,
            resource_name: "r".into(),
            platform: "PC".into(),
            share_key: "5yqBTE".into(),
            pan_path: "/a.rar".into(),
            file_name: "a.rar".into(),
            expected_size: 100,
            out_dir: "/tmp".into(),
            download_url: String::new(),
            url_fetched_at: 0,
            status: JobStatus::Pending,
            aria2_gid: None,
            attempts: 0,
            last_error: None,
            updated_at: 0,
        };
        assert!(job.needs_url_refresh(2700, 1000));
        job.download_url = "https://example.com/file".into();
        job.url_fetched_at = 1000;
        assert!(!job.needs_url_refresh(2700, 2000));
        assert!(job.needs_url_refresh(2700, 3700));
        job.last_error = Some("HTTP 403 Forbidden".into());
        assert!(job.needs_url_refresh(2700, 1100));
    }

    #[test]
    fn state_save_load_and_upsert_roundtrip() {
        let dir = std::env::temp_dir().join(format!("touchgal-test-{}", unix_now()));
        let path = dir.join("downloads.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut state = DownloadState::default();
        let job = DownloadJob {
            id: make_job_id("k", "/f.rar", "/tmp", "f.rar"),
            game_name: "Test".into(),
            unique_id: "a555829b".into(),
            patch_id: 637,
            resource_id: 10,
            resource_name: "Official".into(),
            platform: "Windows".into(),
            share_key: "k".into(),
            pan_path: "/f.rar".into(),
            file_name: "f.rar".into(),
            expected_size: 1234,
            out_dir: "/tmp".into(),
            download_url: "https://example.com/f".into(),
            url_fetched_at: 42,
            status: JobStatus::Pending,
            aria2_gid: None,
            attempts: 0,
            last_error: None,
            updated_at: 42,
        };
        let i1 = state.upsert_job(job.clone());
        let i2 = state.upsert_job(job);
        assert_eq!(i1, i2);
        assert_eq!(state.jobs.len(), 1);

        state.save(&path).unwrap();
        let loaded = DownloadState::load(&path).unwrap();
        assert_eq!(loaded.jobs.len(), 1);
        assert_eq!(loaded.jobs[0].share_key, "k");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
