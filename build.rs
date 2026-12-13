use std::{env, fs, path::PathBuf};

fn main() {
    const ICON: &str = "assets/hexa-icon.ico";
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("Cargo must set CARGO_MANIFEST_DIR"),
    );
    let icon = manifest.join(ICON);
    assert!(icon.is_file(), "Windows icon missing: {}", icon.display());

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"));
    let resource = out.join("hexa-agent.rc");
    let icon = icon.display().to_string().replace('\\', "/");
    fs::write(&resource, format!("1 ICON \"{icon}\"\n"))
        .expect("Could not write the Windows icon resource script");
    embed_resource::compile_for(resource, ["hexa-agent"], embed_resource::NONE)
        .manifest_required()
        .expect("Could not embed the Windows icon resource");
}
