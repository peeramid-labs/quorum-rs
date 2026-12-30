#!/usr/bin/env bash
# quorum-rs without its default features: the library passes clippy, and its
# dependency tree holds none of the agent runtime's packages. With the
# provider records alone the same holds, but for the YAML reader they need,
# and a key is checked.
#
#   scripts/check-no-default-build.sh
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

cargo clippy -p quorum-rs --no-default-features -- -D warnings

# Packages only the `agent-runtime` feature brings: LLM clients, the MCP
# runtime, the tokenizer, the output repairer and its Python parser, signing,
# dylib middleware, and the image codecs the tokenizer pulls.
runtime=(async-openai openai-harmony rmcp llm-repair rustpython-parser quorum-crypto-core
  libloading fs4 dyn-clone schemars serde_yaml image)

tree=$(cargo tree -p quorum-rs --no-default-features -e normal,build --prefix none)
found=()
for package in "${runtime[@]}"; do
  if grep -q "^$package v" <<<"$tree"; then
    found+=("$package")
  fi
done
if [ ${#found[@]} -gt 0 ]; then
  echo "quorum-rs without default features depends on the agent runtime's ${found[*]}" >&2
  for package in "${found[@]}"; do
    cargo tree -p quorum-rs --no-default-features -e normal,build,features -i "$package" >&2
  done
  exit 1
fi
# Without the runtime, JSON object keys still keep their insertion order.
if ! cargo tree -p quorum-rs --no-default-features -e features -i serde_json | grep -q 'serde_json feature "preserve_order"'; then
  echo "quorum-rs without default features builds serde_json without preserve_order" >&2
  exit 1
fi
count=$(sed -E 's/ \((\*|proc-macro)\)//g; s/ \(.*\)$//' <<<"$tree" | sort -u | wc -l | tr -d ' ')
echo "quorum-rs without default features: $count packages, none of the agent runtime's"

records=(--no-default-features --features provider-records)
cargo clippy -p quorum-rs "${records[@]}" -- -D warnings
tree=$(cargo tree -p quorum-rs "${records[@]}" -e normal,build --prefix none)
for package in "${runtime[@]}"; do
  if [ "$package" != serde_yaml ] && grep -q "^$package v" <<<"$tree"; then
    echo "quorum-rs with the provider records alone depends on the agent runtime's $package" >&2
    exit 1
  fi
done
cargo test -p quorum-rs "${records[@]}" --test key_check
