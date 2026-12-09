#!/usr/bin/env bash
set -euo pipefail

# Prints the crates of a release group, such as `compilers`, in publish order.

GROUP="${1:?usage: release-group.sh <block-explorers|compilers|fork-db|wallets>}"

case "$GROUP" in
    compilers)
        echo "foundry-compilers-core foundry-compilers-artifacts-solc foundry-compilers-artifacts-vyper foundry-compilers-artifacts foundry-compilers"
        ;;
    block-explorers)
        echo "foundry-block-explorers"
        ;;
    fork-db)
        echo "foundry-fork-db"
        ;;
    wallets)
        echo "foundry-wallets"
        ;;
    *)
        echo "error: unknown crate group '${GROUP}'" >&2
        exit 1
        ;;
esac
