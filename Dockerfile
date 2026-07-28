# --- build stage ---
FROM rust:1.82-slim AS builder
WORKDIR /app

# cache dependency compilation separately from source changes
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo "fn main() {}" > src/main.rs \
    && echo "" > src/lib.rs
RUN cargo build --release && rm -rf src

COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release

# --- runtime stage ---
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /app/target/release/codex-sentinel /app/codex-sentinel

EXPOSE 8000
ENV PORT=8000

CMD ["/app/codex-sentinel"]
