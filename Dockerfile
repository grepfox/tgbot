FROM rust:bookworm AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    aria2 \
    ffmpeg \
    unzip \
    docker.io \
    python3 \
    libatomic1 \
    && curl -L https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o /usr/local/bin/yt-dlp \
    && chmod a+rx /usr/local/bin/yt-dlp \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

# Install rclone from upstream: Debian's package is years behind (bookworm ships
# 1.60), and that version kept restarting large Drive uploads from scratch.
RUN ARCH="$(dpkg --print-architecture)" \
    && case "$ARCH" in \
        amd64|arm64) ;; \
        *) echo "Unsupported architecture: $ARCH" >&2; exit 1 ;; \
    esac \
    && curl -fsSL "https://downloads.rclone.org/rclone-current-linux-${ARCH}.zip" -o /tmp/rclone.zip \
    && unzip -q /tmp/rclone.zip -d /tmp/rclone \
    && install -m 0755 /tmp/rclone/rclone-*/rclone /usr/local/bin/rclone \
    && rm -rf /tmp/rclone.zip /tmp/rclone \
    && rclone version

# Install the Node.js
RUN ARCH="$(dpkg --print-architecture)" \
    && case "$ARCH" in \
        amd64) NODE_ARCH="x64" ;; \
        arm64) NODE_ARCH="arm64" ;; \
        *) echo "Unsupported architecture: $ARCH" >&2; exit 1 ;; \
    esac \
    && NODE_VERSION="$(curl -fsSL https://nodejs.org/dist/index.json | grep -o '"version":"v[^"]*"' | cut -d'"' -f4 | grep -v -- '-' | head -n1)" \
    && curl -fsSL "https://nodejs.org/dist/${NODE_VERSION}/node-${NODE_VERSION}-linux-${NODE_ARCH}.tar.gz" -o /tmp/node.tar.gz \
    && tar -xzf /tmp/node.tar.gz -C /usr/local --strip-components=1 \
    && rm /tmp/node.tar.gz \
    && node --version \
    && npm --version

COPY --from=builder /app/target/release/tgbot /usr/local/bin/tgbot

WORKDIR /app

CMD ["tgbot"]
