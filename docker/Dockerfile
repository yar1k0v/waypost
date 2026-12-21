# syntax=docker/dockerfile:1
# Two images from one build:
#   docker build --target server  -t waypost-server .
#   docker build --target builder -t waypost-builder .
FROM rust:1.100.0-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# Cache mounts keep the crate registry and compiled dependencies between
# local builds, so a code change does not rebuild every dependency.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && mkdir /out \
 && cp target/release/waypost-server target/release/waypost-builder /out/

# Server: one binary, runs as non-root, reads the index from /index. With
# WAYPOST_STORAGE it downloads the index into /index (a volume or emptyDir
# that uid 10001 can write) and needs the CA certificates for https.
FROM debian:trixie-20261104-slim AS server
RUN useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin waypost \
 && mkdir /index && chown 10001 /index
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /out/waypost-server /usr/local/bin/waypost-server
USER 10001
ENV WAYPOST_INDEX=/index/waypost.wpi WAYPOST_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/waypost-server"]

# Builder: osmium-tool, 7zip, curl and the index builder. Writes /index/waypost.wpi.
# /work holds the region database: put it on a volume to keep it between runs.
# The image has no settings of a region: mount a region file and set WAYPOST_REGION.
FROM debian:trixie-20261104-slim AS builder
RUN apt-get update \
 && apt-get install -y --no-install-recommends osmium-tool 7zip curl ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --create-home waypost \
 && mkdir /index /work && chown 10001 /index /work
COPY --from=build /out/waypost-builder /usr/local/bin/waypost-builder
COPY --chmod=0755 scripts/fetch.sh scripts/prep.sh scripts/build-index.sh /usr/local/bin/
USER 10001
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/build-index.sh"]
