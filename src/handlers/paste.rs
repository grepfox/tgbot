use crate::state::AppState;
use crate::utils::{
    attachment, download_telegram_file, no_preview, safe_edit_message, send_edit, text_of, Attachment,
    InTopic,
};
use teloxide::prelude::*;
use teloxide::types::{ChatId, Message, MessageId};

pub async fn upload_to_pastebin(
    client: &reqwest::Client,
    filename: &str,
    data: Vec<u8>,
) -> Result<String, String> {
    let part = reqwest::multipart::Part::bytes(data)
        .file_name(filename.to_string())
        .mime_str("text/plain")
        .map_err(|e| e.to_string())?;

    let form = reqwest::multipart::Form::new().part("file", part);

    let resp = client
        .post("https://paste.grepfox.online/")
        .multipart(form)
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!("Failed to paste. Status code: {status}"));
    }

    let text = resp.text().await.map_err(|e| e.to_string())?;
    Ok(text.trim().to_string())
}

async fn edit_paste_success(bot: &Bot, chat_id: ChatId, message_id: MessageId, url: &str) {
    let raw_url = format!("{}/raw", url.trim_end_matches('/'));
    let text = format!("Pasted successfully: {url}\nView Raw: {raw_url}");
    send_edit(
        bot.edit_message_text(chat_id, message_id, text)
            .link_preview_options(no_preview()),
    )
    .await;
}

/// Download a Telegram file and upload it to the pastebin.
async fn paste_file(bot: &Bot, state: &AppState, file: &Attachment, status: (ChatId, MessageId)) -> Result<String, String> {
    let dir = tempfile::Builder::new().prefix("tg_paste_").tempdir().map_err(|e| e.to_string())?;
    let local_path = dir.path().join(&file.name);
    download_telegram_file(bot, state, &file.file_id, &local_path).await?;
    safe_edit_message(bot, status.0, status.1, "Uploading file to pastebin...", None, None).await;
    let bytes = tokio::fs::read(&local_path).await.map_err(|e| format!("reading file: {e}"))?;
    upload_to_pastebin(&state.http_client, &file.name, bytes).await
}

pub async fn paste_cmd(
    bot: &Bot,
    msg: &Message,
    args: &[String],
    state: &AppState,
) -> ResponseResult<()> {
    let file = attachment(msg, "paste.txt")
        .or_else(|| msg.reply_to_message().and_then(|r| attachment(r, "paste.txt")));

    let mut text_content = args.join(" ");
    if file.is_none() && text_content.is_empty() {
        if let Some(reply) = msg.reply_to_message() {
            text_content = text_of(reply).to_string();
        }
    }

    let (status_text, result) = if let Some(file) = &file {
        ("Fetching file from Telegram...", Some(file))
    } else if !text_content.is_empty() {
        ("Uploading paste...", None)
    } else {
        bot.send_message(
            msg.chat.id,
            "Please provide text, reply to a message containing text/file, or upload a file to paste.",
        ).in_topic(msg)
        .await?;
        return Ok(());
    };

    let status_msg = bot.send_message(msg.chat.id, status_text).in_topic(msg).await?;
    let pasted = match result {
        Some(file) => paste_file(bot, state, file, (msg.chat.id, status_msg.id)).await,
        None => upload_to_pastebin(&state.http_client, "paste.txt", text_content.into_bytes()).await,
    };
    match pasted {
        Ok(url) => edit_paste_success(bot, msg.chat.id, status_msg.id, &url).await,
        Err(e) => {
            safe_edit_message(bot, msg.chat.id, status_msg.id, &format!("Error: {e}"), None, None).await;
        }
    }
    Ok(())
}
