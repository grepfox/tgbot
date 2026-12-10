use crate::state::{AppState, MirrorSource, MirrorTask};
use crate::utils::{
    attachment, download_telegram_file, escape_html, fmt_bytes, fmt_eta, fmt_speed, safe_edit_message,
    zip_path, InTopic,
};
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use teloxide::prelude::*;
use teloxide::types::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message, ParseMode};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;
use url::Url;

const MAX_WORKERS: usize = 4;
/// How often a progress message is edited at most.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(4);

/// The Drive folder mirrors are uploaded to.
pub const DRIVE_DIR: &str = "drive:tgbot/";
/// rclone flags for Google Drive transfers: big chunks, a gentle request rate, retries.
pub const DRIVE_FLAGS: &[&str] = &[
    "--drive-chunk-size",
    "64M",
    "--tpslimit",
    "10",
    "--tpslimit-burst",
    "10",
    "--drive-pacer-min-sleep",
    "100ms",
    "--drive-acknowledge-abuse",
    "--low-level-retries",
    "10",
    "--retries",
    "5",
];

fn regex(re: &str) -> Regex {
    Regex::new(re).unwrap()
}

pub fn extract_gdrive_info(url: &str) -> (Option<String>, bool) {
    static FOLDER: LazyLock<Regex> = LazyLock::new(|| regex(r"/folders/([a-zA-Z0-9_-]+)"));
    static ID: LazyLock<Regex> = LazyLock::new(|| regex(r"id=([a-zA-Z0-9_-]+)"));
    static FILE: LazyLock<Regex> = LazyLock::new(|| regex(r"/file/d/([a-zA-Z0-9_-]+)"));
    static QUERY_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"[?&]id=([a-zA-Z0-9_-]+)"));
    let first = |re: &Regex| re.captures(url).map(|c| c[1].to_string());

    if let Some(id) = first(&FOLDER) {
        return (Some(id), true);
    }
    if url.contains("drive.google.com/drive/folders/") {
        if let Some(id) = first(&ID) {
            return (Some(id), true);
        }
    }
    (first(&FILE).or_else(|| first(&QUERY_ID)), false)
}

/// The URL-decoded last path segment of `url`, if there is one.
fn last_segment(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let seg = parsed.path_segments()?.next_back()?;
    if seg.is_empty() {
        return None;
    }
    urlencoding::decode(seg).ok().map(|s| s.into_owned())
}

/// The file name in a `Content-Disposition` header.
fn content_disposition_name(cd: &str) -> Option<String> {
    static EXTENDED: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)filename\*=(?:UTF-8''|)([^;]+)"#));
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)filename=([^;]+)"#));

    if let Some(caps) = EXTENDED.captures(cd) {
        if let Ok(decoded) = urlencoding::decode(caps[1].trim().trim_matches('"')) {
            return Some(decoded.into_owned());
        }
    }
    PLAIN.captures(cd).map(|caps| caps[1].trim().trim_matches('"').to_string())
}

pub async fn resolve_download_filename(client: &reqwest::Client, url_str: &str) -> String {
    if let Ok(resp) = client.head(url_str).timeout(Duration::from_secs(10)).send().await {
        let cd = resp.headers().get("content-disposition").and_then(|v| v.to_str().ok());
        if let Some(name) = cd.and_then(content_disposition_name).or_else(|| last_segment(resp.url().as_str())) {
            return name;
        }
    }
    last_segment(url_str).unwrap_or_else(|| format!("download_{}", chrono::Utc::now().timestamp()))
}

/// Where a task's files are downloaded; the worker deletes it when the task ends.
fn task_dir(task_id: &str) -> PathBuf {
    PathBuf::from("downloads").join(task_id)
}

fn zip_name(name: &str) -> String {
    if name.ends_with(".zip") {
        name.to_string()
    } else {
        format!("{name}.zip")
    }
}

fn cancel_keyboard(task_id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new([[InlineKeyboardButton::callback("Cancel", format!("cancel_{task_id}"))]])
}

