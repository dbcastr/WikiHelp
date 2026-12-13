fn main() {
    // tauri-build embeds icons/icon.ico as the exe's icon resource (also the tray icon), but
    // only re-runs when tauri.conf.json or the capabilities change.
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    tauri_build::build()
}
