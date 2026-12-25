# The Sprite container image: sprite-init as process 1, which starts sprited.
# One image for x86-64 and arm64. Nothing privileged, no root, no shell.

FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang perl make && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p sprited -p sprite-init \
 && mkdir -p /out/data \
 && cp target/release/sprited target/release/sprite-init target/release/sprite-console /out/
FROM gcr.io/distroless/cc-debian12:nonroot
LABEL org.opencontainers.image.source="https://github.com/contextsprite/hub" \
      org.opencontainers.image.description="The ContextSprite box: your notes and context on a computer you own, with MCP for assistants."
COPY --from=build /out/sprite-init /usr/bin/sprite-init
COPY --from=build /out/sprited /usr/lib/sprite/sprited
# `sprited` on the PATH is the console: it runs a command with the release
# the box runs, which after an update is the one in the data folder.
COPY --from=build /out/sprite-console /usr/bin/sprited
# The keys a release must be signed by, and where the box looks for one.
COPY deploy/release.keys /usr/lib/sprite/release.keys
# The data folder holds the encrypted databases, the box's certificate, and
# the plugins installed while it runs. The image carries no plugins.
COPY --from=build --chown=65532:65532 /out/data /data
# Which release this image is, when it was built as one: its version and
# its counter. A box started from it then knows a release it already runs,
# and never swaps to an older one. Unset for an image built by hand.
ARG SPRITE_RELEASE_VERSION=
ARG SPRITE_RELEASE_COUNTER=0
ENV SPRITE_DATA=/data SPRITE_LISTEN=0.0.0.0:8443 \
    SPRITE_UPDATE_URL=https://github.com/contextsprite/hub/releases/latest/download \
    SPRITE_RELEASE_VERSION=$SPRITE_RELEASE_VERSION \
    SPRITE_RELEASE_COUNTER=$SPRITE_RELEASE_COUNTER
VOLUME /data
EXPOSE 8443
USER 65532:65532
ENTRYPOINT ["/usr/bin/sprite-init"]
