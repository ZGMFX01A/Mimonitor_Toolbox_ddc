//! 构建脚本与更新模块共用的稳定版本号规范化工具。
//! 发布版本号作为严格受控数据，避免非法片段污染 Windows 资源脚本或下载 URL。
pub fn normalize(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let version = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|p| {
            p.is_empty()
                || !p.bytes().all(|b| b.is_ascii_digit())
                || (p.len() > 1 && p.starts_with('0'))
                || p.parse::<u16>().is_err()
        })
    {
        return Err(
            "版本号必须为稳定的 MAJOR.MINOR.PATCH 格式，且每段需在 0..=65535 范围内".into(),
        );
    }
    Ok(version.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_versions_only() {
        assert_eq!(normalize("v0.2.0").unwrap(), "0.2.0");
        assert_eq!(normalize("1.2.3").unwrap(), "1.2.3");
        for v in [
            "",
            "v",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "65536.0.0",
            "1.2.3-beta",
            "1.2.3+build",
            "1.2.3\"\nBLOCK",
        ] {
            assert!(normalize(v).is_err(), "{v:?}");
        }
    }
}
