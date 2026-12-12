// Embeds a manifest enabling Common Controls v6 (modern-looking settings window).
fn main() {
    embed_resource::compile("icon.rc", embed_resource::NONE).manifest_optional().unwrap();
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );
}
