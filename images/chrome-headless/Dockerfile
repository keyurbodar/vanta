# Vanta Headless Chrome Image
# PID 1 is the single Rust `vanta-node` binary. Zero Python, zero supervisord, zero neko, zero Xorg.

FROM ubuntu:24.04 AS runtime

ENV DEBIAN_FRONTEND=noninteractive
ENV VANTA_NODE_MODE=headless
ENV VANTA_ENGINE=chrome

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    fonts-liberation \
    gnupg \
    libasound2t64 \
    libatk-bridge2.0-0 \
    libatk1.0-0 \
    libcups2 \
    libdrm2 \
    libgbm1 \
    libnspr4 \
    libnss3 \
    libx264-164 \
    libxcomposite1 \
    libxdamage1 \
    libxfixes3 \
    libxkbcommon0 \
    libxrandr2 \
    && curl -fsSL https://dl.google.com/linux/linux_signing_key.pub | gpg --dearmor -o /usr/share/keyrings/google-chrome.gpg \
    && echo "deb [arch=amd64 signed-by=/usr/share/keyrings/google-chrome.gpg] https://dl.google.com/linux/chrome/deb/ stable main" > /etc/apt/sources.list.d/google-chrome.list \
    && apt-get update && apt-get install -y --no-install-recommends google-chrome-stable \
    && rm -rf /var/lib/apt/lists/*

ENV VANTA_CHROME_BIN=/usr/bin/google-chrome-stable

COPY target/release/vanta-node /usr/local/bin/vanta-node

# Run as an unprivileged user that owns only the Vanta state directory.
RUN chmod 0755 /usr/local/bin/vanta-node \
    && useradd --system --user-group --create-home --shell /usr/sbin/nologin hb \
    && mkdir -p /var/lib/vanta/profiles /var/lib/vanta/recordings \
    && chown -R hb:hb /var/lib/vanta

ENV HOME=/home/hb
USER hb

EXPOSE 8443 10001

# --no-sandbox: unprivileged containers cannot create the namespaces Chrome's own sandbox needs.
ENTRYPOINT ["/usr/local/bin/vanta-node"]
CMD ["serve", "--pid1", "--engine", "chrome", "--headless", "--bind", "0.0.0.0:10001", "--cdp-port", "9222", "--no-sandbox"]
