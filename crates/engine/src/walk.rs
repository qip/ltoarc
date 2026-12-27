//! Depth-first traversal of source trees: a directory is visited before its contents.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};

#[derive(Default, Clone)]
pub struct WalkOptions {
    pub excludes: Vec<String>,
    /// Do not descend into other filesystems below a source.
    pub one_file_system: bool,
}

/// Whether a directory that is empty now had a filesystem mounted on it before.
pub type WasMounted<'a> = Box<dyn Fn(&Path, &Metadata) -> bool + Send + 'a>;

pub struct Walker<'a> {
    excludes: GlobSet,
    one_file_system: bool,
    pub warnings: Vec<String>,
    /// Paths whose contents could not be listed or examined this time: an incremental
    /// session must not record what lies there as deleted.
    pub unknown: Vec<PathBuf>,
    /// Those of them that are still there (not deleted since they were found): what a backup
    /// of this walk lacks.
    pub unread: Vec<PathBuf>,
    /// Asked about each empty directory that is no mount point now.
    pub was_mounted: Option<WasMounted<'a>>,
    /// Those it said yes to: neither visited nor known to be empty (they are in `unknown`).
    pub unmounted: Vec<PathBuf>,
}

impl<'a> Walker<'a> {
    pub fn new(opts: &WalkOptions) -> Result<Self> {
        let mut b = GlobSetBuilder::new();
        for pat in &opts.excludes {
            // A pattern without '/' matches a name anywhere; otherwise the full path.
            let p = if pat.contains('/') { pat.clone() } else { format!("**/{pat}") };
            b.add(Glob::new(&p).with_context(|| format!("bad exclude pattern '{pat}'"))?);
        }
        Ok(Walker {
            excludes: b.build()?,
            one_file_system: opts.one_file_system,
            warnings: Vec::new(),
            unknown: Vec::new(),
            unread: Vec::new(),
            was_mounted: None,
            unmounted: Vec::new(),
        })
    }

    pub fn excluded(&self, path: &Path) -> bool {
        self.excludes.is_match(path)
    }

    /// `path` could not be examined (it was found on filesystem `dev`).
    fn failed(&mut self, what: &str, path: &Path, dev: u64, e: &std::io::Error) {
        self.warnings.push(format!("cannot {what} {}: {e}", path.display()));
        self.unknown.push(path.to_path_buf());
        if !crate::meta::deleted(path, dev) {
            self.unread.push(path.to_path_buf());
        }
    }

    /// Whether the directory `path`, in a directory on filesystem `parent_dev`, looks empty only
    /// because the filesystem that belongs there is not mounted.
    fn lacks_mount(&self, path: &Path, md: &Metadata, parent_dev: Option<u64>) -> bool {
        let Some(was_mounted) = &self.was_mounted else { return false };
        // An empty directory has no links but its own.
        md.is_dir()
            && md.nlink() <= 2
            && parent_dev == Some(md.dev())
            && std::fs::read_dir(path).is_ok_and(|mut rd| rd.next().is_none())
            && was_mounted(path, md)
    }

