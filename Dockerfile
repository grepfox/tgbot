FROM archlinux/archlinux:latest AS builder

RUN pacman -Syu --noconfirm --needed rust pkgconf openssl && pacman -Scc --noconfirm

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release

FROM archlinux/archlinux:latest

RUN pacman -Syu --noconfirm --needed \
    ca-certificates \
    aria2 \
    ffmpeg \
    unzip \
    docker \
    python \
    rclone \
    yt-dlp \
    deno \
    && pacman -Scc --noconfirm

COPY --from=builder /app/target/release/tgbot /usr/local/bin/tgbot

WORKDIR /app

CMD ["tgbot"]
