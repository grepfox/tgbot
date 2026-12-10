pub mod help;
pub mod mirror;
pub mod neofetch;
pub mod nowplaying;
pub mod oos;
pub mod paste;
pub mod social;
pub mod status;
pub mod tdl;
pub mod tracker;

use crate::state::AppState;
use crate::utils::{command_sender, parse_command, text_of};
use teloxide::prelude::*;
use teloxide::types::{CallbackQuery, Message};

pub async fn handle_message(bot: Bot, msg: Message, state: AppState) -> ResponseResult<()> {
    let full_text = text_of(&msg).trim();

    if let Some((cmd, args)) = parse_command(full_text) {
        let args: Vec<String> = args.map(str::to_string).collect();

        match cmd {
            "start" | "help" => {
                help::start_or_help(&bot, &msg).await?;
            }
            "status" => {
                status::status_cmd(&bot, &msg).await?;
            }
            "paste" => {
                paste::paste_cmd(&bot, &msg, &args, &state).await?;
            }
            "source_tracker" => {
                tracker::source_tracker_cmd(&bot, &msg).await?;
            }
            "mirror" => {
                mirror::mirror_cmd(&bot, &msg, &args, &state).await?;
            }
            "oos" => {
                oos::oos_cmd(&bot, &msg, &args, &state).await?;
            }
            "tdl" => {
                tdl::tdl_cmd(&bot, &msg, &args).await?;
            }
            "nowplaying" => {
                nowplaying::nowplaying_cmd(&bot, &msg, &state).await?;
            }
            "neofetch" => {
                neofetch::neofetch_cmd(&bot, &msg).await?;
            }
            _ => {}
        }
        return Ok(());
    }

    if let Some(url) = social::detect_social_url(full_text) {
        social::social_media_handler(bot, msg, state, url).await?;
    }

    Ok(())
}

pub async fn handle_callback_query(
    bot: Bot,
    q: CallbackQuery,
    state: AppState,
) -> ResponseResult<()> {
    // A menu sent as a reply to a command belongs to whoever sent the command.
    let owner = q.message.as_ref().and_then(|m| m.regular_message()).and_then(command_sender);
    if owner.is_some_and(|owner| owner != q.from.id) {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Only the person who ran this command can use these buttons.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    let data = q.data.as_deref().unwrap_or_default();
    if data.starts_with("track_") {
        tracker::source_tracker_callback(&bot, &q, &state).await?;
    } else if data.starts_with("oos:") {
        oos::oos_callback(&bot, &q, &state).await?;
    } else if data.starts_with("cancel_") {
        mirror::cancel_callback(&bot, &q, &state).await?;
    }
    Ok(())
}
