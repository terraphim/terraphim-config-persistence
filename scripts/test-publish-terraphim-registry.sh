#!/usr/bin/env bash
# Tests for scripts/publish-terraphim-registry.sh. They run the script's own
# functions over real temporary manifests and real .crate archives; nothing
# is published and no network access is needed.
#
#   bash scripts/test-publish-terraphim-registry.sh

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(git -C "$here" rev-parse --show-toplevel)"
# shellcheck source=scripts/publish-terraphim-registry.sh
source "$here/publish-terraphim-registry.sh"

scratch="$(mktemp -d "${TMPDIR:-/tmp}/terraphim-publish-test.XXXXXX")"
trap 'rm -rf "$scratch"' EXIT

passed=0
failed=0

pass() {
    passed=$((passed + 1))
    printf 'ok   %s\n' "$1"
}

fail() {
    failed=$((failed + 1))
    printf 'FAIL %s\n' "$1"
}

expect_success() {
    local name="$1"
    shift
    if "$@" >"$scratch/out.log" 2>&1; then pass "$name"; else
        fail "$name"
        cat "$scratch/out.log"
    fi
}

expect_failure() {
    local name="$1"
    shift
    if "$@" >"$scratch/out.log" 2>&1; then
        fail "$name"
        cat "$scratch/out.log"
    else pass "$name"; fi
}

# Write a package named NAME 0.1.0 into DIR with the [dependencies] body DEPS.
write_package() {
    local dir="$1" name="$2" deps="$3"
    mkdir -p "$dir/src"
    : >"$dir/src/lib.rs"
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n%s\n' \
        "$name" "$deps" >"$dir/Cargo.toml"
}

# Build a real .crate archive for a package whose [dependencies] are DEPS.
make_crate() {
    local label="$1" deps="$2" base="$scratch/crates/$1"
    write_package "$base/fixture-0.1.0" fixture "$deps"
    tar -C "$base" -czf "$scratch/$label.crate" fixture-0.1.0
    printf '%s\n' "$scratch/$label.crate"
}

test_rewrite_forms() {
    local dir="$scratch/forms"
    mkdir -p "$dir/sibling/src"
    : >"$dir/sibling/src/lib.rs"
    printf '[package]\nname = "terraphim_sibling"\nversion = "1.0.0"\nedition = "2021"\n' >"$dir/sibling/Cargo.toml"
    write_package "$dir" forms '# terraphim_types = "1" is mentioned in a comment only
terraphim_types = { version = "1.0.0" }
terraphim_automata = { version = "1.19.2", features = ["remote-loading"] }
terraphim_rolegraph = "1.0.0"
terraphim_sibling = { path = "sibling", version = "1.0.0", optional = true }
terraphim-dashed = {version = "2"}
terraphim_pinned = { version = "1.0.0", registry = "terraphim" }
serde = { version = "1.0" }'
    add_registry_override "$dir/Cargo.toml"
    configure_registry "$dir"

    local text
    text="$(<"$dir/Cargo.toml")"
    if [[ "$text" == *'# terraphim_types = "1" is mentioned in a comment only'* &&
        "$text" == *'serde = { version = "1.0" }'* &&
        "$text" == *'terraphim_pinned = { version = "1.0.0", registry = "terraphim" }'* &&
        "$text" != *'registry = "terraphim", version = "1.0.0", registry'* ]]; then
        pass "rewrite leaves comments, other crates and existing registries alone"
    else
        fail "rewrite leaves comments, other crates and existing registries alone"
        printf '%s\n' "$text"
    fi
    expect_success "rewrite covers every single-line terraphim dependency form" \
        check_workspace_registries "$dir"
}

test_configure_registry_is_idempotent() {
    local dir="$scratch/config"
    mkdir -p "$dir"
    configure_registry "$dir"
    configure_registry "$dir"
    local count=0 line
    while IFS= read -r line; do
        [[ "$line" == "[registries.terraphim]" ]] && count=$((count + 1))
    done <"$dir/.cargo/config.toml"
    if [[ "$count" == 1 ]]; then pass "registry configuration is written once"; else
        fail "registry configuration is written once (found $count)"
    fi
}

manifest_digest() {
    git -C "$root" ls-files -z -- '*Cargo.toml' | (cd "$root" && xargs -0 cat) | cksum
}

# The committed manifests carry no registry key; the check must reject them
# and accept them once the override is applied.
test_real_workspace() {
    local plain="$scratch/plain" rewritten="$scratch/rewritten" manifest before
    before="$(manifest_digest)"
    mkdir -p "$plain" "$rewritten"
    copy_workspace "$root" "$plain"
    copy_workspace "$root" "$rewritten"
    configure_registry "$plain"
    configure_registry "$rewritten"
    while IFS= read -r manifest; do
        add_registry_override "$rewritten/$manifest"
    done < <(git -C "$root" ls-files -- '*Cargo.toml')

    expect_failure "committed manifests fail the check without the override" \
        check_workspace_registries "$plain"
    expect_success "committed manifests pass the check with the override" \
        check_workspace_registries "$rewritten"
    if [[ "$(manifest_digest)" == "$before" ]]; then
        pass "the override never touches the committed manifests"
    else
        fail "the override never touches the committed manifests"
    fi
}

test_check_crate() {
    local good bad_missing bad_crates_io renamed crates_io
    crates_io="registry-index = \"https://github.com/rust-lang/crates.io-index\""
    good="$(make_crate good "terraphim_types = { version = \"1.0.0\", registry-index = \"$TERRAPHIM_REGISTRY_INDEX\" }
serde = \"1.0\"")"
    bad_missing="$(make_crate missing 'terraphim_types = { version = "1.0.0" }')"
    bad_crates_io="$(make_crate crates-io "terraphim_types = { version = \"1.0.0\", $crates_io }")"
    renamed="$(make_crate renamed 'types = { package = "terraphim_types", version = "1.0.0" }')"

    expect_success "packaged manifest naming the terraphim registry passes" check_crate "$good"
    expect_failure "packaged manifest with no registry fails" check_crate "$bad_missing"
    expect_failure "packaged manifest naming crates.io fails" check_crate "$bad_crates_io"
    expect_failure "renamed terraphim dependency is still checked" check_crate "$renamed"
}

test_rewrite_forms
test_configure_registry_is_idempotent
test_real_workspace
test_check_crate

printf '\n%d passed, %d failed\n' "$passed" "$failed"
((failed == 0))
