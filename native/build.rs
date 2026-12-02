fn main() {
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into()),
    )
    .expect("Slint UI");
    // The program's icon and details, for Explorer and the taskbar.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icon.ico");
        res.set("ProductName", "Lumora Native");
        res.set("FileDescription", "Lumora Native");
        res.set("CompanyName", "Lumora");
        if let Err(e) = res.compile() {
            println!("cargo:warning=couldn't add the icon: {e}");
        }
    }
}
