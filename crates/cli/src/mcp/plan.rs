//! MCP `plan_snapshot` tool implementation (design 0111, TEAM-1).

use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use serde_json::Value;

use super::ToolCallResult;

fn rel_path_within_cwd(cwd: &Path, canon_cwd: &Path, path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return Some(path.to_path_buf());
    }
    if let Ok(rel) = path
        .strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(canon_cwd))
    {
        return Some(rel.to_path_buf());
    }
    for anc in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let Ok(meta) = std::fs::symlink_metadata(anc) else {
            continue;
        };
        if is_link_or_reparse(&meta) {
            continue;
        }
        if let Ok(canon_anc) = std::fs::canonicalize(anc) {
            if canon_anc == *canon_cwd {
                return path.strip_prefix(anc).ok().map(Path::to_path_buf);
            }
        }
    }
    None
}

/// Resolves an optional user-supplied relative or in-workspace path inside `cwd`, refusing `..`,
/// symlinks, and escapes outside `cwd`.
pub(crate) fn confine_mcp_path(
    cwd: &Path,
    raw: &str,
    field: &str,
    expect_dir: bool,
) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err(format!("Property '{field}' must not contain NUL bytes"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("Property '{field}' cannot be empty"));
    }
    if !expect_dir && (trimmed.ends_with('/') || (cfg!(windows) && trimmed.ends_with('\\'))) {
        return Err(format!(
            "Property '{field}' ('{trimmed}') must name a file, not end with a path separator"
        ));
    }
    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!(
            "Property '{field}' ('{trimmed}') must not contain '..' or leave the working directory"
        ));
    }

    let canon_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory '{}': {e}", cwd.display()))?;
    let rel_path = rel_path_within_cwd(cwd, &canon_cwd, candidate).ok_or_else(|| {
        format!(
            "Property '{field}' ('{trimmed}') is outside the working directory '{}'",
            cwd.display()
        )
    })?;

    let mut cur = cwd.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur.push(part);
                let meta = std::fs::symlink_metadata(&cur)
                    .map_err(|e| format!("Property '{field}' ('{trimmed}'): {e}"))?;
                if is_link_or_reparse(&meta) {
                    return Err(format!(
                        "Property '{field}' ('{trimmed}') is or traverses a symbolic link or reparse point ('{}'), which is refused",
                        cur.display()
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "Property '{field}' ('{trimmed}') is not a relative path inside the working directory"
                ));
            }
        }
    }

    let meta = std::fs::symlink_metadata(&cur)
        .map_err(|e| format!("Property '{field}' ('{trimmed}'): {e}"))?;
    if is_link_or_reparse(&meta) {
        return Err(format!(
            "Property '{field}' ('{trimmed}') is a symbolic link or reparse point, which is refused"
        ));
    }
    let canon_target = std::fs::canonicalize(&cur)
        .map_err(|e| format!("Property '{field}' ('{trimmed}'): {e}"))?;
    if !canon_target.starts_with(&canon_cwd) {
        return Err(format!(
            "Property '{field}' ('{trimmed}') resolves outside the working directory"
        ));
    }
    if expect_dir && !meta.is_dir() {
        return Err(format!(
            "Property '{field}' ('{trimmed}') must be a directory"
        ));
    }
    if !expect_dir && !meta.is_file() {
        return Err(format!("Property '{field}' ('{trimmed}') must be a file"));
    }
    Ok(cur)
}

pub(super) async fn tool_plan_snapshot(args: &Value) -> ToolCallResult {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            return ToolCallResult::error(format!("cannot determine working directory: {e}"));
        }
    };
    let args_owned = args.clone();
    match tokio::task::spawn_blocking(move || tool_plan_snapshot_in_dir(&cwd, &args_owned)).await {
        Ok(res) => res,
        Err(e) => ToolCallResult::error(format!("plan_snapshot task failed: {e}")),
    }
}

