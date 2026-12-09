# syntax=docker/dockerfile:1.7
# Facet server: cloud browser streamed to Facet clients.
#
# Built from the release's server package (CI downloads it next to this
# file as facet-server.tar.gz):
#
#   docker build -t facet docker/
#   docker run -d --name facet -p 7878:7878 -p 7878:7878/udp --shm-size 2g -v facet-data:/var/lib/facet facet
#   docker exec facet facet-entrypoint link
#
# See docker/README.md for the settings (environment variables).
# Ubuntu 24.04: the release binaries are built against its glibc (2.39).
FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
# Optional Ubuntu mirror, e.g. --build-arg UBUNTU_MIRROR=http://azure.archive.ubuntu.com/ubuntu
ARG UBUNTU_MIRROR=
RUN if [ -n "$UBUNTU_MIRROR" ]; then \
      sed -i "s#http://archive.ubuntu.com/ubuntu#$UBUNTU_MIRROR#g; s#http://security.ubuntu.com/ubuntu#$UBUNTU_MIRROR#g" /etc/apt/sources.list.d/ubuntu.sources; \
    fi \
 && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends \
      ca-certificates curl tini python3 python3-venv \
      pulseaudio pulseaudio-utils fontconfig \
      libgtk-3-0t64 libdbus-glib-1-2 libxtst6 libx11-xcb1 libpci3 libegl1 libasound2t64 \
 && rm -rf /var/lib/apt/lists/*

RUN --mount=type=bind,source=facet-server.tar.gz,target=/tmp/facet.tar.gz \
    mkdir -p /opt/facet \
 && tar xzf /tmp/facet.tar.gz -C /opt/facet --strip-components=1 \
 && python3 -m venv /opt/facet/venv \
 && /opt/facet/venv/bin/pip install -q --no-cache-dir "/opt/facet/camoufox-python[geoip]" \
 && printf '#!/bin/sh\nexec /opt/facet/venv/bin/python /opt/facet/facet-fingerprint --browser /opt/facet/browser/camoufox-bin "$@"\n' > /usr/local/bin/facet-fingerprint \
 && chmod 755 /usr/local/bin/facet-fingerprint \
 && ln -s /opt/facet/facet-server /usr/local/bin/facet-server \
 # Downloads the fingerprint data model into the (read-only at run time)
 # package directory once.
 && mkdir -p /tmp/fp && HOME=/tmp/fphome facet-fingerprint --os windows --out /tmp/fp/fp.json \
 && rm -rf /tmp/fp /tmp/fphome \
 && useradd --system --uid 999 --home-dir /var/lib/facet --shell /usr/sbin/nologin facet \
 && mkdir -p /var/lib/facet && chown facet:facet /var/lib/facet

COPY --chmod=755 entrypoint.sh /usr/local/bin/facet-entrypoint

ENV HOME=/var/lib/facet \
    MOZ_CRASHREPORTER_DISABLE=1 \
    FACET_OS=windows \
    FACET_GEOIP=1 \
    FACET_START_URL=https://www.google.com
VOLUME /var/lib/facet
EXPOSE 7878 7878/udp
HEALTHCHECK --interval=30s --timeout=5s --start-period=120s CMD test -s /var/lib/facet/link.txt && pgrep -x facet-server >/dev/null
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/facet-entrypoint"]
