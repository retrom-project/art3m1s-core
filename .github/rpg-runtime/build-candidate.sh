#!/usr/bin/env bash
set -euo pipefail
artemis_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
if ! command -v emcc >/dev/null 2>&1; then
  for candidate in "${RETROM_EMSDK_ROOT:-}" "${EMSDK:-}" "$HOME/.cache/kirikiroid2-runtime/emsdk-6.0.9"; do
    if [[ -n "$candidate" && -f "$candidate/emsdk_env.sh" ]]; then
      # shellcheck disable=SC1091
      source "$candidate/emsdk_env.sh" >/dev/null 2>&1
      break
    fi
  done
fi
python3 "$artemis_root/tools/build_retrom_candidate.py" "${1:?absolute empty output directory required}"