pub async fn mirror_cmd(
    bot: &Bot,
    msg: &Message,
    args: &[String],
    state: &AppState,
) -> ResponseResult<()> {
    let target_msg = msg.reply_to_message().unwrap_or(msg);
    let file = attachment(target_msg, "Unknown");

    let caption = msg.caption().unwrap_or_default();
    let do_zip = args.iter().any(|a| a == "-z") || caption.contains("-z");

    let (source, filename, file_size) = match file {
        Some(f) => (MirrorSource::Telegram { file_id: f.file_id }, f.name, f.size),
        None => {
            let Some(url) = args.iter().find(|a| *a != "-z") else {
                bot.send_message(
                    msg.chat.id,
                    "Usage: <code>/mirror &lt;URL&gt; [-z]</code>\n\
                     Or reply to a file/document/video/photo with <code>/mirror [-z]</code>",
                )
                .in_topic(msg)
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            };
            (MirrorSource::Url(url.clone()), "Unknown".to_string(), 0)
        }
    };

    let task_id = uuid::Uuid::new_v4().to_string()[..8].to_string();
    let active = state.active_count.load(Ordering::SeqCst);

    let zip_note = if do_zip { "  |  Zip: ON" } else { "" };
    let initial_text = if active < MAX_WORKERS {
        format!("Starting mirror...{zip_note}")
    } else {
        format!("Added to queue\nActive: {active}/{MAX_WORKERS}{zip_note}")
    };

    let status_msg = bot
        .send_message(msg.chat.id, initial_text)
        .in_topic(msg)
        .reply_markup(cancel_keyboard(&task_id))
        .await?;

    let task = MirrorTask {
        task_id: task_id.clone(),
        source,
        filename,
        file_size,
        do_zip,
        user_name: msg.from.as_ref().map_or_else(|| "User".to_string(), |u| u.first_name.clone()),
        user_id: msg.from.as_ref().map_or(0, |u| u.id.0),
        chat_id: msg.chat.id,
        status_msg_id: status_msg.id,
        cancelled: Arc::new(AtomicBool::new(false)),
        start_time: Instant::now(),
        pid: Arc::new(AtomicU32::new(0)),
    };
    state.tasks.write().await.insert(task_id.clone(), task);

    let _ = state.queue_tx.send(task_id).await;
    Ok(())
}

pub async fn cancel_callback(
    bot: &Bot,
    q: &CallbackQuery,
    state: &AppState,
) -> ResponseResult<()> {
    let task_id = q.data.as_deref().unwrap_or_default().strip_prefix("cancel_").unwrap_or_default();
    let task = state.tasks.read().await.get(task_id).cloned();

    let Some(task) = task else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Task not found or already finished.")
            .await;
        return Ok(());
    };
    if q.from.id.0 != task.user_id {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("You didn't start this task!")
            .show_alert(true)
            .await;
        return Ok(());
    }

    let _ = bot.answer_callback_query(q.id.clone()).text("Task cancelled!").await;
    task.cancelled.store(true, Ordering::SeqCst);

    let pid = task.pid.load(Ordering::SeqCst);
    if pid != 0 {
        let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).output().await;
    }

    safe_edit_message(bot, task.chat_id, task.status_msg_id, "Task Cancelled by user!", None, None).await;
    Ok(())
}

/// View and download buttons for a file in [`DRIVE_DIR`], or a single "Open Link"
/// button when the link isn't a Drive file link. `None` if rclone gave no link.
pub async fn drive_link_keyboard(name: &str) -> Option<InlineKeyboardMarkup> {
    let out = Command::new("rclone").args(["link", &format!("{DRIVE_DIR}{name}")]).output().await.ok()?;
    let link = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let view = Url::parse(&link).ok()?;

    let Some(file_id) = link.split("/file/d/").nth(1).and_then(|rest| rest.split('/').next()) else {
        return Some(InlineKeyboardMarkup::new([[InlineKeyboardButton::url("Open Link", view)]]));
    };
    let download = Url::parse(&format!("https://drive.google.com/uc?export=download&id={file_id}")).ok()?;
    Some(InlineKeyboardMarkup::new([[
        InlineKeyboardButton::url("👁 View File", view),
        InlineKeyboardButton::url("⬇️ Download File", download),
    ]]))
}

