#!/usr/bin/env bash
# 在云端沙箱（容器只能经 HTTPS 代理出网）里用 d1vd 跑 Terminal-Bench 冒烟。
#
#   MODEL=qwen/qwen4-35b-a3b bench/tbench/cloud/run-cloud.sh <数据集目录> <输出目录>
#
# 前提：docker 守护进程已启动；harbor 在 PATH 中（或设置 HARBOR）；
#       环境里已为 pai.d1v.ai 保存好密钥（由代理注入，这里只传占位值）。
# 解决的三个沙箱问题（详见 README.md）：
#   1. 二进制在 rust:1-bookworm 里编译，glibc 2.36，任务镜像里才能运行；
#   2. 任务容器用宿主网络并信任代理 CA，apt 改走 https；
#   3. 代理端口每次重启都会变，所以配置每次运行时按 $HTTPS_PROXY 重新生成。
set -euo pipefail

DATASET=${1:?数据集目录}
OUT=${2:?输出目录}
MODEL=${MODEL:-qwen/qwen4-35b-a3b}
NAME=${NAME:-d1vd}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../../.." && pwd)
WORK=${D1V_TB_WORK:-/tmp/d1v-tb}
CA_SRC=${CA_SRC:-/root/.ccr/ca-bundle.crt}
HARBOR=${HARBOR:-harbor}
PROXY=${HTTPS_PROXY:?需要 HTTPS_PROXY（云端会话已设置）}

# 轻量任务：镜像无需 apt 构建，1 核 2G。debian 组基于 python:3.13-slim-bookworm，ubuntu 组基于 ubuntu:24.04。
DEBIAN_TASKS=${DEBIAN_TASKS:-"log-summary-date-ranges sqlite-db-truncate largest-eigenval cancel-async-tasks schemelike-metacircular-eval gcode-to-text feal-differential-cryptanalysis model-extraction-relu-logits"}
UBUNTU_TASKS=${UBUNTU_TASKS:-"regex-log sparql-university"}

mkdir -p "$WORK/bin" "$OUT"

# 1) 在 bookworm 容器里编译 d1vd 和 d1v-run
if [ ! -x "$WORK/bin/d1vd" ] || [ ! -x "$WORK/bin/d1v-run" ]; then
  echo "编译 Linux 二进制（rust:1-bookworm）..."
  cp "$CA_SRC" "$WORK/ca.crt"; chmod 644 "$WORK/ca.crt"
  docker run --rm --network host -e HTTPS_PROXY="$PROXY" -e HTTP_PROXY="$PROXY" \
    -e SSL_CERT_FILE=/ca.crt -e CARGO_HTTP_CAINFO=/ca.crt -e CARGO_TARGET_DIR=/tmp/target \
    -v "$WORK/ca.crt":/ca.crt:ro -v "$REPO":/src -v "$WORK/bin":/out -w /src rust:1-bookworm bash -c '
      cargo build --release -p d1v-daemon && cp /tmp/target/release/d1vd /out/ &&
      cargo build --release --manifest-path bench/tbench/d1v-run/Cargo.toml --target-dir /tmp/target2 &&
      cp /tmp/target2/release/d1v-run /out/'
fi

# 2) 生成容器网络配置。CA 放在 /etc/ssl 下：apt 以 _apt 用户下载，读不了 /root。
cp "$CA_SRC" "$WORK/ca.crt"; chmod 644 "$WORK/ca.crt"
cat > "$WORK/apt-proxy.conf" <<CONF
Acquire::https::Proxy "$PROXY";
Acquire::https::CaInfo "/etc/ssl/ccr-ca.crt";
CONF
cat > "$WORK/debian.sources" <<'SRC'
Types: deb
URIs: https://deb.debian.org/debian
Suites: bookworm bookworm-updates
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg

Types: deb
URIs: https://deb.debian.org/debian-security
Suites: bookworm-security
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg
SRC
cat > "$WORK/ubuntu.sources" <<'SRC'
Types: deb
URIs: https://archive.ubuntu.com/ubuntu
Suites: noble noble-updates noble-backports
Components: main universe restricted multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg

Types: deb
URIs: https://security.ubuntu.com/ubuntu
Suites: noble-security
Components: main universe restricted multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
SRC
for d in debian ubuntu; do
  cat > "$WORK/compose-$d.yaml" <<YAML
services:
  main:
    network_mode: host
    environment:
      HTTP_PROXY: $PROXY
      HTTPS_PROXY: $PROXY
      http_proxy: $PROXY
      https_proxy: $PROXY
      SSL_CERT_FILE: /etc/ssl/ccr-ca.crt
      REQUESTS_CA_BUNDLE: /etc/ssl/ccr-ca.crt
      NODE_EXTRA_CA_CERTS: /etc/ssl/ccr-ca.crt
    volumes:
      - $WORK/ca.crt:/etc/ssl/ccr-ca.crt:ro
      - $WORK/apt-proxy.conf:/etc/apt/apt.conf.d/99proxy:ro
      - $WORK/$d.sources:/etc/apt/sources.list.d/$d.sources:ro
YAML
done

# 3) 按发行版分组跑
export D1V_TB_BIN="$WORK/bin" D1V_TB_KEY=${D1V_TB_KEY:-proxy-injected} D1V_TB_URL=${D1V_TB_URL:-https://pai.d1v.ai/v1}
export PYTHONPATH="$HERE/..${PYTHONPATH:+:$PYTHONPATH}"
job="${NAME}__$(echo "$MODEL" | tr '/.' '__')"
run_group() {
  local distro=$1; shift; local inc=()
  for t in "$@"; do inc+=(-i "$t"); done
  "$HARBOR" run -p "$DATASET" "${inc[@]}" --agent d1vd_agent:D1vd -m "$MODEL" \
    --extra-docker-compose "$WORK/compose-$distro.yaml" -o "$OUT" \
    --job-name "${job}_$distro" -n 4 -y -q > "$OUT/${job}_$distro.log" 2>&1 \
    || echo "job ${job}_$distro 出错，见 $OUT/${job}_$distro.log"
}
# shellcheck disable=SC2086
run_group debian $DEBIAN_TASKS
# shellcheck disable=SC2086
run_group ubuntu $UBUNTU_TASKS
echo "完成：$OUT/${job}_debian 与 $OUT/${job}_ubuntu"
