# syntax=docker/dockerfile:1
#
# MML 存档云同步服务端
#
# 构建：docker build -t mml-cloud-server .
# 运行：docker run -d --name mml-cloud -p 48080:48080 -v ./data:/data mml-cloud-server

# ---------- 构建 ----------
FROM rust:1-bookworm AS build
WORKDIR /src

# 先只拷清单与构建脚本，依赖层可以复用缓存；源码变了再重编
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir -p src \
    && echo "fn main() {}" > src/main.rs \
    && echo "" > src/lib.rs \
    && cargo build --release --locked || true

COPY src ./src
COPY tests ./tests
COPY README.md LICENSE ./
# 上面那次只装了依赖；这次把真正的源码编进去。touch 一下让 cargo 重新编译本 crate
RUN touch src/main.rs src/lib.rs && cargo build --release --locked \
    && strip target/release/mml-cloud-server

# ---------- 运行 ----------
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home mml \
    && mkdir -p /data \
    && chown mml:mml /data

COPY --from=build /src/target/release/mml-cloud-server /usr/local/bin/mml-cloud-server
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/mml-cloud-server

USER mml
VOLUME ["/data"]
EXPOSE 48080
# 连得上端口就算活：服务端没有单独的 /health
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/48080"]

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
