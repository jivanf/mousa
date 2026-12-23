fn main() {
    println!("cargo:rustc-check-cfg=cfg(bundled_playback)");
    println!("cargo:rerun-if-env-changed=MOUSA_PLAYBACK_BUNDLE");
    if let Some(path) = std::env::var_os("MOUSA_PLAYBACK_BUNDLE") {
        println!(
            "cargo:rerun-if-changed={}",
            std::path::Path::new(&path).display()
        );
        println!("cargo:rustc-cfg=bundled_playback");
    }
    println!("cargo:rerun-if-changed=assets/mousa.ico");
    println!("cargo:rerun-if-changed=assets/windows.rc");
    #[cfg(windows)]
    embed_resource::compile("assets/windows.rc", embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows application icon");
}
