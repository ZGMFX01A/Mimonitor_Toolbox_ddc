//! 维护者与 CI 专用发布清单签名工具。
//! 私钥仅从环境变量 MIMONITOR_UPDATE_SIGNING_KEY（或回退 GPUI_UPDATE_SIGNING_KEY）读取，
//! 绝不通过命令行参数、仓库文件或构建产物传递。
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path};

#[path = "../version_format.rs"]
mod version_format;

const MAX_EXE_SIZE: u64 = 128 * 1024 * 1024;

fn key() -> Result<SigningKey, String> {
    let value = std::env::var("MIMONITOR_UPDATE_SIGNING_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("GPUI_UPDATE_SIGNING_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .ok_or("缺少 MIMONITOR_UPDATE_SIGNING_KEY 环境变量")?;
    let bytes: [u8; 32] = hex::decode(value.trim())
        .map_err(|_| "签名私钥必须为 64 位十六进制字符")?
        .try_into()
        .map_err(|_| "签名私钥必须为 32 字节 Ed25519 种子")?;
    Ok(SigningKey::from_bytes(&bytes))
}

fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let signing = key()?;
    match args.as_slice() {
        [mode] if mode == "public-key" => {
            println!("{}", hex::encode(signing.verifying_key().as_bytes()));
        }
        [mode, version, exe, output] if mode == "sign" => {
            let version = version_format::normalize(version)?;
            let mut file = fs::File::open(exe).map_err(|e| e.to_string())?;
            let size = file.metadata().map_err(|e| e.to_string())?.len();
            if size == 0 || size > MAX_EXE_SIZE {
                return Err("发布可执行文件体积超出允许范围".into());
            }
            let mut hash = Sha256::new();
            let mut buf = [0u8; 65536];
            loop {
                let n = file.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
            }
            let manifest = serde_json::to_string(&serde_json::json!({
                "version": version,
                "size": size,
                "sha256": hex::encode(hash.finalize()),
                "target": "x86_64-pc-windows-msvc",
                "notes": "详情请查看该版本的发布说明。",
                "notes_en": "See the release notes for details."
            }))
            .map_err(|e| e.to_string())?;
            let signature = hex::encode(signing.sign(manifest.as_bytes()).to_bytes());
            let envelope = serde_json::json!({
                "manifest": manifest,
                "signature": signature
            });

            use std::io::Write;
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(Path::new(output))
                .map_err(|e| e.to_string())?;
            out.write_all(
                serde_json::to_string_pretty(&envelope)
                    .map_err(|e| e.to_string())?
                    .as_bytes(),
            )
            .map_err(|e| e.to_string())?;
            out.sync_all().map_err(|e| e.to_string())?;
        }
        _ => {
            return Err("Usage: release_manifest public-key | sign VERSION EXE OUTPUT".into());
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
