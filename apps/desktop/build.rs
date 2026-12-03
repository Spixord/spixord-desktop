fn main() {
    slint_build::compile("ui/app.slint").expect("Slint UI failed to compile");

    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "Spixord Desktop")
            .set("FileDescription", "Spixord Desktop")
            .compile()
            .expect("embedding the Windows icon failed");
    }
}
