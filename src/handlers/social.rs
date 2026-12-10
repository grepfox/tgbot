use crate::handlers::mirror::{drive_link_keyboard, DRIVE_DIR, DRIVE_FLAGS};
use crate::state::AppState;
use crate::utils::{escape_html, fmt_bytes, fmt_eta, no_preview, safe_edit_message, InTopic};
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;
use teloxide::prelude::*;
use teloxide::types::{
    InputFile, InputMedia, InputMediaPhoto,
    InputMediaVideo, Message, ParseMode, ReplyParameters,
};
use tokio::process::Command;
use url::Url;

// Public instances without JWT/Turnstile auth.
const COBALT_APIS: &[&str] = &["https://cobaltapi.cjs.nz"];

// Embed-fixer hosts that redirect straight to the media file for bot user agents.
const INSTAGRAM_EMBED_HOSTS: &[&str] = &["kkinstagram.com"];

/// Captions are cut to this many characters (Telegram allows 1024, with room left
/// for the header lines).
const CAPTION_MAX: usize = 900;
/// User agent for downloading tweet media.
const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";

fn regex(re: &str) -> Regex {
    Regex::new(re).unwrap()
}

pub fn detect_social_url(text: &str) -> Option<String> {
    static SOCIAL_URL: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"(?i)https?://(?:www\.)?(?:(?:twitter\.com|x\.com)/(?:i/)?\S+/status(?:es)?/\d+|t\.co/\S+|(?:youtube\.com/(?:watch|shorts|live)\S*|youtu\.be/\S+)|(?:instagram\.com|instagr\.am)/(?:p|reel|tv)/[A-Za-z0-9_-]+/?\S*)")
    });
    SOCIAL_URL.find(text).map(|m| m.as_str().to_string())
}

