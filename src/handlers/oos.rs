//! `/oos` — look up OnePlus/OPPO/realme OTA packages and resolve their download links.
//!
//! Builds come from Daniel Springer's public OTA catalog (override with
//! `OTA_CATALOG_URL`). The catalog stores unresolved links, so resolving is done here:
//! OPLUS `downloadCheck` links redirect to a signed CDN URL. Other brands in the catalog
//! (Xiaomi, Redmi, POCO) are left out.
//!
//! `/oos` with no arguments opens a menu: brand → device → region → newest build, with
//! the older builds of that region one button away. Callback data (64 bytes at most):
//! `oos:B`, `oos:b:<brand>:<page>`, `oos:d:<device>`, `oos:r:<device>:<region>`,
//! `oos:h:<device>:<region>`, `oos:v:<release id>`.
//!
//! Menus reply to the `/oos` message, and only its sender can press their buttons.

use crate::state::AppState;
use crate::utils::{escape_html, fmt_bytes, InTopic};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, Message,
    MessageId, ParseMode, ReplyParameters,
};

const DEFAULT_CATALOG: &str = "https://roms.danielspringer.at/api/ota.php";
/// The OPLUS download gateway only answers with a redirect when this header is present.
const OTA_USER_ID: &str = "oplus-ota|16002018";
/// The catalog API asks clients to cache for 5 minutes.
const CATALOG_TTL: Duration = Duration::from_secs(300);
const DEVICES_PER_PAGE: usize = 20;
const HISTORY_LEN: usize = 10;
/// The brands offered, in menu order.
const BRANDS: [&str; 3] = ["OnePlus", "OPPO", "realme"];

#[derive(Debug, Clone, Deserialize)]
struct Release {
    id: String,
    device: String,
    region: String,
    version: String,
    #[serde(default)]
    build_timestamp: String,
    #[serde(default)]
    security_patch: String,
    #[serde(default)]
    source_url: String,
    #[serde(default)]
    changelog_url: String,
    #[serde(default)]
    md5: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    published: Option<i64>,
    #[serde(default)]
    is_latest: bool,
}

#[derive(Deserialize)]
struct CatalogResponse {
    releases: Vec<Value>,
}

type Catalog = Arc<Vec<Release>>;
static CATALOG_CACHE: Mutex<Option<(Instant, Catalog)>> = Mutex::new(None);

fn catalog_url() -> String {
    std::env::var("OTA_CATALOG_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CATALOG.to_string())
}

fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

// ── Link resolving ───────────────────────────────────────────────────────────

fn is_oplus_gateway_url(url: &str) -> bool {
    url.contains("/downloadCheck?")
}

/// Whether the link has to be resolved before it can be downloaded.
pub fn needs_resolving(url: &str) -> bool {
    is_oplus_gateway_url(url)
}

/// Turn a catalog link into a direct download link. Links that are already direct are
/// returned unchanged.
pub async fn resolve_ota_url(url: &str) -> Result<String, String> {
    if is_oplus_gateway_url(url) {
        resolve_oplus(url).await
    } else {
        Ok(url.to_string())
    }
}

async fn resolve_oplus(url: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .header("userId", OTA_USER_ID)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;

    if resp.status().is_redirection() {
        if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
            return Ok(loc.to_string());
        }
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("responseCode").map(|c| c.to_string()))
        .map(|c| format!(" (code {c})"))
        .unwrap_or_default();
    Err(format!("server did not redirect: HTTP {status}{detail}; the link may have expired"))
}

/// When a resolved link stops working, from its signed `x-oss-expires` (Unix seconds).
fn link_expiry(url: &str) -> Option<i64> {
    let parsed = url::Url::parse(url).ok()?;
    let value = parsed.query_pairs().find(|(k, _)| k == "x-oss-expires")?.1;
    value.parse().ok()
}

