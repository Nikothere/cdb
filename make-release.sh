#!/usr/bin/env bash
#
# Builds the binaries that are safe to publish, and refuses to hand over
# anything that carries the root key.
#
# Why this exists: a plain `cargo build` used to pick the root key out of
# admin_key.hex, and a Windows build made that way went into a public
# release. Root authority cannot be revoked, so the only remedy was a new
# root key and a protocol bump that cut off every older build. The key is
# opt-in at build time now (see build.rs), and this script is the second
# lock: it checks the bytes it is about to give you.
#
# Usage:  ./make-release.sh [target ...]        (default: this machine)
#   e.g.  ./make-release.sh
#         ./make-release.sh x86_64-pc-windows-gnu
#         ./make-release.sh "" x86_64-pc-windows-gnu
set -euo pipefail

cd "$(dirname "$0")"
out="release"
targets=("${@:-}")

# The root's public key is meant to be in every build. Its private key is
# the 64-hex secret, and that is what must never leave this machine.
secret=""
[ -f admin_key.hex ] && secret="$(tr -d '[:space:]' < admin_key.hex)"

mkdir -p "$out"

for target in "${targets[@]}"; do
    if [ -z "$target" ]; then
        # CDB_ROOT_BUILD is deliberately unset, not set to 0: the build
        # script only embeds the key for exactly "1".
        env -u CDB_ROOT_BUILD -u CDB_ADMIN_SECRET_KEY cargo build --release
        bin="target/release/p2p-chat"
        name="p2p-chat"
    else
        env -u CDB_ROOT_BUILD -u CDB_ADMIN_SECRET_KEY \
            cargo build --release --target "$target"
        bin="target/$target/release/p2p-chat"
        [ -f "$bin.exe" ] && bin="$bin.exe"
        name="$(basename "$bin")"
    fi

    if [ -n "$secret" ] && strings "$bin" | grep -qF "$secret"; then
        echo "REFUSING: $bin contains the root private key. Nothing was copied to $out/." >&2
        exit 1
    fi
    # Belt and braces: any bare 64-hex string that is not the public key is
    # suspicious in a client binary.
    if strings "$bin" | grep -qE '^[0-9a-f]{64}$' && \
       [ "$(strings "$bin" | grep -cE '^[0-9a-f]{64}$')" -gt 1 ]; then
        echo "WARNING: $bin holds more than one 64-hex string - check what they are." >&2
    fi

    cp "$bin" "$out/$name"
    echo "ok: $out/$name (no root key)"
done

echo
echo "Publish only what is in $out/. The root binary is built separately with"
echo "CDB_ROOT_BUILD=1 and must never be uploaded anywhere."
