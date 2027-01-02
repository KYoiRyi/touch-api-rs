//! Lightweight zero-extra-dep interactive TUI with automatic plain-CLI fallback.
//!
//! Uses POSIX `termios` + ANSI escape sequences (`libc` only — no `crossterm` or
//! `ratatui` bloat, compiles cleanly on both Linux and `aarch64-apple-ios`).
//! Whenever `stdin`/`stdout` is not a TTY, `TERM=dumb`, `--plain` is set, or raw
//! mode fails to initialize, it automatically falls back to a plain numbered CLI
//! prompt so it always works over SSH or minimal mobile terminals.

use crate::aria2::{
    self, make_job_id, sanitize_dirname, Aria2Config, DownloadJob, DownloadState, JobStatus,
};
use std::collections::BTreeMap;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use touchgal_core::models::PatchResource;
use touchgal_core::{resource, search, TouchgalClient};

#[derive(Debug, Clone)]
pub struct MenuItem {
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuOutcome {
    Selected(usize),
    Back,
    Quit,
}

fn format_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return "未知大小".to_string();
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

pub fn prompt_line(prompt: &str) -> io::Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    let n = io::stdin().lock().read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_string()))
}

/// Interactive menu selector: tries lightweight ANSI TUI first, falls back to plain CLI.
pub fn select_menu(
    title: &str,
    subtitle: &str,
    items: &[MenuItem],
    force_plain: bool,
) -> MenuOutcome {
    if items.is_empty() {
        return MenuOutcome::Back;
    }
    let can_tui = !force_plain
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true);

    if can_tui {
        if let Ok(outcome) = select_menu_tui(title, subtitle, items) {
            return outcome;
        }
    }
    select_menu_plain(title, subtitle, items)
}

fn select_menu_plain(title: &str, subtitle: &str, items: &[MenuItem]) -> MenuOutcome {
    println!("\n=== {title} ===");
    if !subtitle.is_empty() {
        println!("{subtitle}");
    }
    for (i, item) in items.iter().enumerate() {
        if item.detail.is_empty() {
            println!("  {:>2}. {}", i + 1, item.label);
        } else {
            println!("  {:>2}. {}  ({})", i + 1, item.label, item.detail);
        }
    }
    loop {
        let prompt = format!("选择编号 [1-{}]，b 返回，q 退出 > ", items.len());
        match prompt_line(&prompt) {
            Ok(None) => return MenuOutcome::Quit,
            Ok(Some(raw)) => {
                let s = raw.trim().to_ascii_lowercase();
                if s == "q" || s == "quit" || s == "0" {
                    return MenuOutcome::Quit;
                }
                if s == "b" || s == "back" || s.is_empty() {
                    return MenuOutcome::Back;
                }
                if let Ok(num) = s.parse::<usize>() {
                    if (1..=items.len()).contains(&num) {
                        return MenuOutcome::Selected(num - 1);
                    }
                }
                println!("无效输入，请输入 1-{}、b 或 q。", items.len());
            }
            Err(_) => return MenuOutcome::Quit,
        }
    }
}

#[cfg(unix)]
struct RawModeGuard {
    fd: libc::c_int,
    orig: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = orig;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = write!(io::stdout(), "\x1b[?25l");
        let _ = io::stdout().flush();
        Ok(Self { fd, orig })
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = write!(io::stdout(), "\x1b[?25h\x1b[0m\r\n");
        let _ = io::stdout().flush();
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.orig);
        }
    }
}

#[cfg(unix)]
fn terminal_rows() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ as _, &mut ws) };
    if rc == 0 && ws.ws_row > 0 {
        ws.ws_row as usize
    } else {
        24
    }
}

#[cfg(unix)]
fn read_key() -> io::Result<Key> {
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 1];
    if stdin.read(&mut buf)? == 0 {
        return Ok(Key::CtrlC);
    }
    match buf[0] {
        3 => Ok(Key::CtrlC),
        13 | 10 => Ok(Key::Enter),
        b'k' | b'K' => Ok(Key::Up),
        b'j' | b'J' => Ok(Key::Down),
        b'g' => Ok(Key::Home),
        b'G' => Ok(Key::End),
        b'b' | b'B' | 127 | 8 => Ok(Key::Back),
        b'q' | b'Q' => Ok(Key::Quit),
        27 => {
            // Try reading escape sequence bytes quickly using poll.
            let mut pfd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
            if ready <= 0 {
                return Ok(Key::Back);
            }
            let mut b2 = [0u8; 1];
            if stdin.read(&mut b2)? == 0 {
                return Ok(Key::Back);
            }
            if b2[0] == b'[' || b2[0] == b'O' {
                let ready2 = unsafe { libc::poll(&mut pfd, 1, 25) };
                if ready2 <= 0 {
                    return Ok(Key::Back);
                }
                let mut b3 = [0u8; 1];
                if stdin.read(&mut b3)? == 0 {
                    return Ok(Key::Back);
                }
                match b3[0] {
                    b'A' => Ok(Key::Up),
                    b'B' => Ok(Key::Down),
                    b'H' => Ok(Key::Home),
                    b'F' => Ok(Key::End),
                    b'5' | b'6' => {
                        let _ = stdin.read(&mut [0u8; 1]); // trailing '~'
                        if b3[0] == b'5' {
                            Ok(Key::PageUp)
                        } else {
                            Ok(Key::PageDown)
                        }
                    }
                    _ => Ok(Key::Other),
                }
            } else {
                Ok(Key::Other)
            }
        }
        _ => Ok(Key::Other),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Back,
    Quit,
    CtrlC,
    Other,
}

