#!/usr/bin/env bash
#
# Builds the binaries that are safe to publish, signs them so the updater
# will accept them, and refuses to hand over anything that carries the root
# key.
#
# Why this exists: a plain `cargo build` used to pick the root key out of
# admin_key.hex, and a Windows build made that way went into a public
# release. Root authority cannot be revoked, so the only remedy was a new
# root key and a protocol bump that cut off every older build. The key is
# opt-in at build time now (see build.rs), and this script is the second
# lock: it checks the bytes it is about to give you.
#
# The same key is what makes the updater possible: every client will replace
# itself with a build the root signed and with nothing else (see
# src/update.rs), so each artifact here is published together with the
# <artifact>.sig beside it. Signing needs the root build, which is the one
# binary that holds the private key - point CDB_SIGNER at it, or leave
# ./cdb-admin where it is.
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

# The version the signatures are made out to. It is part of what each one
# covers, so a signature cannot be moved onto a different release.
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
host="$(rustc -vV | sed -n 's/^host: //p')"
signer="${CDB_SIGNER:-./cdb-admin}"

# Whether that signer is one that can sign, and for this version. A root
# build from before the updater existed does not know --sign-release and
# would simply open its window, so it is asked what it is first - with the
# display taken out of its environment, so a build that insists on a window
# fails instead of putting one on the screen.
signer_version=""
if [ -x "$signer" ]; then
    signer_version="$(env -u DISPLAY -u WAYLAND_DISPLAY timeout 20 "$signer" --version 2>/dev/null | awk '{print $2}')"
fi

mkdir -p "$out"
published=()

for target in "${targets[@]}"; do
    if [ -z "$target" ]; then
        # CDB_ROOT_BUILD is deliberately unset, not set to 0: the build
        # script only embeds the key for exactly "1".
        env -u CDB_ROOT_BUILD -u CDB_ADMIN_SECRET_KEY cargo build --release
        bin="target/release/p2p-chat"
        triple="$host"
    else
        env -u CDB_ROOT_BUILD -u CDB_ADMIN_SECRET_KEY \
            cargo build --release --target "$target"
        bin="target/$target/release/p2p-chat"
        triple="$target"
    fi
    # The name the updater looks for: the plain binary name with the
    # platform it was built for (see `update::asset_names`), so a client
    # never picks up the build for somebody else's operating system.
    name="p2p-chat-$triple"
    case "$triple" in *windows*) bin="$bin.exe"; name="$name.exe" ;; esac

    # Searched directly, not through `strings | grep -q`: under pipefail a
    # match makes grep quit early, strings dies of SIGPIPE, and the pipeline
    # counts as "not found" - the check passed exactly when it should not.
    if [ -n "$secret" ] && grep -aqF -- "$secret" "$bin"; then
        echo "REFUSING: $bin contains the root private key. Nothing was copied to $out/." >&2
        exit 1
    fi
    # Belt and braces: any bare 64-hex string that is not the public key is
    # suspicious in a client binary.
    if [ "$(strings "$bin" | grep -cE '^[0-9a-f]{64}$')" -gt 1 ]; then
        echo "WARNING: $bin holds more than one 64-hex string - check what they are." >&2
    fi

    cp "$bin" "$out/$name"
    echo "ok: $out/$name (no root key)"
    published+=("$out/$name")

    # The signature every client checks before it will install this file. A
    # release published without one can still be installed by hand, and the
    # updater will say so rather than fetching it.
    rm -f "$out/$name.sig"
    if [ "$signer_version" = "$version" ]; then
        "$signer" --sign-release "$out/$name" "$version"
        published+=("$out/$name.sig")
        # And the check a client would make, run here with the client build
        # itself whenever it is one this machine can run.
        if [ "$triple" = "$host" ]; then
            "$out/$name" --verify-release "$out/$name" "$version"
        fi
    else
        if [ -z "$signer_version" ]; then
            echo "WARNING: $signer cannot sign (missing, or a build from before" >&2
            echo "         --sign-release existed), so $out/$name is unsigned." >&2
        else
            echo "WARNING: $signer is version $signer_version, not $version, so" >&2
            echo "         $out/$name is unsigned. Rebuild it:" >&2
            echo "         CDB_ROOT_BUILD=1 cargo build --release && cp target/release/p2p-chat cdb-admin" >&2
        fi
        echo "         Clients will refuse to update to it and will say why." >&2
    fi
done

echo
echo "Publish only what is in $out/. The root binary is built separately with"
echo "CDB_ROOT_BUILD=1 and must never be uploaded anywhere."
echo
echo "Upload these to the release tagged $version (or ${version%.0} - both read the"
echo "same way), keeping the names:"
for file in "${published[@]}"; do
    echo "  $file"
done
