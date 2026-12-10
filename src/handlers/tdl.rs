use crate::utils::escape_html;
use std::collections::HashMap;
use std::fs;
use crate::utils::InTopic;
use teloxide::prelude::*;
use teloxide::types::{Message, ParseMode};

const TDL_FILE: &str = "tdl_data.json";

fn tdl_load() -> HashMap<String, Vec<String>> {
    fs::read_to_string(TDL_FILE)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

fn tdl_save(data: &HashMap<String, Vec<String>>) {
    if let Ok(content) = serde_json::to_string_pretty(data) {
        let _ = fs::write(TDL_FILE, content);
    }
}

fn tdl_render(items: &[String]) -> String {
    if items.is_empty() {
        return "<b>Your To-Do List</b>\n\n<i>Nothing here yet. Add something with /tdl &lt;item&gt;</i>"
            .to_string();
    }
    let lines: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, item)| format!("  {}. {}", i + 1, escape_html(item)))
        .collect();
    let body = lines.join("\n");
    format!("<b>Your To-Do List</b>\n<pre>{body}</pre>")
}

pub async fn tdl_cmd(bot: &Bot, msg: &Message, args: &[String]) -> ResponseResult<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let mut data = tdl_load();
    let items = data.entry(user.id.to_string()).or_default();

    let reply = match args.first().map(|a| a.to_ascii_lowercase()).as_deref() {
        None => tdl_render(items),
        Some("clear") => {
            items.clear();
            tdl_save(&data);
            "To-do list cleared.".to_string()
        }
        Some("del") => match args.get(1) {
            None => "Usage: /tdl del &lt;number&gt;".to_string(),
            Some(arg) => match arg.parse::<usize>() {
                Ok(num) if (1..=items.len()).contains(&num) => {
                    let removed = items.remove(num - 1);
                    let reply = format!("Removed: <code>{}</code>\n\n{}", escape_html(&removed), tdl_render(items));
                    tdl_save(&data);
                    reply
                }
                _ => format!("No item #{} in your list.", escape_html(arg)),
            },
        },
        Some(_) => {
            let item = args.join(" ");
            let reply = format!("Added: <code>{}</code>\n\n", escape_html(&item));
            items.push(item);
            let reply = reply + &tdl_render(items);
            tdl_save(&data);
            reply
        }
    };

    bot.send_message(msg.chat.id, reply).in_topic(msg).parse_mode(ParseMode::Html).await?;
    Ok(())
}
