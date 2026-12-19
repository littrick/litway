#!/usr/bin/env bash
set -euo pipefail

# 在 Ubuntu 18.04–26.04 容器中验证 litway / litwayd 的 deb 安装与基本启动。
#
# 用法：
#   deb-package/verify-deb-matrix.sh [deb 目录]
# deb 目录默认 <repo>/litway/target/debian。
# 通过环境变量 VERSIONS 覆盖测试版本，例如 VERSIONS="18.04 24.04"。

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEB_DIR="${1:-$ROOT/litway/target/debian}"
# docker -v 需要绝对路径（否则相对路径会被当成 volume 名）。
DEB_DIR="$(cd "$DEB_DIR" && pwd)"
read -r -a VERSIONS <<<"${VERSIONS:-18.04 20.04 22.04 24.04 26.04}"

if ! ls "$DEB_DIR"/litway_*_amd64.deb >/dev/null 2>&1; then
    echo "找不到客户端 deb：$DEB_DIR/litway_*_amd64.deb" >&2
    exit 1
fi
if ! ls "$DEB_DIR"/litwayd_*_amd64.deb >/dev/null 2>&1; then
    echo "找不到服务端 deb：$DEB_DIR/litwayd_*_amd64.deb" >&2
    exit 1
fi

for version in "${VERSIONS[@]}"; do
    echo "################ ubuntu:$version"
    docker run --rm -v "$DEB_DIR:/debs:ro" "ubuntu:$version" bash -euo pipefail -c '
        . /etc/os-release
        echo "release=$PRETTY_NAME glibc=$(ldd --version | head -1)"
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends \
            /debs/litway_*_amd64.deb /debs/litwayd_*_amd64.deb

        echo -n "litway --version: "; litway --version
        echo -n "litway-ctl --version: "; litway-ctl --version
        echo -n "litwayd --version: "; litwayd --version
        litway --help >/dev/null

        # 启动监听并确认 TCP 监听成功（2 秒后由 timeout 终止）。
        log="$(timeout 2 litwayd --listen 127.0.0.1:17878 2>&1 || true)"
        if ! grep -q "tcp listening" <<<"$log"; then
            echo "litwayd 启动失败：" >&2
            echo "$log" >&2
            exit 1
        fi
        echo "litwayd listen smoke: OK"
        echo "RESULT ubuntu:'"$version"' PASS"
    '
done

echo "全部发行版验证通过：${VERSIONS[*]}"
