use crate::state::AppState;
use std::fs::File;
use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{
    ChatId, FileId, InlineKeyboardMarkup, LinkPreviewOptions, MessageId, ParseMode, UserId,
};
use teloxide::{ApiError, RequestError};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

pub fn fmt_bytes(b: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = b as f64;
    for unit in units {
        if val < 1024.0 {
            return format!("{:.2} {}", val, unit);
        }
        val /= 1024.0;
    }
    format!("{:.2} PB", val)
}

pub fn fmt_speed(b: f64) -> String {
    format!("{}/s", fmt_bytes(b as u64))
}

pub fn fmt_eta(seconds: u64) -> String {
    if seconds < 60 {
        return format!("{}s", seconds);
    }
    let m = seconds / 60;
    let s = seconds % 60;
    if m < 60 {
        return format!("{}m {}s", m, s);
    }
    let h = m / 60;
    let m = m % 60;
    format!("{}h {}m {}s", h, m, s)
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The text of a message, or the caption of a media message (commands work in both).
pub fn text_of(msg: &Message) -> &str {
    msg.text().or_else(|| msg.caption()).unwrap_or_default()
}

/// The command name and arguments, if `text` is a bot command:
/// `/cos@my_bot 13 IN` gives `("cos", ["13", "IN"])`.
pub fn parse_command(text: &str) -> Option<(&str, std::str::SplitWhitespace<'_>)> {
    let mut parts = text.split_whitespace();
    let name = parts.next()?.strip_prefix('/')?.split('@').next()?;
    Some((name, parts))
}

/// The user who sent the command that `reply` answers. `None` if `reply` doesn't
/// answer a command, or the command came from an anonymous admin or a channel,
/// whose real sender Telegram hides.
pub fn command_sender(reply: &Message) -> Option<UserId> {
    let cmd = reply.reply_to_message()?;
    parse_command(text_of(cmd))?;
    if cmd.sender_chat.is_some() {
        return None;
    }
    cmd.from.as_ref().map(|u| u.id)
}

/// Link previews off, for messages that contain download links.
pub fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

/// Send an edit request, ignoring Telegram's "message is not modified" error (an edit
/// to the same text, e.g. a button pressed twice) and logging any other error.
pub async fn send_edit<T>(req: impl IntoFuture<Output = Result<T, RequestError>>) {
    match req.await {
        Ok(_) | Err(RequestError::Api(ApiError::MessageNotModified)) => {}
        Err(e) => eprintln!("Edit message error: {e}"),
    }
}

pub async fn safe_edit_message(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    text: &str,
    reply_markup: Option<InlineKeyboardMarkup>,
    parse_mode: Option<ParseMode>,
) {
    let mut req = bot.edit_message_text(chat_id, message_id, text);
    if let Some(rm) = reply_markup {
        req = req.reply_markup(rm);
    }
    if let Some(pm) = parse_mode {
        req = req.parse_mode(pm);
    }
    send_edit(req).await;
}

/// A file attached to a message.
pub struct Attachment {
    pub file_id: String,
    pub name: String,
    pub size: u64,
}

/// The document, video, audio or (largest) photo in `msg`. Files without a name are
/// named after their type and id; documents get `doc_default`.
pub fn attachment(msg: &Message, doc_default: &str) -> Option<Attachment> {
    let short = |id: &FileId| id.0.chars().take(6).collect::<String>();
    let (file, name) = if let Some(doc) = msg.document() {
        (&doc.file, doc.file_name.clone().unwrap_or_else(|| doc_default.to_string()))
    } else if let Some(video) = msg.video() {
        let name = video.file_name.clone();
        (&video.file, name.unwrap_or_else(|| format!("video_{}.mp4", short(&video.file.id))))
    } else if let Some(audio) = msg.audio() {
        let name = audio.file_name.clone();
        (&audio.file, name.unwrap_or_else(|| format!("audio_{}.mp3", short(&audio.file.id))))
    } else {
        let photo = msg.photo()?.last()?;
        (&photo.file, format!("photo_{}.jpg", short(&photo.file.id)))
    };
    Some(Attachment { file_id: file.id.to_string(), name, size: file.size as u64 })
}

/// Download a Telegram file to `dest`. With the local Bot API server the file is
/// already on disk inside its container, so it is copied out with `docker cp`.
pub async fn download_telegram_file(
    bot: &Bot,
    state: &AppState,
    file_id: &str,
    dest: &Path,
) -> Result<(), String> {
    let file_path = bot
        .get_file(FileId(file_id.to_string()))
        .await
        .map_err(|e| e.to_string())?
        .path;

    if !state.config.is_local_api() {
        let mut out = tokio::fs::File::create(dest).await.map_err(|e| e.to_string())?;
        return bot.download_file(&file_path, &mut out).await.map_err(|e| e.to_string());
    }

    const DATA_DIR: &str = "/var/lib/telegram-bot-api";
    let container_path = if let Some(idx) = file_path.find(DATA_DIR) {
        file_path[idx..].to_string()
    } else if file_path.starts_with('/') {
        file_path
    } else {
        let token = &state.config.tg_token;
        let prefix = format!("bot{token}/");
        let rel = file_path.find(&prefix).map_or(&file_path[..], |idx| &file_path[idx + prefix.len()..]);
        format!("{DATA_DIR}/{token}/{rel}")
    };

    if Path::new(&container_path).exists() {
        tokio::fs::copy(&container_path, dest).await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    let output = tokio::process::Command::new("docker")
        .args(["cp", &format!("telegram-bot-api:{container_path}")])
        .arg(dest)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("docker cp failed: {}", String::from_utf8_lossy(&output.stderr)));
    }
    Ok(())
}

