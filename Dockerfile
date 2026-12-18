# Container deployment (blitz): download the prebuilt musl static binary from
# GitHub Releases instead of cargo-building in the image (build resources are
# limited). Pair with FREEHAND_PUBLIC_ORIGIN (public https origin) and
# FREEHAND_WEB_TOKEN (fixed access token) behind the platform reverse proxy.
FROM alpine:3.21

ARG FREEHAND_VERSION=v0.1.5
ARG FREEHAND_SHA256=5c6c627769cb160e7f29549b2728670187a4d22652e7b0ebab55d602947f0656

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
