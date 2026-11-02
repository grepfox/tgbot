use crate::utils::escape_html;
use regex::Regex;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use crate::utils::InTopic;
use teloxide::prelude::*;
use teloxide::types::{Message, ParseMode};
use tokio::process::Command;

pub fn clean_neofetch_ansi(raw_bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw_bytes);
    let mut grid: HashMap<(i32, i32), char> = HashMap::new();
    let mut x: i32 = 0;
    let mut y: i32 = 0;
    let mut max_x: i32 = 0;
    let mut max_y: i32 = 0;

    let ansi_re = Regex::new(r"\x1b\[([?0-9;]*)([a-zA-Z])").unwrap();
    let mut last_idx = 0;

    for mat in ansi_re.find_iter(&text) {
        let normal_text = &text[last_idx..mat.start()];
        for ch in normal_text.chars() {
            if ch == '\n' {
                y += 1;
                x = 0;
            } else if ch == '\r' {
                x = 0;
            } else {
                grid.insert((x, y), ch);
                x += 1;
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }

        let caps = ansi_re.captures(mat.as_str()).unwrap();
        let args_str = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
        let cmd = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
        last_idx = mat.end();

        let clean_args = args_str.trim_start_matches('?');
        let args: Vec<i32> = clean_args
            .split(';')
            .filter_map(|v| v.parse::<i32>().ok())
            .collect();

        match cmd {
            "A" => {
                let val = *args.first().unwrap_or(&1);
                y = 0.max(y - val);
            }
            "B" => {
                let val = *args.first().unwrap_or(&1);
                y += val;
                max_y = max_y.max(y);
            }
            "C" => {
                let val = *args.first().unwrap_or(&1);
                x += val;
                max_x = max_x.max(x);
            }
            "D" => {
                let val = *args.first().unwrap_or(&1);
                x = 0.max(x - val);
            }
            _ => {}
        }
    }

    let remaining_text = &text[last_idx..];
    for ch in remaining_text.chars() {
        if ch == '\n' {
            y += 1;
            x = 0;
        } else if ch == '\r' {
            x = 0;
        } else {
            grid.insert((x, y), ch);
            x += 1;
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    let mut lines = Vec::new();
    for cur_y in 0..=max_y {
        let mut line_chars = Vec::new();
        for cur_x in 0..=max_x {
            line_chars.push(*grid.get(&(cur_x, cur_y)).unwrap_or(&' '));
        }
        let line_str: String = line_chars.into_iter().collect();
        lines.push(line_str.trim_end().to_string());
    }

    while lines.last().map(|s| s.is_empty()).unwrap_or(false) {
        lines.pop();
    }

    lines.join("\n")
}

async fn run_command(mut cmd: Command) -> Result<Vec<u8>, String> {
    let output = cmd.output().await.map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        Err(if stderr.is_empty() {
            format!("exited with {}", output.status)
        } else {
            stderr.to_string()
        })
    }
}

/// Run the host's own fastfetch from inside the container by chrooting into
/// the host root (mounted at `/host`). This reports the real host instead of
/// the Docker container and picks up `~/.config/fastfetch` from `HOST_HOME`.
async fn run_host_fastfetch() -> Result<Vec<u8>, String> {
    let host_home = std::env::var("HOST_HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .ok_or_else(|| "HOST_HOME is not set".to_string())?;
    let host_root = std::env::var("HOST_ROOT").unwrap_or_else(|_| "/host".to_string());

    let root = Path::new(&host_root);
    if !root.is_dir() {
        return Err(format!("{host_root} is not mounted"));
    }

    let host_home = host_home.trim_end_matches('/');
    let home_in_root = root.join(host_home.trim_start_matches('/'));
    let meta = std::fs::metadata(&home_in_root)
        .map_err(|e| format!("cannot read {host_home}: {e}"))?;

    if !root.join("usr/bin/fastfetch").exists()
        && !root.join("usr/local/bin/fastfetch").exists()
        && !root.join("bin/fastfetch").exists()
    {
        return Err("fastfetch is not installed on the host".to_string());
    }

    let mut cmd = Command::new("chroot");
    cmd.arg(format!("--userspec={}:{}", meta.uid(), meta.gid()));
    cmd.arg(&host_root);
    if root.join("usr/bin/fastfetch").exists() {
        cmd.arg("/usr/bin/fastfetch");
    } else if root.join("usr/local/bin/fastfetch").exists() {
        cmd.arg("/usr/local/bin/fastfetch");
    } else {
        cmd.arg("/bin/fastfetch");
    }

    let config = home_in_root.join(".config/fastfetch/config.jsonc");
    if config.exists() {
        cmd.arg("--config");
        cmd.arg(format!("{host_home}/.config/fastfetch/config.jsonc"));
    }

    cmd.env("HOME", host_home)
        .env("XDG_CONFIG_HOME", format!("{host_home}/.config"));

    run_command(cmd).await
}

async fn system_info() -> Result<Vec<u8>, String> {
    let mut errors = Vec::new();

    match run_host_fastfetch().await {
        Ok(output) => return Ok(output),
        Err(e) => errors.push(format!("host fastfetch: {e}")),
    }

    match run_command(Command::new("fastfetch")).await {
        Ok(output) => return Ok(output),
        Err(e) => errors.push(format!("fastfetch: {e}")),
    }

    Err(errors.join("; "))
}

pub async fn neofetch_cmd(bot: &Bot, msg: &Message) -> ResponseResult<()> {
    match system_info().await {
        Ok(output) => {
            let clean = clean_neofetch_ansi(&output);
            if clean.trim().is_empty() {
                bot.send_message(msg.chat.id, "Error: fastfetch returned empty output.").in_topic(msg)
                    .await?;
                return Ok(());
            }

            let resp = format!("<pre>{}</pre>", escape_html(&clean));
            bot.send_message(msg.chat.id, resp).in_topic(msg)
                .parse_mode(ParseMode::Html)
                .await?;
        }
        Err(e) => {
            bot.send_message(msg.chat.id, format!("Error running fastfetch: {e}")).in_topic(msg)
                .await?;
        }
    }

    Ok(())
}
