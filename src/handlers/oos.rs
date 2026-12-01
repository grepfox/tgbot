//! `/oos` — look up OnePlus/OPPO/realme OTA packages and resolve their download links.
//!
//! Querying the OTA server needs OPLUS's encrypted protocol, so lookups go through the
//! oosdownloader-gui API (override with `OOS_API_URL`). Resolving a `downloadCheck`
//! link into its signed CDN URL is done locally.
//!
//! `/oos` with no arguments opens a menu: brand → device → region → Android version.
//! Callback data stays under Telegram's 64-byte limit by using indexes into the cached
//! device list: `oos:B`, `oos:b:<brand>:<page>`, `oos:d:<dev>`, `oos:r:<dev>:<region>`,
//! `oos:a:<dev>:<region>:<android>`.

use crate::state::AppState;
use crate::utils::{escape_html, fmt_bytes, InTopic};
use futures_util::future::join_all;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, Message,
    MessageId, ParseMode,
};

const DEFAULT_API: &str = "https://oosdownloader-gui.fly.dev";
/// The OTA download gateway only answers with a redirect when this header is present.
const OTA_USER_ID: &str = "oplus-ota|16002018";
const DEVICE_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
const DEVICES_PER_PAGE: usize = 20;

type DeviceCache = Option<(Instant, Arc<Vec<Value>>)>;
static DEVICE_CACHE: Mutex<DeviceCache> = Mutex::new(None);

