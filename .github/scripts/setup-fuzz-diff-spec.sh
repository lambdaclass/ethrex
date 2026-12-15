#!/usr/bin/env bash
# Installs the execution spec's t8n that crates/guest-program-v2/fuzz-diff adjudicates with
# (README: Setup), and exports its Python as FUZZ_DIFF_SPEC_PYTHON. The directory is reused when
# a cache restored it.
#
#   setup-fuzz-diff-spec.sh <directory>
set -euo pipefail

TAG="tests-zkevm@v21.0.7"
UV_VERSION="0.13.9"
dir="$1"
# The interpreter uv installs lives in the directory too, so a cache of it is whole: the
# environment's python links to it.
export UV_PYTHON_INSTALL_DIR="$dir/.uv-python"

if [ ! -x "$dir/.venv/bin/python" ]; then
  rm -rf "$dir"
  git clone --quiet --depth 1 --branch "$TAG" https://github.com/ethereum/execution-specs "$dir"
  python3 -m pip install --quiet --user "uv==$UV_VERSION"
  # 3.12, the interpreter the fuzzer was set up and run with: the spec's locked dependencies
  # have wheels for it (lxml has none for the newest, and building it needs libxml2 headers).
  (cd "$dir" && "$HOME/.local/bin/uv" sync --frozen --quiet --python 3.12)
fi
"$dir/.venv/bin/python" -c "import execution_testing.evm_tools"
echo "FUZZ_DIFF_SPEC_PYTHON=$dir/.venv/bin/python" >> "${GITHUB_ENV:-/dev/null}"
echo "spec: $dir/.venv/bin/python ($TAG)"
