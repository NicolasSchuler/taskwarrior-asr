#!/usr/bin/env bash
# Sign macOS release binaries with a Developer ID certificate and notarize them. The release
# workflow's `macos-sign` job runs it, only when signing is switched on (see CONTRIBUTING.md),
# on a runner that never ran cargo or the binaries. It fails unless every binary is signed and
# accepted by Apple, so a switched-on release cannot go out unsigned.
#
#   bash scripts/macos-sign-notarize.sh BINARY...
#
# Environment, from the `macos-signing` environment's secrets (all six are required):
#   APPLE_CERTIFICATE_P12_BASE64  "Developer ID Application" certificate and private key
#                                 exported as .p12, base64-encoded
#   APPLE_CERTIFICATE_PASSWORD    the .p12 export password
#   APPLE_SIGNING_IDENTITY        e.g. "Developer ID Application: Jane Doe (TEAMID1234)"
#   APPLE_NOTARY_KEY_P8_BASE64    App Store Connect API key (.p8), base64-encoded
#   APPLE_NOTARY_KEY_ID           that key's ID
#   APPLE_NOTARY_ISSUER_ID        that key's issuer ID
#
# A bare executable cannot have its notarization ticket stapled, so Gatekeeper looks the
# ticket up online the first time a downloaded copy runs.
set -euo pipefail

if [[ $# -eq 0 ]]; then
  echo "usage: $0 BINARY..." >&2
  exit 2
fi

required=(
  APPLE_CERTIFICATE_P12_BASE64
  APPLE_CERTIFICATE_PASSWORD
  APPLE_SIGNING_IDENTITY
  APPLE_NOTARY_KEY_P8_BASE64
  APPLE_NOTARY_KEY_ID
  APPLE_NOTARY_ISSUER_ID
)
missing=()
for name in "${required[@]}"; do
  if [[ -z "${!name:-}" ]]; then
    missing+=("${name}")
  fi
done
if [[ ${#missing[@]} -gt 0 ]]; then
  echo "::error::Signing is switched on, but these secrets are missing from the macos-signing environment: ${missing[*]}"
  exit 1
fi
for binary in "$@"; do
  if [[ ! -f "${binary}" ]]; then
    echo "::error::${binary} does not exist"
    exit 1
  fi
done

work="$(mktemp -d)"
keychain="${work}/signing.keychain-db"
keychain_password="$(openssl rand -hex 24)"
original_keychains=()
while IFS= read -r line; do
  line="${line#"${line%%[![:space:]]*}"}"
  original_keychains+=("${line//\"/}")
done < <(security list-keychains -d user)
cleanup() {
  if [[ ${#original_keychains[@]} -gt 0 ]]; then
    security list-keychains -d user -s "${original_keychains[@]}" >/dev/null 2>&1 || true
  else
    security list-keychains -d user -s >/dev/null 2>&1 || true
  fi
  security delete-keychain "${keychain}" >/dev/null 2>&1 || true
  rm -rf "${work}"
}
trap cleanup EXIT

printf '%s' "${APPLE_CERTIFICATE_P12_BASE64}" | base64 --decode > "${work}/certificate.p12"
printf '%s' "${APPLE_NOTARY_KEY_P8_BASE64}" | base64 --decode > "${work}/notary.p8"

security create-keychain -p "${keychain_password}" "${keychain}"
security set-keychain-settings -lut 3600 "${keychain}"
security unlock-keychain -p "${keychain_password}" "${keychain}"
security import "${work}/certificate.p12" -k "${keychain}" \
  -P "${APPLE_CERTIFICATE_PASSWORD}" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "${keychain_password}" \
  "${keychain}" >/dev/null
if [[ ${#original_keychains[@]} -gt 0 ]]; then
  security list-keychains -d user -s "${keychain}" "${original_keychains[@]}"
else
  security list-keychains -d user -s "${keychain}"
fi

index=0
for binary in "$@"; do
  index=$((index + 1))
  codesign --force --options runtime --timestamp --keychain "${keychain}" \
    --sign "${APPLE_SIGNING_IDENTITY}" "${binary}"
  codesign --verify --strict --verbose=2 "${binary}"

  archive="${work}/notarize-${index}.zip"
  ditto -c -k --keepParent "${binary}" "${archive}"
  result="$(xcrun notarytool submit "${archive}" \
    --key "${work}/notary.p8" --key-id "${APPLE_NOTARY_KEY_ID}" \
    --issuer "${APPLE_NOTARY_ISSUER_ID}" --wait --output-format json)"
  status="$(python3 -c 'import json, sys; print(json.load(sys.stdin).get("status", ""))' <<< "${result}")"
  if [[ "${status}" != "Accepted" ]]; then
    echo "::error::Notarization of ${binary} ended with status '${status}'."
    submission="$(python3 -c 'import json, sys; print(json.load(sys.stdin).get("id", ""))' <<< "${result}")"
    if [[ -n "${submission}" ]]; then
      xcrun notarytool log "${submission}" --key "${work}/notary.p8" \
        --key-id "${APPLE_NOTARY_KEY_ID}" --issuer "${APPLE_NOTARY_ISSUER_ID}" || true
    fi
    exit 1
  fi
  echo "Signed and notarized ${binary}."
done
