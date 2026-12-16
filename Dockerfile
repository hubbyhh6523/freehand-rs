# Container deployment (blitz): download the prebuilt musl static binary from
# GitHub Releases instead of cargo-building in the image (build resources are
# limited). Pair with FREEHAND_PUBLIC_ORIGIN (public https origin) and
# FREEHAND_WEB_TOKEN (fixed access token) behind the platform reverse proxy.
FROM alpine:3.21

ARG FREEHAND_VERSION=v0.1.5
ARG FREEHAND_SHA256=2791c9e4a000efe961ecebce086d8aa72e5ae5995f86c86f5076eed389a47f49

RUN apk add --no-cache bash ca-certificates curl git \
 && curl -fsSL -o /usr/local/bin/freehand \
      "https://github.com/hubbyhh6523/freehand-rs/releases/download/${FREEHAND_VERSION}/freehand-x86_64-unknown-linux-musl" \
 && echo "${FREEHAND_SHA256}  /usr/local/bin/freehand" | sha256sum -c - \
 && chmod +x /usr/local/bin/freehand \
 && freehand --version

ENV FREEHAND_HOME=/data/freehand
WORKDIR /data
EXPOSE 8080
CMD ["sh", "-c", "exec freehand web --no-open --host 0.0.0.0 --port ${PORT:-8080}"]
