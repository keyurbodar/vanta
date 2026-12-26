# Vanta Lean Blood-Browser Image (~40 MB total)
# Single Rust PID-1 `vanta-node` + single 26 MB `blood-browser` binary. Zero Chrome, zero Xorg, zero Python.

# The binary is built on Ubuntu 24.04 and needs its glibc (2.39) or a newer one.
FROM ubuntu:24.04 AS runtime

ENV VANTA_NODE_MODE=headless
ENV VANTA_ENGINE=blood-browser

ARG BLOOD_BROWSER_VERSION=0.1.1
# Pinned SHA-256 of blood-browser-linux-x64.gz from the v0.1.1 release SHA256SUMS; build fails if empty or mismatched.
ARG BLOOD_BROWSER_SHA256=0456b8a9be60a4f03fc6be2628e568885d238a7a9d7c631fa8f5a024e8e0bf03
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    fonts-liberation \
    libx264-164 \
    && test -n "${BLOOD_BROWSER_SHA256}" \
    && curl -fsSL "https://github.com/context-dot-dev/blood-browser/releases/download/v${BLOOD_BROWSER_VERSION}/blood-browser-linux-x64.gz" -o /tmp/blood-browser.gz \
    && echo "${BLOOD_BROWSER_SHA256}  /tmp/blood-browser.gz" | sha256sum -c - \
    && gzip -dc /tmp/blood-browser.gz > /usr/local/bin/blood-browser \
    && rm -f /tmp/blood-browser.gz \
    && chmod +x /usr/local/bin/blood-browser \
    && rm -rf /var/lib/apt/lists/*

ENV VANTA_BLOOD_BROWSER_BIN=/usr/local/bin/blood-browser

COPY target/release/vanta-node /usr/local/bin/vanta-node

RUN chmod 0755 /usr/local/bin/vanta-node \
    && useradd --system --user-group --create-home --shell /usr/sbin/nologin hb \
    && mkdir -p /var/lib/vanta/profiles /var/lib/vanta/recordings \
    && chown -R hb:hb /var/lib/vanta

ENV HOME=/home/hb
USER hb

EXPOSE 8443 10001

ENTRYPOINT ["/usr/local/bin/vanta-node"]
CMD ["serve", "--pid1", "--engine", "blood-browser", "--headless", "--bind", "0.0.0.0:10001", "--cdp-port", "9222"]
