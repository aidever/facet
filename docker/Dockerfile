# syntax=docker/dockerfile:1.7
# NVR browser server: headless Camoufox streamed to NVR clients.
#
# Built from the release's server package (CI downloads it next to this
# file as nvr-server.tar.gz):
#
#   docker build -t nvr-browser docker/
#   docker run -d --name nvr -p 7878:7878 --shm-size 2g -v nvr-data:/var/lib/nvr nvr-browser
#   docker exec nvr nvr-entrypoint link
#
# See docker/README.md for the settings (environment variables).
# Ubuntu 24.04: the release binaries are built against its glibc (2.39).
FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends \
      ca-certificates curl tini python3 python3-venv \
      pulseaudio pulseaudio-utils fontconfig \
      libgtk-3-0t64 libdbus-glib-1-2 libxtst6 libx11-xcb1 libpci3 libegl1 libasound2t64 \
 && rm -rf /var/lib/apt/lists/*

RUN --mount=type=bind,source=nvr-server.tar.gz,target=/tmp/nvr.tar.gz \
    mkdir -p /opt/nvr \
 && tar xzf /tmp/nvr.tar.gz -C /opt/nvr --strip-components=1 \
 && python3 -m venv /opt/nvr/venv \
 && /opt/nvr/venv/bin/pip install -q --no-cache-dir "/opt/nvr/camoufox-python[geoip]" \
 && printf '#!/bin/sh\nexec /opt/nvr/venv/bin/python /opt/nvr/nvr-fingerprint --browser /opt/nvr/browser/camoufox-bin "$@"\n' > /usr/local/bin/nvr-fingerprint \
 && chmod 755 /usr/local/bin/nvr-fingerprint \
 && ln -s /opt/nvr/nvr-server /usr/local/bin/nvr-server \
 # Downloads the fingerprint data model into the (read-only at run time)
 # package directory once.
 && mkdir -p /tmp/fp && HOME=/tmp/fphome nvr-fingerprint --os windows --out /tmp/fp/fp.json \
 && rm -rf /tmp/fp /tmp/fphome \
 && useradd --system --uid 999 --home-dir /var/lib/nvr --shell /usr/sbin/nologin nvr \
 && mkdir -p /var/lib/nvr && chown nvr:nvr /var/lib/nvr

COPY --chmod=755 entrypoint.sh /usr/local/bin/nvr-entrypoint

ENV HOME=/var/lib/nvr \
    MOZ_CRASHREPORTER_DISABLE=1 \
    NVR_OS=windows \
    NVR_GEOIP=1 \
    NVR_START_URL=https://www.google.com
VOLUME /var/lib/nvr
EXPOSE 7878
HEALTHCHECK --interval=30s --timeout=5s --start-period=120s CMD test -s /var/lib/nvr/link.txt && pgrep -x nvr-server >/dev/null
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/nvr-entrypoint"]