async fn generate_link_and_finish(bot: &Bot, task: &MirrorTask) {
    safe_edit_message(bot, task.chat_id, task.status_msg_id, "Status: Generating public links...", None, None)
        .await;

    let keyboard = drive_link_keyboard(&task.filename).await;
    let mut text = format!(
        "Mirror Complete!\n\nFile: <code>{}</code>\nTime Taken: {}",
        escape_html(&task.filename),
        fmt_eta(task.start_time.elapsed().as_secs())
    );
    if keyboard.is_none() {
        text.push_str("\n\n<i>Note: Could not generate public link.</i>");
    }
    safe_edit_message(bot, task.chat_id, task.status_msg_id, &text, keyboard, Some(ParseMode::Html)).await;
}

/// The progress message: file, owner, a bar, then the `rows` (processed, speed, ETA...).
fn progress_text(task: &MirrorTask, label: &str, name: &str, pct: u64, rows: &[String]) -> String {
    let filled = (pct / 10).min(10) as usize;
    let bar = format!("{}{}", "●".repeat(filled), "○".repeat(10 - filled));
    let mut lines = vec![
        format!("<b>{}:</b> <code>{}</code>", escape_html(label), escape_html(name)),
        String::new(),
        format!("Task By {} ( #ID{} )", escape_html(&task.user_name), task.user_id),
        format!("┣ [{bar}] {pct}%"),
    ];
    for (i, row) in rows.iter().enumerate() {
        let branch = if i + 1 == rows.len() { "┗" } else { "┣" };
        lines.push(format!("{branch} {row}"));
    }
    lines.join("\n")
}

/// The progress message for an rclone `stats` log entry.
fn rclone_status_text(task: &MirrorTask, label: &str, action: &str, stats: &Value) -> String {
    let int = |key: &str| stats.get(key).and_then(Value::as_u64).unwrap_or(0);
    let float = |key: &str| stats.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let (done, total) = (int("bytes"), int("totalBytes"));
    let pct = if total > 0 { (done as f64 / total as f64 * 100.0) as u64 } else { 0 };

    let mut rows = vec![
        format!("Processed → {} of {}", fmt_bytes(done), fmt_bytes(total)),
        format!("Status → {}", escape_html(action)),
    ];
    let (speed, upload_speed) = (float("speed"), float("uploadSpeed"));
    if upload_speed > 0.0 {
        rows.push(format!("Download → {}", fmt_speed(speed)));
        rows.push(format!("Upload → {}", fmt_speed(upload_speed)));
    } else {
        rows.push(format!("Speed → {}", fmt_speed(speed)));
    }
    rows.push(format!("ETA → {}", fmt_eta(int("eta"))));
    progress_text(task, label, &task.filename, pct, &rows)
}

