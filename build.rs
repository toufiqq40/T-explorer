fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=assets/t-explorer.ico");
    // The exe's version resource follows Cargo.toml, so a release only bumps one place.
    let v = env!("CARGO_PKG_VERSION");
    let parts: Vec<&str> = v.split(['.', '-']).take(3).collect();
    let p = |i: usize| parts.get(i).copied().unwrap_or("0");
    let num = format!("{},{},{},0", p(0), p(1), p(2));
    embed_resource::compile(
        "app.rc",
        [format!("VERSION_NUM={num}"), format!("VERSION_STR=\"{v}\"")],
    )
    .manifest_optional()
    .unwrap();
}
