# syntax=docker/dockerfile:1
# The mfleet gateway. See docs/deployment.md.

# When changing the sops version, take both checksums from
# https://github.com/getsops/sops/releases/download/<version>/sops-<version>.checksums.txt
FROM scratch AS sops-amd64
ADD --checksum=sha256:e5bec3346a873ae91d871550f3e698c1aad962aff462a080e40f25fde17fef6b --chmod=755 \
    https://github.com/getsops/sops/releases/download/v3.13.3/sops-v3.13.3.linux.amd64 /sops

FROM scratch AS sops-arm64
ADD --checksum=sha256:53b0abacd38ef1b12a66d6c100956691b9cefce018d91f81e73ddf7438b94d77 --chmod=755 \
    https://github.com/getsops/sops/releases/download/v3.13.3/sops-v3.13.3.linux.arm64 /sops

FROM sops-${TARGETARCH} AS sops

FROM rust:1.101.0-slim-trixie@sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 AS build
WORKDIR /src
COPY . .
# The target directory is a cache mount and not part of the layer, so copy the binary out of it.
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=mfleet-target-${TARGETARCH} \
    cargo build --release --locked -p mfleet && cp target/release/mfleet /mfleet

FROM debian:trixie-20261218-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --user-group --create-home mfleet \
    && install -d /etc/mfleet \
    # New volumes mounted here take over this ownership.
    && install -d -o mfleet -g mfleet -m 700 /var/lib/mfleet /var/cache/mfleet
COPY --from=sops /sops /usr/local/bin/sops
COPY --from=build /mfleet /usr/local/bin/mfleet
ENV MFLEET_CONFIG_DIR=/etc/mfleet \
    MFLEET_STATE_DIR=/var/lib/mfleet \
    MFLEET_CACHE_DIR=/var/cache/mfleet
USER mfleet
WORKDIR /home/mfleet
EXPOSE 8437
# tini passes signals on to mfleet and reaps processes that stdio servers leave behind.
ENTRYPOINT ["tini", "--", "mfleet"]
CMD ["service", "gateway", "start", "--listen", "0.0.0.0:8437"]
