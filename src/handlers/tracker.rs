use crate::state::AppState;
use crate::utils::{escape_html, no_preview, safe_edit_message, send_edit};
use chrono::{Duration, Utc};
use serde_json::Value;
use crate::utils::InTopic;
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, InputFile,
    Message, ParseMode,
};

pub async fn source_tracker_cmd(bot: &Bot, msg: &Message) -> ResponseResult<()> {
    let keyboard = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("LineageOS", "track_LineageOS"),
        InlineKeyboardButton::callback("YAAP", "track_yaap"),
    ]]);

    bot.send_message(
        msg.chat.id,
        "Select the organization to track commits for the past week:",
    ).in_topic(msg)
    .reply_markup(keyboard)
    .await?;

    Ok(())
}

/// One commit, as listed.
struct Commit<'a> {
    sha: &'a str,
    url: &'a str,
    repo: &'a str,
    title: &'a str,
}

impl<'a> Commit<'a> {
    fn new(item: &'a Value, org: &'a str) -> Self {
        let sha = item.get("sha").and_then(Value::as_str).unwrap_or_default();
        let message = item.get("commit").and_then(|c| c.get("message")).and_then(Value::as_str);
        Commit {
            sha: sha.get(..7).unwrap_or(sha),
            url: item.get("html_url").and_then(Value::as_str).unwrap_or_default(),
            repo: item.get("repository").and_then(|r| r.get("name")).and_then(Value::as_str).unwrap_or(org),
            title: message.and_then(|m| m.lines().next()).unwrap_or_default(),
        }
    }
}

/// The org's commits from the past week, up to 5 pages of 100. Errors are user-facing.
async fn fetch_commits(state: &AppState, org: &str) -> Result<Vec<Value>, String> {
    let one_week_ago = (Utc::now() - Duration::days(7)).format("%Y-%m-%d");
    let mut commits = Vec::new();
    for page in 1..=5 {
        let url = format!(
            "https://api.github.com/search/commits?q=org:{org}+committer-date:>{one_week_ago}&per_page=100&page={page}"
        );
        let resp = state
            .http_client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "tgbot")
            .send()
            .await
            .map_err(|e| format!("Error fetching commits: {e}"))?;
        if !resp.status().is_success() {
            if page == 1 {
                return Err(format!("Failed to fetch commits. GitHub API Status: {}", resp.status()));
            }
            break;
        }
        let Ok(data) = resp.json::<Value>().await else {
            break;
        };
        let items = data.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        let last_page = items.len() < 100;
        commits.extend(items);
        if last_page {
            break;
        }
    }
    Ok(commits)
}

pub async fn source_tracker_callback(
    bot: &Bot,
    q: &CallbackQuery,
    state: &AppState,
) -> ResponseResult<()> {
    let _ = bot.answer_callback_query(q.id.clone()).await;

    let Some(org) = q.data.as_deref().and_then(|d| d.strip_prefix("track_")) else {
        return Ok(());
    };
    let Some(message) = &q.message else {
        return Ok(());
    };
    let (chat_id, message_id) = (message.chat().id, message.id());
    let edit = |text: String| async move { safe_edit_message(bot, chat_id, message_id, &text, None, None).await };

    edit(format!("Fetching recent commits for {org}...")).await;
    let items = match fetch_commits(state, org).await {
        Ok(items) => items,
        Err(e) => {
            edit(e).await;
            return Ok(());
        }
    };
    if items.is_empty() {
        edit(format!("No commits found in the past week for {org}.")).await;
        return Ok(());
    }
    let commits: Vec<Commit> = items.iter().map(|item| Commit::new(item, org)).collect();

    let mut html_msg = format!("Commits in the past week for <b>{}</b>:\n\n", escape_html(org));
    for c in &commits {
        html_msg.push_str(&format!(
            "- <a href=\"{}\">{}</a> ({}): {}\n",
            c.url,
            c.sha,
            escape_html(c.repo),
            escape_html(c.title)
        ));
    }

    if html_msg.chars().count() <= 4000 {
        send_edit(
            bot.edit_message_text(chat_id, message_id, html_msg)
                .parse_mode(ParseMode::Html)
                .link_preview_options(no_preview()),
        )
        .await;
        return Ok(());
    }

    let mut plain_msg = format!("Commits in the past week for {org}:\n\n");
    for c in &commits {
        plain_msg.push_str(&format!("- {} ({}): {}\n  Link: {}\n", c.sha, c.repo, c.title, c.url));
    }
    edit("Too many commits to display! Sending as a file...".to_string()).await;

    let file = InputFile::memory(plain_msg.into_bytes()).file_name(format!("{org}_recent_commits.txt"));
    let mut req = bot.send_document(chat_id, file).caption(format!("Recent commits for {org}"));
    if let Some(m) = message.regular_message() {
        req = req.in_topic(m);
    }
    let _ = req.await;
    Ok(())
}
