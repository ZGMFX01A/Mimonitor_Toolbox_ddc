use std::{
    env, fs,
    path::{Path, PathBuf},
};

mod version_format;

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", directory.display());
    for entry in fs::read_dir(directory).expect("read license directory") {
        let path = entry.expect("read license entry").path();
        if path.is_dir() {
            collect_files(&path, files);
        } else if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            files.push(path);
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=APP_VERSION");
    println!("cargo:rerun-if-env-changed=MIMONITOR_UPDATE_PUBLIC_KEY");
    println!("cargo:rerun-if-env-changed=GPUI_UPDATE_PUBLIC_KEY");
    println!("cargo:rerun-if-changed=version_format.rs");
    println!("cargo:rerun-if-changed=assets/app/app.rc");
    println!("cargo:rerun-if-changed=assets/app/icon.ico");

    let raw_version = env::var("APP_VERSION")
        .unwrap_or_else(|_| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string()));
    let version = version_format::normalize(&raw_version).expect("invalid APP_VERSION");
    println!("cargo:rustc-env=APP_VERSION={version}");

    let update_key = env::var("MIMONITOR_UPDATE_PUBLIC_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            env::var("GPUI_UPDATE_PUBLIC_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    if let Some(key) = update_key {
        let key = key.trim();
        assert!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid MIMONITOR_UPDATE_PUBLIC_KEY: expected 64 hex chars"
        );
        println!("cargo:rustc-env=MIMONITOR_UPDATE_PUBLIC_KEY={key}");
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let icon_path = root.join("assets").join("app").join("icon.ico");
        let icon_path_str = icon_path.to_string_lossy().replace('\\', "/");
        let parts: Vec<u32> = version
            .split('.')
            .filter_map(|s| s.parse::<u32>().ok())
            .collect();
        let maj = parts.first().copied().unwrap_or(0);
        let min = parts.get(1).copied().unwrap_or(1);
        let pat = parts.get(2).copied().unwrap_or(0);

        let rc_path = out_dir.join("app_generated.rc");
        let rc_content = format!(
            r#"#include <windows.h>
1 ICON "{icon_path_str}"
1 VERSIONINFO
 FILEVERSION {maj},{min},{pat},0
 PRODUCTVERSION {maj},{min},{pat},0
 FILEOS 0x40004
 FILETYPE 1
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
 BLOCK "040904B0"
 BEGIN
 VALUE "FileDescription", "Mimonitor Toolbox DDC\0"
 VALUE "FileVersion", "{maj}.{min}.{pat}.0\0"
 VALUE "ProductName", "Mimonitor Toolbox DDC\0"
 VALUE "ProductVersion", "{version}\0"
 VALUE "OriginalFilename", "MimonitorToolbox.exe\0"
 END
 END
 BLOCK "VarFileInfo"
 BEGIN
 VALUE "Translation", 0x409,1200
 END
END
"#
        );
        fs::write(&rc_path, rc_content).expect("write generated app.rc");
        embed_resource::compile(&rc_path, embed_resource::NONE)
            .manifest_required()
            .unwrap();
    }

    // Keep every third-party notice inside the distributed executable.
    println!("cargo:rerun-if-changed=licenses");
    println!("cargo:rerun-if-changed=THIRD_PARTY_NOTICES.md");
    let mut files = vec![root.join("THIRD_PARTY_NOTICES.md")];
    collect_files(&root.join("licenses"), &mut files);
    files.sort();
    let mut source = String::from("const LICENSE_FILES: &[(&str, &[u8])] = &[\n");
    for path in files {
        let name = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        source.push_str(&format!(
            "({name:?}, include_bytes!({:?})),\n",
            path.to_string_lossy()
        ));
    }
    source.push_str("];\n");
    fs::write(out_dir.join("licenses.rs"), source).expect("embed third-party licenses");
}
