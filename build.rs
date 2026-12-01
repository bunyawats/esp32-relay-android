fn main() {
    // toml-cfg reads cfg.toml at compile time; rebuild when it changes.
    println!("cargo:rerun-if-changed=cfg.toml");
    slint_build::compile("ui/app-window.slint").expect("failed to compile ui/app-window.slint");
}
