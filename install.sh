#!/usr/bin/env bash
set -euo pipefail

release=0.1.0-preview.1
archive=qiushi-engine-cli-linux-x64-cloaking.tgz
url="https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v$release/$archive"
bundle=${BASH_SOURCE[0]:-}
if [[ -n $bundle ]]; then bundle=$(dirname "$(readlink -f "$bundle")"); fi
if [[ ${BASH_SOURCE[0]:-} == "$0" && ${1:-} == --update ]]; then
    prefix=$(dirname "$(dirname "$bundle")")
else
    prefix=${PREFIX:-"$HOME/.local"}
fi
[[ $prefix = /* ]] || prefix="$PWD/$prefix"
root="$prefix/share/origo-cli"
entry="$prefix/bin/qiushi"
native="$root/bin/origo"
tokenizer_cache=${TIKTOKEN_CACHE_DIR:-${DATA_GYM_CACHE_DIR:-}}
if [[ -n $tokenizer_cache && $tokenizer_cache != /* ]]; then tokenizer_cache="$PWD/$tokenizer_cache"; fi

stage_tokenizer() {
    local python=$1 destination=$2 cache
    # Only carry tiktoken's o200k_base file, never a user's entire cache.
    local key=fb374d419588a4632f3f557e76b4b70aebbca790
    local prepared=$tokenizer_cache
    if [[ -z $prepared ]]; then
        prepared=$("$python" -c 'import tempfile; print(tempfile.gettempdir())')/data-gym-cache
    fi
    mkdir -p "$destination"
    for cache in tokenizer-cache "$prepared" "${3:-}"; do
        if [[ -n $cache && -f $cache/$key ]]; then
            cp "$cache/$key" "$destination/"
            break
        fi
    done
    TIKTOKEN_CACHE_DIR="$destination" "$python" -c 'import tiktoken; tiktoken.get_encoding("o200k_base")'
}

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
    # Several scripts can start the first local session at the same time.
    exec 8>>"$prefix/share/.origo-install.lock"
    flock 8
    if [[ $mode == --npm && $# == 1 && -x $native && -f $root/install.sh && ! $bundle/bin/origo -nt $native ]]; then
        exit 0
    fi
    stage=$(mktemp -d "$prefix/share/.origo-XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    if [[ -d $root ]]; then
        [[ -f $native ]] || { echo "Installation directory in use: $root" >&2; exit 1; }
        exec 9>>"$root/.use.lock"
        flock -n 9 || { echo 'Qiushi Engine CLI is running. Finish active work and run qiushi service down before updating.' >&2; exit 1; }
    fi

    case "$mode" in
        --from-source)
            cd "$bundle"
            cargo build --release --locked --bins
            binaries="${CARGO_TARGET_DIR:-target}/release"
            packages=(./contracts/generated/python ./extensions ./research)
            ;;
        --npm|download|--local)
            if [[ -n $bundle && -d $bundle/wheels && $# == 1 ]]; then
                cd "$bundle"
            else
                echo "Downloading Qiushi Engine CLI" >&2
                curl -fsSL "${2:-$url}" | tar -xz -C "$stage"
                cd "$stage/package"
            fi
            binaries=bin
            packages=(wheels/aros_protocol-*.whl wheels/aros_extensions-*.whl wheels/aros_research-*.whl)
            ;;
        *) echo 'Usage: ./install.sh [--from-source]' >&2; exit 1 ;;
    esac

    next="$stage/runtime"
    mkdir -p "$next/bin"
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
    stage_tokenizer "$python" "$next/python/tokenizer-cache" "$root/python/tokenizer-cache"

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
        mode=--npm
        if [[ $entry -ef $native || $prefix/bin/origo -ef $native ]]; then mode=download; fi
        latest=$(curl -fsSL https://api.github.com/repos/unknowncore-AI/qiushi-engine-cli/releases |
            "$bundle/venv/bin/python" -c '
import datetime, json, os, sys
current, installed = sys.argv[1:]
for release in json.load(sys.stdin):
    packages = [a for a in release["assets"] if a["state"] == "uploaded"
                and a["name"].startswith("qiushi-engine-cli-linux-x64") and a["name"].endswith(".tgz")]
    if packages:
        package = max(packages, key=lambda a: a["created_at"])
        published = datetime.datetime.fromisoformat(package["created_at"]).timestamp()
        if published > os.path.getmtime(installed) or (
            any(a["browser_download_url"] == current for a in packages) and
            package["browser_download_url"] != current
        ):
            print(package["browser_download_url"])
        break
else:
    sys.exit("No Linux x86-64 package is published.")
' "$url" "$native")
        if [[ -z $latest ]]; then
            echo "Qiushi Engine CLI $release is up to date."
        else
            install_origo "$mode" "$latest"
            echo "Qiushi Engine CLI updated."
        fi
    elif [[ $# == 0 && -d $bundle/wheels ]]; then
        install_origo --local
    else
        install_origo "$@"
    fi
fi
