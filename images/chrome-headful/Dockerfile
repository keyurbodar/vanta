# Vanta Headful Chrome Image
# Zero Python, zero supervisord, zero Go API/shim/wrapper binaries, zero neko, zero ncat.
# PID 1 is the single Rust `vanta-node` binary supervising Xorg, Openbox, Chrome, FFmpeg, and native str0m WebRTC.

FROM ubuntu:24.04 AS runtime

ENV DEBIAN_FRONTEND=noninteractive
ENV DISPLAY=:1
ENV VANTA_NODE_MODE=headful
ENV VANTA_ENGINE=chrome

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    dbus \
    ffmpeg \
    fonts-liberation \
    fonts-noto-color-emoji \
    gnupg \
    libasound2t64 \
    libatk-bridge2.0-0 \
    libatk1.0-0 \
    libcups2 \
    libdrm2 \
    libgbm1 \
    libgtk-3-0 \
    libnspr4 \
    libnss3 \
    libpango-1.0-0 \
    libx264-164 \
    libxcomposite1 \
    libxdamage1 \
    libxfixes3 \
    libxkbcommon0 \
    libxrandr2 \
    openbox \
    pulseaudio \
    pulseaudio-utils \
    x11-xserver-utils \
    xclip \
    xserver-xorg-core \
    xserver-xorg-video-dummy \
    xvfb \
    && curl -fsSL https://dl.google.com/linux/linux_signing_key.pub | gpg --dearmor -o /usr/share/keyrings/google-chrome.gpg \
    && echo "deb [arch=amd64 signed-by=/usr/share/keyrings/google-chrome.gpg] https://dl.google.com/linux/chrome/deb/ stable main" > /etc/apt/sources.list.d/google-chrome.list \
    && apt-get update && apt-get install -y --no-install-recommends google-chrome-stable \
    && rm -rf /var/lib/apt/lists/*

ENV VANTA_CHROME_BIN=/usr/bin/google-chrome-stable

# Copy prebuilt Rust PID-1 node binary (embeds clean WebRTC + bare-canvas viewers via vanta-viewer).
COPY target/release/vanta-node /usr/local/bin/vanta-node

# Run as an unprivileged user that owns only the Vanta state directory.
RUN chmod 0755 /usr/local/bin/vanta-node \
    && useradd --system --user-group --create-home --shell /usr/sbin/nologin hb \
    && mkdir -p /var/lib/vanta/profiles /var/lib/vanta/recordings \
    && chown -R hb:hb /var/lib/vanta \
    && install -d -m 1777 /tmp/.X11-unix

ENV HOME=/home/hb
ENV PULSE_SINK=vanta_sink
USER hb

EXPOSE 8443 10001 9222 40000-40049/udp

# --no-sandbox: unprivileged containers cannot create the namespaces Chrome's own sandbox needs.
ENTRYPOINT ["/usr/local/bin/vanta-node"]
CMD ["serve", "--pid1", "--engine", "chrome", "--headful", "--bind", "0.0.0.0:10001", "--cdp-port", "9222", "--display", ":1", "--no-sandbox"]
