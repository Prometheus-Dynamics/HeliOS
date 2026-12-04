# Build root for eidos-plugin: raze-base's pinned rust:1.99-slim plus the zig cc linker wrapper.
FROM docker.io/library/rust:1.99-slim@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7
COPY --chmod=0755 zigcc-aarch64-gnu /usr/local/bin/zigcc-aarch64-gnu
