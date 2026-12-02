//! Portable tool packs delivered as content-addressed cached blobs (`TOOL-2`, design 0110 D7).
//!
//! Each tool pack is named on a task with its normalized name, optional version, archive format,
//! byte size, and BLAKE3 [`BlobId`]. The worker verifies the archive's BLAKE3 hash from its blob
//! cache, extracts it read-only into `<sandbox base>/cache/tools/<blake3>/`, evicts it alongside
//! the blob cache, and prepends its executable directories to the task's `PATH`.
//!
//! Transport seam: packs currently travel as validated `opt:tool-pack=...` task tags (protocol 10
//! wire-compatible) behind [`task_has_tool_packs`], [`extract_task_tool_packs`], and
//! [`attach_task_tool_packs`], so changing transport requires updating only this module.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use crate::blob::BlobId;
use crate::placement::{validate_tool_name, EXT_TAG_PREFIX};
use crate::task::Task;

/// Worker capability tag advertising support for cached tool packs (`TOOL-2`).
pub const OPT_TOOL_PACKS_TAG: &str = "opt:tool-packs";

/// Prefix of per-pack task option tags (`opt:tool-pack=<name>[@<ver>]=<fmt>:<bytes>:<blake3>`).
pub const OPT_TOOL_PACK_PREFIX: &str = "opt:tool-pack=";

/// Maximum number of tool packs attached to a single task.
pub const MAX_TOOL_PACKS_PER_TASK: usize = 16;

/// Maximum byte length of a tool pack's optional version string.
pub const MAX_TOOL_PACK_VERSION_LEN: usize = 64;

/// Supported archive container formats for portable tool packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolPackFormat {
    Zip,
    Tar,
    TarGz,
}

impl ToolPackFormat {
    /// Canonical lowercase identifier used in serialized tool-pack metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            ToolPackFormat::Zip => "zip",
            ToolPackFormat::Tar => "tar",
            ToolPackFormat::TarGz => "tar.gz",
        }
    }

    /// Detects archive format from filename extension and leading magic bytes.
    pub fn from_path_or_magic(path: &Path, magic: &[u8]) -> Result<Self, String> {
        let lower_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        let is_zip_magic = magic.starts_with(b"PK\x03\x04") || magic.starts_with(b"PK\x05\x06");
        let is_gzip_magic = magic.starts_with(&[0x1f, 0x8b]);
        let is_ustar_magic = magic.len() >= 262 && &magic[257..262] == b"ustar";

        if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
            if magic.len() >= 2 && !is_gzip_magic {
                return Err(format!(
                    "'{}' ends with .tar.gz/.tgz but does not start with gzip magic bytes",
                    path.display()
                ));
            }
            return Ok(ToolPackFormat::TarGz);
        }
        if lower_name.ends_with(".tar") {
            if is_zip_magic || is_gzip_magic {
                return Err(format!(
                    "'{}' ends with .tar but looks compressed (use .tar.gz or .zip)",
                    path.display()
                ));
            }
            return Ok(ToolPackFormat::Tar);
        }
        if lower_name.ends_with(".zip") {
            if magic.len() >= 4 && !is_zip_magic {
                return Err(format!(
                    "'{}' ends with .zip but does not start with ZIP magic bytes",
                    path.display()
                ));
            }
            return Ok(ToolPackFormat::Zip);
        }

        if is_zip_magic {
            Ok(ToolPackFormat::Zip)
        } else if is_gzip_magic {
            Ok(ToolPackFormat::TarGz)
        } else if is_ustar_magic {
            Ok(ToolPackFormat::Tar)
        } else {
            Err(format!(
                "unsupported tool pack archive format for '{}' (expected .zip, .tar, or .tar.gz/.tgz)",
                path.display()
            ))
        }
    }
}

impl fmt::Display for ToolPackFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ToolPackFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "zip" => Ok(ToolPackFormat::Zip),
            "tar" => Ok(ToolPackFormat::Tar),
            "tar.gz" | "tgz" => Ok(ToolPackFormat::TarGz),
            other => Err(format!(
                "unknown tool pack format '{other}' (expected zip, tar, or tar.gz)"
            )),
        }
    }
}

/// Validates and normalizes a tool pack name (same rules as `--require-tool`, plus no `'@'`).
pub fn validate_tool_pack_name(name: &str) -> Result<String, String> {
    if name.contains('@') {
        return Err(format!("tool pack name `{name}` cannot contain `@`"));
    }
    validate_tool_name(name)
}

/// Validates an optional tool pack version string (`1..=64` ASCII `[A-Za-z0-9._+-]`).
pub fn validate_tool_pack_version(version: &str) -> Result<String, String> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return Err("tool pack version cannot be empty".to_string());
    }
    if trimmed.len() > MAX_TOOL_PACK_VERSION_LEN {
        return Err(format!(
            "tool pack version `{trimmed}` is {} bytes long; the limit is {MAX_TOOL_PACK_VERSION_LEN}",
            trimmed.len()
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return Err(format!(
            "tool pack version `{trimmed}` may contain only ASCII letters, digits, `.`, `_`, `+`, or `-`"
        ));
    }
    Ok(trimmed.to_string())
}

/// Content-addressed reference to a portable tool pack required by a task.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolPackRef {
    pub name: String,
    pub version: Option<String>,
    pub blob_id: BlobId,
    pub size_bytes: u64,
    pub format: ToolPackFormat,
}

