# syntax=docker/dockerfile:1
FROM rust:1.98-slim-bookworm AS build
# rusqlite is bundled: it compiles SQLite with a C compiler.
RUN apt-get update && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY bridges/omp/extension ./bridges/omp/extension
RUN cargo build --release --locked --bin fleetly

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/cr0hn/fleetly" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.description="fleetly: wake and coordinate AI coding agent sessions"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin fleetly \
    && mkdir /data && chown fleetly /data && chmod 700 /data
COPY --from=build /src/target/release/fleetly /usr/local/bin/fleetly
USER fleetly
# Listening on all interfaces is only for the container network; publish the port deliberately.
ENV FLEETLY_SERVER_DATA_DIR=/data \
    FLEETLY_SERVER_BIND=0.0.0.0:7878
VOLUME /data
EXPOSE 7878
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD curl -fsS http://127.0.0.1:7878/healthz || exit 1
ENTRYPOINT ["fleetly"]
CMD ["serve"]
