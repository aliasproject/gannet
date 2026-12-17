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

/// Whether a folder on this kind of filesystem is never looked into for suggestions: a network
/// share, where each listing is a round trip; anything through FUSE, such as GVfs's folders for
/// its connections or sshfs, but not `fuseblk`, a local NTFS or exFAT drive; and autofs, where a
/// look inside mounts a share, perhaps one on a NAS that has to wake up.
pub fn avoided_fs(fs_type: &str) -> bool {
    [
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "smbfs",
        "sshfs",
        "afs",
        "ceph",
        "glusterfs",
        "davfs",
        "9p",
        "autofs",
    ]
    .contains(&fs_type)
        || (fs_type.starts_with("fuse") && fs_type != "fuseblk")
}

/// The mount points never looked into, picked out of the mount table once for a listing. `/` is
/// never one, even as a container's fuse-overlayfs root. A mount inside one of them is avoided
/// too.
pub struct Avoid(Vec<PathBuf>);

impl Avoid {
    pub fn new(mounts: &[Mount]) -> Self {
        Self(
            mounts
                .iter()
                .filter(|m| avoided_fs(&m.fs_type) && m.point != Path::new("/"))
                .map(|m| m.point.clone())
                .collect(),
        )
    }

    /// Whether `path` is, or is inside, one of them.
    fn has(&self, path: &Path) -> bool {
        self.0.iter().any(|p| path.starts_with(p))
    }
}

/// What a path is, without following a link.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Folder,
    Link,
    Other,
}

/// The lookups listing makes, so tests can see that none of them land in a mount that's avoided.
pub trait Look {
    /// What's at `p`, as `lstat` says.
    fn kind(&self, p: &Path) -> Option<Kind>;
    fn read_link(&self, p: &Path) -> Option<PathBuf>;
    /// The names in `dir`, each with what it is, from the folder's own record where it has one.
    /// A name whose path `skip` says is avoided is given no kind, and nothing is looked up about
    /// it.
    fn entries(
        &self,
        dir: &Path,
        skip: &dyn Fn(&Path) -> bool,
    ) -> Option<Vec<(std::ffi::OsString, Option<Kind>)>>;
}

/// The disk itself.
pub struct Disk;

impl Look for Disk {
    fn kind(&self, p: &Path) -> Option<Kind> {
        std::fs::symlink_metadata(p)
            .ok()
            .map(|m| kind_of(m.file_type()))
    }

    fn read_link(&self, p: &Path) -> Option<PathBuf> {
        std::fs::read_link(p).ok()
    }

    fn entries(
        &self,
        dir: &Path,
        skip: &dyn Fn(&Path) -> bool,
    ) -> Option<Vec<(std::ffi::OsString, Option<Kind>)>> {
        let entries = std::fs::read_dir(dir).ok()?;
        Some(
            entries
                .flatten()
                .map(|e| {
                    let name = e.file_name();
                    // Without the folder's own record, file_type looks the name up.
                    let kind = if skip(&dir.join(&name)) {
                        None
                    } else {
                        e.file_type().ok().map(kind_of)
                    };
                    (name, kind)
                })
                .collect(),
        )
    }
}

fn kind_of(t: std::fs::FileType) -> Kind {
    if t.is_symlink() {
        Kind::Link
    } else if t.is_dir() {
        Kind::Folder
    } else {
        Kind::Other
    }
}

/// How many links are followed for one path before giving up, as the kernel does (ELOOP).
const MAX_LINKS: usize = 40;

/// A path's parts, `..` as None.
fn parts(p: &Path) -> Vec<Option<std::ffi::OsString>> {
    use std::path::Component;
    p.components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(Some(n.to_os_string())),
            Component::ParentDir => Some(None),
            _ => None,
        })
        .collect()
}

/// Where `path` really is, and what's there, followed one part at a time: each link is read and
/// followed, at most 40 of them, and each path is checked against the mount table before it's
/// looked up, so nothing inside a mount that's avoided is ever touched. None if the path leads
/// into one, or isn't there.
pub fn resolve(path: &Path, mounts: &[Mount], look: &impl Look) -> Option<(PathBuf, Kind)> {
    if !path.is_absolute() {
        return None;
    }
    walk(
        PathBuf::from("/"),
        parts(path),
        0,
        &Avoid::new(mounts),
        look,
    )
}

