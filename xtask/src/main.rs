use std::{env, error::Error, path::Path, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() != 1 || args[0] != "dist" {
        return Err("usage: cargo xtask dist".into());
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(cargo);
    build.current_dir(root).args([
        "zigbuild",
        "--locked",
        "--release",
        "--target-dir",
        "target",
        "--bin",
        "hog",
        "--target",
        "x86_64-unknown-linux-gnu.2.17",
        "--target",
        "aarch64-unknown-linux-gnu.2.17",
        "--target",
        "x86_64-apple-darwin",
        "--target",
        "aarch64-apple-darwin",
    ]);
    if env::var_os("MACOSX_DEPLOYMENT_TARGET").is_none() {
        build.env("MACOSX_DEPLOYMENT_TARGET", "11.0");
    }
    let status = build.status()?;
    if !status.success() {
        return Err(format!("cargo zigbuild failed with {status}").into());
    }
    Ok(())
}
