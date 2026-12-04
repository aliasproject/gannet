//! The folders offered under the path bar while a path is typed, and Tab's completion of them.
//! A typed parent is listed once, off the UI thread, and the list is then only filtered as
//! the name after the last `/` is typed.

use std::path::{Path, PathBuf};

use crate::mounts::Mount;
use crate::sort::natural_cmp;

/// The folders in one parent, in the list's order: by name, as `natural_cmp` sorts.
#[derive(Debug, Default, PartialEq)]
pub struct Folders {
    pub parent: PathBuf,
    names: Vec<String>,
    /// Each name in lower case, so filtering as each key is typed doesn't fold them again.
    lower: Vec<String>,
}

/// What filtering offers: the first matches, and how many there are in all.
#[derive(Debug, PartialEq)]
pub struct Matches<'a> {
    pub first: Vec<&'a str>,
    pub count: usize,
}

/// A typed path's parent, as typed with its last `/`, and the name being typed after it. Only
/// a path starting with `/` or `~/` has one: an address like `smb://nas` has none.
pub fn split(typed: &str) -> Option<(&str, &str)> {
    if !(typed.starts_with('/') || typed.starts_with("~/")) {
        return None;
    }
    let cut = typed.rfind('/')? + 1;
    Some(typed.split_at(cut))
}

/// Whether a folder on this kind of filesystem is somewhere on the network, where each listing
/// is a round trip: a share, or GVfs's folders for its connections.
pub fn is_network(fs_type: &str) -> bool {
    ["nfs", "nfs4", "cifs", "smb3", "smbfs", "sshfs", "fuse.sshfs", "fuse.gvfsd-fuse", "fuse.rclone", "afs", "ceph", "glusterfs", "davfs", "9p"].contains(&fs_type)
}

