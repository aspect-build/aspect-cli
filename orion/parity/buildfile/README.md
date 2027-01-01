# Formatter parity corpus

The cases `cargo test -p bazel-starlark --test corpus` (and the Bazel target
`//crates/bazel-starlark:corpus_test`) format with buildifier's builtin profile
and compare against the goldens of `build.Format` at the synced buildtools
release. `NOTICE` says where each
set comes from; `sets.py` describes the set layout and `manifest.tsv` format.

The scripts that regenerate and settle the sets (`full.sh`, `import.py`,
`mutate.py`, `minimise.py`, `settle.py`) build the `build.Format` oracle from
`orion/parity/reference/buildfmt`, which this repository does not have yet, so
they cannot run here. The test reads only the committed files.
