use crate::utils::escape_html;
use regex::Regex;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::LazyLock;
use crate::utils::InTopic;
use teloxide::prelude::*;
use teloxide::types::{Message, ParseMode};
use tokio::process::Command;

/// A character grid that text and ANSI cursor movements are written into, the way a
/// terminal would show them.
#[derive(Default)]
struct Screen {
    grid: HashMap<(i32, i32), char>,
    x: i32,
    y: i32,
    max_x: i32,
    max_y: i32,
}

impl Screen {
    fn write(&mut self, text: &str) {
        for ch in text.chars() {
            match ch {
                '\n' => {
                    self.y += 1;
                    self.x = 0;
                }
                '\r' => self.x = 0,
                _ => {
                    self.grid.insert((self.x, self.y), ch);
                    self.x += 1;
                    self.max_x = self.max_x.max(self.x);
                    self.max_y = self.max_y.max(self.y);
                }
            }
        }
    }

    /// Cursor up, down, forward or back (`A`/`B`/`C`/`D`) by `n`; other commands are ignored.
    fn move_cursor(&mut self, cmd: &str, n: i32) {
        match cmd {
            "A" => self.y = 0.max(self.y - n),
            "B" => {
                self.y += n;
                self.max_y = self.max_y.max(self.y);
            }
            "C" => {
                self.x += n;
                self.max_x = self.max_x.max(self.x);
            }
            "D" => self.x = 0.max(self.x - n),
            _ => {}
        }
    }

    fn render(&self) -> String {
        let mut lines: Vec<String> = (0..=self.max_y)
            .map(|y| {
                let line: String = (0..=self.max_x).map(|x| *self.grid.get(&(x, y)).unwrap_or(&' ')).collect();
                line.trim_end().to_string()
            })
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }
}

pub fn clean_neofetch_ansi(raw_bytes: &[u8]) -> String {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[([?0-9;]*)([a-zA-Z])").unwrap());
    let text = String::from_utf8_lossy(raw_bytes);
    let mut screen = Screen::default();
    let mut last_idx = 0;

    for caps in ANSI.captures_iter(&text) {
        let whole = caps.get(0).unwrap();
        screen.write(&text[last_idx..whole.start()]);
        last_idx = whole.end();
        let n = caps[1].trim_start_matches('?').split(';').find_map(|v| v.parse().ok()).unwrap_or(1);
        screen.move_cursor(&caps[2], n);
    }
    screen.write(&text[last_idx..]);
    screen.render()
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

    let fastfetch = ["usr/bin/fastfetch", "usr/local/bin/fastfetch", "bin/fastfetch"]
        .into_iter()
        .find(|path| root.join(path).exists())
        .ok_or("fastfetch is not installed on the host")?;

    let mut cmd = Command::new("chroot");
    cmd.arg(format!("--userspec={}:{}", meta.uid(), meta.gid()))
        .arg(&host_root)
        .arg(format!("/{fastfetch}"));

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
