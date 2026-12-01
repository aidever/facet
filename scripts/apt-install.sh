#!/usr/bin/env bash
# CI：apt-get install，带超时与重试。GitHub 的机器有时连不上 azure.archive.ubuntu.com
# （解析失败、一卡二十分钟）：失败时换成 archive.ubuntu.com 再试一次。
#   scripts/apt-install.sh 包名…
set -euo pipefail
o=(-qq -y -o Acquire::Retries=3 -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20)
if sudo apt-get "${o[@]}" update && sudo apt-get "${o[@]}" install "$@"; then exit 0; fi
echo "::warning::apt 镜像连不上，换 archive.ubuntu.com 再试"
echo 'http://archive.ubuntu.com/ubuntu/' | sudo tee /etc/apt/apt-mirrors.txt >/dev/null
sudo sed -i 's#azure\.archive\.ubuntu\.com#archive.ubuntu.com#g' /etc/apt/sources.list /etc/apt/sources.list.d/* 2>/dev/null || true
sudo apt-get "${o[@]}" update && sudo apt-get "${o[@]}" install "$@"