impl ToolPackRef {
    /// Serializes this reference as a validated `opt:tool-pack=...` task tag.
    pub fn to_tag(&self) -> String {
        let ver_part = self
            .version
            .as_deref()
            .map(|v| format!("@{v}"))
            .unwrap_or_default();
        format!(
            "{OPT_TOOL_PACK_PREFIX}{}{ver_part}={}:{}:{}",
            self.name,
            self.format.as_str(),
            self.size_bytes,
            self.blob_id.to_hex()
        )
    }

    /// Parses and validates an `opt:tool-pack=<name>[@<ver>]=<fmt>:<size>:<blake3>` tag.
    pub fn parse_tag(tag: &str) -> Result<Self, String> {
        let rest = tag
            .strip_prefix(OPT_TOOL_PACK_PREFIX)
            .ok_or_else(|| format!("tag '{tag}' does not start with '{OPT_TOOL_PACK_PREFIX}'"))?;
        let (name_ver, meta) = rest.split_once('=').ok_or_else(|| {
            format!("tool pack tag '{tag}' must have form {OPT_TOOL_PACK_PREFIX}<name>[@<version>]=<format>:<size>:<blake3>")
        })?;
        let (raw_name, version) = match name_ver.split_once('@') {
            Some((n, v)) => (n, Some(validate_tool_pack_version(v)?)),
            None => (name_ver, None),
        };
        let name = validate_tool_pack_name(raw_name)?;
        let mut parts = meta.split(':');
        let fmt_str = parts
            .next()
            .ok_or_else(|| format!("tool pack tag '{tag}' is missing archive format"))?;
        let size_str = parts
            .next()
            .ok_or_else(|| format!("tool pack tag '{tag}' is missing byte size"))?;
        let hex_str = parts
            .next()
            .ok_or_else(|| format!("tool pack tag '{tag}' is missing BLAKE3 digest"))?;
        if parts.next().is_some() {
            return Err(format!("tool pack tag '{tag}' has extra ':' fields"));
        }
        let format = fmt_str.parse::<ToolPackFormat>()?;
        let size_bytes = size_str
            .parse::<u64>()
            .map_err(|e| format!("tool pack tag '{tag}' has invalid size '{size_str}': {e}"))?;
        if size_bytes == 0 {
            return Err(format!("tool pack '{name}' archive size must be positive"));
        }
        let blob_id = BlobId::from_hex(hex_str)?;
        Ok(Self {
            name,
            version,
            blob_id,
            size_bytes,
            format,
        })
    }
}

/// Validates a list of tool packs for a single task (count limit, fields, unique names).
pub fn validate_tool_packs(packs: &[ToolPackRef]) -> Result<(), String> {
    if packs.len() > MAX_TOOL_PACKS_PER_TASK {
        return Err(format!(
            "task specifies {} tool pack(s); the limit is {MAX_TOOL_PACKS_PER_TASK}",
            packs.len()
        ));
    }
    let mut seen_names = HashSet::with_capacity(packs.len());
    for pack in packs {
        let name = validate_tool_pack_name(&pack.name)?;
        if let Some(ref ver) = pack.version {
            validate_tool_pack_version(ver)?;
        }
        if pack.size_bytes == 0 {
            return Err(format!("tool pack '{name}' archive size must be positive"));
        }
        if !seen_names.insert(name.clone()) {
            return Err(format!(
                "tool pack '{name}' is specified more than once on the same task"
            ));
        }
    }
    Ok(())
}

/// True when `task` references any portable tool packs.
pub fn task_has_tool_packs(task: &Task) -> bool {
    task.tags
        .iter()
        .any(|t| t.starts_with(OPT_TOOL_PACK_PREFIX))
}

/// Extracts and validates every tool pack named on `task`.
pub fn extract_task_tool_packs(task: &Task) -> Result<Vec<ToolPackRef>, String> {
    let mut packs = Vec::new();
    for tag in &task.tags {
        if tag.starts_with(OPT_TOOL_PACK_PREFIX) {
            packs.push(ToolPackRef::parse_tag(tag)?);
        }
    }
    validate_tool_packs(&packs)?;
    Ok(packs)
}

/// Attaches validated tool packs onto `task` (replacing any prior tool-pack references).
pub fn attach_task_tool_packs(task: &mut Task, packs: &[ToolPackRef]) -> Result<(), String> {
    validate_tool_packs(packs)?;
    task.tags.retain(|t| !t.starts_with(OPT_TOOL_PACK_PREFIX));
    for pack in packs {
        task.tags.push(pack.to_tag());
    }
    Ok(())
}

