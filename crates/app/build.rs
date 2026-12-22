fn main() {
    // The icon of the .exe.
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("../../assets/icon.ico")
        .compile()
        .unwrap();
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
}
