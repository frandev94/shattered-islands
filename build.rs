fn main() {
    println!("cargo:rerun-if-changed=assets/icon/shattered-islands.rc");
    println!("cargo:rerun-if-changed=assets/icon/shattered-islands.ico");
    // ICON id 1: GPUI's window class and the tray (`tray::APP_ICON`) both load it. Icon only: the
    // manifest stays gpui-pre's, and a second one would not link.
    if let Err(e) =
        embed_resource::compile("assets/icon/shattered-islands.rc", embed_resource::NONE)
            .manifest_required()
    {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