/// Run a download or upload process and show its progress in the status message.
/// `progress` turns an output line into the status text, or `None` for other lines.
/// The process's pid is stored in the task so Cancel can kill it.
/// Returns whether the process succeeded.
async fn run_with_progress(
    mut cmd: Command,
    progress_on_stderr: bool,
    task: &MirrorTask,
    bot: &Bot,
    progress: impl Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    // Read every piped stream, or a full pipe blocks the process (see run_rclone).
    if progress_on_stderr {
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    task.pid.store(child.id().unwrap_or(0), Ordering::SeqCst);

    let output: Box<dyn AsyncRead + Unpin + Send> = if progress_on_stderr {
        Box::new(child.stderr.take().ok_or("Failed to capture stderr")?)
    } else {
        Box::new(child.stdout.take().ok_or("Failed to capture stdout")?)
    };
    let mut lines = BufReader::new(output).lines();
    let keyboard = cancel_keyboard(&task.task_id);
    let mut last_update = Instant::now();

    while let Ok(Some(line)) = lines.next_line().await {
        if task.is_cancelled() {
            let _ = child.kill().await;
            break;
        }
        if last_update.elapsed() < PROGRESS_INTERVAL {
            continue;
        }
        if let Some(text) = progress(&line) {
            last_update = Instant::now();
            safe_edit_message(
                bot,
                task.chat_id,
                task.status_msg_id,
                &text,
                Some(keyboard.clone()),
                Some(ParseMode::Html),
            )
            .await;
        }
    }

    let status = child.wait().await.map_err(|e| e.to_string())?;
    task.pid.store(0, Ordering::SeqCst);
    Ok(status.success())
}

/// Run an rclone transfer (`copy ...`) with [`DRIVE_FLAGS`], showing its progress.
async fn run_rclone(args: &[&str], task: &MirrorTask, bot: &Bot, label: &str, action: &str) -> Result<bool, String> {
    // Show the new stage right away, so the message doesn't stay on the previous
    // stage's last update (e.g. a download at 99%) until the first stats line.
    let start = serde_json::json!({ "totalBytes": task.file_size });
    safe_edit_message(
        bot,
        task.chat_id,
        task.status_msg_id,
        &rclone_status_text(task, label, action, &start),
        Some(cancel_keyboard(&task.task_id)),
        Some(ParseMode::Html),
    )
    .await;

    // With --use-json-log rclone writes its logs, stats included, to stderr. Reading
    // stderr also keeps the pipe drained: when nobody reads it, the pipe fills up and
    // rclone blocks on its next log line, stalling the transfer for good.
    let mut cmd = Command::new("rclone");
    cmd.args(args)
        .args(DRIVE_FLAGS)
        .args(["--use-json-log", "--log-level", "INFO", "--stats", "1s"]);
    run_with_progress(cmd, true, task, bot, |line| {
        let entry: Value = serde_json::from_str(line).ok()?;
        if entry.get("level")?.as_str()? != "info" {
            return None;
        }
        Some(rclone_status_text(task, label, action, entry.get("stats")?))
    })
    .await
}

/// Download `url` into `dl_dir/out_name` with aria2c, showing its progress.
async fn run_aria2c(
    url: &str,
    dl_dir: &Path,
    out_name: &str,
    label: &str,
    task: &MirrorTask,
    bot: &Bot,
) -> Result<bool, String> {
    static PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"\[#\w+\s+([\d.]+\w+)/([\d.]+\w+)\((\d+)%\)(?:[^\]]*DL:([\d.]+\w+))?(?:[^\]]*ETA:(\S+))?\]")
    });

    let mut cmd = Command::new("aria2c");
    cmd.arg(url).arg("--dir").arg(dl_dir).args([
        "--out",
        out_name,
        "--file-allocation=none",
        "--console-log-level=notice",
        "--summary-interval=1",
        "--max-connection-per-server=8",
        "--split=8",
        "--connect-timeout=15",
        "--timeout=30",
        "--max-tries=3",
        "--retry-wait=2",
    ]);
    run_with_progress(cmd, false, task, bot, |line| {
        let caps = PROGRESS.captures(line)?;
        let get = |i: usize, default: &'static str| caps.get(i).map_or(default, |m| m.as_str());
        let rows = [
            format!("Processed → {} of {}", get(1, "0"), get(2, "0")),
            "Status → Downloading".to_string(),
            format!("Speed → {}/s", get(4, "N/A")),
            format!("ETA → {}", get(5, "N/A")),
        ];
        Some(progress_text(task, label, out_name, get(3, "0").parse().unwrap_or(0), &rows))
    })
    .await
}

/// Run a quick rclone command; whether it succeeded.
async fn rclone_ok(args: &[&str]) -> bool {
    Command::new("rclone").args(args).output().await.is_ok_and(|o| o.status.success())
}

/// After a download: whether to go on. False if the task was cancelled, or if the
/// download failed, in which case `error` is shown.
async fn download_ok(bot: &Bot, task: &MirrorTask, ok: bool, error: &str) -> bool {
    if task.is_cancelled() {
        return false;
    }
    if !ok {
        safe_edit_message(bot, task.chat_id, task.status_msg_id, error, None, None).await;
    }
    ok
}

