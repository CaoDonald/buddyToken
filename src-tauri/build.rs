use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let assets = root.join("temp/tauri-frontend");
    let files = [
        ("workbuddy-token.html", "index.html"),
        ("vendor/xlsx.full.min.js", "vendor/xlsx.full.min.js"),
        ("vendor/chart.umd.js", "vendor/chart.umd.js"),
    ];
    let vendor = assets.join("vendor");
    fs::create_dir_all(&assets)?;
    // 在写入及打包前校验目录，拒绝额外文件和指向目录外的链接。
    for dir in [&assets, &vendor] {
        if !dir.exists() && dir == &vendor {
            fs::create_dir(dir)?;
        }
        if !fs::symlink_metadata(dir)?.file_type().is_dir() {
            return Err("Tauri 静态资源路径必须是实际目录".into());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if !((kind.is_file()
                && files
                    .iter()
                    .any(|(_, dest)| entry.path() == assets.join(dest)))
                || (kind.is_dir() && entry.path() == vendor))
            {
                return Err("Tauri 静态资源目录含白名单外的文件".into());
            }
        }
    }
    for (src, dest) in files {
        let source = root.join(src);
        let destination = assets.join(dest);
        println!("cargo:rerun-if-changed={}", source.display());
        let bytes = fs::read(source)?;
        if fs::read(&destination).ok().as_deref() != Some(bytes.as_slice()) {
            fs::write(destination, bytes)?;
        }
    }
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "load_history",
            "scan_local_tokens",
            "discover_accounts",
            "list_switchable",
            "fetch_credits",
            "sync_billing",
            "checkin_status_cmd",
            "checkin_cmd",
            "travel_cmd",
            "get_limits",
            "cloud_status",
            "cloud_sync",
        ]),
    ))?;
    Ok(())
}