pub(crate) fn tool_plan_snapshot_in_dir(cwd: &Path, args: &Value) -> ToolCallResult {
    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };
    let repo_dir_opt = match super::check_opt_str(obj, "repo_dir") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let plan_path_opt = match super::check_opt_str(obj, "plan_path") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let base_override = match super::check_opt_str(obj, "base") {
        Ok(Some(base)) => {
            if base.trim().is_empty()
                || base.starts_with('-')
                || base.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return ToolCallResult::error(format!(
                    "Property 'base' ('{base}') must be a non-empty git ref without leading '-' or whitespace"
                ));
            }
            Some(base)
        }
        Ok(None) => None,
        Err(e) => return ToolCallResult::error(e),
    };
    let repo_dir = match repo_dir_opt {
        Some(raw) => match confine_mcp_path(cwd, raw, "repo_dir", true) {
            Ok(p) => p,
            Err(e) => return ToolCallResult::error(e),
        },
        None => cwd.to_path_buf(),
    };
    let plan_path = match plan_path_opt {
        Some(raw) => match confine_mcp_path(&repo_dir, raw, "plan_path", false) {
            Ok(p) => Some(p),
            Err(e) => return ToolCallResult::error(e),
        },
        None => None,
    };

    match crate::plan::build_snapshot(&repo_dir, plan_path.as_deref(), base_override, Utc::now()) {
        Ok(snapshot) => match serde_json::to_value(&snapshot) {
            Ok(val) => ToolCallResult::ok_json(&val),
            Err(e) => ToolCallResult::error(format!("Failed to serialize plan snapshot: {e}")),
        },
        Err(e) => ToolCallResult::error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{call_tool, validate_tool_arguments, McpState, ToolContent};
    use serde_json::json;

    #[test]
    fn test_plan_snapshot_confines_paths_and_refuses_symlinks() {
        let outer = tempfile::tempdir().unwrap();
        let cwd = outer.path().join("repo");
        std::fs::create_dir_all(cwd.join(".oxideswarm")).unwrap();
        std::fs::write(
            cwd.join(".oxideswarm/plan.toml"),
            "[project]\nbase = \"master\"\n\n[[task]]\nid = \"T-1\"\ntitle = \"One\"\nstatus = \"open\"\n",
        )
        .unwrap();

        let outside = outer.path().join("outside.toml");
        std::fs::write(&outside, "[project]\nbase = \"main\"\n").unwrap();

        // Valid relative plan path inside repo_dir
        let ok = tool_plan_snapshot_in_dir(&cwd, &json!({}));
        assert!(!ok.is_error, "{:?}", ok);
        let ToolContent::Text { text } = &ok.content[0];
        let body: Value = serde_json::from_str(text).unwrap();
        assert!(body["line_count"].as_u64().unwrap() <= crate::plan::MAX_SNAPSHOT_LINES as u64);
        assert!(body["text"].as_str().unwrap().contains("T-1"));

        // Refuses '..' and outside absolute paths
        let err_parent = tool_plan_snapshot_in_dir(&cwd, &json!({"plan_path": "../outside.toml"}));
        assert!(err_parent.is_error);
        let err_abs =
            tool_plan_snapshot_in_dir(&cwd, &json!({"repo_dir": outer.path().to_string_lossy()}));
        assert!(err_abs.is_error);
        assert!(validate_tool_arguments("plan_snapshot", &json!({"repo_dir": "../x"})).is_err());

        #[cfg(unix)]
        {
            let link = cwd.join("link.toml");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let err_link = tool_plan_snapshot_in_dir(&cwd, &json!({"plan_path": "link.toml"}));
            assert!(err_link.is_error);
        }
    }

    #[tokio::test]
    async fn test_call_tool_plan_snapshot_validation_rejects_bad_types() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let res = call_tool(&state, "plan_snapshot", &json!({"base": 42})).await;
        assert!(res.is_error);
        let ToolContent::Text { text } = &res.content[0];
        assert!(text.contains("must be a string"), "{text}");
    }

    #[cfg(windows)]
    #[test]
    fn confine_mcp_path_refuses_ntfs_junction_even_inside_cwd() {
        let outer = tempfile::tempdir().unwrap();
        let cwd = outer.path().join("repo");
        let real_sub = cwd.join("real_sub");
        std::fs::create_dir_all(&real_sub).unwrap();
        std::fs::write(real_sub.join("plan.toml"), "x").unwrap();

        let junc = cwd.join("junc_sub");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&real_sub)
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J failed");

        let err_dir = confine_mcp_path(&cwd, "junc_sub", "repo_dir", true).unwrap_err();
        assert!(
            err_dir.contains("symbolic link") || err_dir.contains("reparse"),
            "unexpected dir junction error: {err_dir}"
        );
        let err_file =
            confine_mcp_path(&cwd, "junc_sub/plan.toml", "plan_path", false).unwrap_err();
        assert!(
            err_file.contains("symbolic link") || err_file.contains("reparse"),
            "unexpected file junction error: {err_file}"
        );
    }

    #[test]
    fn bug153_tool_plan_snapshot_in_dir_validates_types_and_rejects_unsafe_base() {
        let outer = tempfile::tempdir().unwrap();
        let cwd = outer.path().join("repo");
        std::fs::create_dir_all(cwd.join(".oxideswarm")).unwrap();
        std::fs::write(
            cwd.join(".oxideswarm/plan.toml"),
            "[project]\nbase = \"master\"\n\n[[task]]\nid = \"T-1\"\ntitle = \"One\"\nstatus = \"open\"\n",
        )
        .unwrap();

        for non_obj in [json!([]), json!("bad"), json!(42)] {
            let res = tool_plan_snapshot_in_dir(&cwd, &non_obj);
            assert!(res.is_error, "non-object {non_obj} must fail");
            let ToolContent::Text { text } = &res.content[0];
            assert!(text.contains("object"), "unexpected error: {text}");
        }

        for bad_type in [
            json!({"repo_dir": 123}),
            json!({"plan_path": true}),
            json!({"base": 42}),
        ] {
            let res = tool_plan_snapshot_in_dir(&cwd, &bad_type);
            assert!(res.is_error, "wrong-typed {bad_type} must fail");
            let ToolContent::Text { text } = &res.content[0];
            assert!(text.contains("string"), "unexpected error: {text}");
        }

        for bad_base in [
            "",
            "   ",
            "--upload-pack=evil",
            "-x",
            "main branch",
            "main\nfoo",
        ] {
            let res = tool_plan_snapshot_in_dir(&cwd, &json!({"base": bad_base}));
            assert!(res.is_error, "unsafe base {bad_base:?} must fail");
            let ToolContent::Text { text } = &res.content[0];
            assert!(text.contains("base"), "unexpected error: {text}");
        }
    }

    #[test]
    fn bug153_confine_mcp_path_rejects_trailing_sep_on_file_nul_and_external_link_to_cwd() {
        let outer = tempfile::tempdir().unwrap();
        let cwd = outer.path().join("repo");
        std::fs::create_dir_all(cwd.join(".oxideswarm")).unwrap();
        std::fs::write(cwd.join(".oxideswarm/plan.toml"), "[project]\n").unwrap();

        assert!(
            confine_mcp_path(&cwd, ".oxideswarm/plan.toml/", "plan_path", false).is_err(),
            "trailing '/' must be refused when expect_dir is false"
        );
        #[cfg(windows)]
        assert!(
            confine_mcp_path(&cwd, ".oxideswarm\\plan.toml\\", "plan_path", false).is_err(),
            "trailing '\\\\' must be refused when expect_dir is false"
        );
        assert!(
            confine_mcp_path(&cwd, ".oxideswarm/plan.toml\0", "plan_path", false).is_err(),
            "NUL byte must be refused"
        );

        // External link/junction pointing to cwd must not bypass link checks via ancestors().
        let ext_link = outer.path().join("ext_link_to_cwd");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&cwd, &ext_link).expect("create symlink");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&ext_link)
                .arg(&cwd)
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "mklink /J failed");
        }
        let via_ext = ext_link.join(".oxideswarm").join("plan.toml");
        assert!(
            confine_mcp_path(&cwd, &via_ext.to_string_lossy(), "plan_path", false).is_err(),
            "path traversing external symlink/junction to cwd must be refused"
        );

        // Sanity: valid file and valid dir (with trailing slash) still succeed.
        assert!(confine_mcp_path(&cwd, ".oxideswarm/plan.toml", "plan_path", false).is_ok());
        assert!(confine_mcp_path(&cwd, ".oxideswarm/", "repo_dir", true).is_ok());
    }
}
