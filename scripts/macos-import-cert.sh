#!/usr/bin/env bash
# CI（macOS）：把 secrets 里的自签名代码签名证书（scripts/macos-sign-cert.sh 生成）导入临时钥匙串，
# 并把它的标识写进 $GITHUB_ENV 的 MACOS_SIGN_IDENTITY（Facet.app 用）和 APPLE_SIGNING_IDENTITY（Tauri 用）。
# 没有证书时什么都不做：照旧 ad-hoc 签名（能用，只是升级后 macOS 会重新询问权限）。
#   MACOS_SIGN_P12=<base64> MACOS_SIGN_P12_PASSWORD=<密码> scripts/macos-import-cert.sh
set -euo pipefail
if [[ -z ${MACOS_SIGN_P12:-} ]]; then
  echo "::warning::没有设置 MACOS_SIGN_P12：ad-hoc 签名，用户升级后 macOS 会重新询问权限"
  exit 0
fi
kc=$RUNNER_TEMP/sign.keychain-db
kcpw=$(openssl rand -hex 16)
printf '%s' "$MACOS_SIGN_P12" | base64 --decode >"$RUNNER_TEMP/sign.p12"
security create-keychain -p "$kcpw" "$kc"
security set-keychain-settings -lut 21600 "$kc"
security unlock-keychain -p "$kcpw" "$kc"
security import "$RUNNER_TEMP/sign.p12" -k "$kc" -P "$MACOS_SIGN_P12_PASSWORD" -T /usr/bin/codesign
rm -f "$RUNNER_TEMP/sign.p12"
security set-key-partition-list -S apple-tool:,apple: -s -k "$kcpw" "$kc" >/dev/null
# shellcheck disable=SC2046
security list-keychains -d user -s "$kc" $(security list-keychains -d user | tr -d '"')
# 自签名证书要先被信任为代码签名证书，codesign 才肯用
security find-certificate -a -p "$kc" >"$RUNNER_TEMP/sign.pem"
sudo security add-trusted-cert -d -r trustRoot -p codeSign -k /Library/Keychains/System.keychain "$RUNNER_TEMP/sign.pem"
id=$(security find-identity -v -p codesigning "$kc" | awk '$2 ~ /^[0-9A-F]{40}$/ { print $2; exit }')
if [[ -z $id ]]; then
  echo "::error::钥匙串里没有可用的代码签名证书"
  security find-identity -p codesigning "$kc"
  exit 1
fi
echo "签名证书 $id"
{
  echo "MACOS_SIGN_IDENTITY=$id"
  echo "APPLE_SIGNING_IDENTITY=$id"
} >>"$GITHUB_ENV"
