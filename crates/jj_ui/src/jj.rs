use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use util::command::new_command;

/// ASCII unit/record separators, used to delimit fields and records in `jj log`
/// template output so parsing doesn't depend on human-facing formatting.
const FIELD_SEP: char = '\x1f';
const RECORD_SEP: char = '\x1e';

#[derive(Debug, Clone)]
pub struct JjChange {
    pub change_id: String,
    pub commit_id: String,
    pub description: String,
    pub is_working_copy: bool,
    pub bookmarks: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JjFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}

#[derive(Debug, Clone)]
pub struct JjFileChange {
    pub status: JjFileStatus,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct JjWorkspace {
    pub name: String,
    pub change_id: String,
}

#[derive(Debug, Clone)]
pub struct JjRepoSnapshot {
    pub root: PathBuf,
    pub working_copy: Vec<JjFileChange>,
    pub log: Vec<JjChange>,
    pub workspaces: Vec<JjWorkspace>,
}

impl JjRepoSnapshot {
    /// The change ID of the working-copy commit (`@`), used to identify which
    /// workspace in `workspaces` is the active one.
    pub fn working_copy_change_id(&self) -> Option<&str> {
        self.log
            .iter()
            .find(|change| change.is_working_copy)
            .map(|change| change.change_id.as_str())
    }
}

/// True if two change IDs refer to the same change. jj reports IDs as shortest
/// unique prefixes, which can differ in length between commands, so we compare
/// by prefix in either direction.
pub fn change_ids_match(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

async fn run_jj(working_dir: &Path, args: &[&str]) -> Result<String> {
    let mut command = new_command("jj");
    command.current_dir(working_dir);
    command.arg("--no-pager");
    command.args(args);
    let output = command
        .output()
        .await
        .with_context(|| format!("spawning jj {args:?}"))?;
    anyhow::ensure!(
        output.status.success(),
        "jj {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

/// Returns the workspace root if `dir` is inside a jj repo/workspace, otherwise `None`.
///
/// Uses `--ignore-working-copy` so detection never snapshots or mutates the repo.
pub async fn workspace_root(dir: &Path) -> Option<PathBuf> {
    let out = run_jj(dir, &["workspace", "root", "--ignore-working-copy"])
        .await
        .ok()?;
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// The working-copy changes: the diff of `@` against its parent.
pub async fn working_copy_changes(root: &Path) -> Result<Vec<JjFileChange>> {
    let out = run_jj(root, &["diff", "--summary"]).await?;
    Ok(parse_diff_summary(&out))
}

fn parse_diff_summary(out: &str) -> Vec<JjFileChange> {
    out.lines()
        .filter_map(|line| {
            let (marker, rest) = line.split_once(' ')?;
            let status = match marker {
                "A" => JjFileStatus::Added,
                "M" => JjFileStatus::Modified,
                "D" => JjFileStatus::Deleted,
                "R" => JjFileStatus::Renamed,
                "C" => JjFileStatus::Copied,
                _ => return None,
            };
            Some(JjFileChange {
                status,
                path: rest.trim().to_string(),
            })
        })
        .collect()
}

pub async fn log(root: &Path, limit: usize) -> Result<Vec<JjChange>> {
    let template = format!(
        "change_id.shortest(8) ++ \"{FIELD_SEP}\" \
         ++ commit_id.shortest(8) ++ \"{FIELD_SEP}\" \
         ++ if(current_working_copy, \"1\", \"0\") ++ \"{FIELD_SEP}\" \
         ++ bookmarks.join(\",\") ++ \"{FIELD_SEP}\" \
         ++ description.first_line() ++ \"{RECORD_SEP}\""
    );
    let revset = format!("ancestors(@, {limit})");
    let out = run_jj(
        root,
        &[
            "log",
            "--no-graph",
            "--ignore-working-copy",
            "-r",
            &revset,
            "-T",
            &template,
        ],
    )
    .await?;
    Ok(parse_log(&out))
}

fn parse_log(out: &str) -> Vec<JjChange> {
    out.split(RECORD_SEP)
        .filter_map(|record| {
            let record = record.trim_matches(|c| c == '\n' || c == '\r');
            if record.is_empty() {
                return None;
            }
            let mut fields = record.split(FIELD_SEP);
            Some(JjChange {
                change_id: fields.next()?.to_string(),
                commit_id: fields.next()?.to_string(),
                is_working_copy: fields.next()? == "1",
                bookmarks: fields.next().unwrap_or("").to_string(),
                description: fields.next().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// Contents of `path` at revision `rev`, or `None` if the file does not exist
/// there (e.g. it was added or deleted).
pub async fn file_content(root: &Path, rev: &str, path: &str) -> Option<String> {
    run_jj(root, &["file", "show", "-r", rev, path]).await.ok()
}

/// The paths changed by a specific change (`-r <change_id>`).
pub async fn change_files(root: &Path, change_id: &str) -> Result<Vec<String>> {
    let out = run_jj(root, &["diff", "-r", change_id, "--summary"]).await?;
    Ok(parse_diff_summary(&out)
        .into_iter()
        .map(|change| change.path)
        .collect())
}

pub async fn workspaces(root: &Path) -> Result<Vec<JjWorkspace>> {
    let out = run_jj(root, &["workspace", "list", "--ignore-working-copy"]).await?;
    Ok(parse_workspaces(&out))
}

fn parse_workspaces(out: &str) -> Vec<JjWorkspace> {
    // Each line looks like: "name: <change_id> <commit_id> (description)"
    out.lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(": ")?;
            let change_id = rest.split_whitespace().next().unwrap_or("").to_string();
            Some(JjWorkspace {
                name: name.trim().to_string(),
                change_id,
            })
        })
        .collect()
}

/// Resolve the distinct jj workspace roots reachable from `candidate_roots`,
/// preserving order and de-duplicating.
pub async fn discover_roots(candidate_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for dir in candidate_roots {
        if let Some(root) = workspace_root(dir).await
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    roots
}

/// Load a snapshot for a specific, already-resolved workspace root.
pub async fn load_snapshot_for(root: PathBuf) -> JjRepoSnapshot {
    let working_copy = working_copy_changes(&root).await.unwrap_or_default();
    let log = log(&root, 30).await.unwrap_or_default();
    let workspaces = workspaces(&root).await.unwrap_or_default();
    JjRepoSnapshot {
        root,
        working_copy,
        log,
        workspaces,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_diff_summary() {
        let out = "M crates/foo.rs\nA crates/bar.rs\nD old.txt\n";
        let changes = parse_diff_summary(out);
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].status, JjFileStatus::Modified);
        assert_eq!(changes[0].path, "crates/foo.rs");
        assert_eq!(changes[1].status, JjFileStatus::Added);
        assert_eq!(changes[2].status, JjFileStatus::Deleted);
    }

    #[test]
    fn parses_log_records() {
        let out = format!(
            "abcd1234{FIELD_SEP}ef567890{FIELD_SEP}1{FIELD_SEP}main{FIELD_SEP}Do the thing{RECORD_SEP}\
             wxyz9999{FIELD_SEP}aa112233{FIELD_SEP}0{FIELD_SEP}{FIELD_SEP}Earlier change{RECORD_SEP}"
        );
        let log = parse_log(&out);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].change_id, "abcd1234");
        assert!(log[0].is_working_copy);
        assert_eq!(log[0].bookmarks, "main");
        assert_eq!(log[0].description, "Do the thing");
        assert!(!log[1].is_working_copy);
        assert_eq!(log[1].bookmarks, "");
    }

    #[test]
    fn matches_change_ids_by_prefix() {
        assert!(change_ids_match("rwkmxsvp", "rwkmxsvpsurz"));
        assert!(change_ids_match("rwkmxsvpsurz", "rwkmxsvp"));
        assert!(change_ids_match("abcd1234", "abcd1234"));
        assert!(!change_ids_match("rwkmxsvp", "xmpmyvtu"));
        assert!(!change_ids_match("", "abcd"));
        assert!(!change_ids_match("abcd", ""));
    }

    #[test]
    fn parses_workspaces() {
        let out = "default: xmpmyvtu ec6fe372 (empty) (no description set)\n\
                   feature: rwkmxsvp a0b1049d (empty) (no description set)\n";
        let workspaces = parse_workspaces(out);
        assert_eq!(workspaces.len(), 2);
        assert_eq!(workspaces[0].name, "default");
        assert_eq!(workspaces[0].change_id, "xmpmyvtu");
        assert_eq!(workspaces[1].name, "feature");
    }
}