    /// Visit every entry under each source (sources themselves included). `visit` returning
    /// `Ok(false)` stops the walk.
    pub fn walk(&mut self, sources: &[PathBuf], visit: &mut dyn FnMut(&Path, &Metadata) -> Result<bool>) -> Result<()> {
        for src in sources {
            if !src.is_absolute() {
                bail!("source {} is not an absolute path", src.display());
            }
            let md = std::fs::symlink_metadata(src).with_context(|| format!("cannot access {}", src.display()))?;
            let parent_dev = src.parent().and_then(|p| std::fs::metadata(p).ok()).map(|p| p.dev());
            if !self.visit_tree(src, &md, md.dev(), parent_dev, visit)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn visit_tree(
        &mut self,
        path: &Path,
        md: &Metadata,
        root_dev: u64,
        parent_dev: Option<u64>,
        visit: &mut dyn FnMut(&Path, &Metadata) -> Result<bool>,
    ) -> Result<bool> {
        if self.excluded(path) {
            return Ok(true);
        }
        if self.lacks_mount(path, md, parent_dev) {
            self.warnings.push(format!("{}: nothing is mounted here now, unlike when it was last backed up", path.display()));
            self.unknown.push(path.to_path_buf());
            self.unmounted.push(path.to_path_buf());
            return Ok(true);
        }
        if !visit(path, md)? {
            return Ok(false);
        }
        if !md.is_dir() || (self.one_file_system && md.dev() != root_dev) {
            return Ok(true);
        }
        // A listing that breaks off gives what it had; the rest is unknown.
        let mut entries: Vec<PathBuf> = Vec::new();
        let listed = std::fs::read_dir(path).and_then(|mut rd| {
            rd.try_for_each(|e| {
                entries.push(e?.path());
                Ok(())
            })
        });
        if let Err(e) = listed {
            self.failed("read directory", path, md.dev(), &e);
        }
        entries.sort();
        for child in entries {
            let cmd = match std::fs::symlink_metadata(&child) {
                Ok(m) => m,
                Err(e) => {
                    self.failed("stat", &child, md.dev(), &e);
                    continue;
                }
            };
            if self.one_file_system && cmd.dev() != root_dev && cmd.is_dir() {
                // Record the mount point itself but not its contents.
                if !self.excluded(&child) && !visit(&child, &cmd)? {
                    return Ok(false);
                }
                continue;
            }
            if !self.visit_tree(&child, &cmd, root_dev, Some(md.dev()), visit)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_and_excludes() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("a/b")).unwrap();
        std::fs::write(r.join("a/b/f.txt"), "x").unwrap();
        std::fs::write(r.join("a/skip.tmp"), "x").unwrap();
        std::fs::write(r.join("z"), "x").unwrap();
        let mut w = Walker::new(&WalkOptions { excludes: vec!["*.tmp".into()], one_file_system: false }).unwrap();
        let mut seen = Vec::new();
        w.walk(&[r.to_path_buf()], &mut |p, _| {
            seen.push(p.strip_prefix(r).unwrap().display().to_string());
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen, ["", "a", "a/b", "a/b/f.txt", "z"]);
        assert!(w.unread.is_empty() && w.unknown.is_empty());
    }

    #[test]
    fn empty_mount_points() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for name in ["disk", "empty", "full/sub"] {
            std::fs::create_dir_all(r.join(name)).unwrap();
        }
        std::fs::write(r.join("full/f"), "x").unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let mut w = Walker::new(&WalkOptions::default()).unwrap();
        w.was_mounted = Some(Box::new(|p, _| {
            asked.lock().unwrap().push(p.to_path_buf());
            p.ends_with("disk")
        }));
        let mut seen = Vec::new();
        w.walk(&[r.to_path_buf()], &mut |p, _| {
            seen.push(p.strip_prefix(r).unwrap().display().to_string());
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen, ["", "empty", "full", "full/f", "full/sub"]);
        assert_eq!((&w.unmounted, &w.unknown), (&vec![r.join("disk")], &vec![r.join("disk")]));
        assert!(w.unread.is_empty() && w.warnings.len() == 1);
        drop(w);
        assert_eq!(asked.into_inner().unwrap(), [r.join("disk"), r.join("empty"), r.join("full/sub")], "only empty ones");
    }

    #[test]
    fn directories_that_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for name in ["gone", "locked", "open"] {
            std::fs::create_dir(r.join(name)).unwrap();
            std::fs::write(r.join(name).join("f"), "x").unwrap();
        }
        std::fs::set_permissions(r.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it all the same.
        let locked = std::fs::read_dir(r.join("locked")).is_err();
        let mut w = Walker::new(&WalkOptions::default()).unwrap();
        let mut seen = 0;
        w.walk(&[r.to_path_buf()], &mut |p, _| {
            seen += 1;
            // Deleted after it was found, before it is listed: nothing the backup lacks.
            if p.ends_with("gone") {
                std::fs::remove_dir_all(p).unwrap();
            }
            Ok(true)
        })
        .unwrap();
        std::fs::set_permissions(r.join("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
        if locked {
            assert_eq!(seen, 5, "the source, its three directories, and open/f");
            assert_eq!(w.unread, [r.join("locked")]);
            assert_eq!(w.unknown, [r.join("gone"), r.join("locked")]);
            assert_eq!(w.warnings.len(), 2);
        }
    }
}
