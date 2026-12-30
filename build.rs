fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    let manifest = std::fs::read_to_string("Cargo.toml").expect("failed to read Cargo.toml");
    let target = manifest
        .lines()
        .skip_while(|line| line.trim() != "[package.metadata.gravpath]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
        .find_map(|line| {
            let (k, v) = line.split_once('=')?;
            if k.trim() == "target_agy" {
                Some(v.trim().trim_matches('"').to_string())
            } else {
                None
            }
        })
        .expect("missing target_agy in [package.metadata.gravpath]");
    println!("cargo:rustc-env=TARGET_AGY_VERSION={target}");
}
