# syntax=docker/dockerfile:1

# ---------- Dependency planner (cargo-chef) ----------
FROM lukemathwalker/cargo-chef:latest-rust-1-slim-bookworm AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# ---------- Build ----------
FROM chef AS builder
# Compile-time SQL: the checked query metadata in .sqlx is committed, so the
# build never needs a live database or DATABASE_URL.
ENV SQLX_OFFLINE=true
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --package app --bin music-bot --bin music-bot-worker --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked --package app --bin music-bot --bin music-bot-worker

# ---------- ytdlprs (Rust yt-dlp replacement) ----------
FROM lukemathwalker/cargo-chef:latest-rust-1-slim-bookworm AS ytdlprs-builder
ARG YTDLPRS_REV=6c17599ee50574ea89553f1a8cc8833b4ffecd95
WORKDIR /ytdlprs
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && curl -fSL "https://github.com/lolikhehe/yt-dlprs-maslo/archive/${YTDLPRS_REV}.tar.gz" \
      | tar -xz --strip-components=1 \
 && cargo build --release --locked --bin ytdlprs \
 && strip /ytdlprs/target/release/ytdlprs

# ---------- Minimal audio-only ffmpeg + static fpcalc ----------
FROM debian:bookworm-slim AS ffmpeg-builder
ARG FFMPEG_VERSION=7.1.1
ARG CHROMAPRINT_VERSION=1.5.1
WORKDIR /build
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential pkg-config nasm yasm curl ca-certificates xz-utils \
      zlib1g-dev libmp3lame-dev libopus-dev \
 && rm -rf /var/lib/apt/lists/* \
 && curl -fSL "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
      | tar -xJ --strip-components=1 \
 && ./configure \
      --prefix=/opt/ffmpeg \
      --enable-small \
      --disable-everything \
      --disable-doc \
      --disable-debug \
      --disable-ffplay \
      --disable-ffprobe \
      --disable-network \
      --disable-autodetect \
      --enable-zlib \
      --enable-libmp3lame \
      --enable-libopus \
      --enable-protocol=file,pipe \
      --enable-demuxer=mov,mp3,flac,ogg,matroska,wav,aac,mpegts,image2,mjpeg,png_pipe,webp_pipe \
      --enable-muxer=ipod,mp4,mp3,flac,ogg,opus,matroska,webm,wav,image2,mjpeg \
      --enable-decoder=aac,mp3,mp3float,flac,opus,libopus,vorbis,alac,pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,pcm_u8,mjpeg,png,webp \
      --enable-encoder=aac,flac,libmp3lame,libopus,pcm_s16le,mjpeg \
      --enable-parser=aac,mpegaudio,flac,opus,vorbis,mjpeg,png,webp \
      --enable-bsf=aac_adtstoasc \
      --enable-filter=aresample,aformat,volume,alimiter,anull,anullsink,scale,loudnorm \
 && make -j"$(nproc)" \
 && make install \
 && strip /opt/ffmpeg/bin/ffmpeg \
 && curl -fSL "https://github.com/acoustid/chromaprint/releases/download/v${CHROMAPRINT_VERSION}/chromaprint-fpcalc-${CHROMAPRINT_VERSION}-linux-x86_64.tar.gz" \
      | tar -xz -C /tmp \
 && cp "/tmp/chromaprint-fpcalc-${CHROMAPRINT_VERSION}-linux-x86_64/fpcalc" /opt/ffmpeg/bin/fpcalc \
 && chmod 755 /opt/ffmpeg/bin/fpcalc

# ---------- Local Telegram Bot API bundle (for 2-service clouds) ----------
FROM aiogram/telegram-bot-api:latest AS botapi-bundle
RUN mkdir -p /opt/botapi \
 && cp -L /usr/local/bin/telegram-bot-api /lib/ld-musl-x86_64.so.1 \
      /usr/lib/libssl.so.3 /usr/lib/libcrypto.so.3 /usr/lib/libz.so.1 \
      /usr/lib/libstdc++.so.6 /usr/lib/libgcc_s.so.1 /opt/botapi/

# ---------- Runtime ----------
FROM debian:bookworm-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl tini libmp3lame0 libopus0 zlib1g \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin bot

WORKDIR /app
COPY --from=ffmpeg-builder /opt/ffmpeg/bin/ffmpeg /usr/bin/ffmpeg
COPY --from=ffmpeg-builder /opt/ffmpeg/bin/fpcalc /usr/local/bin/fpcalc
COPY --from=ytdlprs-builder /ytdlprs/target/release/ytdlprs /usr/local/bin/ytdlprs
COPY --from=botapi-bundle /opt/botapi /opt/botapi
COPY --from=builder /app/target/release/music-bot /usr/local/bin/music-bot
COPY --from=builder /app/target/release/music-bot-worker /usr/local/bin/music-bot-worker
RUN mkdir -p /data /var/lib/telegram-bot-api \
 && chown -R bot:bot /data /var/lib/telegram-bot-api \
 && printf '%s\n' \
    '#!/bin/sh' \
    'set -eu' \
    'if [ "${EMBEDDED_BOT_API:-}" != "1" ]; then' \
    '  exec /usr/local/bin/music-bot "$@"' \
    'fi' \
    'mkdir -p /var/lib/telegram-bot-api /tmp/telegram-bot-api' \
    '/opt/botapi/ld-musl-x86_64.so.1 --library-path /opt/botapi \' \
    '  /opt/botapi/telegram-bot-api \' \
    '  --local \' \
    '  --http-port="${TELEGRAM_HTTP_PORT:-8081}" \' \
    '  --dir=/var/lib/telegram-bot-api \' \
    '  --temp-dir=/tmp/telegram-bot-api &' \
    'API_PID=$!' \
    '/usr/local/bin/music-bot "$@" &' \
    'BOT_PID=$!' \
    'trap '\''kill -TERM "$BOT_PID" 2>/dev/null || true'\'' INT TERM' \
    'set +e' \
    'wait "$BOT_PID"' \
    'RC=$?' \
    'while kill -0 "$BOT_PID" 2>/dev/null; do' \
    '  wait "$BOT_PID"' \
    '  RC=$?' \
    'done' \
    'kill -TERM "$API_PID" 2>/dev/null || true' \
    'wait "$API_PID" 2>/dev/null || true' \
    'exit "$RC"' \
    > /usr/local/bin/music-bot-entrypoint \
 && chmod 755 /usr/local/bin/music-bot-entrypoint

# Image default is intentionally NOT a working credential: compose/.env must
# supply DATABASE_URL with the real password.
ENV DATABASE_URL=postgresql://musicbot:CHANGE_ME@postgres:5432/musicbot \
    TMP_DIR=/data/tmp \
    TMPDIR=/data/tmp \
    YTDLP_PATH=/usr/local/bin/ytdlprs \
    FFMPEG_PATH=/usr/bin/ffmpeg \
    METRICS_ADDR=0.0.0.0:9090 \
    WEBHOOK_ADDR=0.0.0.0:8080 \
    MALLOC_ARENA_MAX=2 \
    LOG_LEVEL=info

VOLUME ["/data"]
EXPOSE 9090 8080

USER bot
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/music-bot-entrypoint"]
