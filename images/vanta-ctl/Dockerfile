# Vanta Control Plane (`vanta-ctl`) Image
# Single Rust binary with bundled SQLite WAL, native rustls TLS 1.3, quinn QUIC mesh,
# official rmcp Streamable HTTP MCP, and embedded clean browser-only viewers.

# The binary is built on Ubuntu 24.04 and needs its glibc (2.39) or a newer one.
FROM ubuntu:24.04 AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY target/release/vanta-ctl /usr/local/bin/vanta-ctl
RUN chmod 0755 /usr/local/bin/vanta-ctl \
    && useradd --system --user-group --create-home --shell /usr/sbin/nologin hb \
    && mkdir -p /var/lib/vanta \
    && chown -R hb:hb /var/lib/vanta

ENV HOME=/home/hb
USER hb

EXPOSE 8443/tcp 10000/udp

ENTRYPOINT ["/usr/local/bin/vanta-ctl"]
CMD ["serve", "--bind", "0.0.0.0:8443", "--mesh-bind", "0.0.0.0:10000", "--db", "/var/lib/vanta/ctl.db"]
