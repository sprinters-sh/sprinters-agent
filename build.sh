#!/bin/sh
# Builds the agent in Docker, so that nobody needs Rust installed:
#
#   build.sh                     formats, checks and tests the code
#   build.sh check               the same, but fails if the code isn't formatted
#   build.sh bin                 builds target/bin/sprinters-agent for this machine
#   build.sh release <directory> builds sprinters-agent-x64.tar.gz and sprinters-agent-arm64.tar.gz, with the licenses of what they contain
set -e
cd "$(dirname "$0")"

docker build -q --load -t sprinters-agent-build . > /dev/null

in_docker() {
  docker run --rm -v "$PWD:/agent" -v sprinters-agent-cargo:/usr/local/cargo/registry -v sprinters-agent-target:/target -w /agent \
    ${CPUS:+--cpus "$CPUS"} -e CARGO_TARGET_DIR=/target -e OWNER="$(id -u):$(id -g)" "$@"
}

if [ "$1" = "release" ]; then
  mkdir -p "$2"
  # shellcheck disable=SC2016
  in_docker -v "$2:/out" sprinters-agent-build sh -ec '
      # The linker of the image only supports its own architecture, and the one of Rust only programs without shared libraries
      if [ "$(uname -m)" = x86_64 ]; then
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
      else
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
      fi
      mkdir /tmp/release
      {
        echo "== musl =="
        cat licenses/musl.txt
        echo "== Rust =="
        cat "$(rustc --print sysroot)/share/doc/rust/licenses/MIT.txt"
        cargo tree --locked --edges normal,no-proc-macro --prefix none --format "{p}" | cut -d " " -f 1,2 | sort -u |
          while read -r name version _; do
            [ "$name" = "sprinters-agent" ] && continue
            echo "== $name =="
            cd /usr/local/cargo/registry/src/*/"$name-${version#v}"
            # Without the one of MIT, all of them, e.g. of aws-lc
            if [ -f LICENSE-MIT ]; then cat LICENSE-MIT; else cat LICENSE*; fi
            # The C code of mimalloc has one of its own
            if [ -d c_src/mimalloc ]; then cat c_src/mimalloc/v3/LICENSE; fi
          done
      } > /tmp/release/LICENSES
      for arch in x64:x86_64 arm64:aarch64; do
        target=${arch#*:}-unknown-linux-musl
        cargo build -q --locked --release --bin sprinters-agent --target "$target"
        cp "/target/$target/release/sprinters-agent" /tmp/release/
        tar -czf "/out/sprinters-agent-${arch%:*}.tar.gz" -C /tmp/release sprinters-agent LICENSES
      done
      chown "$OWNER" /out/sprinters-agent-*'
elif [ "$1" = "bin" ]; then
  # shellcheck disable=SC2016
  in_docker sprinters-agent-build sh -ec '
      cargo build -q --locked --release
      mkdir -p target/bin
      cp /target/release/sprinters-agent target/bin/
      chown -R "$OWNER" target'
else
  # shellcheck disable=SC2016
  in_docker -e MODE="$1" sprinters-agent-build sh -ec '
      trap "chown -R $OWNER ." EXIT
      if [ "$MODE" = "check" ]; then
        cargo fmt --check
        locked=--locked
      else
        cargo fmt
      fi
      cargo clippy -q $locked --all-targets
      cargo test -q $locked'
fi
