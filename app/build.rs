fn main() {
    // GPUI's typed layout builders use a deeper stack than a bare Win32 app,
    // especially in diagnostics builds. Reserve enough on the UI thread.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/sound-library.rc");
        println!("cargo:rerun-if-changed=assets/sound-library-logo.ico");
        embed_resource::compile("assets/sound-library.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embed the Sound Library Windows icon");
        println!("cargo:rustc-link-arg=/STACK:16777216");
    }
}
