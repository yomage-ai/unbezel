fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/brand/desktop/unbezel.ico");
        res.set("ProductName", "Unbezel");
        res.set("FileDescription", "Unbezel Cross-Device Desk Space");
        res.set("CompanyName", "Shanghai Yomage Intelligent Technology Co., Ltd.");
        res.set(
            "LegalCopyright",
            "Copyright (c) 2026 Shanghai Yomage Intelligent Technology Co., Ltd.",
        );
        if let Err(err) = res.compile() {
            println!("cargo:warning=failed to embed Windows icon resource: {err}");
        }
    }
}
