//! Formatting a drive: the dialog that asks for its new name and format and warns what will be
//! erased. The work is udisks2's (`gannet_core::disks::Udisks::format`), on a thread of its own
//! (`crate::drives::format`), shown as a job.
//!
//! There's nothing to type to confirm. What keeps a drive from being erased by mistake is the
//! warning, which names the drive and lists what's on it; the keyboard starting on Cancel, with
//! Enter never pressing Erase and Format; and the system's own password prompt after it.

use std::borrow::Cow;

use gannet_core::disks::{FormatTarget, FsKind};

use crate::field::Field;

/// A part of the dialog that takes the keyboard, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Name,
    /// The formats, a group of choices: the arrows move among them.
    Kind,
    Button(usize),
}

/// Erase and Format, then Cancel.
pub const ERASE: usize = 0;
pub const CANCEL: usize = 1;

/// What each format is for, said under its name.
pub fn kind_note(kind: FsKind) -> &'static str {
    match kind {
        FsKind::Exfat => "Windows, macOS and Linux. Files of any size",
        FsKind::Fat32 => "For older devices. Files up to 4 GB",
        FsKind::Ext4 => "For Linux only",
    }
}

pub struct FormatAsk {
    pub target: FormatTarget,
    pub name: Field,
    pub kind: FsKind,
    pub focus: Stop,
    /// How far the formats are scrolled, in device pixels, where the dialog is too short to
    /// show them all. Held to how far they can be where it's used (`App::format_layout`).
    pub scroll: i32,
}

impl FormatAsk {
    /// Starts on Cancel, with exFAT picked, or the first format that can be made here.
    pub fn new(target: FormatTarget) -> Self {
        let kind = FsKind::ALL
            .into_iter()
            .find(|k| !target.missing.iter().any(|(m, _)| m == k))
            .unwrap_or(FsKind::Exfat);
        let mut a = Self {
            target,
            name: Field::new(""),
            kind,
            focus: Stop::Button(CANCEL),
            scroll: 0,
        };
        a.check();
        a
    }

    pub fn buttons() -> [Cow<'static, str>; 2] {
        [Cow::Borrowed("Erase and Format"), Cow::Borrowed("Cancel")]
    }

