# syntax=docker/dockerfile:1

FROM rust:1.100-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY examples ./examples
COPY assets/brand/exports/svg ./assets/brand/exports/svg
COPY assets/fonts ./assets/fonts

RUN cargo build --release --locked -p metten

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /home/metten --shell /usr/sbin/nologin metten \
    && mkdir -p /data /strategies /run/secrets \
    && chown -R metten:metten /data

COPY --from=builder /src/target/release/metten /usr/local/bin/metten
COPY --from=builder /src/examples /examples

USER metten
WORKDIR /data

ENV METTEN_WORKSPACE=/data
ENV METTEN_ENVIRONMENT=production

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/metten"]
CMD ["--help"]
