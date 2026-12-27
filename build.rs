//! Stamps the version into the build. The release image sets COLDARR_VERSION
//! to its tag; any other build is "dev".

fn main() {
    println!("cargo::rerun-if-env-changed=COLDARR_VERSION");
    let version = std::env::var("COLDARR_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo::rustc-env=COLDARR_VERSION={version}");
}
