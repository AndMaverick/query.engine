# query.engine server image. Build: docker build -t query-engine .
# Run:   docker run -d --name qe -p 127.0.0.1:7878:7878 -v qe-data:/data \
#          -v /path/to/token:/run/secrets/qe_token:ro query-engine
FROM rust:1.97-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock LICENSE ./
COPY src ./src
COPY bench ./bench
RUN cargo build --release --locked --bins

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin qe \
 && mkdir -p /data/tmp && chown -R qe:qe /data
COPY --from=build /src/target/release/qe /src/target/release/qe-server /usr/local/bin/
COPY LICENSE NOTICE.md /usr/share/doc/query-engine/
USER qe
VOLUME ["/data"]
EXPOSE 7878
# The port accepting a connection is the health signal; the server also answers {"op":"ping"}.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/7878"]
# SIGTERM (docker stop) triggers a clean shutdown with a checkpoint.
STOPSIGNAL SIGTERM
ENTRYPOINT ["qe-server", "/data/main.qdb", "--listen", "0.0.0.0:7878", "--token-file", "/run/secrets/qe_token", "--temp-dir", "/data/tmp"]