    /// Why `kind` can't be made here, if it can't, like "needs the exfatprogs package".
    pub fn missing(&self, kind: FsKind) -> Option<&str> {
        self.target
            .missing
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, p)| p.as_str())
    }

    /// What a format's choice says under its name: what it's for, or what it needs.
    pub fn note(&self, kind: FsKind) -> String {
        match self.missing(kind) {
            Some(why) => format!("Unavailable: {why}"),
            None => kind_note(kind).to_string(),
        }
    }

    /// How the drive is named: its make and model and its size, like “SanDisk Ultra, 116 GB”.
    pub fn drive_name(&self) -> String {
        let size = crate::format::size(self.target.size);
        if self.target.model.is_empty() {
            format!("{size} drive")
        } else {
            format!("{}, {size}", self.target.model)
        }
    }

    pub fn title(&self) -> String {
        format!("Format “{}”?", self.drive_name())
    }

    /// What will be erased, partition by partition, as it's said and drawn.
    pub fn warning(&self) -> String {
        let parts: Vec<String> = self
            .target
            .parts
            .iter()
            .map(|p| {
                let size = crate::format::size(p.size);
                match (&p.label, p.stored, p.locked) {
                    (_, _, true) => format!("an encrypted partition ({size})"),
                    (Some(l), Some(stored), _) => {
                        format!("“{l}” ({} of files)", crate::format::size(stored))
                    }
                    (Some(l), None, _) => format!("“{l}” ({size})"),
                    (None, Some(stored), _) => format!(
                        "an unnamed partition ({} of files)",
                        crate::format::size(stored)
                    ),
                    (None, None, _) => format!("an unnamed partition ({size})"),
                }
            })
            .collect();
        // The title already names the drive, so the warning says what's on it.
        let what = match parts.as_slice() {
            [] => String::new(),
            [one] => format!(": {one}"),
            [rest @ .., last] => format!(": {} and {last}", rest.join(", ")),
        };
        format!("Everything on this drive will be erased{what}. This can't be undone.")
    }

    /// The warning without its partitions, drawn where the whole of it doesn't fit: what must
    /// always be seen, that the drive will be erased and that it can't be undone.
    pub fn warning_brief(&self) -> String {
        "Everything on this drive will be erased. This can't be undone.".to_string()
    }

    /// The line under the name: why it can't be used, or the format's rule for names.
    pub fn name_line(&self) -> String {
        self.name
            .error
            .clone()
            .unwrap_or_else(|| self.kind.label_rule().to_string())
    }

    /// Checks the name against the format picked, and says why it can't be used, under it.
    pub fn check(&mut self) {
        self.name.error = self.kind.label(&self.name.text).err();
    }

    /// Picks a format, if it can be made here.
    pub fn pick(&mut self, kind: FsKind) -> bool {
        if self.missing(kind).is_some() {
            return false;
        }
        self.kind = kind;
        self.check();
        true
    }

    /// Picks the next format that can be made, `by` one way or the other, round past the ends.
    pub fn step_kind(&mut self, by: isize) {
        let all = FsKind::ALL;
        let n = all.len() as isize;
        let mut i = all.iter().position(|k| *k == self.kind).unwrap_or(0) as isize;
        for _ in 0..n {
            i = (i + by).rem_euclid(n);
            if self.pick(all[i as usize]) {
                return;
            }
        }
    }

    pub fn tab(&mut self, back: bool) {
        let stops = [
            Stop::Name,
            Stop::Kind,
            Stop::Button(ERASE),
            Stop::Button(CANCEL),
        ];
        let n = stops.len();
        let i = stops.iter().position(|s| *s == self.focus).unwrap_or(0);
        self.focus = stops[if back { (i + n - 1) % n } else { (i + 1) % n }];
    }

    /// The name to write and the format, when Erase and Format can go ahead: the name fits the
    /// format and the format can be made here.
    pub fn ready(&self) -> Option<(FsKind, String)> {
        if self.missing(self.kind).is_some() {
            return None;
        }
        self.kind
            .label(&self.name.text)
            .ok()
            .map(|l| (self.kind, l))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_core::disks::{Identity, Part};

    fn target(parts: Vec<Part>, missing: Vec<(FsKind, String)>) -> FormatTarget {
        FormatTarget {
            drive: "/d".into(),
            identity: Identity {
                id: "x".into(),
                size: 1,
                media_detected: 1,
            },
            whole: "/b".into(),
            model: "SanDisk Ultra".into(),
            size: 116_000_000_000,
            parts,
            missing,
            mkfs_args: true,
        }
    }

    #[test]
    fn the_warning_names_the_drive_and_lists_what_is_on_it() {
        let iso = Part {
            label: Some("ARCH_202601".into()),
            size: 1_300_000_000,
            stored: Some(1_200_000_000),
            locked: false,
        };
        let efi = Part {
            label: Some("ARCHISO_EFI".into()),
            size: 263_000_000,
            stored: None,
            locked: false,
        };
        let a = FormatAsk::new(target(vec![iso.clone()], vec![]));
        assert_eq!(
            a.warning(),
            "Everything on this drive will be erased: “ARCH_202601” (1.2 GB of files). This can't be undone."
        );
        let a = FormatAsk::new(target(
            vec![
                iso,
                efi.clone(),
                Part {
                    label: None,
                    size: 8_000_000_000,
                    stored: None,
                    locked: true,
                },
            ],
            vec![],
        ));
        assert_eq!(
            a.warning(),
            "Everything on this drive will be erased: “ARCH_202601” (1.2 GB of files), “ARCHISO_EFI” (263 MB) and an encrypted partition (8.0 GB). This can't be undone."
        );
        let a = FormatAsk::new(target(
            vec![
                efi,
                Part {
                    label: None,
                    size: 8_000_000_000,
                    stored: Some(4_000_000),
                    locked: false,
                },
            ],
            vec![],
        ));
        assert_eq!(
            a.warning(),
            "Everything on this drive will be erased: “ARCHISO_EFI” (263 MB) and an unnamed partition (4.0 MB of files). This can't be undone."
        );
        let mut t = target(vec![], vec![]);
        t.model.clear();
        assert_eq!(
            FormatAsk::new(t).warning(),
            "Everything on this drive will be erased. This can't be undone."
        );
    }

    #[test]
    fn it_starts_on_cancel_with_the_first_format_that_can_be_made() {
        let a = FormatAsk::new(target(vec![], vec![]));
        assert_eq!((a.focus, a.kind), (Stop::Button(CANCEL), FsKind::Exfat));
        let mut a = FormatAsk::new(target(
            vec![],
            vec![(FsKind::Exfat, "needs the exfatprogs package".into())],
        ));
        assert_eq!(a.kind, FsKind::Fat32);
        assert_eq!(
            a.note(FsKind::Exfat),
            "Unavailable: needs the exfatprogs package"
        );
        assert!(!a.pick(FsKind::Exfat), "can't be picked");
        a.step_kind(1);
        assert_eq!(a.kind, FsKind::Ext4);
        a.step_kind(1);
        assert_eq!(
            a.kind,
            FsKind::Fat32,
            "round past exFAT, which can't be made"
        );
    }

    #[test]
    fn the_name_is_checked_against_the_format() {
        let mut a = FormatAsk::new(target(vec![], vec![]));
        a.name = Field::new("Holiday photos");
        a.check();
        assert_eq!(
            a.name.error.as_deref(),
            Some("11 characters at most. This has 14.")
        );
        a.pick(FsKind::Ext4);
        assert_eq!(
            a.ready(),
            Some((FsKind::Ext4, "Holiday photos".into())),
            "fits ext4's 16 bytes"
        );
        a.pick(FsKind::Fat32);
        assert_eq!(
            a.name.error.as_deref(),
            Some("11 characters at most. This has 14.")
        );
        assert_eq!(a.ready(), None);
        a.name = Field::new("photos");
        a.check();
        assert_eq!(
            a.ready(),
            Some((FsKind::Fat32, "PHOTOS".into())),
            "kept in capitals"
        );
        a.pick(FsKind::Ext4);
        assert_eq!(a.name_line(), FsKind::Ext4.label_rule());
    }
}
