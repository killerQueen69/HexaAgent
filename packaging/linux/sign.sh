#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 5 || $1 != *.asc || $2 != *.deb || $3 != *.deb || $4 != *.rpm || $5 != *.rpm ]]; then
  echo "Usage: $0 PUBLIC_KEY.asc X64.deb ARM64.deb X64.rpm ARM64.rpm" >&2
  exit 2
fi

umask 077
work=$(mktemp -d)
export GNUPGHOME="$work/gnupg"
mkdir "$GNUPGHOME" "$work/rpmdb"
cleanup() {
  local result=$?
  gpgconf --kill gpg-agent || result=1
  rm -r "$work" || result=1
  exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

signer='HexaAgent Release'
gpg --batch --passphrase '' --quick-generate-key "$signer" rsa3072 sign 0
fingerprint=$(gpg --batch --with-colons --list-secret-keys "$signer" | awk -F: '$1 == "fpr" { print $10 }')
[[ $fingerprint =~ ^[A-F0-9]{40}$ ]]
gpg --batch --export "$fingerprint" > "$work/hexa-agent.gpg"

for package in "$2" "$3"; do
  debsigs --sign=origin --default-key="$fingerprint" "$package"
  # Verify the embedded origin signature over the three package members it covers.
  ar p "$package" _gpgorigin > "$work/deb.sig"
  ar p "$package" debian-binary control.tar.xz data.tar.xz > "$work/deb.payload"
  gpgv --keyring "$work/hexa-agent.gpg" "$work/deb.sig" "$work/deb.payload"
done

gpg --batch --armor --export "$fingerprint" > "$work/public.asc"
rpmkeys --dbpath "$work/rpmdb" --import "$work/public.asc"
for package in "$4" "$5"; do
  rpmsign --define "_gpg_name $fingerprint" --define "__gpg $(command -v gpg)" \
    --addsign "$package"
  rpmkeys --dbpath "$work/rpmdb" --define '_pkgverify_level signature' --checksig "$package"
done

cp "$work/public.asc" "$1"
printf '%s\n' "$fingerprint"
