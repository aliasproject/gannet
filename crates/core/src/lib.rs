//! Everything in Gannet that isn't drawing: folder listings, file operations, the
//! Trash, the system theme, D-Bus. No code here reads the environment; every path comes in
//! as an argument, so tests can't reach real user data by accident.

pub mod apps;
pub mod archive;
pub mod bidi;
pub mod bookmarks;
pub mod bus;
pub mod cli;
pub mod clipboard;
pub mod complete;
pub mod counts;
pub mod disks;
pub mod folder_sorts;
pub mod foldersize;
pub mod gvfs;
pub mod history;
pub mod jail;
pub mod listing;
pub mod mime;
pub mod mounts;
pub mod open;
pub mod ops;
pub mod pane_state;
pub mod places;
pub mod recent;
pub mod rename_many;
pub mod search;
pub mod servers;
pub mod settings;
pub mod sort;
pub mod space;
pub mod terminal;
pub mod theme;
pub mod thumbcache;
pub mod thumbnailers;
pub mod time;
pub mod tokens;
pub mod trash;
pub mod uri;
pub mod wallpaper;
pub mod watch;
pub mod webdrop;

#[cfg(test)]
pub(crate) mod testutil;