/// "valid until 18:46 UTC (29 min left)", "expired, resolve it again", "expiry unknown"
/// for signed links that don't state it, or "no expiry" for plain links.
fn validity_text(url: &str) -> String {
    let Some(expires) = link_expiry(url) else {
        return if url.contains('?') { "expiry unknown" } else { "no expiry" }.to_string();
    };
    let left = expires - chrono::Utc::now().timestamp();
    if left <= 0 {
        return "expired, resolve it again".to_string();
    }
    let at = chrono::DateTime::from_timestamp(expires, 0)
        .map(|t| t.format("%H:%M UTC").to_string())
        .unwrap_or_default();
    let mins = (left + 59) / 60;
    let left = if mins >= 60 { format!("{}h {}m", mins / 60, mins % 60) } else { format!("{mins} min") };
    format!("valid until {at} ({left} left)")
}

// ── Catalog ──────────────────────────────────────────────────────────────────

async fn get_catalog(client: &reqwest::Client) -> Result<Catalog, String> {
    let cached = CATALOG_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(at, _)| at.elapsed() < CATALOG_TTL)
        .map(|(_, c)| c.clone());
    if let Some(c) = cached {
        return Ok(c);
    }
    let resp: CatalogResponse = client
        .get(catalog_url())
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| format!("bad catalog: {e}"))?;
    // Parse entries one by one so a single malformed entry can't hide the rest.
    let releases: Vec<Release> = resp
        .releases
        .into_iter()
        .filter_map(|v| serde_json::from_value::<Release>(v).ok())
        .filter(|r| BRANDS.contains(&brand_of(&r.device)))
        .collect();
    if releases.is_empty() {
        return Err("the catalog is empty".into());
    }
    let catalog = Arc::new(releases);
    *CATALOG_CACHE.lock().unwrap() = Some((Instant::now(), catalog.clone()));
    Ok(catalog)
}

fn brand_of(device: &str) -> &'static str {
    match device.split_whitespace().next().unwrap_or("").to_uppercase().as_str() {
        "OP" => "OnePlus",
        "OPPO" => "OPPO",
        "REALME" => "realme",
        _ => "",
    }
}

/// Display name: the catalog abbreviates OnePlus as "OP".
fn pretty(device: &str) -> String {
    match device.strip_prefix("OP ") {
        Some(rest) => format!("OnePlus {rest}"),
        None => device.to_string(),
    }
}

/// Device labels in catalog order, without duplicates.
fn devices(catalog: &[Release]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for r in catalog {
        if !out.contains(&r.device.as_str()) {
            out.push(&r.device);
        }
    }
    out
}

fn brands(catalog: &[Release]) -> Vec<&'static str> {
    let present: Vec<&str> = devices(catalog).into_iter().map(brand_of).collect();
    BRANDS.into_iter().filter(|b| present.contains(b)).collect()
}

fn regions_of<'a>(catalog: &'a [Release], device: &str) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for r in catalog.iter().filter(|r| r.device == device) {
        if !out.contains(&r.region.as_str()) {
            out.push(&r.region);
        }
    }
    out
}

/// Builds for one device and region, newest first.
fn history<'a>(catalog: &'a [Release], device: &str, region: &str) -> Vec<&'a Release> {
    let mut list: Vec<&Release> = catalog
        .iter()
        .filter(|r| r.device == device && r.region == region)
        .collect();
    // The catalog lists versions in ascending order; is_latest marks the newest build.
    list.reverse();
    if let Some(pos) = list.iter().position(|r| r.is_latest) {
        let latest = list.remove(pos);
        list.insert(0, latest);
    }
    list
}

fn latest<'a>(catalog: &'a [Release], device: &str, region: &str) -> Option<&'a Release> {
    history(catalog, device, region).into_iter().next()
}

fn norm(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Pick devices matching the query: an exact name (with or without the brand) first,
/// then names containing every query word.
fn match_devices<'a>(catalog: &'a [Release], query: &str) -> Vec<&'a str> {
    let q = norm(query);
    let all = devices(catalog);
    let exact: Vec<&str> = all
        .iter()
        .copied()
        .filter(|d| {
            let b = norm(brand_of(d));
            // "OnePlus 12R/Ace 3"-style labels should match either name.
            [d.to_string(), pretty(d)].iter().any(|name| {
                name.split('/').any(|part| {
                    let p = norm(part);
                    p == q || p.strip_prefix(b.as_str()) == Some(q.as_str()) || format!("{b}{p}") == q
                })
            })
        })
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    let words: Vec<String> = query.split_whitespace().map(norm).filter(|w| !w.is_empty()).collect();
    all.into_iter()
        .filter(|d| {
            let n = norm(&format!("{} {}", brand_of(d), pretty(d)));
            words.iter().all(|w| n.contains(w.as_str()))
        })
        .collect()
}