#[cfg(unix)]
fn select_menu_tui(title: &str, subtitle: &str, items: &[MenuItem]) -> io::Result<MenuOutcome> {
    let _guard = RawModeGuard::enter()?;
    let mut selected: usize = 0;
    let mut offset: usize = 0;

    loop {
        let rows = terminal_rows();
        let header_lines = if subtitle.is_empty() { 2 } else { 3 };
        let footer_lines = 2;
        let visible = rows.saturating_sub(header_lines + footer_lines).max(5);

        if selected < offset {
            offset = selected;
        } else if selected >= offset + visible {
            offset = selected + 1 - visible;
        }

        let mut out = io::stdout().lock();
        write!(out, "\x1b[2J\x1b[H")?;
        write!(out, "\x1b[1;36m{}\x1b[0m\r\n", title)?;
        if !subtitle.is_empty() {
            write!(out, "\x1b[2m{}\x1b[0m\r\n", subtitle)?;
        }
        write!(out, "\r\n")?;

        let end = (offset + visible).min(items.len());
        for (i, item) in items[offset..end].iter().enumerate() {
            let idx = offset + i;
            if idx == selected {
                write!(out, "\x1b[7m> {}", item.label)?;
                if !item.detail.is_empty() {
                    write!(out, "  \x1b[0m\x1b[7;2m({})\x1b[0m", item.detail)?;
                } else {
                    write!(out, "\x1b[0m")?;
                }
                write!(out, "\r\n")?;
            } else {
                write!(out, "  {}", item.label)?;
                if !item.detail.is_empty() {
                    write!(out, "  \x1b[2m({})\x1b[0m", item.detail)?;
                }
                write!(out, "\r\n")?;
            }
        }
        if items.len() > visible {
            write!(
                out,
                "\r\n\x1b[2m[{}/{}] ↑/↓/j/k 移动  PgUp/PgDn 翻页  Enter 选择  b/Esc 返回  q 退出\x1b[0m",
                selected + 1,
                items.len()
            )?;
        } else {
            write!(
                out,
                "\r\n\x1b[2m↑/↓/j/k 移动  Enter 选择  b/Esc 返回  q 退出\x1b[0m"
            )?;
        }
        out.flush()?;

        match read_key()? {
            Key::Up => {
                selected = if selected == 0 {
                    items.len() - 1
                } else {
                    selected - 1
                };
            }
            Key::Down => {
                selected = (selected + 1) % items.len();
            }
            Key::PageUp => {
                selected = selected.saturating_sub(visible);
            }
            Key::PageDown => {
                selected = (selected + visible).min(items.len() - 1);
            }
            Key::Home => selected = 0,
            Key::End => selected = items.len() - 1,
            Key::Enter => return Ok(MenuOutcome::Selected(selected)),
            Key::Back => return Ok(MenuOutcome::Back),
            Key::Quit | Key::CtrlC => return Ok(MenuOutcome::Quit),
            Key::Other => {}
        }
    }
}

#[cfg(not(unix))]
fn select_menu_tui(_title: &str, _subtitle: &str, _items: &[MenuItem]) -> io::Result<MenuOutcome> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "raw-mode TUI unsupported on this platform",
    ))
}

/// Groups official resources by platform label.
pub fn group_resources_by_platform(resources: &[PatchResource]) -> Vec<(String, Vec<PatchResource>)> {
    let mut map: BTreeMap<String, Vec<PatchResource>> = BTreeMap::new();
    for res in resources {
        if res.platform.is_empty() {
            map.entry("未标注".to_string())
                .or_default()
                .push(res.clone());
        } else {
            for p in &res.platform {
                let key = if p.trim().is_empty() {
                    "未标注".to_string()
                } else {
                    p.trim().to_string()
                };
                map.entry(key).or_default().push(res.clone());
            }
        }
    }
    map.into_iter().collect()
}

