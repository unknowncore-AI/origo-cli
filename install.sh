#!/usr/bin/env bash
set -euo pipefail

release=0.1.0-preview.1
prefix=${PREFIX:-"$HOME/.local"}
[[ $prefix = /* ]] || prefix="$PWD/$prefix"
root="$prefix/share/origo-cli"
entry="$prefix/bin/origo"
native="$root/bin/origo"
bundle=${BASH_SOURCE[0]:-}
if [[ -n $bundle ]]; then bundle=$(dirname "$(readlink -f "$bundle")"); fi

install_origo() (
    mode=${1:-download}
    platform=$(uname -m)
    if [[ $(uname -s) != Linux || ( $platform != x86_64 && $mode != --from-source ) ]]; then
        echo 'The prebuilt release is for Linux x86-64. See the source build instructions.' >&2
        exit 1
    fi
    if [[ $mode != --npm && -e $entry && ! $entry -ef $native ]]; then
        echo "$entry already exists. Set PREFIX to use another directory." >&2
        exit 1
    fi
    mkdir -p "$prefix/share"
    stage=$(mktemp -d "$prefix/share/.origo-XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    if [[ -d $root ]]; then
        [[ -f $native ]] || { echo "Installation directory in use: $root" >&2; exit 1; }
        exec 9>>"$root/.use.lock"
        flock -n 9 || { echo 'Origo is running. Finish active work and run origo service down before updating.' >&2; exit 1; }
    fi

    case "$mode" in
        --from-source)
            cd "$bundle"
            cargo build --release --locked --bins
            binaries="${CARGO_TARGET_DIR:-target}/release"
            packages=(./contracts/generated/python ./extensions ./research)
            ;;
        --npm|download|--local)
            if [[ -n $bundle && -d $bundle/wheels ]]; then
                cd "$bundle"
            else
                url="https://github.com/unknowncore-AI/origo-cli/releases/download/v$release"
                echo "Downloading Origo CLI $release" >&2
                curl -fsSL "$url/origo-cli-linux-x64.tgz" | tar -xz -C "$stage"
                cd "$stage/package"
            fi
            binaries=bin
            packages=(wheels/aros_protocol-*.whl wheels/aros_extensions-*.whl wheels/aros_research-*.whl)
            ;;
        *) echo 'Usage: ./install.sh [--from-source]' >&2; exit 1 ;;
    esac

    next="$stage/runtime"
    mkdir -p "$next/bin" "$next/python/tokenizer-cache"
    install -m 755 install.sh "$next/install.sh"
    for tool in origo aros-host aros-execution-supervisor aros-universe; do
        install -m 755 "$binaries/$tool" "$next/bin/$tool"
    done
    if [[ $mode == --npm ]]; then
        "$next/bin/origo" --version >/dev/null
    else
        "$next/bin/origo" --version
    fi
    "$next/bin/aros-host" --help >/dev/null
    if ! command -v uv >/dev/null; then
        curl -fsSL "https://github.com/astral-sh/uv/releases/latest/download/uv-$platform-unknown-linux-musl.tar.gz" |
            tar -xz -C "$stage" --strip-components=1 "uv-$platform-unknown-linux-musl/uv"
        export PATH="$stage:$PATH"
    fi
    uv venv --quiet --relocatable --python "${PYTHON:->=3.11,<3.15}" "$next/venv"
    python="$next/venv/bin/python"
    uv pip install --quiet --python "$python" "${packages[0]}" "${packages[1]}" \
        "${packages[2]}[tokenization,knowledge,knowledge-pdf,knowledge-epub]"
    export TIKTOKEN_CACHE_DIR="$next/python/tokenizer-cache"
    if [[ -d tokenizer-cache ]]; then
        cp -R tokenizer-cache/. "$TIKTOKEN_CACHE_DIR/"
    fi
    "$python" -c 'import tiktoken; tiktoken.get_encoding("o200k_base")'

    if [[ -d $root ]]; then mv "$root" "$stage/previous"; fi
    if ! mv "$next" "$root"; then
        if [[ -d $stage/previous ]]; then mv "$stage/previous" "$root"; fi
        exit 1
    fi
    if [[ $mode != --npm ]]; then
        mkdir -p "$prefix/bin"
        ln -sfn "$native" "$entry"
        printf 'Start with %s\n' "$entry"
    fi
)

if [[ -z ${BASH_SOURCE[0]:-} ]]; then
    install_origo "${1:-download}"
elif [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    if [[ ${1:-} == --update ]]; then
        prefix=$(dirname "$(dirname "$bundle")")
        mode=--npm
        if [[ $prefix/bin/origo -ef $bundle/bin/origo ]]; then mode=download; fi
        latest=$(curl -fsSL https://raw.githubusercontent.com/unknowncore-AI/origo-cli/main/install.sh)
        if grep -Fxq "release=$release" <<<"$latest"; then
            echo "Origo CLI $release is up to date."
        else
            PREFIX="$prefix" bash -s -- "$mode" <<<"$latest"
        fi
    elif [[ $# == 0 && -d $bundle/wheels ]]; then
        install_origo --local
    else
        install_origo "$@"
    fi
fi
