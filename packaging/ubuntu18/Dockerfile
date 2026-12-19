# Ubuntu 18.04 deb 构建环境。
#
# 以 Ubuntu 18.04（glibc 2.27）为构建基线，产物只依赖 18.04 已有的
# glibc / libstdc++ / libva / libxcb / libxkbcommon 符号版本，
# 因此可运行于 Ubuntu 18.04–26.04。
FROM ubuntu:18.04

ENV DEBIAN_FRONTEND=noninteractive
ENV LANG=C.UTF-8
ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH

# 构建 litway/litwayd 所需的系统依赖。
# - clang-10/libclang-10-dev：bindgen 需要 libclang（18.04 仓库最高为 10）
# - nasm：OpenH264 汇编
# - libva-dev/libdrm-dev/libwayland-dev：server 与 video crate
# - libxcb1-dev/libxkbcommon*-dev：GPUI client
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl nasm pkg-config \
        clang-10 libclang-10-dev \
        libva-dev libdrm-dev libwayland-dev \
        libxcb1-dev libxcb-xkb-dev \
        libxkbcommon-dev libxkbcommon-x11-dev \
    && rm -rf /var/lib/apt/lists/*

# clang-10 供 bindgen 与 OpenH264 的 C/C++ 编译使用。
ENV LIBCLANG_PATH=/usr/lib/llvm-10/lib
ENV CC=clang-10
ENV CXX=clang++-10

# vacc-libva 需要较新的 VA-API 头文件（Ubuntu 24.04 的 libva 2.20 / VA-API 1.20），
# 而 18.04 的 libva-dev 只有 1.1.0（缺 AV1/HEVC Rext/VPP 字段）。
# 这里仅提取 24.04 libva-dev 的头文件供 bindgen 使用；链接与运行仍用
# 18.04 的 libva2/libva-drm2（litwayd 实际调用的 VA 符号均为旧 API）。
# 构建时会按 libva 1.20 头文件启用 libva_1_20_or_higher cfg；
# VPP/dmabuf 零拷贝路径（默认关闭）在 18.04 旧驱动上可能不兼容。
ARG UBUNTU_MIRROR=http://archive.ubuntu.com/ubuntu
ARG LIBVA_HEADERS_VERSION=2.20.0-2ubuntu0.2
RUN curl -fsSL \
        "${UBUNTU_MIRROR}/pool/universe/libv/libva/libva-dev_${LIBVA_HEADERS_VERSION}_amd64.deb" \
        -o /tmp/libva-dev.deb \
    && dpkg-deb -x /tmp/libva-dev.deb /opt/libva-headers \
    && rm -f /tmp/libva-dev.deb
ENV CROS_LIBVA_H_PATH=/opt/libva-headers/usr/include

# 可选镜像源（默认官方源；构建脚本可通过 build-arg 覆盖）。
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
ARG RUSTUP_UPDATE_ROOT=https://static.rust-lang.org/rustup
ARG CARGO_MIRROR=

# Rust stable（rustup 支持 Ubuntu 18.04 / glibc 2.27）。
RUN curl --proto '=https' --tlsv1.2 -sSf \
        "${RUSTUP_UPDATE_ROOT}/dist/x86_64-unknown-linux-gnu/rustup-init" \
        -o /tmp/rustup-init \
    && chmod +x /tmp/rustup-init \
    && RUSTUP_DIST_SERVER="${RUSTUP_DIST_SERVER}" \
       RUSTUP_UPDATE_ROOT="${RUSTUP_UPDATE_ROOT}" \
       /tmp/rustup-init -y --profile minimal --default-toolchain stable --no-modify-path \
    && rm -f /tmp/rustup-init \
    && rustc -V && cargo -V

# 可选 crates.io 稀疏镜像。
RUN if [ -n "${CARGO_MIRROR}" ]; then \
        printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "sparse+%s"\n' \
            "${CARGO_MIRROR}" > "${CARGO_HOME}/config.toml"; \
        cat "${CARGO_HOME}/config.toml"; \
    fi

# 打包工具。
RUN cargo install cargo-deb --locked --version 3.8.0
