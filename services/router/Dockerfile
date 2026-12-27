FROM rust:1.90-slim AS build

# 1. ADD protobuf-compiler HERE
RUN apt-get update && apt-get install -y pkg-config libssl-dev protobuf-compiler && rm -rf /var/lib/apt/lists/*

WORKDIR /app
ARG ROUTER_PROFILE=release

# 2. COPY build.rs and proto/ BEFORE building
COPY Cargo.toml Cargo.lock* ./
COPY build.rs ./
COPY proto ./proto

RUN mkdir src && echo "fn main(){}" > src/main.rs && cargo build --locked --profile "${ROUTER_PROFILE}"

COPY src ./src
RUN touch src/main.rs && cargo build --locked --profile "${ROUTER_PROFILE}" \
    && cp "target/${ROUTER_PROFILE}/projectt-router" /app/projectt-router

FROM debian:bookworm-slim
WORKDIR /app
RUN apt-get update && apt-get install -y ca-certificates curl libjemalloc2 && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/projectt-router .
EXPOSE 8081
CMD ["./projectt-router"]