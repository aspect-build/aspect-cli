#!/usr/bin/env bash
#
# Regenerate crates/aspect-cli/src/builtins/task_catalog.json, the record of
# the tasks each builtin task file defines that lets a run evaluate only the
# files it needs. Run after changing a builtin task file, or the runtime code
# that turns one into tasks; the test that rewrites it here fails in CI until
# then:
#
#   tools/gen_task_catalog.sh
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
UPDATE_GOLDEN=1 cargo test -p aspect-cli --bin aspect-cli -- \
    builtins::tests::the_task_catalog_is_what_the_builtin_tree_evaluates_to
cargo test -p aspect-cli --bin aspect-cli -- \
    builtins::tests::the_task_catalog_is_what_the_builtin_tree_evaluates_to