fn summarize_resource(res: &PatchResource, official_only: bool) -> String {
    let links: Vec<_> = res
        .links
        .iter()
        .filter(|l| !official_only || l.storage == resource::STORAGE_TOUCHGAL)
        .collect();
    let sizes: Vec<&str> = links
        .iter()
        .map(|l| l.size.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    let size_text = if sizes.is_empty() {
        "-".to_string()
    } else {
        sizes.join("/")
    };
    let lang = if res.language.is_empty() {
        "-".to_string()
    } else {
        res.language.join(",")
    };
    let uploader = res
        .user
        .as_ref()
        .map(|u| format!(" · {}", u.name))
        .unwrap_or_default();
    format!("语言:{lang} · {size_text} · dl:{}{uploader}", res.download)
}

pub async fn run_interactive_flow(
    client: &TouchgalClient,
    base_cfg: &Aria2Config,
    initial_query: Option<String>,
    force_plain: bool,
    official_only: bool,
) -> anyhow::Result<()> {
    let mut next_query = initial_query;

    loop {
        let query_text = match next_query.take() {
            Some(q) if !q.trim().is_empty() => q,
            _ => match prompt_line("\n输入游戏名（q 退出）> ")? {
                None => return Ok(()),
                Some(s) if s.is_empty() => continue,
                Some(s) if s.eq_ignore_ascii_case("q") => return Ok(()),
                Some(s) => s,
            },
        };

        eprintln!("正在搜索: {query_text} ...");
        let query = search::SearchQuery::keyword(&query_text).with_limit(20);
        let hits = match search::search(client, &query).await {
            Ok(h) => h,
            Err(e) => {
                eprintln!("搜索失败: {e}");
                continue;
            }
        };
        if hits.galgames.is_empty() {
            eprintln!("未找到与 \"{query_text}\" 匹配的游戏，请换个关键词重试。");
            continue;
        }

        let game_items: Vec<MenuItem> = hits
            .galgames
            .iter()
            .map(|g| {
                let rating = g
                    .average_rating
                    .map(|r| format!("{r:.1}"))
                    .unwrap_or_else(|| "-".to_string());
                MenuItem {
                    label: g.name.clone(),
                    detail: format!(
                        "评分:{rating} · 资源:{} · dl:{} · {}",
                        g.count.resource, g.download, g.unique_id
                    ),
                }
            })
            .collect();

        let game_idx = match select_menu(
            &format!("搜索结果: {query_text}"),
            &format!("共 {} 条，展示前 {} 条", hits.total, hits.galgames.len()),
            &game_items,
            force_plain,
        ) {
            MenuOutcome::Selected(i) => i,
            MenuOutcome::Back => continue,
            MenuOutcome::Quit => return Ok(()),
        };
        let game = &hits.galgames[game_idx];

        eprintln!("正在获取「{}」的官方资源列表...", game.name);
        let all_resources = match resource::list(client, game.id).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("获取资源失败: {e}");
                continue;
            }
        };
        let filtered = if official_only {
            resource::official_resources(&all_resources)
        } else {
            all_resources
        };
        if filtered.is_empty() {
            eprintln!("「{}」暂无标注官方 (storage=touchgal) 的资源。", game.name);
            continue;
        }

        // Platform submenu loop.
        let groups = group_resources_by_platform(&filtered);
        let platform_items: Vec<MenuItem> = groups
            .iter()
            .map(|(plat, list)| MenuItem {
                label: plat.clone(),
                detail: format!("{} 个官方资源", list.len()),
            })
            .collect();

        loop {
            let plat_idx = match select_menu(
                &format!("{} — 选择平台", game.name),
                "已自动过滤为标注官方 (touchgal) 的资源",
                &platform_items,
                force_plain,
            ) {
                MenuOutcome::Selected(i) => i,
                MenuOutcome::Back => break,
                MenuOutcome::Quit => return Ok(()),
            };

            let (plat_name, plat_resources) = &groups[plat_idx];
            let chosen_resource = if plat_resources.len() == 1 {
                &plat_resources[0]
            } else {
                let res_items: Vec<MenuItem> = plat_resources
                    .iter()
                    .map(|r| MenuItem {
                        label: if r.name.is_empty() {
                            format!("资源 #{}", r.id)
                        } else {
                            r.name.clone()
                        },
                        detail: summarize_resource(r, official_only),
                    })
                    .collect();
                match select_menu(
                    &format!("{} / {} — 选择官方资源", game.name, plat_name),
                    "选择后将自动解析官方网盘并交给 aria2 断点下载",
                    &res_items,
                    force_plain,
                ) {
                    MenuOutcome::Selected(i) => &plat_resources[i],
                    MenuOutcome::Back => continue,
                    MenuOutcome::Quit => return Ok(()),
                }
            };

            eprintln!(
                "正在解析官方网盘文件列表: {} [{}] ...",
                chosen_resource.name, plat_name
            );
            let files = match aria2::resolve_resource_pan_files(client, chosen_resource, 4).await {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("解析官方网盘失败: {e}");
                    continue;
                }
            };

            let total_bytes: i64 = files.iter().map(|f| f.size).sum();
            let mut target_dir = base_cfg
                .out_dir
                .join(sanitize_dirname(&game.name))
                .join(sanitize_dirname(plat_name));

            loop {
                let confirm_items = vec![
                    MenuItem {
                        label: "立即开始/续传下载 (aria2)".to_string(),
                        detail: format!(
                            "{} 个文件 · 合计 {} · 保存至 {}",
                            files.len(),
                            format_bytes(total_bytes),
                            target_dir.display()
                        ),
                    },
                    MenuItem {
                        label: "修改下载目录".to_string(),
                        detail: target_dir.display().to_string(),
                    },
                    MenuItem {
                        label: "返回重选平台".to_string(),
                        detail: String::new(),
                    },
                ];

                let subtitle = files
                    .iter()
                    .take(3)
                    .map(|f| format!("{} ({})", f.file_name, format_bytes(f.size)))
                    .collect::<Vec<_>>()
                    .join(" | ");

                match select_menu(
                    &format!("确认下载: {} [{}]", game.name, plat_name),
                    &subtitle,
                    &confirm_items,
                    force_plain,
                ) {
                    MenuOutcome::Selected(0) => {
                        let mut cfg = base_cfg.clone();
                        cfg.out_dir = target_dir.clone();
                        let mut state = DownloadState::load(&cfg.state_file)?;
                        let mut job_indices = Vec::new();
                        let now = aria2::unix_now();
                        for f in &files {
                            let out_dir_str = target_dir.to_string_lossy().to_string();
                            let job = DownloadJob {
                                id: make_job_id(&f.share_key, &f.pan_path, &out_dir_str, &f.file_name),
                                game_name: game.name.clone(),
                                unique_id: game.unique_id.clone(),
                                patch_id: game.id,
                                resource_id: chosen_resource.id,
                                resource_name: chosen_resource.name.clone(),
                                platform: plat_name.clone(),
                                share_key: f.share_key.clone(),
                                pan_path: f.pan_path.clone(),
                                file_name: f.file_name.clone(),
                                expected_size: f.size,
                                out_dir: out_dir_str,
                                download_url: String::new(),
                                url_fetched_at: 0,
                                status: JobStatus::Pending,
                                aria2_gid: None,
                                attempts: 0,
                                last_error: None,
                                updated_at: now,
                            };
                            job_indices.push(state.upsert_job(job));
                        }
                        state.save(&cfg.state_file)?;
                        eprintln!(
                            "已写入 {} 个下载任务到 {}（支持随时 Ctrl+C 后 `touchgal resume` 断点续传）",
                            job_indices.len(),
                            cfg.state_file.display()
                        );
                        for idx in job_indices {
                            match aria2::execute_job(client, &mut state, idx, &cfg).await {
                                Ok(true) => return Ok(()),
                                Ok(false) => {}
                                Err(e) => eprintln!("  ✗ {e}"),
                            }
                        }
                        return Ok(());
                    }
                    MenuOutcome::Selected(1) => {
                        if let Some(new_dir) = prompt_line("输入新的下载目录 > ")? {
                            if !new_dir.is_empty() {
                                target_dir = std::path::PathBuf::from(new_dir);
                            }
                        }
                    }
                    MenuOutcome::Selected(_) | MenuOutcome::Back => break,
                    MenuOutcome::Quit => return Ok(()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_res(id: i64, platforms: &[&str]) -> PatchResource {
        PatchResource {
            id,
            name: format!("res-{id}"),
            section: String::new(),
            unique_id: "a555829b".into(),
            r#type: vec![],
            language: vec!["zh-Hans".into()],
            note: String::new(),
            platform: platforms.iter().map(|s| s.to_string()).collect(),
            emulator_type: vec![],
            model_name: String::new(),
            download: 10,
            links: vec![],
            like_count: 0,
            is_like: false,
            status: 0,
            user_id: 1,
            patch_id: 637,
            created: String::new(),
            user: None,
        }
    }

    #[test]
    fn groups_resources_by_platform() {
        let res = vec![
            fake_res(1, &["windows"]),
            fake_res(2, &["windows", "apk"]),
            fake_res(3, &[]),
        ];
        let groups = group_resources_by_platform(&res);
        let map: BTreeMap<_, _> = groups.into_iter().collect();
        assert_eq!(map["windows"].len(), 2);
        assert_eq!(map["apk"].len(), 1);
        assert_eq!(map["未标注"].len(), 1);
    }
}
