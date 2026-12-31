FROM rust:1.98.1-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ src/
COPY skills/ skills/
COPY web/dist/ web/dist/
RUN cargo build --locked --release

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 0700 -o 10001 -g 10001 /var/lib/postquay
COPY --from=build /build/target/release/postquay /usr/local/bin/postquay
COPY deploy/server.container.toml /etc/postquay/server.toml
USER 10001:10001
EXPOSE 8787
VOLUME ["/var/lib/postquay"]
HEALTHCHECK --interval=10s --timeout=3s --start-period=15s \
    CMD curl -fsS http://127.0.0.1:8787/readyz >/dev/null || exit 1
ENTRYPOINT ["postquay"]
CMD ["serve", "--config", "/etc/postquay/server.toml"]