/// Zip a file or folder next to it as `zip_name`. Blocking: run it with
/// `spawn_blocking`. Files are streamed, so large ones don't have to fit in memory.
pub fn zip_path(src_path: &Path, zip_name: &str) -> std::io::Result<PathBuf> {
    let parent = src_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let zip_path_out = parent.join(zip_name);

    let file = File::create(&zip_path_out)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o755);

    if src_path.is_dir() {
        for entry in WalkDir::new(src_path) {
            let entry = entry?;
            let path = entry.path();
            let name = path
                .strip_prefix(parent)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;

            let name_str = name.to_string_lossy();
            if path.is_file() {
                zip.start_file(name_str, options)?;
                std::io::copy(&mut File::open(path)?, &mut zip)?;
            } else if !name.as_os_str().is_empty() {
                zip.add_directory(name_str, options)?;
            }
        }
    } else {
        let file_name = src_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        zip.start_file(file_name, options)?;
        std::io::copy(&mut File::open(src_path)?, &mut zip)?;
    }

    zip.finish()?;
    Ok(zip_path_out)
}

/// The forum topic a message was sent in, if any. `None` means the General topic
/// or a chat without topics.
pub fn topic_of(msg: &Message) -> Option<teloxide::types::ThreadId> {
    if msg.is_topic_message {
        msg.thread_id
    } else {
        None
    }
}

pub trait TopicPayload {
    fn set_topic(&mut self, thread: teloxide::types::ThreadId);
}

macro_rules! impl_topic_payload {
    ($($p:ty),*) => {$(
        impl TopicPayload for $p {
            fn set_topic(&mut self, thread: teloxide::types::ThreadId) {
                self.message_thread_id = Some(thread);
            }
        }
    )*};
}

impl_topic_payload!(
    teloxide::payloads::SendMessage,
    teloxide::payloads::SendPhoto,
    teloxide::payloads::SendVideo,
    teloxide::payloads::SendDocument,
    teloxide::payloads::SendMediaGroup
);

/// Send a reply into the same forum topic as `msg`, so it doesn't land in General.
pub trait InTopic: Sized {
    fn in_topic(self, msg: &Message) -> Self;
}

impl<R> InTopic for R
where
    R: teloxide::requests::HasPayload,
    R::Payload: TopicPayload,
{
    fn in_topic(mut self, msg: &Message) -> Self {
        if let Some(thread) = topic_of(msg) {
            self.payload_mut().set_topic(thread);
        }
        self
    }
}
