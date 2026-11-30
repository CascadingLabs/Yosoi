# syntax=docker/dockerfile:1
ARG BROWSER_IMAGE=ghcr.io/cascadinglabs/chromium-cdp:headful-0.2.1
FROM ${BROWSER_IMAGE}

USER root
ARG CHROME_VERSION=158.0.8127.88
ARG CHROME_DEB_SHA256=a656b2db00a8cb7f13a1d754f6aad91f84014906452c6dfb7f3ead93035da03b
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends xvfb xauth x11vnc; \
    if ! /opt/google/chrome/chrome --version 2>/dev/null | grep -Fx "Google Chrome ${CHROME_VERSION} "; then \
      curl --fail --silent --show-error --location \
        "https://dl.google.com/linux/chrome/deb/pool/main/g/google-chrome-stable/google-chrome-stable_${CHROME_VERSION}-1_amd64.deb" \
        -o /tmp/google-chrome-stable.deb; \
      printf '%s  /tmp/google-chrome-stable.deb\n' "$CHROME_DEB_SHA256" | sha256sum -c -; \
      apt-get install -y --no-install-recommends /tmp/google-chrome-stable.deb; \
      rm /tmp/google-chrome-stable.deb; \
    fi; \
    rm -rf /var/lib/apt/lists/*; \
    /opt/google/chrome/chrome --version | grep -Fx "Google Chrome ${CHROME_VERSION} "

COPY --chmod=0755 docker/chromium/search-entrypoint.sh /usr/local/bin/yosoi-search-entrypoint
COPY --chmod=0755 docker/chromium/viewerctl.sh /usr/local/bin/viewerctl
RUN install -d -m 0755 /usr/share/yosoi
COPY --chmod=0444 docker/browser/seccomp-chrome.json /usr/share/yosoi/search-seccomp.json
HEALTHCHECK NONE
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/yosoi-search-entrypoint"]
