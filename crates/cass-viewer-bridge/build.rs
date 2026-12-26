//! Lightweight build metadata emitter for cass-viewer-bridge (no vergen-gix).
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    emit_git_metadata(&manifest_dir);
}

fn find_git_dir(start: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut cur = start;
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return Some((dot_git.clone(), dot_git));
        }
        if dot_git.is_file() {
            let content = fs::read_to_string(&dot_git).ok()?;
            let gitdir_raw = content.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
            let gitdir = if Path::new(gitdir_raw).is_absolute() {
                PathBuf::from(gitdir_raw)
            } else {
                cur.join(gitdir_raw)
            };
            let common_dir = fs::read_to_string(gitdir.join("commondir"))
                .ok()
                .map(|c| {
                    let trimmed = c.trim();
                    if Path::new(trimmed).is_absolute() {
                        PathBuf::from(trimmed)
                    } else {
                        gitdir.join(trimmed)
                    }
                })
                .unwrap_or_else(|| gitdir.clone());
            return Some((gitdir, common_dir));
        }
        cur = cur.parent()?;
    }
}

fn emit_git_metadata(manifest_dir: &Path) {
    if let Some((git_dir, common_dir)) = find_git_dir(manifest_dir) {
        let head = git_dir.join("HEAD");
        if head.is_file() {
            println!("cargo:rerun-if-changed={}", head.display());
            if let Ok(head_text) = fs::read_to_string(&head) {
                if let Some(reference) = head_text.trim().strip_prefix("ref: ") {
                    let local_ref = git_dir.join(reference);
                    let common_ref = common_dir.join(reference);
                    if local_ref.is_file() {
                        println!("cargo:rerun-if-changed={}", local_ref.display());
                    } else if common_ref.is_file() {
                        println!("cargo:rerun-if-changed={}", common_ref.display());
                    } else {
                        let packed = common_dir.join("packed-refs");
                        if packed.is_file() {
                            println!("cargo:rerun-if-changed={}", packed.display());
                        }
                    }
                }
            }
        }
    }

    if let Some(commit) = git_output(manifest_dir, &["rev-parse", "HEAD"]) {
        let short: String = commit.chars().take(12).collect();
        let dirty = git_output(manifest_dir, &["status", "--short", "--untracked-files=no"])
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let suffix = if dirty { "-dirty" } else { "" };
        println!("cargo:rustc-env=CASS_BUILD_COMMIT={short}{suffix}");
        if let Some(date) = git_output(manifest_dir, &["show", "-s", "--format=%cs", "HEAD"]) {
            println!("cargo:rustc-env=CASS_BUILD_COMMIT_DATE={date}");
        }
    }
}

fn git_output(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git").arg("-C").arg(cwd).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}
