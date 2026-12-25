//! CLI helper for `export` subcommand under `--freehand`.
//!
//! Interactive sessions and headless (`-p`) runs both use Prong's unified Minimal TUI
//! and ACP pipeline via `xai_grok_shell::freehand::acp_bridge`.

use crate::export_cmd::ExportArgs;
use anyhow::{Context, Result};
use std::io::{self, Write};
use std::path::PathBuf;
use xai_grok_shell::freehand::store::{export_markdown, find_session};

pub fn run_export(args: ExportArgs) -> Result<()> {
    let dir = find_session(&args.session_id, None)?;
    let md = export_markdown(&dir)?;
    if let Some(path) = args.output {
        let expanded = PathBuf::from(shellexpand::tilde(&path.to_string_lossy()).as_ref());
        if let Some(parent) = expanded.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
        std::fs::write(&expanded, &md)
            .with_context(|| format!("Failed to write {}", expanded.display()))?;
        eprintln!("Conversation exported to {}", expanded.display());
    } else if args.clipboard {
        let _ = crate::clipboard::copy_text(&md);
        eprintln!(
            "Conversation copied to clipboard ({} chars)",
            md.len()
        );
    } else {
        if let Err(err) = io::stdout().write_all(md.as_bytes())
            && err.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(err.into());
        }
    }
    Ok(())
}
