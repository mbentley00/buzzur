//! Gives the Windows .exe its icon, for Explorer, shortcuts and the taskbar.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/buzzur.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/buzzur.ico")
            .compile()
            .expect("could not add the icon to the .exe");
    }
}
