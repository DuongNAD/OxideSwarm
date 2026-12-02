# syntax=docker/dockerfile:1

ARG OXIDESWARM_VERSION=0.4.6
ARG OXIDESWARM_DOWNLOAD_BASE=https://github.com/DuongNAD/OxideSwarm/releases/download
ARG OXIDESWARM_VARIANT=standard
ARG OXIDESWARM_SHA256_LINUX_AMD64=a61edc448d168786e219f80b968304843c2fc4478c000a8f0d82b868218d12bd
ARG OXIDESWARM_SHA256_LINUX_AMD64_GPU=b79a963ed8c14a0ade1ce322261cf4b31ccbdf8f1818b2e9519357c678e60114

FROM debian:bookworm-slim AS fetcher

ARG OXIDESWARM_VERSION
ARG OXIDESWARM_DOWNLOAD_BASE
ARG OXIDESWARM_VARIANT
ARG OXIDESWARM_SHA256_LINUX_AMD64
ARG OXIDESWARM_SHA256_LINUX_AMD64_GPU

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

RUN set -eu; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
        amd64) target="x86_64-unknown-linux-gnu" ;; \
        *) echo "Unsupported container architecture: $arch (only amd64 has prebuilt Linux release archives)" >&2; exit 1 ;; \
    esac; \
    case "${OXIDESWARM_VARIANT}" in \
        standard) \
            archive="oxideswarm-${OXIDESWARM_VERSION}-${target}.tar.gz"; \
            expected_sha="${OXIDESWARM_SHA256_LINUX_AMD64}" ;; \
        gpu) \
            archive="oxideswarm-${OXIDESWARM_VERSION}-${target}-gpu.tar.gz"; \
            expected_sha="${OXIDESWARM_SHA256_LINUX_AMD64_GPU}" ;; \
        *) echo "Unsupported OXIDESWARM_VARIANT: ${OXIDESWARM_VARIANT} (expected standard or gpu)" >&2; exit 1 ;; \
    esac; \
    if ! printf '%s' "$expected_sha" | grep -Eq '^[0-9a-f]{64}$'; then \
        echo "Invalid or empty SHA-256 checksum for ${archive}" >&2; \
        exit 1; \
    fi; \
    url="${OXIDESWARM_DOWNLOAD_BASE}/v${OXIDESWARM_VERSION}/${archive}"; \
    curl -fsSL "$url" -o "/tmp/${archive}"; \
    printf '%s  /tmp/%s\n' "$expected_sha" "$archive" | sha256sum -c -; \
    mkdir -p /tmp/extract /out; \
    tar -xzf "/tmp/${archive}" -C /tmp/extract; \
    dir="/tmp/extract/oxideswarm-${OXIDESWARM_VERSION}-${target}"; \
    if [ "${OXIDESWARM_VARIANT}" = "gpu" ]; then \
        dir="${dir}-gpu"; \
    fi; \
    cp "${dir}/oxideswarm" "${dir}/rusty-grid" "${dir}/ox-mode" "${dir}/LICENSE-MIT" "${dir}/LICENSE-APACHE" /out/; \
    chmod 0755 /out/oxideswarm /out/rusty-grid /out/ox-mode; \
    rm -rf /tmp/extract "/tmp/${archive}"

FROM debian:bookworm-slim AS base

ARG OXIDESWARM_VERSION

LABEL org.opencontainers.image.title="OxideSwarm" \
      org.opencontainers.image.description="Zero-broker distributed compute grid and agent mesh written in Rust" \
      org.opencontainers.image.source="https://github.com/DuongNAD/OxideSwarm" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="${OXIDESWARM_VERSION}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 --system oxideswarm \
    && useradd --uid 10001 --gid 10001 --system --home-dir /var/lib/oxideswarm --shell /usr/sbin/nologin oxideswarm \
    && install -d -m 0700 -o 10001 -g 10001 \
        /var/lib/oxideswarm \
        /var/lib/oxideswarm/.oxideswarm \
        /var/lib/oxideswarm/state \
        /var/lib/oxideswarm/sandboxes \
    && install -d -m 0755 /run/secrets /usr/local/share/licenses/oxideswarm

COPY --from=fetcher --chmod=0755 /out/oxideswarm /out/rusty-grid /out/ox-mode /usr/local/bin/
COPY --from=fetcher --chmod=0644 /out/LICENSE-MIT /out/LICENSE-APACHE /usr/local/share/licenses/oxideswarm/
COPY --chmod=0755 packaging/container/entrypoint.sh /usr/local/bin/oxideswarm-entrypoint.sh

ENV HOME=/var/lib/oxideswarm \
    OXIDESWARM_HOME=/var/lib/oxideswarm/.oxideswarm

WORKDIR /var/lib/oxideswarm
USER 10001:10001

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/oxideswarm-entrypoint.sh"]

FROM base AS master

EXPOSE 8088 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/oxideswarm-entrypoint.sh", "healthcheck"]

CMD ["master", "--listen", "0.0.0.0:8088", "--state-dir", "/var/lib/oxideswarm/state", "--discovery-port", "0"]

FROM base AS worker

CMD ["worker", "--no-portal", "--sandbox-base-dir", "/var/lib/oxideswarm/sandboxes", "--isolation", "off"]