/// Zip `src` if asked, upload it to Drive as `name` and show the links.
async fn upload_and_finish(
    bot: &Bot,
    task: &mut MirrorTask,
    src: PathBuf,
    name: String,
    label: &str,
    zip: bool,
) -> Result<(), String> {
    let (src, name) = if zip {
        safe_edit_message(bot, task.chat_id, task.status_msg_id, "Status: Zipping...", None, None).await;
        let name = zip_name(&name);
        let zip_file = name.clone();
        let zipped = tokio::task::spawn_blocking(move || zip_path(&src, &zip_file))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        (zipped, name)
    } else {
        (src, name)
    };

    task.filename = name;
    let uploaded = run_rclone(&["copy", src.to_str().unwrap_or("."), DRIVE_DIR], task, bot, label, "Uploading to Drive").await?;
    if task.is_cancelled() {
        return Ok(());
    }
    if uploaded {
        generate_link_and_finish(bot, task).await;
    } else {
        safe_edit_message(bot, task.chat_id, task.status_msg_id, "Error: Failed to upload to Drive.", None, None).await;
    }
    Ok(())
}

/// Copy a Drive file into [`DRIVE_DIR`] on Drive's side; it is only downloaded to be zipped.
async fn mirror_drive_file(bot: &Bot, task: &mut MirrorTask, file_id: &str, dl_dir: &Path) -> Result<(), String> {
    safe_edit_message(bot, task.chat_id, task.status_msg_id, "Copying file to Drive...", None, None).await;

    let tmp_remote = format!("{DRIVE_DIR}tmp_{}/", task.task_id);
    if !rclone_ok(&["backend", "copyid", "drive:", file_id, &tmp_remote]).await || task.is_cancelled() {
        rclone_ok(&["purge", &tmp_remote]).await;
        if !task.is_cancelled() {
            safe_edit_message(bot, task.chat_id, task.status_msg_id, "Error: Failed to copy Google Drive file.", None, None)
                .await;
        }
        return Ok(());
    }

    let listing = Command::new("rclone").args(["lsjson", &tmp_remote]).output().await.ok();
    let real_name = listing
        .and_then(|out| serde_json::from_slice::<Vec<Value>>(&out.stdout).ok())
        .and_then(|items| items.first()?.get("Name")?.as_str().map(str::to_string));
    task.filename = real_name.unwrap_or_else(|| format!("file_{file_id}"));

    if task.do_zip {
        tokio::fs::create_dir_all(dl_dir).await.map_err(|e| e.to_string())?;
        let downloaded =
            run_rclone(&["copy", &tmp_remote, dl_dir.to_str().unwrap_or(".")], task, bot, "Filename", "Downloading for zip")
                .await?;
        rclone_ok(&["purge", &tmp_remote]).await;
        if !download_ok(bot, task, downloaded, "Error: Failed to download for zipping.").await {
            return Ok(());
        }
        let name = task.filename.clone();
        return upload_and_finish(bot, task, dl_dir.join(&name), name, "Filename", true).await;
    }

    let src = format!("{tmp_remote}{}", task.filename);
    let dst = format!("{DRIVE_DIR}{}", task.filename);
    let moved = rclone_ok(&["moveto", &src, &dst, "--drive-acknowledge-abuse"]).await;
    rclone_ok(&["purge", &tmp_remote]).await;
    if task.is_cancelled() {
        return Ok(());
    }
    if moved {
        generate_link_and_finish(bot, task).await;
    } else {
        safe_edit_message(bot, task.chat_id, task.status_msg_id, "Error: Failed to move file to final location.", None, None)
            .await;
    }
    Ok(())
}

