//! Every file mbq reads or writes lives under one directory, `~/.metabase` by
//! default (shared with the old `mb.py`, so the env and session files carry over).
//! `MBQ_HOME` moves it, which the tests use to stay out of the real home.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Expands a leading `~/` to the home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest)
    } else if path == "~" {
        home_dir()
    } else {
        PathBuf::from(path)
    }
}

impl Paths {
    pub fn from_env() -> Self {
        let root = std::env::var_os("MBQ_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".metabase"));
        Self { root }
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn env_file(&self) -> PathBuf {
        self.root.join("env")
    }
    pub fn session_file(&self) -> PathBuf {
        self.root.join("session")
    }
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn catalog_db(&self) -> PathBuf {
        self.root.join("catalog.db")
    }
    pub fn usage_log(&self) -> PathBuf {
        self.root.join("usage.jsonl")
    }
    pub fn history_log(&self) -> PathBuf {
        self.root.join("history.jsonl")
    }
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }
    pub fn snippets_dir(&self) -> PathBuf {
        self.root.join("snippets")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.root.join("mbq.lock")
    }

    pub fn ensure_root(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        restrict_dir(&self.root);
        Ok(())
    }
}

/// Owner-only permissions on a directory (no-op off Unix).
pub fn restrict_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Writes a file readable only by the owner, atomically (temp file + rename),
/// so a crash never leaves a half-written secret or config behind.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, path)
}

/// True when a file is readable by group or others (Unix only).
pub fn is_too_open(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o077 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}
