# The Sprite container image: sprite-init as process 1, which starts sprited.
# One image for x86-64 and arm64. Nothing privileged, no root, no shell.

FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang perl make && rm -rf /var/lib/apt/lists/*
RUN rustup target add wasm32-wasip2
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p sprited -p sprite-init \
 && mkdir -p /out/data /out/connectors \
 && cp target/release/sprited target/release/sprite-init /out/
# Connectors are WebAssembly components, the same file for every machine.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/connectors/mail/target \
    cd connectors/mail && cargo build --release --locked --target wasm32-wasip2 \
 && cp target/wasm32-wasip2/release/sprite_connector_mail.wasm /out/connectors/mail.wasm \
 && cp manifest.json /out/connectors/mail.json

FROM gcr.io/distroless/cc-debian12:nonroot
LABEL org.opencontainers.image.source="https://github.com/contextsprite/hub" \
      org.opencontainers.image.description="The ContextSprite box: your notes and context on a computer you own, with MCP for assistants."
COPY --from=build /out/sprite-init /usr/bin/sprite-init
COPY --from=build /out/sprited /usr/lib/sprite/sprited
COPY --from=build /out/connectors /usr/lib/sprite/connectors
# The data folder holds the encrypted databases and the box's certificate.
COPY --from=build --chown=65532:65532 /out/data /data
ENV SPRITE_DATA=/data SPRITE_LISTEN=0.0.0.0:8443
VOLUME /data
EXPOSE 8443
USER 65532:65532
ENTRYPOINT ["/usr/bin/sprite-init"]
