#!/usr/bin/env bash
set -euo pipefail

# 在 Ubuntu 18.04 容器内构建 litway / litwayd 的 deb 包。
#
# 构建基线为 Ubuntu 18.04（glibc 2.27），产物可安装运行于
# Ubuntu 18.04 / 20.04 / 22.04 / 24.04 / 26.04。
#
# 可选镜像源（默认官方源）：
#   RUSTUP_DIST_SERVER=https://rsproxy.cn \
#   RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup \
#   CARGO_MIRROR=https://rsproxy.cn/index/ \
#   deb-package/build-deb-ubuntu18.sh
#
# 环境变量：
#   IMAGE          构建镜像名，默认 litway-ubuntu18-build:local
#   CARGO_VOLUME   cargo registry 缓存卷，默认 litway-u18-cargo
#   TARGET_VOLUME  target 构建缓存卷，默认 litway-u18-target
#   DEB_OUT        产物输出目录，默认 <workspace>/target/debian
#   REBUILD_IMAGE  设为 1 时强制重建镜像

# 仓库根目录（cargo-deb 的 license-file 指向仓库根的 LICENSE）。
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORKSPACE="$REPO_ROOT/litway"
IMAGE="${IMAGE:-litway-ubuntu18-build:local}"
CARGO_VOLUME="${CARGO_VOLUME:-litway-u18-cargo}"
TARGET_VOLUME="${TARGET_VOLUME:-litway-u18-target}"
DEB_OUT="${DEB_OUT:-$WORKSPACE/target/debian}"
DOCKERFILE_DIR="$REPO_ROOT/deb-package/ubuntu18"

BUILD_ARGS=()
[ -n "${RUSTUP_DIST_SERVER:-}" ] && BUILD_ARGS+=(--build-arg "RUSTUP_DIST_SERVER=$RUSTUP_DIST_SERVER")
[ -n "${RUSTUP_UPDATE_ROOT:-}" ] && BUILD_ARGS+=(--build-arg "RUSTUP_UPDATE_ROOT=$RUSTUP_UPDATE_ROOT")
[ -n "${CARGO_MIRROR:-}" ] && BUILD_ARGS+=(--build-arg "CARGO_MIRROR=$CARGO_MIRROR")
[ -n "${UBUNTU_MIRROR:-}" ] && BUILD_ARGS+=(--build-arg "UBUNTU_MIRROR=$UBUNTU_MIRROR")
[ -n "${LIBVA_HEADERS_VERSION:-}" ] && BUILD_ARGS+=(--build-arg "LIBVA_HEADERS_VERSION=$LIBVA_HEADERS_VERSION")

if [ "${REBUILD_IMAGE:-0}" = "1" ] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "== build image $IMAGE =="
    docker build "${BUILD_ARGS[@]}" -t "$IMAGE" "$DOCKERFILE_DIR"
fi

docker volume create "$CARGO_VOLUME" >/dev/null
docker volume create "$TARGET_VOLUME" >/dev/null

echo "== build litway / litwayd in ubuntu:18.04 =="
# 挂载整个仓库根目录，workspace 位于 <repo>/litway。
docker run --rm \
    -v "$REPO_ROOT:/repo" \
    -v "$CARGO_VOLUME:/usr/local/cargo/registry" \
    -v "$TARGET_VOLUME:/repo/litway/target" \
    "$IMAGE" bash -euo pipefail -c '
        cd /repo/litway
        rustc -V
        cargo build --release --locked -p litway-client --bins
        cargo build --release --locked -p litway-server
        cargo deb --no-build -p litway-client
        cargo deb --no-build -p litway-server
        ls -l target/debian/litway_*_amd64.deb target/debian/litwayd_*_amd64.deb
    '

echo "== collect debs to $DEB_OUT =="
mkdir -p "$DEB_OUT"
# 以宿主机用户身份拷出，避免产物 root 属主。
docker run --rm \
    --user "$(id -u):$(id -g)" \
    -v "$TARGET_VOLUME:/repo/litway/target:ro" \
    -v "$DEB_OUT:/out" \
    "$IMAGE" sh -c '
        cp /repo/litway/target/debian/litway_*_amd64.deb /repo/litway/target/debian/litwayd_*_amd64.deb /out/
    '
ls -l "$DEB_OUT"/litway_*_amd64.deb "$DEB_OUT"/litwayd_*_amd64.deb
