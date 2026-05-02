FROM rust:1-alpine AS builder

RUN apk add --no-cache build-base pkgconfig
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM alpine:3.22

# Use the Open Container Image Annotation Spec (https://github.com/opencontainers/image-spec/blob/master/annotations.md)
LABEL org.opencontainers.image.title="markdown-link-check"
LABEL org.opencontainers.image.description="checks that all hyperlinks in a markdown text to determine if they are alive or dead"
LABEL org.opencontainers.image.documentation="https://github.com/nktkt/markdown-link-check-rust/blob/main/README.md"
LABEL org.opencontainers.image.source="https://github.com/nktkt/markdown-link-check-rust"

COPY --from=builder /src/target/release/markdown-link-check /usr/local/bin/markdown-link-check
ENTRYPOINT [ "markdown-link-check" ]
