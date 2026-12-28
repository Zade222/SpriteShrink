//! Checks that the C headers in the libraries' `include/` folders are what
//! cbindgen generates from their code.
//!
//! After a change to the C API or its doc comments, regenerate them:
//!
//! ```text
//! SPRITE_SHRINK_BLESS=1 cargo test -p sprite_shrink_c_headers
//! ```

use std::{env, fs, path::Path};

const BLESS_VAR: &str = "SPRITE_SHRINK_BLESS";

/// Compares the header of the library in `crates/<folder>` with its code, or
/// replaces it when `SPRITE_SHRINK_BLESS` is set.
fn check_header(folder: &str, file_name: &str) {
    let crate_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).with_file_name(folder);
    let config =
        cbindgen::Config::from_file(crate_dir.join("cbindgen.toml")).unwrap();
    let mut generated = Vec::new();
    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()
        .unwrap()
        .write(&mut generated);
    let generated = String::from_utf8(generated).unwrap();

    let path = crate_dir.join("include").join(file_name);
    if env::var_os(BLESS_VAR).is_some() {
        fs::write(&path, generated).unwrap();
        return;
    }

    let committed = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("can't read {}: {e}", path.display()));
    if let Some(difference) = first_line_difference(&generated, &committed) {
        panic!(
            "{file_name} doesn't match the code: {difference}. If the change \
             to the C API is meant, run `{BLESS_VAR}=1 cargo test -p \
             sprite_shrink_c_headers` and commit the header."
        );
    }
}

/// Describes the first line that differs, or returns `None` if the texts are
/// equal. Splits at `\n` only, so a `\r` shows up as a difference.
fn first_line_difference(generated: &str, committed: &str) -> Option<String> {
    let generated: Vec<&str> = generated.split('\n').collect();
    let committed: Vec<&str> = committed.split('\n').collect();
    (0..generated.len().max(committed.len()))
        .map(|i| (i + 1, generated.get(i), committed.get(i)))
        .find(|(_, code, file)| code != file)
        .map(|(line, code, file)| {
            format!("at line {line}, the code gives {code:?}, not {file:?}")
        })
}

#[test]
fn sprite_shrink_header_matches_the_code() {
    check_header("lib_sprite_shrink", "sprite_shrink.h");
}

#[test]
fn sprite_shrink_cd_header_matches_the_code() {
    check_header("lib_ss_cd", "sprite_shrink_cd.h");
}