/// Goes on from `cur`, a folder with no links in its path, through `todo`, having followed
/// `links` links so far.
fn walk(
    mut cur: PathBuf,
    mut todo: Vec<Option<std::ffi::OsString>>,
    mut links: usize,
    avoid: &Avoid,
    look: &impl Look,
) -> Option<(PathBuf, Kind)> {
    let mut kind = Kind::Folder;
    if avoid.has(&cur) {
        return None;
    }
    // `todo` is backwards, so the next part is popped off its end.
    todo.reverse();
    while let Some(part) = todo.pop() {
        if kind != Kind::Folder {
            return None;
        }
        let Some(name) = part else {
            // cur has no links in it, so going up is going to its parent.
            cur.pop();
            continue;
        };
        let next = cur.join(&name);
        if avoid.has(&next) {
            return None;
        }
        match look.kind(&next)? {
            Kind::Link => {
                links += 1;
                if links > MAX_LINKS {
                    return None;
                }
                let target = look.read_link(&next)?;
                if target.is_absolute() {
                    cur = PathBuf::from("/");
                }
                let mut more = parts(&target);
                more.reverse();
                todo.extend(more);
            }
            k => {
                cur = next;
                kind = k;
            }
        }
    }
    Some((cur, kind))
}

impl Folders {
    /// Lists the folders in `parent`, links to folders included. Nothing is listed, and no link
    /// is followed, into a mount that's avoided, as `mounts` says, or where the parent can't be
    /// read.
    pub fn list(parent: &Path, mounts: &[Mount]) -> Self {
        Self::list_with(parent, mounts, &Disk)
    }

    pub fn list_with(parent: &Path, mounts: &[Mount], look: &impl Look) -> Self {
        let mut out = Self {
            parent: parent.to_path_buf(),
            ..Self::default()
        };
        if !parent.is_absolute() {
            return out;
        }
        let avoid = Avoid::new(mounts);
        let Some((real, Kind::Folder)) = walk(PathBuf::from("/"), parts(parent), 0, &avoid, look)
        else {
            return out;
        };
        let skip = |p: &Path| avoid.has(p);
        let Some(entries) = look.entries(&real, &skip) else {
            return out;
        };
        // A link in the folder is followed from the folder, which is already where it really is,
        // or from / for one that starts there.
        let is_folder = |name: &std::ffi::OsStr| {
            let target = look.read_link(&real.join(name))?;
            let from = if target.is_absolute() {
                PathBuf::from("/")
            } else {
                real.clone()
            };
            walk(from, parts(&target), 1, &avoid, look)
        };
        let mut names: Vec<String> = entries
            .into_iter()
            .filter(|(name, kind)| match kind {
                Some(Kind::Folder) => true,
                // A link to a folder counts, unless it leads into a mount that's avoided.
                Some(Kind::Link) => matches!(is_folder(name), Some((_, Kind::Folder))),
                Some(Kind::Other) => false,
                // An avoided mount point, which is a folder, offered by its name alone.
                None => true,
            })
            // The field holds text, so a name that isn't UTF-8 can't be typed or offered.
            .filter_map(|(name, _)| name.into_string().ok())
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
        Self {
            parent: parent.into(),
            lower: names.iter().map(|n| n.to_lowercase()).collect(),
            names,
        }
    }

