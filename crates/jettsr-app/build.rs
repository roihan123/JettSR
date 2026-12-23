fn main() {
    println!("cargo:rerun-if-changed=../../assets/jettsr.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/jettsr.ico");
        res.set("ProductName", "JettSR");
        res.set("FileDescription", "JettSR Lightweight Zero-Copy Local Recorder");
        res.set(
            "LegalCopyright",
            "Copyright (c) 2026 roihan123 (Non-Commercial License)",
        );
        if let Err(e) = res.compile() {
            println!("cargo:warning=winresource skipped: {e}");
        }
    }
}
