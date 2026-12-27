//! Embeds the icon and version information in the .exe.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .set("ProductName", "DriverViewer")
        .set("FileDescription", "DriverViewer")
        .compile()
        .expect("could not embed the icon");
}