    /// The names `typed` starts, ignoring case, in order. Hidden folders only once `typed` starts
    /// with `.`.
    fn matching<'a>(&'a self, typed: &str) -> impl Iterator<Item = &'a str> + 'a {
        let lower = typed.to_lowercase();
        let hidden = typed.starts_with('.');
        self.names
            .iter()
            .zip(&self.lower)
            .filter(move |(n, l)| (hidden || !n.starts_with('.')) && l.starts_with(&lower))
            .map(|(n, _)| n.as_str())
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
            common = first
                .chars()
                .zip(n.chars())
                .take(common)
                .take_while(|(a, b)| a == b || a.to_lowercase().eq(b.to_lowercase()))
                .count();
        }
        if !any_more {
            return Some(format!("{first}/"));
        }
        Some(first.chars().take(common).collect())
    }

    /// None listed: what a listing that went wrong gives.
    pub fn none(parent: PathBuf) -> Self {
        Self {
            parent,
            ..Self::default()
        }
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
        assert_eq!(
            split("~"),
            None,
            "~ on its own is a name, not a folder to look in"
        );
        assert_eq!(split("smb://nas/photos"), None, "an address isn't a path");
        assert_eq!(split("sftp://"), None);
        assert_eq!(split("relative/x"), None);
    }

    #[test]
    fn names_are_matched_ignoring_case_in_the_lists_order() {
        let f = Folders::of(
            "/home/mike",
            &[
                "Projects",
                "pictures",
                "Public",
                "Music",
                "projects-old",
                "Pro 10",
                "Pro 9",
            ],
        );
        let m = f.matches("pro", 8);
        assert_eq!(
            m.first,
            ["Pro 9", "Pro 10", "Projects", "projects-old"],
            "natural order, case ignored"
        );
        assert_eq!(m.count, 4);
        let m = f.matches("P", 2);
        assert_eq!(
            (m.first, m.count),
            (vec!["pictures", "Pro 9"], 6),
            "only the first few, and how many in all"
        );
        assert_eq!(f.matches("", 8).count, 7, "nothing typed offers every one");
        assert_eq!(f.matches("x", 8).count, 0);
    }

    #[test]
    fn hidden_folders_wait_for_a_dot() {
        let f = Folders::of(
            "/home/mike",
            &[".config", ".cache", "Code", "cache-not-hidden"],
        );
        assert_eq!(f.matches("c", 8).first, ["cache-not-hidden", "Code"]);
        assert_eq!(f.matches("", 8).first, ["cache-not-hidden", "Code"]);
        assert_eq!(f.matches(".", 8).first, [".cache", ".config"]);
        assert_eq!(f.matches(".co", 8).first, [".config"]);
    }

    #[test]
    fn tab_fills_one_match_and_the_start_several_share() {
        let f = Folders::of(
            "/home/mike",
            &["Projects", "Programs", "Public", "Music", ".profile.d"],
        );
        assert_eq!(
            f.complete("Mu").as_deref(),
            Some("Music/"),
            "one: all of it, and a /"
        );
        assert_eq!(
            f.complete("music").as_deref(),
            Some("Music/"),
            "written as the folder is"
        );
        assert_eq!(
            f.complete("pro").as_deref(),
            Some("Pro"),
            "several: what they share"
        );
        assert_eq!(f.complete("P").as_deref(), Some("P"));
        assert_eq!(f.complete("proj").as_deref(), Some("Projects/"));
        assert_eq!(f.complete("x"), None);
        assert_eq!(f.complete(".p").as_deref(), Some(".profile.d/"));
        let f = Folders::of("/", &["Photos 2025", "photos 2026"]);
        assert_eq!(
            f.complete("ph").as_deref(),
            Some("Photos 202"),
            "case aside, as the first is written"
        );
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
        assert_eq!(
            f.names,
            [".hid", "A", "b", "c", "link-to-b"],
            "folders and links to them, not files or links to files"
        );
        assert!(
            Folders::list(&root.join("missing"), &[]).is_empty(),
            "nothing, where there's no folder"
        );
    }

    #[test]
    fn nothing_is_listed_on_the_network() {
        let scratch = crate::testutil::Scratch::new();
        let root = scratch.path().to_path_buf();
        std::fs::create_dir_all(root.join("share/docs")).unwrap();
        let mount = |fs_type: &str| {
            vec![
                Mount {
                    point: "/".into(),
                    fs_type: "ext4".into(),
                    source: String::new(),
                },
                Mount {
                    point: root.join("share"),
                    fs_type: fs_type.into(),
                    source: String::new(),
                },
            ]
        };
        assert_eq!(Folders::list(&root.join("share"), &mount("ext4")).len(), 1);
        assert_eq!(
            Folders::list(&root.join("share"), &mount("fuseblk")).len(),
            1,
            "a local NTFS or exFAT drive is listed"
        );
        for fs_type in ["fuse.gvfsd-fuse", "cifs", "nfs4", "fuse.sshfs", "autofs"] {
            assert!(
                Folders::list(&root.join("share"), &mount(fs_type)).is_empty(),
                "{fs_type}"
            );
        }
        assert_eq!(
            Folders::list(&root, &mount("cifs")).len(),
            1,
            "the folder holding a share is still listed"
        );
    }

    /// A made-up tree of folders, files and links, which notes every lookup made in it.
    #[derive(Default)]
    struct Fake {
        nodes: std::collections::HashMap<PathBuf, Node>,
        looked: std::cell::RefCell<Vec<PathBuf>>,
    }

    enum Node {
        Folder,
        File,
        Link(PathBuf),
    }

    impl Fake {
        fn with(spec: &[(&str, Node)]) -> Self {
            let mut f = Self::default();
            for (p, n) in spec {
                let p = PathBuf::from(p);
                for a in p.ancestors().skip(1) {
                    f.nodes.entry(a.to_path_buf()).or_insert(Node::Folder);
                }
                f.nodes.insert(
                    p,
                    match n {
                        Node::Folder => Node::Folder,
                        Node::File => Node::File,
                        Node::Link(t) => Node::Link(t.clone()),
                    },
                );
            }
            f
        }

        fn note(&self, p: &Path) {
            self.looked.borrow_mut().push(p.to_path_buf());
        }

        /// Whether anything at or under `point` was looked up.
        fn looked_in(&self, point: &str) -> Vec<PathBuf> {
            self.looked
                .borrow()
                .iter()
                .filter(|p| p.starts_with(point))
                .cloned()
                .collect()
        }
    }

    impl Look for Fake {
        fn kind(&self, p: &Path) -> Option<Kind> {
            self.note(p);
            self.nodes.get(p).map(|n| match n {
                Node::Folder => Kind::Folder,
                Node::File => Kind::Other,
                Node::Link(_) => Kind::Link,
            })
        }

        fn read_link(&self, p: &Path) -> Option<PathBuf> {
            self.note(p);
            match self.nodes.get(p) {
                Some(Node::Link(t)) => Some(t.clone()),
                _ => None,
            }
        }

        fn entries(
            &self,
            dir: &Path,
            skip: &dyn Fn(&Path) -> bool,
        ) -> Option<Vec<(std::ffi::OsString, Option<Kind>)>> {
            self.note(dir);
            Some(
                self.nodes
                    .iter()
                    .filter(|(p, _)| p.parent() == Some(dir) && p.as_path() != dir)
                    .map(|(p, n)| {
                        let kind = if skip(p) {
                            None
                        } else {
                            Some(match n {
                                Node::Folder => Kind::Folder,
                                Node::File => Kind::Other,
                                Node::Link(_) => Kind::Link,
                            })
                        };
                        (p.file_name().unwrap().to_os_string(), kind)
                    })
                    .collect(),
            )
        }
    }

    fn mounts(list: &[(&str, &str)]) -> Vec<Mount> {
        list.iter()
            .map(|(point, fs_type)| Mount {
                point: point.into(),
                fs_type: fs_type.to_string(),
                source: String::new(),
            })
            .collect()
    }

    #[test]
    fn an_autofs_point_is_never_looked_into() {
        let fake = Fake::with(&[
            ("/mnt/nas/photos", Node::Folder),
            ("/mnt/usb", Node::Folder),
        ]);
        let m = mounts(&[("/", "ext4"), ("/mnt/nas", "autofs")]);
        assert!(Folders::list_with(Path::new("/mnt/nas"), &m, &fake).is_empty());
        assert!(Folders::list_with(Path::new("/mnt/nas/photos"), &m, &fake).is_empty());
        let f = Folders::list_with(Path::new("/mnt"), &m, &fake);
        assert_eq!(
            f.names,
            ["nas", "usb"],
            "offered by name, from the folder holding it"
        );
        assert_eq!(
            fake.looked_in("/mnt/nas"),
            Vec::<PathBuf>::new(),
            "and nothing looked up in or at it"
        );
        // Where the autofs mount holds the shares, as an indirect map does.
        let m = mounts(&[("/", "ext4"), ("/mnt", "autofs")]);
        assert!(Folders::list_with(Path::new("/mnt"), &m, &fake).is_empty());
        assert!(
            !avoided_fs("fuseblk")
                && avoided_fs("fuse.rclone")
                && avoided_fs("autofs")
                && !avoided_fs("btrfs")
        );
        // A container's root through fuse-overlayfs is still looked into.
        let m = mounts(&[("/", "fuse.fuse-overlayfs")]);
        assert_eq!(
            Folders::list_with(Path::new("/mnt"), &m, &fake).names,
            ["nas", "usb"]
        );
    }

    #[test]
    fn a_link_to_a_share_is_never_followed_into_it() {
        let fake = Fake::with(&[
            ("/home/m/nas", Node::Link("/srv/share".into())),
            ("/home/m/rel", Node::Link("../m/real".into())),
            ("/home/m/photos", Node::Link("/srv/share/photos".into())),
            ("/home/m/docs", Node::Link("real".into())),
            ("/home/m/note", Node::Link("file".into())),
            ("/home/m/file", Node::File),
            ("/home/m/real/x", Node::Folder),
            ("/srv/share/photos", Node::Folder),
        ]);
        let m = mounts(&[("/", "ext4"), ("/srv/share", "cifs")]);
        assert!(
            Folders::list_with(Path::new("/home/m/nas"), &m, &fake).is_empty(),
            "~/nas leads to a share"
        );
        assert_eq!(
            Folders::list_with(Path::new("/home/m/rel"), &m, &fake).names,
            ["x"],
            "a relative link is followed"
        );
        let f = Folders::list_with(Path::new("/home/m"), &m, &fake);
        assert_eq!(
            f.names,
            ["docs", "real", "rel"],
            "a link into the share is left out, and links to files"
        );
        assert_eq!(
            fake.looked_in("/srv/share"),
            Vec::<PathBuf>::new(),
            "nothing looked up in the share"
        );
    }

    #[test]
    fn links_in_a_loop_give_up() {
        let fake = Fake::with(&[
            ("/a", Node::Link("/b".into())),
            ("/b", Node::Link("/a".into())),
        ]);
        let m = mounts(&[("/", "ext4")]);
        assert_eq!(resolve(Path::new("/a"), &m, &fake), None);
        assert_eq!(
            fake.looked.borrow().len(),
            2 * MAX_LINKS + 1,
            "after 40 links"
        );
        let fake = Fake::with(&[("/f", Node::File)]);
        assert_eq!(
            resolve(Path::new("/f/x"), &m, &fake),
            None,
            "a file isn't a folder to go into"
        );
    }
}