/// Logical host-tool names satisfied when these packs are extracted onto a task's `PATH`.
pub fn tool_pack_provided_tools(packs: &[ToolPackRef]) -> Vec<String> {
    let mut provided = Vec::with_capacity(packs.len().saturating_mul(2));
    for pack in packs {
        let norm = pack.name.to_ascii_lowercase();
        if !provided.contains(&norm) {
            provided.push(norm.clone());
        }
        if norm == "rust" {
            for implied in ["cargo", "rustc"] {
                let s = implied.to_string();
                if !provided.contains(&s) {
                    provided.push(s);
                }
            }
        }
    }
    provided
}

/// Helper keeping unused imports quiet if `EXT_TAG_PREFIX` is reserved for future extension transport.
pub fn reserved_worker_capability_tag_prefixes() -> [&'static str; 1] {
    let _ = EXT_TAG_PREFIX;
    [OPT_TOOL_PACKS_TAG]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskSpec;

    fn sample_pack(name: &str, version: Option<&str>, format: ToolPackFormat) -> ToolPackRef {
        ToolPackRef {
            name: name.to_string(),
            version: version.map(str::to_string),
            blob_id: BlobId::of(name.as_bytes()),
            size_bytes: 4096,
            format,
        }
    }

    #[test]
    fn tool_pack_tag_round_trip_with_and_without_version() {
        for pack in [
            sample_pack("python", Some("3.12.8"), ToolPackFormat::Zip),
            sample_pack("rust", None, ToolPackFormat::TarGz),
            sample_pack("mingw", Some("2.11+w64"), ToolPackFormat::Tar),
        ] {
            let tag = pack.to_tag();
            let parsed = ToolPackRef::parse_tag(&tag).expect("round-trip tag");
            assert_eq!(parsed, pack);
        }
    }

    #[test]
    fn tool_pack_rejects_malformed_inputs_duplicates_and_overflow() {
        assert!(ToolPackRef::parse_tag("opt:tool-pack=bad@=zip:10:00").is_err());
        assert!(ToolPackRef::parse_tag("opt:tool-pack=py/thon=zip:10:00").is_err());
        assert!(ToolPackRef::parse_tag(&format!(
            "opt:tool-pack=py=zip:0:{}",
            BlobId::of(b"py").to_hex()
        ))
        .is_err());
        assert!(ToolPackRef::parse_tag(&format!(
            "opt:tool-pack=py=rar:12:{}",
            BlobId::of(b"py").to_hex()
        ))
        .is_err());
        assert!(ToolPackRef::parse_tag("opt:tool-pack=py=zip:12:nothex").is_err());

        let dup = vec![
            sample_pack("python", Some("3.11"), ToolPackFormat::Zip),
            sample_pack("python", Some("3.12"), ToolPackFormat::TarGz),
        ];
        assert!(validate_tool_packs(&dup).is_err());

        let too_many: Vec<_> = (0..=MAX_TOOL_PACKS_PER_TASK)
            .map(|i| sample_pack(&format!("tool{i}"), None, ToolPackFormat::Tar))
            .collect();
        assert!(validate_tool_packs(&too_many).is_err());
    }

    #[test]
    fn task_adapter_attaches_validates_and_maps_rust_pack_tools() {
        let mut task = Task::new(
            TaskSpec::command("cargo", vec!["--version".into()]),
            Default::default(),
        );
        let packs = vec![
            sample_pack("rust", Some("1.96.0"), ToolPackFormat::TarGz),
            sample_pack("python", Some("3.15"), ToolPackFormat::Zip),
        ];
        attach_task_tool_packs(&mut task, &packs).unwrap();
        assert!(task_has_tool_packs(&task));
        assert!(task.uses_blobs());
        let parsed = extract_task_tool_packs(&task).unwrap();
        assert_eq!(parsed, packs);
        assert_eq!(
            tool_pack_provided_tools(&parsed),
            vec![
                "rust".to_string(),
                "cargo".to_string(),
                "rustc".to_string(),
                "python".to_string(),
            ]
        );
    }

    #[test]
    fn archive_format_detection_handles_extensions_and_magic_bytes() {
        assert_eq!(
            ToolPackFormat::from_path_or_magic(Path::new("py.zip"), b"PK\x03\x04rest").unwrap(),
            ToolPackFormat::Zip
        );
        assert_eq!(
            ToolPackFormat::from_path_or_magic(Path::new("rust.tgz"), &[0x1f, 0x8b, 0x08]).unwrap(),
            ToolPackFormat::TarGz
        );
        assert_eq!(
            ToolPackFormat::from_path_or_magic(Path::new("bin.tar"), &[0u8; 32]).unwrap(),
            ToolPackFormat::Tar
        );
        assert!(
            ToolPackFormat::from_path_or_magic(Path::new("fake.zip"), &[0x1f, 0x8b, 0, 0]).is_err()
        );
        assert!(
            ToolPackFormat::from_path_or_magic(Path::new("fake.tar"), b"PK\x03\x04rest").is_err()
        );
        assert!(ToolPackFormat::from_path_or_magic(Path::new("unknown"), b"hello").is_err());
    }
}
