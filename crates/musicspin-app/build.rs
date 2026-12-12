fn main() {
    slint_build::compile("ui/app.slint").expect("failed to compile Slint UI");

    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../../assets/app-icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/app-icon.ico");
        res.set("ProductName", "MusicSpinNano");
        res.set("FileDescription", "MusicSpinNano — Portable Hi-Res Music Player");
        res.set("LegalCopyright", "Copyright (C) 2026 Gabriel-Eugen Vaduva");
        res.compile()
            .expect("failed to compile Windows icon and version resource");
    }
}
