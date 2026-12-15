//! Embed the application icon and version metadata into the Windows binary.
//! The icon lands in resources with ID 1 — `tray.rs` loads it at runtime
//! with `LoadImageW(hmodule, MAKEINTRESOURCE(1), IMAGE_ICON, ...)`.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/app.ico");
    res.set("ProductName", "QuickCalc Input");
    res.set("FileDescription", "QuickCalc Input - \u{5168}\u{5c40}\u{8fb9}\u{6253}\u{8fb9}\u{7b97}\u{8f93}\u{5165}\u{52a9}\u{624b}");
    res.set("LegalCopyright", "MIT License");
    if let Err(e) = res.compile() {
        panic!("failed to compile Windows resources: {e}");
    }
}
