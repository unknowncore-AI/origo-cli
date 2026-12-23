#!/usr/bin/env bash
set -eu

cd "$(dirname "$0")/.."
python=${PYTHON:-python3}
source ./install.sh
name="$archive"
[[ $(uname -m) == x86_64 && $(uname -s) == Linux ]] || { echo "Build this package on Linux x86-64." >&2; exit 1; }
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
package="$stage/package"
mkdir -p "$package"/{bin,wheels,notices/hayagriva,tools}

cargo build --release --locked --bins
native="${CARGO_TARGET_DIR:-target}/release"
install -m 755 "$native"/{origo,aros-host,aros-execution-supervisor,aros-universe} "$package/bin/"
cp README.md install.sh package.json "$package/"
cp -R examples "$package/"
cp tools/qiushi "$package/tools/"
cp universe/vendor/hayagriva/{LICENSE-APACHE,LICENSE-MIT,NOTICE} "$package/notices/hayagriva/"
"$python" -m pip wheel --disable-pip-version-check --quiet --no-deps --wheel-dir "$package/wheels" \
    ./contracts/generated/python ./extensions ./research
TIKTOKEN_CACHE_DIR="$package/tokenizer-cache" "$python" -c 'import tiktoken; tiktoken.get_encoding("o200k_base")'
mkdir -p dist
tar -C "$stage" -czf "dist/$name" package
printf '%s\n' "dist/$name"