impl Folders {
    /// Lists the folders in `parent`, links to folders included. Nothing is listed on the
    /// network, as `mounts` says, or where the parent can't be read.
    pub fn list(parent: &Path, mounts: &[Mount]) -> Self {
        let mut out = Self { parent: parent.to_path_buf(), ..Self::default() };
        let on = mounts.iter().filter(|m| parent.starts_with(&m.point)).max_by_key(|m| m.point.as_os_str().len());
        if on.is_some_and(|m| is_network(&m.fs_type)) {
            return out;
        }
        let Ok(dir) = std::fs::read_dir(parent) else { return out };
        let mut names: Vec<String> = dir
            .flatten()
            .filter(|e| match e.file_type() {
                Ok(t) if t.is_dir() => true,
                Ok(t) if t.is_symlink() => std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()),
                _ => false,
            })
            // The field holds text, so a name that isn't UTF-8 can't be typed or offered.
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort_unstable_by(|a, b| natural_cmp(a.as_bytes(), b.as_bytes()));
        out.lower = names.iter().map(|n| n.to_lowercase()).collect();
        out.names = names;
        out
    }

    #[cfg(test)]
    fn of(parent: &str, names: &[&str]) -> Self {
        let mut names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        names.sort_unstable_by(|a, b| natural_cmp(a.as_bytes(), b.as_bytes()));
        Self { parent: parent.into(), lower: names.iter().map(|n| n.to_lowercase()).collect(), names }
    }

    /// The names `typed` starts, ignoring case, in order. Hidden folders only once `typed` starts
    /// with `.`.
    fn matching<'a>(&'a self, typed: &str) -> impl Iterator<Item = &'a str> + 'a {
        let lower = typed.to_lowercase();
        let hidden = typed.starts_with('.');
        self.names.iter().zip(&self.lower).filter(move |(n, l)| (hidden || !n.starts_with('.')) && l.starts_with(&lower)).map(|(n, _)| n.as_str())
    }

    /// The first `limit` names `typed` starts, and how many it starts in all.
    pub fn matches(&self, typed: &str, limit: usize) -> Matches<'_> {
        let mut first = Vec::with_capacity(limit);
        let mut count = 0;
        for n in self.matching(typed) {
            if first.len() < limit {
                first.push(n);
            }
            count += 1;
        }
        Matches { first, count }
    }

    /// What Tab puts in place of `typed`: the one name it starts, with a `/` after it, or the
    /// longest start that all the names it starts share, ignoring case and written as the
    /// first is. None if no name fits.
    pub fn complete(&self, typed: &str) -> Option<String> {
        let mut names = self.matching(typed);
        let first = names.next()?;
        let mut common = first.chars().count();
        let mut any_more = false;
        for n in names {
            any_more = true;
            common = first.chars().zip(n.chars()).take(common).take_while(|(a, b)| a == b || a.to_lowercase().eq(b.to_lowercase())).count();
        }
        if !any_more {
            return Some(format!("{first}/"));
        }
        Some(first.chars().take(common).collect())
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_splits_at_its_last_slash() {
        assert_eq!(split("~/Pro"), Some(("~/", "Pro")));
        assert_eq!(split("/usr/sh"), Some(("/usr/", "sh")));
        assert_eq!(split("/usr/"), Some(("/usr/", "")));
        assert_eq!(split("/"), Some(("/", "")));
        assert_eq!(split("~"), None, "~ on its own is a name, not a folder to look in");
        assert_eq!(split("smb://nas/photos"), None, "an address isn't a path");
        assert_eq!(split("sftp://"), None);
        assert_eq!(split("relative/x"), None);
    }

    #[test]
    fn names_are_matched_ignoring_case_in_the_lists_order() {
        let f = Folders::of("/home/mike", &["Projects", "pictures", "Public", "Music", "projects-old", "Pro 10", "Pro 9"]);
        let m = f.matches("pro", 8);
        assert_eq!(m.first, ["Pro 9", "Pro 10", "Projects", "projects-old"], "natural order, case ignored");
        assert_eq!(m.count, 4);
        let m = f.matches("P", 2);
        assert_eq!((m.first, m.count), (vec!["pictures", "Pro 9"], 6), "only the first few, and how many in all");
        assert_eq!(f.matches("", 8).count, 7, "nothing typed offers every one");
        assert_eq!(f.matches("x", 8).count, 0);
    }

    #[test]
    fn hidden_folders_wait_for_a_dot() {
        let f = Folders::of("/home/mike", &[".config", ".cache", "Code", "cache-not-hidden"]);
        assert_eq!(f.matches("c", 8).first, ["cache-not-hidden", "Code"]);
        assert_eq!(f.matches("", 8).first, ["cache-not-hidden", "Code"]);
        assert_eq!(f.matches(".", 8).first, [".cache", ".config"]);
        assert_eq!(f.matches(".co", 8).first, [".config"]);
    }

    #[test]
    fn tab_fills_one_match_and_the_start_several_share() {
        let f = Folders::of("/home/mike", &["Projects", "Programs", "Public", "Music", ".profile.d"]);
        assert_eq!(f.complete("Mu").as_deref(), Some("Music/"), "one: all of it, and a /");
        assert_eq!(f.complete("music").as_deref(), Some("Music/"), "written as the folder is");
        assert_eq!(f.complete("pro").as_deref(), Some("Pro"), "several: what they share");
        assert_eq!(f.complete("P").as_deref(), Some("P"));
        assert_eq!(f.complete("proj").as_deref(), Some("Projects/"));
        assert_eq!(f.complete("x"), None);
        assert_eq!(f.complete(".p").as_deref(), Some(".profile.d/"));
        let f = Folders::of("/", &["Photos 2025", "photos 2026"]);
        assert_eq!(f.complete("ph").as_deref(), Some("Photos 202"), "case aside, as the first is written");
    }

    #[test]
    fn only_folders_are_listed_with_links_to_them() {
        let scratch = crate::testutil::Scratch::new();
        let root = scratch.path().to_path_buf();
        for d in ["b", "A", ".hid", "c/inner"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("file"), "").unwrap();
        std::os::unix::fs::symlink(root.join("b"), root.join("link-to-b")).unwrap();
        std::os::unix::fs::symlink(root.join("file"), root.join("link-to-file")).unwrap();
        let f = Folders::list(&root, &[]);
        assert_eq!(f.parent, root);
        assert_eq!(f.names, [".hid", "A", "b", "c", "link-to-b"], "folders and links to them, not files or links to files");
        assert!(Folders::list(&root.join("missing"), &[]).is_empty(), "nothing, where there's no folder");
    }

    #[test]
    fn nothing_is_listed_on_the_network() {
        let scratch = crate::testutil::Scratch::new();
        let root = scratch.path().to_path_buf();
        std::fs::create_dir_all(root.join("share/docs")).unwrap();
        let mount = |fs_type: &str| vec![Mount { point: "/".into(), fs_type: "ext4".into(), source: String::new() }, Mount { point: root.join("share"), fs_type: fs_type.into(), source: String::new() }];
        assert_eq!(Folders::list(&root.join("share"), &mount("ext4")).len(), 1);
        for fs_type in ["fuse.gvfsd-fuse", "cifs", "nfs4", "fuse.sshfs"] {
            assert!(Folders::list(&root.join("share"), &mount(fs_type)).is_empty(), "{fs_type}");
        }
        assert_eq!(Folders::list(&root, &mount("cifs")).len(), 1, "the folder holding a share is still listed");
    }
}