pub async fn process_mirror(bot: &Bot, state: &AppState, task_id: &str) -> Result<(), String> {
    let mut task = state.tasks.read().await.get(task_id).cloned().ok_or("Task not found")?;
    if task.is_cancelled() {
        return Ok(());
    }
    let dl_dir = task_dir(task_id);
    let zip = task.do_zip;

    let url = match task.source.clone() {
        MirrorSource::Url(url) => url,
        MirrorSource::Telegram { file_id } => {
            safe_edit_message(
                bot,
                task.chat_id,
                task.status_msg_id,
                "Status: Fetching file details from Telegram...",
                None,
                None,
            )
            .await;
            tokio::fs::create_dir_all(&dl_dir).await.map_err(|e| e.to_string())?;
            let local_path = dl_dir.join(&task.filename);
            download_telegram_file(bot, state, &file_id, &local_path)
                .await
                .map_err(|e| format!("Telegram file transfer failed: {e}"))?;
            if task.is_cancelled() {
                return Ok(());
            }
            let name = task.filename.clone();
            return upload_and_finish(bot, &mut task, local_path, name, "Filename", zip).await;
        }
    };

    if url.to_lowercase().starts_with("magnet:") {
        tokio::fs::create_dir_all(&dl_dir).await.map_err(|e| e.to_string())?;
        safe_edit_message(
            bot,
            task.chat_id,
            task.status_msg_id,
            "Starting aria2c...",
            Some(cancel_keyboard(&task.task_id)),
            None,
        )
        .await;

        let ok = run_aria2c(&url, &dl_dir, "torrent_data", "Torrent", &task, bot).await?;
        if !download_ok(bot, &task, ok, "Error: aria2c download failed.").await {
            return Ok(());
        }
        let mut name = task.task_id.clone();
        if let Ok(mut entries) = tokio::fs::read_dir(&dl_dir).await {
            if let Ok(Some(entry)) = entries.next_entry().await {
                name = entry.file_name().to_string_lossy().into_owned();
            }
        }
        return upload_and_finish(bot, &mut task, dl_dir, name, "Torrent", zip).await;
    }

    if let (Some(file_id), is_folder) = extract_gdrive_info(&url) {
        if !is_folder {
            return mirror_drive_file(bot, &mut task, &file_id, &dl_dir).await;
        }
        let folder_name = format!("Folder_{file_id}");
        let local_folder = dl_dir.join(&folder_name);
        tokio::fs::create_dir_all(&local_folder).await.map_err(|e| e.to_string())?;
        task.filename = folder_name.clone();

        let args = ["copy", "drive:", local_folder.to_str().unwrap_or("."), "--drive-root-folder-id", &file_id];
        let ok = run_rclone(&args, &task, bot, "Foldername", "Downloading Folder").await?;
        if !download_ok(bot, &task, ok, "Error: Failed to download Google Drive folder.").await {
            return Ok(());
        }
        return upload_and_finish(bot, &mut task, local_folder, folder_name, "Foldername", true).await;
    }

    // OPLUS downloadCheck links only redirect to the file when asked with the OTA
    // client's header; other links come back unchanged.
    let url = super::oos::resolve_ota_url(&url).await.map_err(|e| format!("OTA link: {e}"))?;
    let name = resolve_download_filename(&state.http_client, &url).await;
    tokio::fs::create_dir_all(&dl_dir).await.map_err(|e| e.to_string())?;
    task.filename = name.clone();

    let ok = run_aria2c(&url, &dl_dir, &name, "Filename", &task, bot).await?;
    if !download_ok(bot, &task, ok, "Error: Download failed.").await {
        return Ok(());
    }
    upload_and_finish(bot, &mut task, dl_dir.join(&name), name, "Filename", zip).await
}

pub fn start_mirror_workers(bot: Bot, state: AppState, rx: tokio::sync::mpsc::Receiver<String>) {
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..MAX_WORKERS {
        let (bot, state, rx) = (bot.clone(), state.clone(), rx.clone());
        tokio::spawn(async move {
            loop {
                let Some(task_id) = rx.lock().await.recv().await else {
                    break;
                };

                state.active_count.fetch_add(1, Ordering::SeqCst);
                let res = process_mirror(&bot, &state, &task_id).await;
                state.active_count.fetch_sub(1, Ordering::SeqCst);

                // Done, failed or cancelled: the downloaded files aren't needed anymore.
                let _ = tokio::fs::remove_dir_all(task_dir(&task_id)).await;
                let task = state.tasks.write().await.remove(&task_id);
                if let (Err(e), Some(task)) = (res, task) {
                    safe_edit_message(
                        &bot,
                        task.chat_id,
                        task.status_msg_id,
                        &format!("Error: <code>{}</code>", escape_html(&e)),
                        None,
                        Some(ParseMode::Html),
                    )
                    .await;
                }
            }
        });
    }
}
