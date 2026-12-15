//! Writes the C header, `sprite_shrink_cd.h`, to
//! `<target dir>/<target triple>/<profile>/`. Cargo always gives build
//! scripts the target triple, so a build without `--target` still uses
//! that folder, not the `<target dir>/<profile>/` its library goes in.

use std::{
    env,
    error::Error,
    path::{Path, PathBuf},
};

fn main() -> Result<(), Box<dyn Error>> {
    let crate_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR")
            .ok_or("CARGO_MANIFEST_DIR is not set")?,
    );
    let package_name = env::var("CARGO_PKG_NAME")?;
    let output_file = target_dir(&crate_dir).join(format!("{package_name}.h"));

    let config = cbindgen::Config::from_file(crate_dir.join("cbindgen.toml"))?;

    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()?
        .write_to_file(output_file);

    Ok(())
}

/// `CARGO_TARGET_DIR`, or the workspace's `target` folder, then the target
/// triple and the profile.
fn target_dir(crate_dir: &Path) -> PathBuf {
    let mut path = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| crate_dir.join("../../target"), PathBuf::from);

    if let Some(target_triple) = env::var_os("TARGET") {
        path.push(target_triple);
    }

    if let Some(profile) = env::var_os("PROFILE") {
        path.push(profile);
    }

    path
}
