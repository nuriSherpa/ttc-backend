FROM rust:1.90-slim AS build

# 1. ADD protobuf-compiler HERE
RUN apt-get update && apt-get install -y pkg-config libssl-dev protobuf-compiler && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# 2. COPY build.rs and proto/ BEFORE building
COPY Cargo.toml Cargo.lock* ./
COPY build.rs ./
COPY proto ./proto

RUN mkdir src && echo "fn main(){}" > src/main.rs && cargo build --release

COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM debian:bookworm-slim
WORKDIR /app
RUN apt-get update && apt-get install -y ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/ttc-router .
EXPOSE 8081
CMD ["./ttc-router"]