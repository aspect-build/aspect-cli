//! Rebuilds the crate when a builtin profile file changes: `include_dir!`
//! embeds them without telling cargo.

fn main() {
    println!("cargo:rerun-if-changed=../aspect-cli/src/builtins/aspect/starlark_format");
}
