fn main() {
    let cfg = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", cfg).unwrap();
    winresource::WindowsResource::new()
        .set_icon("ui/icon.ico")
        .set("FileDescription", "AuraScope")
        .set("ProductName", "AuraScope")
        .set("CompanyName", "MaddyAurora")
        .compile()
        .unwrap();
}