fn api_base() -> String {
    std::env::var("OOS_API_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_API.to_string())
        .trim_end_matches('/')
        .to_string()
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

pub fn is_ota_gateway_url(url: &str) -> bool {
    url.contains("/downloadCheck?")
}

/// Turn an OTA `downloadCheck` link into the signed CDN link it redirects to.
/// Links that are not gateway links are returned unchanged.
pub async fn resolve_ota_url(url: &str) -> Result<String, String> {
    if !is_ota_gateway_url(url) {
        return Ok(url.to_string());
    }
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

/// "valid until 18:46 UTC (29 min left)", "expired", or "no expiry" for unsigned links.
fn validity_text(url: &str) -> String {
    let Some(expires) = link_expiry(url) else {
        return "no expiry".to_string();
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

// ── Device list ──────────────────────────────────────────────────────────────

async fn get_devices(client: &reqwest::Client) -> Result<Arc<Vec<Value>>, String> {
    let cached = DEVICE_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(at, _)| at.elapsed() < DEVICE_CACHE_TTL)
        .map(|(_, list)| list.clone());
    if let Some(list) = cached {
        return Ok(list);
    }
    let list: Vec<Value> = client
        .get(format!("{}/api/ota/devices", api_base()))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    if list.is_empty() {
        return Err("empty device list".into());
    }
    let list = Arc::new(list);
    *DEVICE_CACHE.lock().unwrap() = Some((Instant::now(), list.clone()));
    Ok(list)
}

fn dev_name(d: &Value) -> &str {
    d.get("name").and_then(|v| v.as_str()).unwrap_or("")
}

fn dev_brand(d: &Value) -> &str {
    d.get("brand").and_then(|v| v.as_str()).unwrap_or("OnePlus")
}

fn str_field(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string())
}

fn android_key_num(k: &str) -> u32 {
    k.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0)
}

fn brands(devices: &[Value]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for d in devices {
        let b = dev_brand(d);
        if !out.contains(&b) {
            out.push(b);
        }
    }
    out
}

/// Android version groups of a device, newest first.
fn android_keys(device: &Value) -> Vec<String> {
    let mut keys: Vec<String> = device
        .get("firmwareGroups")
        .and_then(|g| g.as_object())
        .map(|g| g.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort_by_key(|k| std::cmp::Reverse(android_key_num(k)));
    keys
}

fn group_variants<'a>(device: &'a Value, key: &str) -> Vec<&'a Value> {
    device
        .get("firmwareGroups")
        .and_then(|g| g.get(key))
        .and_then(|v| v.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn variant_region(v: &Value) -> &str {
    v.get("displayName").and_then(|x| x.as_str()).unwrap_or("")
}

/// Every region the device has firmware for, in a stable order.
fn device_regions(device: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in android_keys(device) {
        for v in group_variants(device, &key) {
            let r = variant_region(v).to_string();
            if !r.is_empty() && !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

/// Android versions (newest first) that have firmware for the region.
fn android_keys_for_region(device: &Value, region: &str) -> Vec<String> {
    android_keys(device)
        .into_iter()
        .filter(|k| group_variants(device, k).iter().any(|v| variant_region(v) == region))
        .collect()
}

fn norm(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Pick devices matching the query: exact name (with or without the brand) first,
/// then names containing every query word.
fn match_devices<'a>(devices: &'a [Value], query: &str) -> Vec<&'a Value> {
    let q = norm(query);
    let exact: Vec<&Value> = devices
        .iter()
        .filter(|d| {
            let b = norm(dev_brand(d));
            // "OnePlus 12R/Ace 3" should match "oneplus 12r", "12r" and "ace 3"
            dev_name(d).split('/').any(|part| {
                let p = norm(part);
                p == q || p.strip_prefix(b.as_str()) == Some(q.as_str()) || format!("{b}{p}") == q
            })
        })
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    let words: Vec<String> = query.split_whitespace().map(norm).filter(|w| !w.is_empty()).collect();
    devices
        .iter()
        .filter(|d| {
            let n = norm(&format!("{} {}", dev_brand(d), dev_name(d)));
            words.iter().all(|w| n.contains(w.as_str()))
        })
        .collect()
}

// ── OTA lookup ───────────────────────────────────────────────────────────────

struct Lookup {
    region: String,
    result: Result<Value, String>,
}

async fn fetch_best(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let ok = resp.status().is_success();
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if ok && v.get("components").and_then(|c| c.get(0)).is_some() {
        Ok(v)
    } else {
        Err(v.get("error").and_then(|e| e.as_str()).unwrap_or("no firmware found").to_string())
    }
}

async fn query_best(client: &reqwest::Client, device: &str, variant: &Value) -> Lookup {
    let region = variant_region(variant).to_string();
    let letter = variant.get("versionLetter").and_then(|v| v.as_str()).unwrap_or("A");
    let base = format!(
        "{}/api/ota/best/{}/{}",
        api_base(),
        urlencoding::encode(device),
        urlencoding::encode(&region)
    );
    let mut primary = format!("{base}?letter={}", urlencoding::encode(letter));
    if let Some(mode) = variant.get("reqMode").and_then(|v| v.as_str()) {
        primary.push_str(&format!("&mode={}", urlencoding::encode(mode)));
    }

    // Same order as the web UI: the exact letter/mode first, then the API's own fallback.
    let result = match fetch_best(client, &primary).await {
        Ok(v) => Ok(v),
        Err(_) => fetch_best(client, &base).await,
    };
    Lookup { region, result }
}

async fn format_lookup(l: &Lookup) -> String {
    let region = escape_html(&l.region);
    let data = match &l.result {
        Ok(v) => v,
        Err(e) => return format!("<b>{region}</b>: {}", escape_html(e)),
    };
    let comp = &data["components"][0];

    let version = str_field(data, "versionName")
        .or_else(|| str_field(comp, "versionName"))
        .or_else(|| str_field(comp, "componentVersion"))
        .unwrap_or_else(|| "?".to_string());
    let os = str_field(comp, "osVersion")
        .or_else(|| str_field(data, "osVersion"))
        .unwrap_or_else(|| "—".into());
    let android = str_field(comp, "androidVersion")
        .map(|a| format!("Android {a}"))
        .unwrap_or_default();
    let patch = str_field(comp, "securityPatch")
        .or_else(|| str_field(data, "securityPatch"))
        .unwrap_or_else(|| "—".into());
    let size = str_field(comp, "size")
        .and_then(|x| x.parse::<u64>().ok())
        .map(fmt_bytes)
        .unwrap_or_else(|| "—".into());
    let md5 = str_field(comp, "md5").unwrap_or_else(|| "—".into());
    let source = match str_field(data, "source").as_deref() {
        Some("fallback_oxygen_updater") => "Oxygen Updater".to_string(),
        _ => match str_field(data, "mode") {
            Some(m) => format!("OTA · {m}"),
            None => "OTA".to_string(),
        },
    };

    let link = match str_field(comp, "url").or_else(|| str_field(comp, "manualUrl")) {
        Some(u) => match resolve_ota_url(&u).await {
            Ok(r) => format!(
                "<a href=\"{}\">Download ({size})</a> · {}",
                escape_html(&r),
                validity_text(&r)
            ),
            Err(e) => format!(
                "<a href=\"{}\">Download (unresolved)</a> — {}",
                escape_html(&u),
                escape_html(&e)
            ),
        },
        None => "No download link".to_string(),
    };

    format!(
        "<b>{region}</b> · <code>{}</code>\n┣ {} {}\n┣ Patch: {}\n┣ Size: {size}\n┣ MD5: <code>{}</code>\n┣ Source: {}\n┗ {link}",
        escape_html(&version),
        escape_html(&os),
        escape_html(&android),
        escape_html(&patch),
        escape_html(&md5),
        escape_html(&source),
    )
}

/// Query every listed variant of one Android version and format the result message.
async fn lookup_text(client: &reqwest::Client, device: &Value, key: &str, variants: &[&Value]) -> String {
    let name = dev_name(device);
    let lookups = join_all(variants.iter().map(|v| query_best(client, name, v))).await;
    let blocks = join_all(lookups.iter().map(format_lookup)).await;
    format!(
        "<b>{}</b> · {}\n\n{}",
        escape_html(name),
        escape_html(key),
        blocks.join("\n\n")
    )
}

// ── Menus ────────────────────────────────────────────────────────────────────

fn btn(label: &str, data: String) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(label.to_string(), data)
}

/// Lay buttons out `per_row` to a row.
fn grid(buttons: Vec<InlineKeyboardButton>, per_row: usize) -> Vec<Vec<InlineKeyboardButton>> {
    buttons.chunks(per_row).map(|c| c.to_vec()).collect()
}

fn brand_menu(devices: &[Value]) -> (String, InlineKeyboardMarkup) {
    let buttons = brands(devices)
        .iter()
        .enumerate()
        .map(|(i, b)| btn(b, format!("oos:b:{i}:0")))
        .collect();
    ("<b>OOS OTA</b>\nSelect a brand:".to_string(), InlineKeyboardMarkup::new(grid(buttons, 3)))
}

fn device_menu(devices: &[Value], brand_idx: usize, page: usize) -> Option<(String, InlineKeyboardMarkup)> {
    let brand = *brands(devices).get(brand_idx)?;
    let list: Vec<(usize, &Value)> = devices
        .iter()
        .enumerate()
        .filter(|(_, d)| dev_brand(d) == brand)
        .collect();
    let pages = list.len().div_ceil(DEVICES_PER_PAGE).max(1);
    let page = page.min(pages - 1);

    let buttons = list
        .iter()
        .skip(page * DEVICES_PER_PAGE)
        .take(DEVICES_PER_PAGE)
        .map(|(i, d)| btn(dev_name(d), format!("oos:d:{i}")))
        .collect();
    let mut rows = grid(buttons, 2);

    let mut nav = Vec::new();
    if page > 0 {
        nav.push(btn("‹ Prev", format!("oos:b:{brand_idx}:{}", page - 1)));
    }
    nav.push(btn("« Brands", "oos:B".to_string()));
    if page + 1 < pages {
        nav.push(btn("Next ›", format!("oos:b:{brand_idx}:{}", page + 1)));
    }
    rows.push(nav);

    let page_note = if pages > 1 { format!(" (page {}/{pages})", page + 1) } else { String::new() };
    let text = format!("<b>{}</b> — select a device{page_note}:", escape_html(brand));
    Some((text, InlineKeyboardMarkup::new(rows)))
}

/// The brand index and device-menu page a device is listed on, for "back" buttons.
fn brand_page_of(devices: &[Value], dev_idx: usize) -> (usize, usize) {
    let brand = dev_brand(&devices[dev_idx]);
    let brand_idx = brands(devices).iter().position(|b| *b == brand).unwrap_or(0);
    let pos = devices[..dev_idx].iter().filter(|d| dev_brand(d) == brand).count();
    (brand_idx, pos / DEVICES_PER_PAGE)
}

fn region_menu(devices: &[Value], dev_idx: usize) -> Option<(String, InlineKeyboardMarkup)> {
    let device = devices.get(dev_idx)?;
    let regions = device_regions(device);
    let buttons = regions
        .iter()
        .enumerate()
        .map(|(i, r)| btn(r, format!("oos:r:{dev_idx}:{i}")))
        .collect();
    let mut rows = grid(buttons, 3);
    let (brand_idx, page) = brand_page_of(devices, dev_idx);
    rows.push(vec![btn("« Devices", format!("oos:b:{brand_idx}:{page}"))]);

    let text = if regions.is_empty() {
        format!("<b>{}</b> has no firmware listed.", escape_html(dev_name(device)))
    } else {
        format!("<b>{}</b> — select a region:", escape_html(dev_name(device)))
    };
    Some((text, InlineKeyboardMarkup::new(rows)))
}

fn android_menu(
    device: &Value,
    dev_idx: usize,
    region_idx: usize,
    region: &str,
    keys: &[String],
) -> (String, InlineKeyboardMarkup) {
    let buttons = keys
        .iter()
        .enumerate()
        .map(|(i, k)| btn(k, format!("oos:a:{dev_idx}:{region_idx}:{i}")))
        .collect();
    let mut rows = grid(buttons, 3);
    rows.push(vec![btn("« Regions", format!("oos:d:{dev_idx}"))]);
    let text = format!(
        "<b>{}</b> · {} — select an Android version:",
        escape_html(dev_name(device)),
        escape_html(region)
    );
    (text, InlineKeyboardMarkup::new(rows))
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

pub async fn oos_callback(bot: &Bot, q: &CallbackQuery, state: &AppState) -> ResponseResult<()> {
    let _ = bot.answer_callback_query(q.id.clone()).await;
    let Some(message) = &q.message else {
        return Ok(());
    };
    let chat_id = message.chat().id;
    let message_id = message.id();
    let expired = || "This menu is out of date; run /oos again.".to_string();

    let devices = match get_devices(&state.http_client).await {
        Ok(d) => d,
        Err(e) => {
            let text = format!("Could not load the device list: {}", escape_html(&e));
            show(bot, chat_id, message_id, text, None).await;
            return Ok(());
        }
    };

    let data = q.data.as_deref().unwrap_or_default();
    let parts: Vec<&str> = data.split(':').collect();
    let num = |i: usize| parts.get(i).and_then(|s| s.parse::<usize>().ok());

    let step = parts.get(1).copied().unwrap_or_default();
    match step {
        "B" => {
            let (text, kb) = brand_menu(&devices);
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        "b" => match device_menu(&devices, num(2).unwrap_or(0), num(3).unwrap_or(0)) {
            Some((text, kb)) => show(bot, chat_id, message_id, text, Some(kb)).await,
            None => show(bot, chat_id, message_id, expired(), None).await,
        },
        "d" => match num(2).and_then(|d| region_menu(&devices, d)) {
            Some((text, kb)) => show(bot, chat_id, message_id, text, Some(kb)).await,
            None => show(bot, chat_id, message_id, expired(), None).await,
        },
        "r" | "a" => {
            let device = num(2).and_then(|i| devices.get(i).map(|d| (i, d)));
            let region = device.and_then(|(_, d)| num(3).and_then(|i| device_regions(d).get(i).cloned()));
            let (Some((dev_idx, device)), Some(region)) = (device, region) else {
                show(bot, chat_id, message_id, expired(), None).await;
                return Ok(());
            };
            let region_idx = num(3).unwrap_or(0);
            let keys = android_keys_for_region(device, &region);

            // The Android version: chosen from the menu, or the only one there is.
            let key = if step == "a" {
                num(4).and_then(|i| keys.get(i)).cloned()
            } else if keys.len() == 1 {
                keys.first().cloned()
            } else {
                let (text, kb) = android_menu(device, dev_idx, region_idx, &region, &keys);
                show(bot, chat_id, message_id, text, Some(kb)).await;
                return Ok(());
            };
            let Some(key) = key else {
                show(bot, chat_id, message_id, expired(), None).await;
                return Ok(());
            };

            let querying = format!(
                "Querying OTA for <b>{}</b> · {} · {}...",
                escape_html(dev_name(device)),
                escape_html(&region),
                escape_html(&key)
            );
            show(bot, chat_id, message_id, querying, None).await;

            let variants: Vec<&Value> = group_variants(device, &key)
                .into_iter()
                .filter(|v| variant_region(v) == region)
                .take(1)
                .collect();
            let text = lookup_text(&state.http_client, device, &key, &variants).await;
            let kb = InlineKeyboardMarkup::new(vec![vec![
                btn("« Regions", format!("oos:d:{dev_idx}")),
                btn("« Brands", "oos:B".to_string()),
            ]]);
            show(bot, chat_id, message_id, text, Some(kb)).await;
        }
        _ => {}
    }
    Ok(())
}

// ── Command ──────────────────────────────────────────────────────────────────

const USAGE_HINT: &str = "\n\n<i>Or type</i> <code>/oos &lt;device&gt; [region] [android]</code>, \
e.g. <code>/oos 13 EU 16</code>, or <code>/oos &lt;downloadCheck link&gt;</code> to resolve an OTA link.";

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
        if !is_ota_gateway_url(link) {
            bot.send_message(msg.chat.id, "That is not an OTA downloadCheck link; it can be downloaded as is.")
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

    let client = &state.http_client;
    let devices = match get_devices(client).await {
        Ok(d) => d,
        Err(e) => {
            bot.send_message(msg.chat.id, format!("Could not load the device list from the OTA API: {e}"))
                .in_topic(msg)
                .await?;
            return Ok(());
        }
    };

    if args.is_empty() {
        let (text, kb) = brand_menu(&devices);
        bot.send_message(msg.chat.id, format!("{text}{USAGE_HINT}"))
            .in_topic(msg)
            .parse_mode(ParseMode::Html)
            .reply_markup(kb)
            .await?;
        return Ok(());
    }

    let status = bot.send_message(msg.chat.id, "Looking up OTA...").in_topic(msg).await?;
    let edit = |text: String| show(bot, msg.chat.id, status.id, text, None);

    // A region may appear anywhere after the device name; an Android version
    // ("16", "a16", "android16") may close the arguments.
    let known_regions: Vec<String> = devices
        .iter()
        .flat_map(device_regions)
        .map(|r| r.to_uppercase())
        .collect();
    let mut words: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut region: Option<String> = None;
    if words.len() > 1 {
        if let Some(pos) = (1..words.len())
            .rev()
            .find(|&i| known_regions.contains(&words[i].to_uppercase()))
        {
            region = Some(words.remove(pos).to_uppercase());
        }
    }
    let mut android: Option<u32> = None;
    if words.len() > 1 {
        let last = words[words.len() - 1].to_lowercase();
        let stripped = last
            .strip_prefix("android")
            .or_else(|| last.strip_prefix('a'))
            .map(|s| s.to_string());
        let explicit = stripped.is_some();
        let num = stripped.unwrap_or_else(|| last.clone());
        let is_num = !num.is_empty() && num.chars().all(|c| c.is_ascii_digit());
        // A bare "16" only counts when the words before it already name exactly one device.
        if is_num
            && (explicit
                || (num.len() == 2
                    && match_devices(&devices, &words[..words.len() - 1].join(" ")).len() == 1))
        {
            android = num.parse().ok();
            words.pop();
        }
    }
    let query = words.join(" ");

    let matches = match_devices(&devices, &query);
    let device = match matches.as_slice() {
        [] => {
            edit(format!("No device matches <code>{}</code>.", escape_html(&query))).await;
            return Ok(());
        }
        [one] => *one,
        many => {
            let list: Vec<String> = many
                .iter()
                .take(15)
                .map(|d| format!("• <code>{}</code>", escape_html(dev_name(d))))
                .collect();
            let more = if many.len() > 15 { format!("\n…and {} more", many.len() - 15) } else { String::new() };
            edit(format!(
                "<code>{}</code> matches several devices:\n{}{more}",
                escape_html(&query),
                list.join("\n")
            ))
            .await;
            return Ok(());
        }
    };
    let name = dev_name(device);

    // Without a version, use the newest one (that has the requested region, if any).
    let keys = match region.clone() {
        Some(r) => match device_regions(device).into_iter().find(|x| x.eq_ignore_ascii_case(&r)) {
            Some(canon) => {
                let keys = android_keys_for_region(device, &canon);
                region = Some(canon);
                keys
            }
            None => {
                edit(format!(
                    "{} has no {} firmware. Regions: {}",
                    escape_html(name),
                    escape_html(&r),
                    escape_html(&device_regions(device).join(", "))
                ))
                .await;
                return Ok(());
            }
        },
        None => android_keys(device),
    };
    let key = match android {
        Some(n) => keys.iter().find(|k| android_key_num(k) == n).cloned(),
        None => keys.first().cloned(),
    };
    let Some(key) = key else {
        edit(format!(
            "{} has no Android {} firmware{}. Available: {}",
            escape_html(name),
            android.unwrap_or(0),
            region.as_deref().map(|r| format!(" for {}", escape_html(r))).unwrap_or_default(),
            escape_html(&keys.join(", "))
        ))
        .await;
        return Ok(());
    };

    let mut variants: Vec<&Value> = Vec::new();
    for v in group_variants(device, &key) {
        let r = variant_region(v);
        if variants.iter().any(|x| variant_region(x) == r) {
            continue;
        }
        if region.as_deref().map_or(true, |want| r == want) {
            variants.push(v);
        }
    }

    let regions_list: Vec<&str> = variants.iter().map(|v| variant_region(v)).collect();
    edit(format!(
        "Querying OTA for <b>{}</b> ({}) · {}...",
        escape_html(name),
        escape_html(&key),
        escape_html(&regions_list.join(", "))
    ))
    .await;

    let text = lookup_text(client, device, &key, &variants).await;
    edit(text).await;
    Ok(())
}
