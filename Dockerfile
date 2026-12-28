# syntax=docker/dockerfile:1
# alpine 版已內含 musl 工具鏈，產生完全靜態的執行檔
FROM rust:1-alpine AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY data ./data
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked && install -D target/release/flight-kml-bot /out/flight-kml-bot && mkdir /out/state

# 只含執行檔與 CA 憑證，沒有 shell，以非 root 執行
FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=build /out/flight-kml-bot /flight-kml-bot
COPY --from=build --chown=nonroot:nonroot /out/state /data
ENV DATA_DIR=/data
VOLUME /data
ENTRYPOINT ["/flight-kml-bot"]
