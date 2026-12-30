# The tools to build and test the agent. In an image, so that they are only downloaded once.
FROM rust:1.100-alpine
RUN apk add --no-cache clang llvm musl-dev && \
    rustup component add clippy rustfmt && \
    rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
# aws-lc-rs is partly written in C. Clang compiles it for any architecture, but needs the headers of that architecture.
RUN for arch in x86_64 aarch64; do \
        mkdir -p /sysroot/$arch && apk add --no-cache --initdb --root /sysroot/$arch --arch $arch --keys-dir /usr/share/apk/keys/$arch \
            --repositories-file /etc/apk/repositories --no-scripts musl-dev || exit 1; \
    done
ENV CC_x86_64_unknown_linux_musl=clang CFLAGS_x86_64_unknown_linux_musl=--sysroot=/sysroot/x86_64 \
    CC_aarch64_unknown_linux_musl=clang CFLAGS_aarch64_unknown_linux_musl=--sysroot=/sysroot/aarch64 \
    AR_x86_64_unknown_linux_musl=llvm-ar AR_aarch64_unknown_linux_musl=llvm-ar
