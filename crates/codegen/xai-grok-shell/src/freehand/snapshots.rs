//! Per-turn workspace snapshots using external `git` CLI, directly compatible with
//! upstream `microsoft/FreeHand` (`src/freehand/snapshots.py`).
//!
//! Layout:
//! - Shared private git store: `$FREEHAND_HOME/snapshots/<folder>-<sha16>/`
//!   (containing `workdir`, `freehand.lock`, `objects/info/alternates` when inside a git repo)
//! - Legacy per-session store `<session>/snapshots.git` is automatically recognized if present.
//! - Per-session index `<session>/snapshots.json`: bare JSON array matching upstream FreeHand:
//!   `[{ "commit": "<before-sha>", "end": "<after-sha>", "label": "...", "time": 1766039789.1, "owner": "<session_id>" }]`
//!
//! Zero Rust `git2`/`gix` dependency; degrades gracefully if `git` is absent or `cwd` is `/` / `$HOME`.

use crate::freehand::{ensure_private_dir, freehand_home, freehand_snapshots_root};
use crate::freehand::store::{atomic_write_json, sha256_hex};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Files larger than 1 MiB are excluded from per-turn snapshots.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

const ALWAYS_EXCLUDED: &[&str] = &[
    ".git/",
    "node_modules/",
    ".venv/",
    "venv/",
    "target/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".DS_Store",
];

/// Exact upstream FreeHand `snapshots.json` entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub time: f64,
    #[serde(default)]
    pub owner: String,
    /// Preserve any extra upstream fields losslessly.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct RewindSummary {
    pub target_commit: String,
    pub target_user_index: usize,
    pub restored_files: usize,
    pub removed_files: usize,
    pub reverted_paths: Vec<String>,
}

pub struct WorkspaceSnapshots {
    git_dir: PathBuf,
    index_path: PathBuf,
    owner_id: String,
    workdir: PathBuf,
    disabled_reason: Option<String>,
}

impl WorkspaceSnapshots {
    pub fn new(session_dir: &Path, workdir: &Path) -> Self {
        Self::with_store_root(session_dir, workdir, &freehand_snapshots_root())
    }

    /// Construct a permanently disabled snapshot tracker (used by ephemeral subagents so they
    /// never take redundant git snapshots or contend on the parent session's snapshot lock).
    pub fn disabled(session_dir: &Path, workdir: &Path, reason: impl Into<String>) -> Self {
        let canon = dunce::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        Self {
            git_dir: session_dir.join("snapshots.git"),
            index_path: session_dir.join("snapshots.json"),
            owner_id: session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string(),
            workdir: canon,
            disabled_reason: Some(reason.into()),
        }
    }

    pub fn with_store_root(session_dir: &Path, workdir: &Path, store_root: &Path) -> Self {
        let canon = dunce::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        let own = session_dir.join("snapshots.git");
        let git_dir = if own.join("HEAD").exists() {
            own
        } else {
            store_dir_for(&canon, store_root)
        };
        let owner_id = session_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        let mut disabled_reason = None;
        if canon == Path::new("/")
            || std::env::var_os("HOME")
                .map(PathBuf::from)
                .is_some_and(|h| dunce::canonicalize(&h).unwrap_or(h) == canon)
        {
            disabled_reason = Some(format!(
                "undo is off when working directly in {}",
                canon.display()
            ));
        } else if !git_available() {
            disabled_reason = Some("external `git` CLI not found on PATH".to_string());
        }

        Self {
            git_dir,
            index_path: session_dir.join("snapshots.json"),
            owner_id,
            workdir: canon,
            disabled_reason,
        }
    }

    pub fn disabled_reason(&self) -> Option<&str> {
        self.disabled_reason.as_deref()
    }

    /// Read `<session>/snapshots.json` (upstream bare JSON array; also tolerates legacy wrapper).
    pub fn list_checkpoints(&self) -> Vec<SnapshotEntry> {
        let Ok(raw) = fs::read_to_string(&self.index_path) else {
            return Vec::new();
        };
        if let Ok(arr) = serde_json::from_str::<Vec<SnapshotEntry>>(&raw) {
            return arr;
        }
        if let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(arr) = val.get("checkpoints")
            && let Ok(parsed) = serde_json::from_value::<Vec<SnapshotEntry>>(arr.clone())
        {
            return parsed;
        }
        Vec::new()
    }

