//! Writes the C header, `sprite_shrink_cd.h`, next to the built library.

use std::{env, error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let crate_dir = env::var("CARGO_MANIFEST_DIR")?;
    let package_name = env::var("CARGO_PKG_NAME")?;
    let output_file = target_dir(&crate_dir).join(format!("{package_name}.h"));

    let config = cbindgen::Config::from_file(
        PathBuf::from(&crate_dir).join("cbindgen.toml")
    )?;

    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()?
        .write_to_file(output_file);

    Ok(())
}

/// The folder the library is built into, where the header goes.
fn target_dir(crate_dir: &str) -> PathBuf {
    let mut path = env::var("CARGO_TARGET_DIR").map_or_else(
        |_| PathBuf::from(crate_dir).join("../../target"),
        PathBuf::from,
    );

    if let Ok(target_triple) = env::var("TARGET") {
        path = path.join(target_triple);
    }

    if let Ok(profile) = env::var("PROFILE") {
        path = path.join(profile);
    }

    path
}
