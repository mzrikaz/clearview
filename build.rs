//! Embeds the app icon and version info into the Windows .exe.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "ClearView");
        res.set("FileDescription", "ClearView video enhancer");
        // Cross-compiling from macOS/Linux with MinGW.
        if std::env::var("HOST").is_ok_and(|h| !h.contains("windows")) {
            res.set_windres_path("x86_64-w64-mingw32-windres");
            res.set_ar_path("x86_64-w64-mingw32-ar");
        }
        res.compile().expect("embed Windows icon");
    }
}