    fn save_checkpoints(&self, checkpoints: &[SnapshotEntry]) -> Result<()> {
        atomic_write_json(&self.index_path, checkpoints)?;
        Ok(())
    }

    fn run_git(&self, args: &[&str]) -> Result<std::process::Output> {
        let out = Command::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotePath=false",
                "-c",
                "user.name=freehand",
                "-c",
                "user.email=freehand@localhost",
                "-c",
                "commit.gpgsign=false",
            ])
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.workdir)
            .args(args)
            .current_dir(&self.workdir)
            .output()
            .with_context(|| format!("failed spawning `git {}`", args.join(" ")))?;
        Ok(out)
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        fs::create_dir_all(&self.git_dir)?;
        let lock_path = self.git_dir.join("freehand.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock_exclusive()?;
        let res = f();
        let _ = file.unlock();
        res
    }

    fn ensure_initialized(&self) -> Result<()> {
        if !self.git_dir.join("HEAD").exists() {
            if self.git_dir.starts_with(freehand_home()) {
                ensure_private_dir(&freehand_home());
            }
            fs::create_dir_all(&self.git_dir)?;
            let out = Command::new("git")
                .args(["init", "--bare", "--quiet"])
                .arg(&self.git_dir)
                .output()
                .context("failed initializing snapshot git store")?;
            if !out.status.success() {
                bail!(
                    "git init failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let _ = fs::write(
                self.git_dir.join("workdir"),
                format!("{}\n", self.workdir.to_string_lossy()),
            );
            // Borrow project's git object store when inside a git repo so committed blobs aren't duplicated.
            let project_objects = self.workdir.join(".git").join("objects");
            if project_objects.is_dir() {
                let alt_dir = self.git_dir.join("objects").join("info");
                let _ = fs::create_dir_all(&alt_dir);
                let _ = fs::write(
                    alt_dir.join("alternates"),
                    format!("{}\n", project_objects.to_string_lossy()),
                );
            }
        }
        self.write_exclude_file()?;
        Ok(())
    }

    fn write_exclude_file(&self) -> Result<()> {
        let info_dir = self.git_dir.join("info");
        fs::create_dir_all(&info_dir)?;
        let mut lines: Vec<String> = ALWAYS_EXCLUDED.iter().map(|s| (*s).to_string()).collect();

        // Also skip oversized files (> 1 MiB) so media/data blobs never bloat snapshots.
        let mut stack = vec![self.workdir.clone()];
        let mut scanned = 0usize;
        while let Some(dir) = stack.pop() {
            if scanned >= 20_000 {
                break;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                scanned += 1;
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if matches!(
                    name_str.as_ref(),
                    ".git" | "node_modules" | "target" | ".venv" | "venv" | "__pycache__"
                ) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    // Exclude nested git repositories (especially freshly `git init`'d repos with
                    // no commits yet, which make `git add -A` abort with "does not have a commit
                    // checked out", as well as populated sub-repos that would turn into gitlinks).
                    if path.join(".git").exists() {
                        if let Ok(rel) = path.strip_prefix(&self.workdir) {
                            lines.push(format!("/{}/", rel.to_string_lossy().replace('\\', "/")));
                        }
                        continue;
                    }
                    stack.push(path);
                } else if meta.is_file()
                    && meta.len() > MAX_FILE_BYTES
                    && let Ok(rel) = path.strip_prefix(&self.workdir)
                {
                    lines.push(format!("/{}", rel.to_string_lossy().replace('\\', "/")));
                }
            }
        }

        fs::write(info_dir.join("exclude"), format!("{}\n", lines.join("\n")))?;
        Ok(())
    }

    fn commit_workdir_locked(&self, message: &str) -> Result<String> {
        self.ensure_initialized()?;
        let add = self.run_git(&["add", "-A", "--", "."])?;
        if !add.status.success() {
            bail!(
                "snapshot `git add` failed: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            );
        }

        let tree_out = self.run_git(&["write-tree"])?;
        if !tree_out.status.success() {
            bail!(
                "snapshot `git write-tree` failed: {}",
                String::from_utf8_lossy(&tree_out.stderr).trim()
            );
        }
        let tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

        let existing_head = self
            .run_git(&["rev-parse", "--verify", "HEAD"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

        let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
        if let Some(ref parent) = existing_head {
            args.push("-p");
            args.push(parent.as_str());
        }
        let commit_out = self.run_git(&args)?;
        if !commit_out.status.success() {
            bail!(
                "snapshot `git commit-tree` failed: {}",
                String::from_utf8_lossy(&commit_out.stderr).trim()
            );
        }
        let new_sha = String::from_utf8_lossy(&commit_out.stdout)
            .trim()
            .to_string();
        let _ = self.run_git(&["update-ref", "HEAD", &new_sha]);
        Ok(new_sha)
    }

    /// Record a pre-turn workspace snapshot commit and append an upstream-compatible entry
    /// to `<session>/snapshots.json`.
    pub fn checkpoint(&self, label: &str) -> Result<Option<SnapshotEntry>> {
        if self.disabled_reason.is_some() {
            return Ok(None);
        }
        let clipped: String = label.chars().take(200).collect();
        self.with_lock(|| {
            let commit = self.commit_workdir_locked(&format!("before: {clipped}"))?;
            let entry = SnapshotEntry {
                commit,
                end: None,
                label: clipped,
                time: Utc::now().timestamp_millis() as f64 / 1000.0,
                owner: self.owner_id.clone(),
                extra: BTreeMap::new(),
            };
            let mut list = self.list_checkpoints();
            list.push(entry.clone());
            self.save_checkpoints(&list)?;
            Ok(Some(entry))
        })
    }

    /// Record the post-turn end commit on the matching checkpoint (upstream `Snapshots.finish`).
    pub fn finish(&self, start_commit: &str) -> Result<Option<String>> {
        if self.disabled_reason.is_some() {
            return Ok(None);
        }
        self.with_lock(|| {
            let end_commit = self.commit_workdir_locked("after turn")?;
            let mut list = self.list_checkpoints();
            for entry in &mut list {
                if entry.commit == start_commit {
                    entry.end = Some(end_commit.clone());
                }
            }
            self.save_checkpoints(&list)?;
            Ok(Some(end_commit))
        })
    }

    /// Truncate `snapshots.json` when conversation history is truncated without file restore
    /// (e.g. `ConversationOnly` rewind or `fork` with `rewind_users`), preventing index drift.
    pub fn truncate_from(&self, first_dropped_commit: Option<&str>, keep_len: usize) -> Result<()> {
        if !self.index_path.is_file() {
            return Ok(());
        }
        let checkpoints = self.list_checkpoints();
        let cut = first_dropped_commit
            .and_then(|sha| checkpoints.iter().position(|c| c.commit == sha))
            .unwrap_or_else(|| keep_len.min(checkpoints.len()));
        if cut < checkpoints.len() {
            let kept = checkpoints.get(..cut).unwrap_or_default();
            self.save_checkpoints(kept)?;
        }
        Ok(())
    }

    /// Rewind workspace files back to the checkpoint matching exact `commit_sha`.
    pub fn rewind_to_commit(&self, commit_sha: &str) -> Result<RewindSummary> {
        if let Some(reason) = &self.disabled_reason {
            bail!("cannot rewind: {reason}");
        }
        let checkpoints = self.list_checkpoints();
        let pos = checkpoints
            .iter()
            .position(|c| c.commit == commit_sha)
            .ok_or_else(|| anyhow::anyhow!("snapshot commit '{}' not found in snapshots.json", commit_sha))?;
        self.rewind_at_position(checkpoints, pos)
    }

    /// Rewind workspace files back to the checkpoint at 1-indexed `target_index`
    /// (or the most recent checkpoint when `None`), matching upstream `restore_to` semantics.
    pub fn rewind_to(&self, target_index: Option<usize>) -> Result<RewindSummary> {
        if let Some(reason) = &self.disabled_reason {
            bail!("cannot rewind: {reason}");
        }
        let checkpoints = self.list_checkpoints();
        if checkpoints.is_empty() {
            bail!("no snapshots recorded for this session yet");
        }
        let pos = match target_index {
            Some(idx) if idx >= 1 && idx <= checkpoints.len() => idx - 1,
            Some(idx) => bail!("snapshot checkpoint #{idx} not found (have {})", checkpoints.len()),
            None => checkpoints.len() - 1,
        };
        self.rewind_at_position(checkpoints, pos)
    }

    fn rewind_at_position(
        &self,
        checkpoints: Vec<SnapshotEntry>,
        pos: usize,
    ) -> Result<RewindSummary> {
        let target = checkpoints
            .get(pos)
            .ok_or_else(|| anyhow::anyhow!("snapshot checkpoint missing"))?
            .clone();

        self.with_lock(|| {
            self.ensure_initialized()?;

            let _ = self.run_git(&["add", "-A", "--", "."]);
            let cur_tree_out = self.run_git(&["write-tree"])?;
            if !cur_tree_out.status.success() {
                bail!(
                    "failed computing current tree: {}",
                    String::from_utf8_lossy(&cur_tree_out.stderr).trim()
                );
            }
            let cur_tree = String::from_utf8_lossy(&cur_tree_out.stdout)
                .trim()
                .to_string();

            let diff_out = self.run_git(&[
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                &target.commit,
                &cur_tree,
            ])?;
            if !diff_out.status.success() {
                bail!(
                    "failed diffing snapshot {}: {}",
                    target.commit,
                    String::from_utf8_lossy(&diff_out.stderr).trim()
                );
            }

            let mut to_restore: BTreeSet<String> = BTreeSet::new();
            let mut to_remove: BTreeSet<String> = BTreeSet::new();
            let tokens: Vec<&[u8]> = diff_out
                .stdout
                .split(|b| *b == 0)
                .filter(|s| !s.is_empty())
                .collect();
            let mut i = 0usize;
            while i + 1 < tokens.len() {
                let status = String::from_utf8_lossy(tokens.get(i).copied().unwrap_or_default());
                let path = String::from_utf8_lossy(tokens.get(i + 1).copied().unwrap_or_default())
                    .to_string();
                if status.starts_with('A') {
                    to_remove.insert(path);
                } else {
                    to_restore.insert(path);
                }
                i += 2;
            }

            // 1) Remove newly created files FIRST (avoids file/dir collision if a tracked file
            //    was replaced with a directory), and prune any newly emptied parent directories.
            let mut removed = 0usize;
            for rel in &to_remove {
                let abs = self.workdir.join(rel);
                if abs.is_file() || abs.is_symlink() {
                    if fs::remove_file(&abs).is_ok() {
                        removed += 1;
                    }
                    let mut parent = abs.parent();
                    while let Some(dir) = parent {
                        if dir == self.workdir || !dir.starts_with(&self.workdir) {
                            break;
                        }
                        if fs::remove_dir(dir).is_err() {
                            break;
                        }
                        parent = dir.parent();
                    }
                }
            }

            // 2) Restore modified/deleted files in batches of 200 (matches upstream snapshots.py,
            //    preventing argv E2BIG on large restores) with `:(literal)` pathspec escaping.
            if !to_restore.is_empty() {
                let literal_paths: Vec<String> =
                    to_restore.iter().map(|p| format!(":(literal){p}")).collect();
                for chunk in literal_paths.chunks(200) {
                    let mut args: Vec<&str> = vec!["checkout", &target.commit, "--"];
                    for lp in chunk {
                        args.push(lp.as_str());
                    }
                    let co = self.run_git(&args)?;
                    if !co.status.success() {
                        bail!(
                            "snapshot restore failed: {}",
                            String::from_utf8_lossy(&co.stderr).trim()
                        );
                    }
                }
            }

            let mut reverted_paths: Vec<String> = to_restore.iter().cloned().collect();
            reverted_paths.extend(to_remove.iter().cloned());

            // Upstream `restore_to` drops checkpoints from `pos` onward (`entries[:at]`).
            let kept = checkpoints.get(..pos).unwrap_or_default();
            let _ = self.save_checkpoints(kept);

            Ok(RewindSummary {
                target_commit: target.commit,
                target_user_index: pos + 1,
                restored_files: to_restore.len(),
                removed_files: removed,
                reverted_paths,
            })
        })
    }
}

fn store_dir_for(workdir: &Path, store_root: &Path) -> PathBuf {
    let key = sha256_hex(workdir.to_string_lossy().as_bytes());
    let short = key.get(..16).unwrap_or(&key);
    let name = workdir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("root");
    store_root.join(format!("{name}-{short}"))
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