// ── Formatting ───────────────────────────────────────────────────────────────

async fn format_release(r: &Release) -> String {
    let size = r.size.map(fmt_bytes).unwrap_or_else(|| "—".into());
    let mut lines = vec![format!(
        "<b>{}</b> · <code>{}</code>{}",
        escape_html(&r.region),
        escape_html(&r.version),
        if r.is_latest { " · latest" } else { "" }
    )];
    if !r.security_patch.is_empty() {
        lines.push(format!("Patch: {}", escape_html(&r.security_patch)));
    }
    let published = r
        .published
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.format("%Y-%m-%d").to_string());
    let built = r.build_timestamp.get(..10).map(|s| s.to_string());
    match (published, built) {
        (Some(p), _) => lines.push(format!("Published: {p}")),
        (None, Some(b)) if !b.is_empty() => lines.push(format!("Built: {}", escape_html(&b))),
        _ => {}
    }
    lines.push(format!("Size: {size}"));
    if let Some(md5) = &r.md5 {
        lines.push(format!("MD5: <code>{}</code>", escape_html(md5)));
    }
    if r.changelog_url.starts_with("http") {
        lines.push(format!("<a href=\"{}\">Changelog</a>", escape_html(&r.changelog_url)));
    }
    let link = if r.source_url.is_empty() {
        "No download link".to_string()
    } else {
        match resolve_ota_url(&r.source_url).await {
            Ok(u) => format!(
                "<a href=\"{}\">Download ({size})</a> · {}",
                escape_html(&u),
                validity_text(&u)
            ),
            Err(e) => format!("Could not resolve the download link: {}", escape_html(&e)),
        }
    };
    lines.push(link);

    let last = lines.len() - 1;
    lines
        .iter()
        .enumerate()
        .map(|(i, l)| match i {
            0 => l.clone(),
            i if i == last => format!("┗ {l}"),
            _ => format!("┣ {l}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One message with a device's builds, links resolved concurrently.
async fn releases_text(device: &str, releases: &[&Release]) -> String {
    let blocks = join_all(releases.iter().map(|r| format_release(r))).await;
    format!("<b>{}</b>\n\n{}", escape_html(&pretty(device)), blocks.join("\n\n"))
}

// ── Menus ────────────────────────────────────────────────────────────────────

fn btn(label: &str, data: String) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(label.to_string(), data)
}

/// Lay buttons out `per_row` to a row.
fn grid(buttons: Vec<InlineKeyboardButton>, per_row: usize) -> Vec<Vec<InlineKeyboardButton>> {
    buttons.chunks(per_row).map(|c| c.to_vec()).collect()
}

/// Telegram rejects the whole keyboard if any callback data is over 64 bytes.
fn fits(data: &str) -> bool {
    data.len() <= 64
}

fn brand_menu(catalog: &[Release]) -> (String, InlineKeyboardMarkup) {
    let buttons = brands(catalog)
        .into_iter()
        .map(|b| btn(b, format!("oos:b:{b}:0")))
        .collect();
    ("<b>OTA downloads</b>\nSelect a brand:".to_string(), InlineKeyboardMarkup::new(grid(buttons, 3)))
}

fn device_menu(catalog: &[Release], brand: &str, page: usize) -> (String, InlineKeyboardMarkup) {
    let list: Vec<&str> = devices(catalog)
        .into_iter()
        .filter(|d| brand_of(d) == brand && fits(&format!("oos:h:{d}:XXXXX")))
        .collect();
    let pages = list.len().div_ceil(DEVICES_PER_PAGE).max(1);
    let page = page.min(pages - 1);

    let buttons = list
        .iter()
        .skip(page * DEVICES_PER_PAGE)
        .take(DEVICES_PER_PAGE)
        .map(|d| btn(&pretty(d), format!("oos:d:{d}")))
        .collect();
    let mut rows = grid(buttons, 2);

    let mut nav = Vec::new();
    if page > 0 {
        nav.push(btn("‹ Prev", format!("oos:b:{brand}:{}", page - 1)));
    }
    nav.push(btn("« Brands", "oos:B".to_string()));
    if page + 1 < pages {
        nav.push(btn("Next ›", format!("oos:b:{brand}:{}", page + 1)));
    }
    rows.push(nav);

    let page_note = if pages > 1 { format!(" (page {}/{pages})", page + 1) } else { String::new() };
    let text = if list.is_empty() {
        format!("No {} devices in the catalog.", escape_html(brand))
    } else {
        format!("<b>{}</b> — select a device{page_note}:", escape_html(brand))
    };
    (text, InlineKeyboardMarkup::new(rows))
}

/// The device-menu page a device is listed on, for "back" buttons.
fn device_page(catalog: &[Release], device: &str) -> usize {
    let brand = brand_of(device);
    devices(catalog)
        .into_iter()
        .filter(|d| brand_of(d) == brand)
        .position(|d| d == device)
        .unwrap_or(0)
        / DEVICES_PER_PAGE
}

fn region_menu(catalog: &[Release], device: &str) -> (String, InlineKeyboardMarkup) {
    let regions = regions_of(catalog, device);
    let buttons = regions
        .iter()
        .map(|r| btn(r, format!("oos:r:{device}:{r}")))
        .collect();
    let mut rows = grid(buttons, 4);
    rows.push(vec![btn(
        "« Devices",
        format!("oos:b:{}:{}", brand_of(device), device_page(catalog, device)),
    )]);
    let text = if regions.is_empty() {
        format!("No builds for <b>{}</b> in the catalog.", escape_html(&pretty(device)))
    } else {
        format!("<b>{}</b> — select a region:", escape_html(&pretty(device)))
    };
    (text, InlineKeyboardMarkup::new(rows))
}

fn history_menu(catalog: &[Release], device: &str, region: &str) -> (String, InlineKeyboardMarkup) {
    let list = history(catalog, device, region);
    let buttons = list
        .iter()
        .take(HISTORY_LEN)
        .map(|r| {
            let label = if r.is_latest { format!("★ {}", r.version) } else { r.version.clone() };
            btn(&label, format!("oos:v:{}", r.id))
        })
        .collect();
    let mut rows = grid(buttons, 1);
    rows.push(vec![btn("« Regions", format!("oos:d:{device}"))]);
    let more = if list.len() > HISTORY_LEN {
        format!(" (newest {HISTORY_LEN} of {})", list.len())
    } else {
        String::new()
    };
    let text = format!(
        "<b>{}</b> · {} — select a build{more}:",
        escape_html(&pretty(device)),
        escape_html(region)
    );
    (text, InlineKeyboardMarkup::new(rows))
}

fn result_keyboard(device: &str, region: &str) -> InlineKeyboardMarkup {
    let mut row = Vec::new();
    let older = format!("oos:h:{device}:{region}");
    if fits(&older) {
        row.push(btn("Older builds", older));
    }
    row.push(btn("« Regions", format!("oos:d:{device}")));
    row.push(btn("« Brands", "oos:B".to_string()));
    InlineKeyboardMarkup::new(vec![row])
}

async fn show(bot: &Bot, chat_id: ChatId, message_id: MessageId, text: String, kb: Option<InlineKeyboardMarkup>) {
    let mut req = bot
        .edit_message_text(chat_id, message_id, text)
        .parse_mode(ParseMode::Html)
        .link_preview_options(no_preview());
    if let Some(kb) = kb {
        req = req.reply_markup(kb);
    }
    // "message is not modified" when a button is pressed twice is harmless.
    let _ = req.await;
}

/// Who ran the `/oos` that a menu answers: menus are sent as replies to the command.
/// `None` (anyone may press) for menus whose command was deleted, menus that predate
/// this check, and commands sent by anonymous admins or as a channel, whose real sender
/// Telegram hides.
fn menu_owner(menu: &Message) -> Option<UserId> {
    let cmd = menu.reply_to_message()?;
    // Parse the command the way `handlers::handle_message` does.
    let text = cmd.text().or_else(|| cmd.caption())?.trim();
    let name = text.split_whitespace().next()?.strip_prefix('/')?.split('@').next()?;
    if name != "oos" || cmd.sender_chat.is_some() {
        return None;
    }
    cmd.from.as_ref().map(|u| u.id)
}

pub async fn oos_callback(bot: &Bot, q: &CallbackQuery, state: &AppState) -> ResponseResult<()> {
    let Some(message) = &q.message else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    // Only the person who ran /oos may use its buttons.
    if let Some(owner) = message.regular_message().and_then(menu_owner) {
        if owner != q.from.id {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Only the person who ran /oos can use these buttons. Run /oos yourself.")
                .show_alert(true)
                .await;
            return Ok(());
        }
    }
    let _ = bot.answer_callback_query(q.id.clone()).await;
    let chat_id = message.chat().id;
    let message_id = message.id();

    let catalog = match get_catalog(&state.http_client).await {
        Ok(c) => c,
        Err(e) => {
            let text = format!("Could not load the OTA catalog: {}", escape_html(&e));
            show(bot, chat_id, message_id, text, None).await;
            return Ok(());
        }
    };

    let data = q.data.as_deref().unwrap_or_default();
    let mut parts = data.splitn(3, ':').skip(1);
    let step = parts.next().unwrap_or_default();
    let rest = parts.next().unwrap_or_default();
    // Device labels contain spaces but never ':', so the last ':' splits off the region.
    let split_last = |s: &str| s.rsplit_once(':').map(|(a, b)| (a.to_string(), b.to_string()));

    match step {
        "B" => {
            let (text, kb) = brand_menu(&catalog);
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        "b" => {
            let (brand, page) = split_last(rest).unwrap_or_default();
            let (text, kb) = device_menu(&catalog, &brand, page.parse().unwrap_or(0));
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        "d" => {
            let (text, kb) = region_menu(&catalog, rest);
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        "h" => {
            let (device, region) = split_last(rest).unwrap_or_default();
            let (text, kb) = history_menu(&catalog, &device, &region);
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        "r" | "v" => {
            let release = if step == "v" {
                catalog.iter().find(|r| r.id == rest)
            } else {
                split_last(rest).and_then(|(d, r)| latest(&catalog, &d, &r))
            };
            let Some(release) = release else {
                let text = "That build is no longer in the catalog; run /oos again.".to_string();
                show(bot, chat_id, message_id, text, None).await;
                return Ok(());
            };
            let resolving = format!(
                "Resolving <b>{}</b> · {} · <code>{}</code>...",
                escape_html(&pretty(&release.device)),
                escape_html(&release.region),
                escape_html(&release.version)
            );
            show(bot, chat_id, message_id, resolving, None).await;
            let text = releases_text(&release.device, &[release]).await;
            let kb = result_keyboard(&release.device, &release.region);
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        _ => {}
    }
    Ok(())
}

// ── Command ──────────────────────────────────────────────────────────────────

const USAGE_HINT: &str = "\n\n<i>Or type</i> <code>/oos &lt;device&gt; [region]</code>, e.g. \
<code>/oos 13 IN</code>, or <code>/oos &lt;link&gt;</code> to resolve an OTA link.";

pub async fn oos_cmd(bot: &Bot, msg: &Message, args: &[String], state: &AppState) -> ResponseResult<()> {
    // A link to resolve, given as an argument or in the replied-to message.
    let replied_text = msg
        .reply_to_message()
        .and_then(|m| m.text().or_else(|| m.caption()))
        .unwrap_or_default();
    let link = args
        .iter()
        .map(|s| s.as_str())
        .chain(replied_text.split_whitespace())
        .find(|a| a.starts_with("http://") || a.starts_with("https://"));

    if let Some(link) = link {
        if !needs_resolving(link) {
            bot.send_message(msg.chat.id, "That link is already direct; it can be downloaded as is.")
                .in_topic(msg)
                .await?;
            return Ok(());
        }
        let text = match resolve_ota_url(link).await {
            Ok(u) => format!(
                "<b>Resolved OTA link</b>\n<code>{}</code>\n\nLink is {}",
                escape_html(&u),
                validity_text(&u)
            ),
            Err(e) => format!("Failed to resolve: {}", escape_html(&e)),
        };
        bot.send_message(msg.chat.id, text)
            .in_topic(msg)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview())
            .await?;
        return Ok(());
    }

    let catalog = match get_catalog(&state.http_client).await {
        Ok(c) => c,
        Err(e) => {
            bot.send_message(msg.chat.id, format!("Could not load the OTA catalog: {e}"))
                .in_topic(msg)
                .await?;
            return Ok(());
        }
    };

    if args.is_empty() {
        let (text, kb) = brand_menu(&catalog);
        bot.send_message(msg.chat.id, format!("{text}{USAGE_HINT}"))
            .in_topic(msg)
            .reply_parameters(ReplyParameters::new(msg.id).allow_sending_without_reply())
            .parse_mode(ParseMode::Html)
            .reply_markup(kb)
            .await?;
        return Ok(());
    }

    let status = bot
        .send_message(msg.chat.id, "Looking up OTA...")
        .in_topic(msg)
        .reply_parameters(ReplyParameters::new(msg.id).allow_sending_without_reply())
        .await?;
    let edit = |text: String, kb: Option<InlineKeyboardMarkup>| show(bot, msg.chat.id, status.id, text, kb);

    // The last word may be a region code.
    let mut words: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut region: Option<String> = None;
    if words.len() > 1 {
        let last = words[words.len() - 1].to_uppercase();
        if catalog.iter().any(|r| r.region.eq_ignore_ascii_case(&last)) {
            region = Some(last);
            words.pop();
        }
    }
    let query = words.join(" ");

    let matches = match_devices(&catalog, &query);
    let device = match matches.as_slice() {
        [] => {
            edit(format!("No device matches <code>{}</code>.", escape_html(&query)), None).await;
            return Ok(());
        }
        [one] => *one,
        many => {
            let list: Vec<String> = many
                .iter()
                .take(15)
                .map(|d| format!("• <code>{}</code>", escape_html(&pretty(d))))
                .collect();
            let more = if many.len() > 15 { format!("\n…and {} more", many.len() - 15) } else { String::new() };
            edit(
                format!(
                    "<code>{}</code> matches several devices:\n{}{more}",
                    escape_html(&query),
                    list.join("\n")
                ),
                None,
            )
            .await;
            return Ok(());
        }
    };

    let regions = regions_of(&catalog, device);
    let wanted: Vec<&str> = match &region {
        Some(r) => match regions.iter().find(|x| x.eq_ignore_ascii_case(r)) {
            Some(x) => vec![*x],
            None => {
                edit(
                    format!(
                        "No {} builds for {}. Regions: {}",
                        escape_html(r),
                        escape_html(&pretty(device)),
                        escape_html(&regions.join(", "))
                    ),
                    None,
                )
                .await;
                return Ok(());
            }
        },
        None => regions.clone(),
    };
    let releases: Vec<&Release> = wanted.iter().filter_map(|r| latest(&catalog, device, r)).collect();

    edit(
        format!(
            "Resolving <b>{}</b> · {}...",
            escape_html(&pretty(device)),
            escape_html(&wanted.join(", "))
        ),
        None,
    )
    .await;
    let text = releases_text(device, &releases).await;
    // With one region, offer its older builds; otherwise let the user pick a region.
    let kb = match wanted.as_slice() {
        [r] => result_keyboard(device, r),
        _ => InlineKeyboardMarkup::new(vec![vec![
            btn("Older builds by region", format!("oos:d:{device}")),
            btn("« Brands", "oos:B".to_string()),
        ]]),
    };
    edit(text, Some(kb)).await;
    Ok(())
}