/// `s` cut to `max` characters, with "..." when it was longer.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}...", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Tweet text without its trailing t.co link, runs of spaces turned into line breaks,
/// cut to the caption length.
fn clean_tweet_text(text: &str) -> String {
    static TRAILING_TCO: LazyLock<Regex> = LazyLock::new(|| regex(r"\s*https?://t\.co/[a-zA-Z0-9]+$"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| regex(r" {2,}"));
    let text = TRAILING_TCO.replace(text, "");
    truncate(&SPACES.replace_all(&text, "\n"), CAPTION_MAX)
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub fn platform_of(url: &str) -> &'static str {
    let u = url.to_lowercase();
    if u.contains("youtube.com") || u.contains("youtu.be") {
        "YouTube"
    } else if u.contains("instagram.com") || u.contains("instagr.am") {
        "Instagram"
    } else if u.contains("twitter.com") || u.contains("x.com") || u.contains("t.co") {
        "X"
    } else {
        "Social"
    }
}

pub fn build_caption(info: &Value, platform: &str, source_url: &str) -> String {
    let title = info
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();
    let description = info
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();
    let uploader = info
        .get("uploader")
        .or_else(|| info.get("channel"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();

    let source = format!("<b>source:</b> <a href=\"{source_url}\">link</a>");

    if platform == "X" {
        let tweet_text = clean_tweet_text(if !description.is_empty() { description } else { title });
        let mut lines = vec!["<b>app: X</b>".to_string(), source];

        if let Some(qrt) = info.get("_qrt") {
            let qrt_text = clean_tweet_text(str_of(qrt, "text"));
            let qrt_user = str_of(qrt, "user_name");
            if !qrt_user.is_empty() {
                lines.push(format!("user: <b>{} (Quoted)</b>", escape_html(qrt_user)));
            }
            lines.push(String::new());
            lines.push(format!("<blockquote>{}</blockquote>", escape_html(&qrt_text)));
            lines.push(String::new());
        }

        if !uploader.is_empty() {
            lines.push(format!("user: <b>{}</b>", escape_html(uploader)));
        }
        lines.push(String::new());
        lines.push(format!("<blockquote>{}</blockquote>", escape_html(&tweet_text)));
        lines.join("\n")
    } else {
        let caption_text = truncate(if !title.is_empty() { title } else { description }, CAPTION_MAX);
        let mut lines = vec![format!("<b>app: {platform}</b>"), source];
        if !uploader.is_empty() {
            lines.push(format!("user: <b>{}</b>", escape_html(uploader)));
        }
        if !caption_text.is_empty() {
            lines.push(String::new());
            lines.push(format!("<blockquote>{}</blockquote>", escape_html(&caption_text)));
        }
        lines.join("\n")
    }
}

async fn extract_instagram_metadata_googlebot(client: &reqwest::Client, url_str: &str) -> Value {
    let req = client
        .get(url_str)
        .header(
            "User-Agent",
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
        );

    let html = match req.send().await {
        Ok(resp) if resp.status().is_success() => resp.text().await.unwrap_or_default(),
        _ => return Value::Null,
    };

    static META: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)<meta\s+[^>]*>"));
    static PROP: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)(?:property|name)\s*=\s*["']([^"']+)["']"#));
    static CONTENT: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)content\s*=\s*["']([^"']+)["']"#));
    static TITLE_UPLOADER: LazyLock<Regex> = LazyLock::new(|| regex(r"^(.+?)\s+on\s+Instagram"));
    static TWITTER_UPLOADER: LazyLock<Regex> = LazyLock::new(|| regex(r"^(.+?)\s*\("));
    static DESC_QUOTE: LazyLock<Regex> = LazyLock::new(|| regex(r#":\s*"(.*)"\s*\.?\s*$"#));
    static TITLE_QUOTE: LazyLock<Regex> = LazyLock::new(|| regex(r#":\s*"(.*)"\s*$"#));

    let mut description = String::new();
    let mut title = String::new();
    let mut twitter_title = String::new();

    for mat in META.find_iter(&html) {
        let tag = mat.as_str();
        if let (Some(pcaps), Some(ccaps)) = (PROP.captures(tag), CONTENT.captures(tag)) {
            let prop = pcaps.get(1).map(|m| m.as_str().to_lowercase()).unwrap_or_default();
            let content = ccaps.get(1).map(|m| m.as_str().trim()).unwrap_or_default();

            if prop == "og:description" || prop == "description" || prop == "twitter:description" {
                if content.len() > description.len() {
                    description = content.to_string();
                }
            } else if prop == "og:title" {
                if content.len() > title.len() {
                    title = content.to_string();
                }
            } else if prop == "twitter:title" {
                twitter_title = content.to_string();
            }
        }
    }

    let mut uploader = String::new();
    if let Some(caps) = TITLE_UPLOADER.captures(&title) {
        uploader = caps.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
    } else if !twitter_title.is_empty() {
        if let Some(caps) = TWITTER_UPLOADER.captures(&twitter_title) {
            uploader = caps.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
        }
    }

    let mut post_text = String::new();
    if let Some(caps) = DESC_QUOTE.captures(&description) {
        post_text = caps.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
    } else if let Some(caps) = TITLE_QUOTE.captures(&title) {
        post_text = caps.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
    }

    if post_text.is_empty() {
        post_text = description;
    }

    serde_json::json!({
        "title": post_text,
        "description": post_text,
        "uploader": if !uploader.is_empty() { uploader } else { "Instagram User".to_string() }
    })
}

struct CobaltItem {
    is_video: bool,
    path: PathBuf,
}

/// Detects media kind from the file's magic bytes: Some(true) = video, Some(false) = image.
fn sniff_media(bytes: &[u8]) -> Option<bool> {
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        return Some(!matches!(brand, b"avif" | b"avis" | b"heic" | b"heix" | b"mif1"));
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(true);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"\x89PNG")
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
    {
        return Some(false);
    }
    None
}

async fn fetch_media(
    client: &reqwest::Client,
    media_url: &str,
    out_dir: &Path,
    stem: &str,
    user_agent: Option<&str>,
) -> Option<CobaltItem> {
    let mut req = client.get(media_url);
    if let Some(ua) = user_agent {
        req = req.header("User-Agent", ua);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let is_video = sniff_media(&bytes)?;
    let ext = if is_video { "mp4" } else { "jpg" };
    let path = out_dir.join(format!("{stem}.{ext}"));
    tokio::fs::write(&path, &bytes).await.ok()?;
    Some(CobaltItem { is_video, path })
}

fn is_instagram_video_url(url_str: &str) -> bool {
    let u = url_str.to_lowercase();
    u.contains("/reel/") || u.contains("/reels/") || u.contains("/tv/")
}

async fn download_instagram_media_cobalt(
    client: &reqwest::Client,
    url_str: &str,
    out_dir: &Path,
) -> Option<Vec<CobaltItem>> {
    let payload = serde_json::json!({ "url": url_str });

    for api_url in COBALT_APIS {
        let base_url = if api_url.ends_with('/') {
            api_url.to_string()
        } else {
            format!("{api_url}/")
        };

        let req = client
            .post(&base_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(&payload);

        let resp = match req.send().await {
            Ok(r) if r.status().is_success() => r,
            _ => continue,
        };

        let data = match resp.json::<Value>().await {
            Ok(d) => d,
            Err(_) => continue,
        };

        let status = data.get("status").and_then(|v| v.as_str()).unwrap_or_default();
        let mut downloaded = Vec::new();

        if status == "picker" {
            if let Some(items) = data.get("picker").and_then(|v| v.as_array()) {
                for (i, item) in items.iter().enumerate() {
                    if let Some(media_url) = item.get("url").and_then(|v| v.as_str()) {
                        if let Some(it) =
                            fetch_media(client, media_url, out_dir, &format!("insta_{i}"), None).await
                        {
                            downloaded.push(it);
                        }
                    }
                }
            }
        } else if matches!(status, "redirect" | "stream" | "tunnel" | "success") {
            if let Some(media_url) = data.get("url").and_then(|v| v.as_str()) {
                if let Some(it) = fetch_media(client, media_url, out_dir, "insta_single", None).await {
                    downloaded.push(it);
                }
            }
        }

        // A reel that only yields images got its thumbnail, not the video.
        if !downloaded.is_empty()
            && (!is_instagram_video_url(url_str) || downloaded.iter().any(|it| it.is_video))
        {
            return Some(downloaded);
        }
    }

    download_instagram_media_embed(client, url_str, out_dir).await
}

async fn download_instagram_media_embed(
    client: &reqwest::Client,
    url_str: &str,
    out_dir: &Path,
) -> Option<Vec<CobaltItem>> {
    let mut parsed = Url::parse(url_str).ok()?;
    for host in INSTAGRAM_EMBED_HOSTS {
        parsed.set_host(Some(host)).ok()?;
        let item = match fetch_media(
            client,
            parsed.as_str(),
            out_dir,
            "insta_single",
            Some("TelegramBot (like TwitterBot)"),
        )
        .await
        {
            Some(it) => it,
            None => continue,
        };
        if !item.is_video && is_instagram_video_url(url_str) {
            continue;
        }
        return Some(vec![item]);
    }
    None
}

/// What a tweet API returned about a tweet and the tweet it quotes.
struct Tweet {
    /// Caption fields for `build_caption`, plus the video size.
    info: Value,
    video_url: Option<String>,
    photo_urls: Vec<String>,
    /// Whether there is any media; text-only tweets are sent as just the caption.
    has_media: bool,
}

async fn get_json(client: &reqwest::Client, url: &str) -> Option<Value> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

/// The first video (or gif) item with its URL, and the photo URLs, among media items.
fn pick_media<'a>(items: &[&'a Value]) -> (Option<(&'a Value, String)>, Vec<String>) {
    let mut video = None;
    let mut photos = Vec::new();
    for item in items {
        let url = str_of(item, "url");
        if url.is_empty() {
            continue;
        }
        match str_of(item, "type") {
            "video" | "gif" if video.is_none() => video = Some((*item, url.to_string())),
            "photo" | "image" => photos.push(url.to_string()),
            _ => {}
        }
    }
    (video, photos)
}

async fn tweet_vxtwitter(client: &reqwest::Client, tweet_id: &str) -> Option<Tweet> {
    let data = get_json(client, &format!("https://api.vxtwitter.com/status/{tweet_id}")).await?;
    let qrt = data.get("qrt");
    let media: Vec<&Value> = [Some(&data), qrt]
        .into_iter()
        .flatten()
        .filter_map(|t| t.get("media_extended")?.as_array())
        .flatten()
        .collect();

    let (user, text) = (str_of(&data, "user_name"), str_of(&data, "text"));
    let mut info = serde_json::json!({
        "title": format!("{user} - {text}"),
        "description": text,
        "uploader": user,
        "_qrt": qrt,
    });
    let (video, photo_urls) = pick_media(&media);
    if let Some(size) = video.as_ref().and_then(|(item, _)| item.get("size")) {
        info["width"] = size.get("width").cloned().unwrap_or(Value::from(0));
        info["height"] = size.get("height").cloned().unwrap_or(Value::from(0));
    }
    Some(Tweet { info, video_url: video.map(|(_, url)| url), photo_urls, has_media: !media.is_empty() })
}

async fn tweet_fxtwitter(client: &reqwest::Client, tweet_id: &str) -> Option<Tweet> {
    let data = get_json(client, &format!("https://api.fxtwitter.com/status/{tweet_id}")).await?;
    let tweet = data.get("tweet").or_else(|| data.get("status"))?;
    let quote = tweet.get("quote");
    let media: Vec<&Value> = [Some(tweet), quote]
        .into_iter()
        .flatten()
        .filter_map(|t| t.get("media")?.get("all")?.as_array())
        .flatten()
        .collect();

    let author_of = |t: &'_ Value| t.get("author").map(|a| str_of(a, "name").to_string()).unwrap_or_default();
    let (author, text) = (author_of(tweet), str_of(tweet, "text"));
    let qrt = quote.map(|q| serde_json::json!({ "text": str_of(q, "text"), "user_name": author_of(q) }));
    let mut info = serde_json::json!({
        "title": format!("{author} - {text}"),
        "description": text,
        "uploader": author,
        "_qrt": qrt,
    });
    let (video, photo_urls) = pick_media(&media);
    if let Some((item, _)) = &video {
        for key in ["width", "height"] {
            if let Some(n) = item.get(key).and_then(Value::as_u64) {
                info[key] = Value::from(n);
            }
        }
    }
    Some(Tweet { info, video_url: video.map(|(_, url)| url), photo_urls, has_media: !media.is_empty() })
}

async fn save_url(client: &reqwest::Client, url: &str, path: &Path) -> bool {
    let Ok(resp) = client.get(url).header("User-Agent", DESKTOP_UA).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(bytes) = resp.bytes().await else {
        return false;
    };
    tokio::fs::write(path, &bytes).await.is_ok()
}

/// The tweet's video, or else its photos (none for a text-only tweet), with the caption
/// info and whether the tweet has media. `None` if neither tweet API answered.
async fn download_x_media(
    client: &reqwest::Client,
    tweet_id: &str,
    out_dir: &Path,
) -> Option<(Vec<CobaltItem>, Value, bool)> {
    let tweet = match tweet_fxtwitter(client, tweet_id).await {
        Some(t) => t,
        None => tweet_vxtwitter(client, tweet_id).await?,
    };

    if let Some(url) = &tweet.video_url {
        let path = out_dir.join(format!("{tweet_id}.mp4"));
        if save_url(client, url, &path).await {
            return Some((vec![CobaltItem { is_video: true, path }], tweet.info, tweet.has_media));
        }
    }
    let mut photos = Vec::new();
    for (i, url) in tweet.photo_urls.iter().enumerate() {
        let path = out_dir.join(format!("x_img_{i}.jpg"));
        if save_url(client, url, &path).await {
            photos.push(CobaltItem { is_video: false, path });
        }
    }
    Some((photos, tweet.info, tweet.has_media))
}

/// Instagram without yt-dlp: the media from cobalt or an embed fixer, the caption from
/// the page's meta tags.
async fn instagram_fallback(client: &reqwest::Client, url: &str, out_dir: &Path) -> Option<(Vec<CobaltItem>, Value)> {
    let items = download_instagram_media_cobalt(client, url, out_dir).await?;
    Some((items, extract_instagram_metadata_googlebot(client, url).await))
}

/// Download the media behind `url` (found by `detect_social_url` in `msg`) and send it.
pub async fn social_media_handler(
    bot: Bot,
    msg: Message,
    state: AppState,
    url: String,
) -> ResponseResult<()> {
    let t0 = Instant::now();
    let platform = platform_of(&url);

    let status_msg = bot
        .send_message(msg.chat.id, format!("Fetching from {platform}...")).in_topic(&msg)
        .reply_parameters(ReplyParameters::new(msg.id))
        .await?;

    // Deleted, with everything downloaded into it, when this function returns.
    let temp_dir = match tempfile::Builder::new().prefix("tgsocial_").tempdir() {
        Ok(dir) => dir,
        Err(e) => {
            let text = format!("Could not create a download folder: {e}");
            safe_edit_message(&bot, msg.chat.id, status_msg.id, &text, None, None).await;
            return Ok(());
        }
    };
    let temp_dir = temp_dir.path();

    let mut downloaded_items: Option<Vec<CobaltItem>> = None;
    let mut media_info: Value = serde_json::json!({});
    let mut download_error: Option<String> = None;

    if platform == "X" {
        static TWEET_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"/status/(\d+)"));
        if let Some(caps) = TWEET_ID.captures(&url) {
            if let Some((items, info, has_media)) =
                download_x_media(&state.http_client, &caps[1], temp_dir).await
            {
                media_info = info;
                if !items.is_empty() {
                    downloaded_items = Some(items);
                } else if !has_media {
                    // Text-only post: nothing to download, just send the caption.
                    downloaded_items = Some(Vec::new());
                }
            }
        }
    }

    if downloaded_items.is_none() && platform == "Instagram" {
        if let Some((items, info)) = instagram_fallback(&state.http_client, &url, temp_dir).await {
            media_info = info;
            downloaded_items = Some(items);
        }
    }

    if downloaded_items.is_none() {
        safe_edit_message(
            &bot,
            msg.chat.id,
            status_msg.id,
            &format!("Downloading from {platform}..."),
            None,
            None,
        )
        .await;

        let outtmpl = temp_dir.join("%(id)s.%(ext)s");
        let mut ytdl_args = vec![
            "--quiet",
            "--no-warnings",
            "--no-playlist",
            "--merge-output-format",
            "mp4",
            "--format",
            "bestvideo[height<=1080]+bestaudio/bv*[height<=1080]+ba/b[height<=1080]/bestvideo+bestaudio/b/best",
            "-o",
            outtmpl.to_str().unwrap_or(""),
            "--print-json",
        ];
        if platform == "YouTube" {
            ytdl_args.extend(["--extractor-args", "youtube:player_client=mweb,android,web,tv"]);
        }
        let cookie_str = state
            .config
            .cookies_file
            .as_ref()
            .and_then(|p| p.to_str())
            .unwrap_or_default();
        if !cookie_str.is_empty() {
            ytdl_args.push("--cookies");
            ytdl_args.push(cookie_str);
        }
        ytdl_args.push(&url);

        let output = Command::new("yt-dlp")
            .args(&ytdl_args)
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => {
                if let Ok(info) = serde_json::from_slice::<Value>(&out.stdout) {
                    media_info = info;
                }

                let mut items = Vec::new();
                if let Ok(mut entries) = tokio::fs::read_dir(temp_dir).await {
                    while let Ok(Some(entry)) = entries.next_entry().await {
                        let path = entry.path();
                        if path.is_file() {
                            let ext = path
                                .extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or_default()
                                .to_lowercase();
                            let is_video = matches!(
                                ext.as_str(),
                                "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v"
                            );
                            items.push(CobaltItem { is_video, path });
                        }
                    }
                }
                if !items.is_empty() {
                    downloaded_items = Some(items);
                }
            }
            Ok(out) => {
                download_error = Some(
                    String::from_utf8_lossy(&out.stderr)
                        .lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("yt-dlp failed")
                        .trim()
                        .to_string(),
                );
                if platform == "Instagram" {
                    if let Some((items, info)) = instagram_fallback(&state.http_client, &url, temp_dir).await {
                        media_info = info;
                        downloaded_items = Some(items);
                    }
                }
            }
            Err(error) => download_error = Some(error.to_string()),
        }
    }

    let caption = build_caption(&media_info, platform, &url);

    let items = match downloaded_items {
        Some(it) => it,
        None => {
            let reason = download_error
                .as_deref()
                .unwrap_or("yt-dlp returned no media");
            safe_edit_message(
                &bot,
                msg.chat.id,
                status_msg.id,
                &format!("Could not fetch content from {platform}: {}", reason.chars().take(300).collect::<String>()),
                None,
                None,
            )
            .await;
            return Ok(());
        }
    };

    if items.is_empty() {
        let _ = bot.delete_message(msg.chat.id, status_msg.id).await;
        bot.send_message(msg.chat.id, caption).in_topic(&msg)
            .parse_mode(ParseMode::Html)
            .reply_parameters(ReplyParameters::new(msg.id))
            .link_preview_options(no_preview())
            .await?;
        return Ok(());
    }

    safe_edit_message(
        &bot,
        msg.chat.id,
        status_msg.id,
        "Uploading to Telegram...",
        None,
        None,
    )
    .await;

    let upload_limit = if state.config.is_local_api() {
        2000 * 1024 * 1024
    } else {
        50 * 1024 * 1024
    };

    let total_size: u64 = items
        .iter()
        .filter_map(|it| std::fs::metadata(&it.path).ok().map(|m| m.len()))
        .sum();

    if items.len() == 1 && total_size > upload_limit {
        let item = &items[0];
        let filename = item
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        let text = format!(
            "File is {} (> {} limit).\nUploading to Google Drive...",
            fmt_bytes(total_size),
            fmt_bytes(upload_limit)
        );
        safe_edit_message(&bot, msg.chat.id, status_msg.id, &text, None, None).await;

        let _ = Command::new("rclone")
            .args(["copy", item.path.to_str().unwrap_or("."), DRIVE_DIR])
            .args(DRIVE_FLAGS)
            .output()
            .await;

        if let Some(keyboard) = drive_link_keyboard(&filename).await {
            let elapsed = t0.elapsed().as_secs();
            let _ = bot.delete_message(msg.chat.id, status_msg.id).await;

            let resp_text = format!(
                "✅ Download Complete (GDrive Mirror)!\n\nFile: <code>{}</code>\nSize: {}\nTime Taken: {}\n\n{caption}",
                escape_html(&filename),
                fmt_bytes(total_size),
                fmt_eta(elapsed)
            );

            bot.send_message(msg.chat.id, resp_text).in_topic(&msg)
                .parse_mode(ParseMode::Html)
                .reply_markup(keyboard)
                .reply_parameters(ReplyParameters::new(msg.id))
                .await?;
        }
        return Ok(());
    }

    let _ = bot.delete_message(msg.chat.id, status_msg.id).await;

    if items.len() == 1 {
        let item = &items[0];
        let file = InputFile::file(&item.path);
        if item.is_video {
            let width = media_info.get("width").and_then(|v| v.as_u64()).map(|v| v as u32);
            let height = media_info.get("height").and_then(|v| v.as_u64()).map(|v| v as u32);
            let duration = media_info.get("duration").and_then(|v| v.as_u64()).map(|v| v as u32);

            let mut req = bot
                .send_video(msg.chat.id, file).in_topic(&msg)
                .caption(&caption)
                .parse_mode(ParseMode::Html)
                .reply_parameters(ReplyParameters::new(msg.id))
                .supports_streaming(true);

            if let Some(w) = width {
                req = req.width(w);
            }
            if let Some(h) = height {
                req = req.height(h);
            }
            if let Some(d) = duration {
                req = req.duration(d);
            }
            let _ = req.await;
        } else {
            let _ = bot
                .send_photo(msg.chat.id, file).in_topic(&msg)
                .caption(&caption)
                .parse_mode(ParseMode::Html)
                .reply_parameters(ReplyParameters::new(msg.id))
                .await;
        }
    } else {
        for chunk in items.chunks(10) {
            let mut media_group: Vec<InputMedia> = Vec::new();
            for (idx, it) in chunk.iter().enumerate() {
                let file = InputFile::file(&it.path);
                let item_caption = if idx == 0 { Some(caption.clone()) } else { None };
                if it.is_video {
                    let mut vid = InputMediaVideo::new(file).supports_streaming(true);
                    if let Some(cap) = item_caption {
                        vid = vid.caption(cap).parse_mode(ParseMode::Html);
                    }
                    media_group.push(InputMedia::Video(vid));
                } else {
                    let mut photo = InputMediaPhoto::new(file);
                    if let Some(cap) = item_caption {
                        photo = photo.caption(cap).parse_mode(ParseMode::Html);
                    }
                    media_group.push(InputMedia::Photo(photo));
                }
            }
            let _ = bot
                .send_media_group(msg.chat.id, media_group).in_topic(&msg)
                .reply_parameters(ReplyParameters::new(msg.id))
                .await;
        }
    }

    Ok(())
}
