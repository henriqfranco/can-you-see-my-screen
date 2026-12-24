//! Puts the icon inside the Windows program; does nothing on Linux. GPUI also uses icon number 1 for the window.
fn main() {
    println!("cargo:rerun-if-changed=assets");
    embed_resource::compile("assets/icon.rc", embed_resource::NONE).manifest_required().unwrap();
}
