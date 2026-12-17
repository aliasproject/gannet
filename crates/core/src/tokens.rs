//! Generated from design/tokens.json by design/build (design-gen 2.2.0) — don't edit.
//!
//! Gannet's design tokens. Colours are sRGB `0xRRGGBB`, one module per theme.

#![allow(dead_code)]

/// The aliasOS (the default) theme's colours.
pub mod aliasos {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x131A1F;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x1B2227;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x232A2E;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x33393E;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x757B7F;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xD8DDE0;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x8D9397;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x7F96A1;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x7F96A1;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x8A9FA9;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x7F96A1;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x2A343A;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xD8DDE0;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xADB3B7;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xD8DDE0;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x232C31;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xB9827B;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x26292D;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x252D32;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xC8B893;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x31383C;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x808A90;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x93A58D;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xA398AA;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xC8B893;
}

/// The aliasOS Amber theme's colours.
pub mod aliasos_amber {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x14100C;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x1C1814;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x25211C;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x36312C;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x746E66;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xE6DFD3;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x928C83;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0xE0B36A;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0xE0B36A;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0xE1B877;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0xE0B36A;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x392E1F;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xE6DFD3;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xBBB3A6;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xE6DFD3;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x2C251B;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xC97B72;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x30231F;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x2C251B;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xD3BD8E;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x34302B;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x8B7F70;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x93A986;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xAC9BB0;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xD3BD8E;
}

/// The aliasOS Azure theme's colours.
pub mod aliasos_azure {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x06121A;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x0F1A22;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x17232A;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x28333B;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x677077;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xDCE2E6;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x868F94;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x5E9AC4;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x5E9AC4;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x6DA3C8;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x5E9AC4;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x192E3D;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xDCE2E6;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xABB5BC;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xDCE2E6;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x182834;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xC97B72;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x27272C;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x172732;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xD3BD8E;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x273239;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x768692;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x93A986;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xAC9BB0;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xD3BD8E;
}

/// The aliasOS Teal theme's colours.
pub mod aliasos_teal {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x06161A;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x0F1E22;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x17262A;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x28373B;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x677377;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xDCE2E6;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x869094;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x5EC4B6;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x5EC4B6;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x6DC8BC;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x5EC4B6;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x153035;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xDCE2E6;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xAAB6BA;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xDCE2E6;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x13272A;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xC97B72;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x24292B;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x152B2D;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xD3BD8E;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x273539;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x768A92;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x93A986;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xAC9BB0;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xD3BD8E;
}

/// The Ayu Dark theme's colours.
pub mod ayu_dark {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x0B0E14;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x12151A;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x191C21;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x282A2E;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x6C6C6B;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xBFBDB6;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x858582;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x53BDFA;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x53BDFA;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x60BDF2;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x53BDFA;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x1B3A5B;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xBFBDB6;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0x9EA3A4;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xBFBDB6;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x161E26;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xEA6C73;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x221B20;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x161F27;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xF9AF4F;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x26292D;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x82827F;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x7FD962;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xCDA1FA;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xF9AF4F;
}

/// The Last Horizon theme's colours.
pub mod last_horizon {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x0C0B0C;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x161516;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x1F1E1F;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x323232;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x6E6F6E;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xFAFCFB;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x9B9C9B;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0xB59790;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0xB59790;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0xBDA39D;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0xB59790;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x584E51;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xFAFCFB;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xD2D1D1;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xFAFCFB;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x393231;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xC38B7B;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x322826;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x262222;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0x6B5E73;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x313031;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x8F908F;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x87A9B0;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xC4D8E2;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0x887E8E;
}

/// The Matte Black theme's colours.
pub mod matte_black {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x121212;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x191919;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x202020;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x2E2E2E;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x6F6F6F;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xBEBEBE;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x878787;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0xE68E0D;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0xE68E0D;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0xE19422;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0xE68E0D;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x333333;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xBEBEBE;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0x9B9B9B;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xBEBEBE;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x241F18;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xD16969;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x261F1F;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x252018;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xB91C1C;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x2D2D2D;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x8A8A8D;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0xFFC107;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xD35F5F;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xBC6D6D;
}

/// The Osaka Jade theme's colours.
pub mod osaka_jade {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x111C18;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x18231D;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x1F2922;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x2D372C;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x70765C;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xC1C497;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x8D9271;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x509475;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x509475;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x5E9A79;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x569677;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0xC1C497;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0x111C18;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0x3D4638;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0x111C18;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x1D2C24;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xFF5345;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x2C2720;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x1D2C25;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0x459451;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x2C352B;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x7F8D73;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x549E6A;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xD2689C;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0x519958;
}

/// The Retro 82 theme's colours.
pub mod retro_82 {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x05182E;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x0F2033;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x182838;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x2C3742;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x737167;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xF6DCAC;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x968E7A;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0xFAA968;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0xFAA968;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0xFAAF70;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0xFAA968;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x134E5A;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xF6DCAC;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xBDB998;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xF6DCAC;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x1C2836;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xF85525;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x272532;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x1F2936;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xE97B3C;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x2A3641;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x8F8876;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x339596;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0x48938C;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xE97B3C;
}

/// The Built-in light (no aliasOS theme) theme's colours.
pub mod light {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0xFAFAFA;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0xF1F1F2;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0xE8E9E9;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0xD7D8D8;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x7B7E80;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0x1F2328;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x65686B;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x2865DC;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0xFFFFFF;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x2865DC;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x275DC6;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x2865DC;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0xCFE0FC;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0x1F2328;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0x4B525D;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0x1F2328;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0xE6E9F1;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xB8382B;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0xFFFFFF;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0xEDE5E5;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0xE2E7F1;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xB7791F;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0xD8D9DA;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x696C6F;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x3A7B37;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xA626A4;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0x916421;
}

/// The Built-in dark (no aliasOS theme) theme's colours.
pub mod dark {
    /// The window's background: the file list, the column headings, text fields and the place a dialog's fields sit on. The theme's background as it is (crates/core/src/theme.rs Colors::base).
    pub const BASE: u32 = 0x1B1D21;

    /// The bars and panels: the toolbar, the sidebar, the status bar, the Trash's bar, menus, dialogs and the jobs panel. The background blended 4% toward the theme's text.
    pub const SURFACE: u32 = 0x232529;

    /// A row, place, crumb or button under the pointer, and the unplayed part of Quick View's seek and volume bars. The background blended 8% toward the theme's text.
    pub const HOVER: u32 = 0x2A2C30;

    /// Lines between parts of the window (under the toolbar, beside the sidebar, above the status bar) and a dialog's or menu's edge. The background blended 16% toward the text. Decoration only: it isn't in the contrast list. Also a place or toolbar button that can't be used.
    pub const BORDER: u32 = 0x393B40;

    /// The 1 px outline of a text field and a checkbox, and a scroll bar's thumb: border moved toward the text until it has 3:1 on base, surface and hover, as a control's edge needs.
    pub const CONTROL_BORDER: u32 = 0x797B80;

    /// Text: file names, labels, menu items, dialog text, notices. The theme's text as it is: the theme must make it readable on its own background.
    pub const FOREGROUND: u32 = 0xD8DBE0;

    /// Quieter text: sizes, dates, column headings, the sidebar's headings, crumbs before the last, hints in empty fields, the status bar. The text blended 40% toward the background, then moved back toward the text until it has 4.5:1 on base, surface and hover.
    pub const MUTED: u32 = 0x909398;

    /// The theme's accent (or color4, or blue), as it is: the default button's fill, a drag's picture and label, the place being shown when its eject button is hovered, Quick View's Open button. The shipped themes' accents have 3:1 on base unchanged.
    pub const ACCENT: u32 = 0x5B9BF5;

    /// Text and icons on an accent fill: the default button's label, a drag's label, the count on a drag's badge. Black or white, whichever has more contrast with accent.
    pub const ON_ACCENT: u32 = 0x000000;

    /// The accent as a mark on the window or the bars: a focused field's outline, the keyboard's outline on a row, folders' icons, checked checkboxes, the pin line, progress bars and Quick View's played part. accent, moved toward the text until it has 3:1 on base, surface and hover.
    pub const ACCENT_MARK: u32 = 0x5B9BF5;

    /// The default button under the pointer: accent blended 12% toward the text, held to 4.5:1 with on-accent.
    pub const ACCENT_HOVER: u32 = 0x6AA3F2;

    /// Links in Quick View's text and documents: accent, moved toward the text until it has 4.5:1 on base and surface, as text needs.
    pub const LINK: u32 = 0x5B9BF5;

    /// Selected rows, the place being shown and a menu's highlighted item. The theme's selection_background (or selection), or the background blended 35% toward the accent. One that stands out from base less than a 12% blend toward the text would is moved toward the accent until it does, so a selected row always stands out more than a hovered one.
    pub const SELECTION: u32 = 0x2C466E;

    /// Text and icons on a selected row: the theme's selection_foreground, else its text, else black or white, whichever reaches 4.5:1 first.
    pub const ON_SELECTION: u32 = 0xEEF1F5;

    /// Quieter text on a selected row, such as its size and date: on-selection blended 25% toward selection, held to 4.5:1 on it.
    pub const ON_SELECTION_MUTED: u32 = 0xBEC6D3;

    /// The 3 px bar down a selected row's or place's edge, and the keyboard's outline on a selected row, so selection isn't told by colour alone: whichever of accent-mark and on-selection stands out more from selection, preferring one with 3:1 on the window too.
    pub const SELECTION_MARK: u32 = 0xEEF1F5;

    /// The row or place a drag is over: accent blended 45% into surface, moved toward surface until text, quieter text and a folder's icon stay readable on it.
    pub const DROP_TARGET: u32 = 0x262C34;

    /// Errors: a name that can't be used, a failed job's bar, an error notice's bar, Quick View's muted speaker. The theme's color1 (or red), moved toward the text until it has 4.5:1 on base, surface and hover.
    pub const DANGER: u32 = 0xE0727A;

    /// The label of a focused Delete, Empty Trash or Erase and Format button on its danger fill: black or white, whichever has more contrast.
    pub const ON_DANGER: u32 = 0x000000;

    /// Behind an error notice and a rename's problem: surface blended 16% toward danger, held so text, quieter text and danger stay at 4.5:1 on it.
    pub const DANGER_TINT: u32 = 0x312A2F;

    /// Behind a notice that only tells, such as a finished copy: surface blended 10% toward the accent, held so text and quieter text stay at 4.5:1 on it.
    pub const INFO_TINT: u32 = 0x272C35;

    /// The theme's color3 (or yellow). Derived, not drawn yet, so it isn't in the contrast list.
    pub const WARNING: u32 = 0xE5C07B;

    /// A plain button under the pointer (Cancel, Empty Trash, the chooser's filter): hover blended 8% toward the text (Colors::button_hover).
    pub const BUTTON_HOVER: u32 = 0x383A3E;

    /// Comments in Quick View's code: a text file in a language Gannet knows, or a Markdown code block that names one. The theme's bright black (color8), moved toward foreground until it reads at 4.5:1 on base and surface; without one, foreground blended 45% toward base, moved the same way.
    pub const SYNTAX_COMMENT: u32 = 0x8C8F93;

    /// Strings (and characters, raw strings, heredocs) in Quick View's code. The theme's green (color2), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_STRING: u32 = 0x98C379;

    /// Keywords in Quick View's code. The theme's magenta (color5), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_KEYWORD: u32 = 0xC678DD;

    /// Numbers in Quick View's code. The theme's yellow (color3, as warning), moved toward foreground until it reads at 4.5:1 on base and surface.
    pub const SYNTAX_NUMBER: u32 = 0xE5C07B;
}

/// Every word Gannet draws apart from a document's own fonts. Not a font name: fontconfig's monospace alias, the desktop's monospace font, which aliasOS's font menu (aliasos-font-set) sets, so Gannet matches the terminal, the bar and the launcher (crates/app/src/text.rs UI_FONT). Drawn unhinted.
pub const FONT_UI: &str = "monospace";

/// Font sizes in px, by group; `<NAME>_WEIGHT` is the weight (400 regular, 700 bold).
pub mod type_scale {
    /// Gannet's interface text (crates/app/src/text.rs UI_PX): one size for everything but a dialog's title. The weight is the font's regular unless it says otherwise.
    pub mod ui {
        /// Everything but a dialog's title: names, sizes, dates, menus, a dialog's message and fields, the status bar. In pixels at scale 1, times the window's scale.
        pub const BODY: f32 = 13.0;

        /// A dialog's title, the question it asks, in the bold of the ui family, on the dialog-line row its title always had. The message under it is body in muted (ALI-3175). Drawn as many times body's size as 16 is to 13, so it grows with the window's scale and with larger text.
        pub const DIALOG_TITLE: f32 = 16.0;
        pub const DIALOG_TITLE_WEIGHT: f32 = 700.0;
    }

    /// Quick View's documents (Markdown and text), in the desktop's sans, serif and monospace fonts (crates/app/src/docview.rs).
    pub mod doc {
        /// A document's paragraphs and lists.
        pub const BODY: f32 = 15.0;

        /// Code, and plain text files.
        pub const MONO: f32 = 13.5;

        /// A first-level heading.
        pub const HEADING_1: f32 = 24.0;

        /// A second-level heading.
        pub const HEADING_2: f32 = 20.0;

        /// Third-level headings and below.
        pub const HEADING_3: f32 = 17.0;
    }
}

/// Spacing, in px.
pub mod spacing {
    /// The scale's smallest step: a field's inset from its row's top and bottom, a highlight's inset with larger targets on, the gap under the toolbar before the path suggestions. Steps of the scale are paddings and gaps; sizes with a meaning of their own have their own tokens.
    pub const SPACE_2: f32 = 2.0;

    /// Between a sort arrow and its heading; a scroll bar thumb's gap from the edge; the Trash bar button's inset.
    pub const SPACE_3: f32 = 3.0;

    /// A menu's padding above its first item and around its highlights; the stack behind a drag of several; the gap before a job's progress bar.
    pub const SPACE_4: f32 = 4.0;

    /// The selection bar's inset from its row's top and bottom (twice it off the row's height).
    pub const SPACE_5: f32 = 5.0;

    /// A place's inset in the sidebar; the gap between an icon and its text in an error box; a toolbar button's highlight inset; a nav button's inset from the window's edge.
    pub const SPACE_6: f32 = 6.0;

    /// The path bar's and filter box's inset from the toolbar's top and bottom (twice it off the height); a place's gap to its right edge.
    pub const SPACE_7: f32 = 7.0;

    /// The common inset: a field's text, a menu's sides, a dialog's gaps between rows, the sidebar's top, a crumb's highlight inset.
    pub const SPACE_8: f32 = 8.0;

    /// Between the name column and the size column; a hint's inset in an empty field; Quick View's controls' inset; a ghost's icon inset.
    pub const SPACE_10: f32 = 10.0;

    /// A dialog's top and bottom padding and its buttons' inset; menu items' text inset; button labels' padding each side (twice it); the status bar's text inset; the scroll bar's room.
    pub const SPACE_12: f32 = 12.0;

    /// The list's and headings' inset from the left; the panel's text inset; the gap between crumbs; Empty Trash's label padding each side (twice it).
    pub const SPACE_14: f32 = 14.0;

    /// A dialog's side padding (twice it off its width); the gap between the size and date columns; a drag label's padding; Quick View's PDF page gap.
    pub const SPACE_16: f32 = 16.0;

    /// A bar button's label padding each side (twice it: Open, Cancel, Save) and the gap in Quick View's view for any file.
    pub const SPACE_18: f32 = 18.0;

    /// Room for a drag badge's count; between the rename dialog's columns.
    pub const SPACE_20: f32 = 20.0;

    /// A panel row's close icon from the row's right; room beside Open With's checkbox label.
    pub const SPACE_22: f32 = 22.0;

    /// A message's room in the list (centred, 12 each side); the space below a document's last line; a dialog field's label room.
    pub const SPACE_24: f32 = 24.0;

    /// Above each sidebar heading after the first (crates/app/src/app.rs SIDEBAR_GAP).
    pub const SIDEBAR_GAP: f32 = 10.0;

    /// The least a dialog keeps from each edge of the window (twice it off the window's size).
    pub const DIALOG_MARGIN: f32 = 12.0;

    /// How far in from the list's or sidebar's left a menu opened from the keyboard (Menu key, Shift+F10) appears.
    pub const MENU_OFFSET: f32 = 40.0;

    /// How far a submenu overlaps the menu it opens from, so its edge meets the end of the highlight on the item that opened it (the menu's padding) and the pointer crosses no gap. Its first item lines up with that item. It opens on the right, or on the left where the right has no room (ALI-3112).
    pub const SUBMENU_OVERLAP: f32 = 4.0;

    /// Quick View's documents: from the view's edges to the text (crates/app/src/docview.rs).
    pub const DOC_MARGIN: f32 = 20.0;

    /// Quick View's documents: each level of a list's indent.
    pub const DOC_INDENT: f32 = 22.0;

    /// Quick View's documents: a quote's indent, with its bar in it.
    pub const DOC_QUOTE: f32 = 16.0;
}

/// Corner radii, in px.
pub mod radius {
    /// Text fields, buttons, the crumbs', places' and toolbar buttons' highlights, the Trash bar's button, a drag's picture and label, Open With's rows.
    pub const CONTROL: f32 = 5.0;

    /// Menus and the path suggestions' popup.
    pub const MENU: f32 = 6.0;

    /// Dialogs.
    pub const DIALOG: f32 = 8.0;

    /// A menu's highlighted item and a hovered eject button.
    pub const HIGHLIGHT: f32 = 4.0;

    /// Checkboxes.
    pub const CHECK: f32 = 3.0;

    /// Quick View's Open button, in the view for any file (crates/app/src/preview.rs).
    pub const LARGE_BUTTON: f32 = 6.0;

    /// The rename dialog's thin scroll bar thumb.
    pub const SCROLL_THUMB: f32 = 1.5;
}

/// Fixed sizes, in px.
pub mod size {
    /// The least a target measures each way: WCAG 2.2's enhanced target size. Back, Forward and Up always have it, panel rows' close buttons are this wide, dialog buttons and Quick View's Open (button-height), dialog fields and Open With's search (field-height), checkbox rows (check-target), menu items and path suggestions (menu-row) and Open With's apps (app-row) are this tall, and with larger targets on (settings: targets = "large") every row, button and field grows to it (crates/app/src/app.rs TARGET, App::target). Empty Trash takes clicks across the Trash bar's full height, which is this.
    pub const TARGET: f32 = 44.0;

    /// Lines between parts of the window and a field's or dialog's outline: one device pixel at any scale, so it's drawn unscaled (crates/app/src/app.rs HAIRLINE).
    pub const HAIRLINE: f32 = 1.0;

    /// A drag picture's edge and an emblem's ring, scaled with the window.
    pub const BORDER_WIDTH: f32 = 1.0;

    /// The keyboard's outline on a row, a place or a checkbox's label: WCAG 2.2's 2 px focus indicator.
    pub const FOCUS_OUTLINE: f32 = 2.0;

    /// The bar down a selected row's, place's or menu item's left edge, in selection-mark, so selection isn't told by colour alone.
    pub const SELECTION_BAR: f32 = 3.0;

    /// The bar down a notice's left edge: danger for an error, accent for one that only tells.
    pub const NOTICE_BAR: f32 = 3.0;

    /// A text field's caret's width, at least one device pixel.
    pub const CARET: f32 = 1.0;

    /// The pin line's width is the sidebar's less this (and the scroll bar's room): 8 px in from the left, 9 from the right.
    pub const PIN_LINE_TRIM: f32 = 17.0;

    /// The line where a pin would land among the pinned places, at least 2 device pixels.
    pub const DROP_LINE: f32 = 2.0;

    /// The toolbar's height: Back, Forward, Up, the crumbs or path bar, and the filter box.
    pub const TOOLBAR: f32 = 44.0;

    /// The Trash's bar under the toolbar, with Empty Trash.
    pub const TRASH_BAR: f32 = 44.0;

    /// The bar of tabs over the list, which shows from the second tab. A tab, its close button, the new tab button and the arrows are each this tall.
    pub const TAB_BAR: f32 = 44.0;

    /// The narrowest a tab gets. When all of them don't fit even so, the bar scrolls.
    pub const TAB_MIN_WIDTH: f32 = 120.0;

    /// How wide a tab is when there's room.
    pub const TAB_MAX_WIDTH: f32 = 200.0;

    /// The status bar's height.
    pub const STATUS_BAR: f32 = 26.0;

    /// A file chooser's bottom bar as if its controls were bar-control tall. Its name field, file type button, Open and Cancel are button-height tall, which adds what they have over bar-control.
    pub const CHOOSER_BAR: f32 = 54.0;

    /// What a bottom bar's sizes are worked out as if its controls were: chooser-bar, open-with-bar and open-with-bar-always. The controls themselves are button-height and field-height, which add what they have over this.
    pub const BAR_CONTROL: f32 = 32.0;

    /// The sidebar's width, at most a third of the window.
    pub const SIDEBAR: f32 = 190.0;

    /// The preview pane's width until it's dragged to another (crates/app/src/preview/pane.rs).
    pub const PANE_WIDTH: f32 = 320.0;

    /// The narrowest the preview pane gets. With less room than this beside the list, it hides.
    pub const PANE_MIN_WIDTH: f32 = 220.0;

    /// The least of the list the preview pane leaves.
    pub const PANE_LIST_MIN: f32 = 240.0;

    /// How much of the line between the list and the preview pane can be pressed to drag it: pane-grip-left over the list, the rest in the pane's own margin.
    pub const PANE_GRIP: f32 = 20.0;

    /// The part of pane-grip that's over the list.
    pub const PANE_GRIP_LEFT: f32 = 4.0;

    /// A line of the preview pane's details: Type, Size and so on.
    pub const PANE_ROW: f32 = 22.0;

    /// From the start of a detail's label in the preview pane to its value.
    pub const PANE_LABEL: f32 = 100.0;

    /// The icon in the preview pane of a file with no picture, or a folder: six times the icons' grid, so it's sharp.
    pub const PANE_ICON: f32 = 96.0;

    /// Beside the preview pane, a list narrower than this leaves out Modified, which the pane shows.
    pub const PANE_DATE_FROM: f32 = 420.0;

    /// Beside the preview pane, a list narrower than this leaves out Size as well.
    pub const PANE_SIZE_FROM: f32 = 300.0;

    /// The column headings' height (Name, Size, Modified).
    pub const HEADER: f32 = 28.0;

    /// A file's row in the list.
    pub const ROW: f32 = 26.0;

    /// A place's row in the sidebar.
    pub const PLACE_ROW: f32 = 30.0;

    /// A row of the panel above the status bar: a job under way or a notice.
    pub const PANEL_ROW: f32 = 30.0;

    /// The Trash bar's Empty Trash and a gone folder's buttons, as drawn: each takes clicks over target's 44 px around it. What dialog-height and rename-many-fixed are worked out as if a dialog's fields and buttons were: button-height and field-height add what they have over this.
    pub const CONTROL_HEIGHT: f32 = 30.0;

    /// A dialog's buttons (questions, conflicts, Format, Connect to Server, Rename many), the buttons and name field in the chooser's and Open With's bottom bars, and Quick View's Open button: target's 44 px, so larger targets don't grow them (ALI-2665, ALI-2669).
    pub const BUTTON_HEIGHT: f32 = 44.0;

    /// A dialog's text fields (Rename many's Find and Replace, Connect to Server's and a share's sign-in fields, Format's label, a drive's passphrase) and Open With's search field: target's 44 px, so larger targets don't grow them (ALI-2669).
    pub const FIELD_HEIGHT: f32 = 44.0;

    /// A checkbox row (a conflict's Do the same for the rest, Remember password, Open With's Always use this app): target's 44 px, so larger targets don't grow it. The whole row takes the click; the box is checkbox-sized in its middle (ALI-2669).
    pub const CHECK_TARGET: f32 = 44.0;

    /// What dialog-height is worked out as if a conflict's checkbox row, or the passphrase field in its place, were: check-target, or field-height for the passphrase, adds what it has over this.
    pub const CHECK_ROW: f32 = 24.0;

    /// A menu item and a path suggestion: target's 44 px, so larger targets don't grow them. A menu or the suggestions taller than the window scroll (ALI-2665).
    pub const MENU_ROW: f32 = 44.0;

    /// The strip at a scrolled menu's or the path suggestions' top or bottom edge with an arrow (icon, in muted on surface) saying there's more that way, and a hairline (border) on its side towards the items. It covers the item under it, which takes no clicks there.
    pub const MENU_SCROLL_CUE: f32 = 20.0;

    /// The room a separator takes between two groups of a menu's items: a hairline (border) across the items' text inset, with 4 px each side (ALI-3112). It takes no clicks, and the keyboard passes over it.
    pub const MENU_SEPARATOR: f32 = 9.0;

    /// A heading row in Open With's list (Recommended, Other apps).
    pub const HEADING_ROW: f32 = 28.0;

    /// An app's row in Open With's list: target's 44 px, so larger targets don't grow it. The list scrolls (ALI-2669).
    pub const APP_ROW: f32 = 44.0;

    /// What open-with-bar-always is worked out as if the "Always use this app" row were: the row is check-target tall, which adds what it has over this.
    pub const ALWAYS_ROW: f32 = 28.0;

    /// Open With's bottom bar with only its buttons, as if they were bar-control tall: button-height adds what it has over that.
    pub const OPEN_WITH_BAR: f32 = 60.0;

    /// Open With's bottom bar with the "Always use this app" row above its buttons, as if they were bar-control tall and the row always-row: button-height, and check-target on the row, add to it.
    pub const OPEN_WITH_BAR_ALWAYS: f32 = 96.0;

    /// A sidebar heading's height, like Devices (crates/app/src/app.rs SIDEBAR_HEADING).
    pub const SIDEBAR_HEADING: f32 = 24.0;

    /// The eject button drawn at a place's right; it takes clicks over target's width.
    pub const SMALL_BUTTON: f32 = 26.0;

    /// The Size column's width.
    pub const SIZE_COLUMN: f32 = 90.0;

    /// The Modified (Deleted, Used) column's width.
    pub const DATE_COLUMN: f32 = 130.0;

    /// Where a row's name starts, from the list's left: the icon's inset (space-14), the icon and a gap.
    pub const NAME_INSET: f32 = 38.0;

    /// Where a place's name starts, from its row's left.
    pub const PLACE_NAME_INSET: f32 = 32.0;

    /// Where the name starts in a drag's picture, from its left.
    pub const GHOST_NAME_INSET: f32 = 34.0;

    /// A drag's picture's width beyond its name: the icon, its gaps and the padding.
    pub const GHOST_ROOM: f32 = 52.0;

    /// The narrowest a drag's picture gets.
    pub const GHOST_MIN_WIDTH: f32 = 120.0;

    /// The widest a drag's picture gets.
    pub const GHOST_MAX_WIDTH: f32 = 320.0;

    /// The pill with the count on a drag of several.
    pub const BADGE_HEIGHT: f32 = 18.0;

    /// A drag's label (Move to Documents, Copy here) and its picture's height.
    pub const DRAG_LABEL: f32 = 26.0;

    /// The widest a drag's label gets.
    pub const DRAG_LABEL_MAX: f32 = 420.0;

    /// The widest a line of a tooltip gets, beside a button. Over a cut name it can reach the window's edge.
    pub const TOOLTIP_MAX: f32 = 420.0;

    /// A line of a tooltip (crates/app/src/tooltip.rs).
    pub const TOOLTIP_LINE: f32 = 20.0;

    /// How far Gannet's drag picture reaches below the pointer, so a label goes under it (crates/app/src/app.rs GANNET_PICTURE).
    pub const DRAG_PICTURE: f32 = 44.0;

    /// How far another app's drag picture is taken to reach below the pointer; clears Nautilus's 64 px stack of icons (crates/app/src/app.rs OTHER_APP_PICTURE).
    pub const OTHER_DRAG_PICTURE: f32 = 84.0;

    /// Icons: in rows, places, the toolbar, menus, Quick View's controls, and the grid the file's big icon is a multiple of.
    pub const ICON: f32 = 16.0;

    /// A row's thumbnail, square: a little bigger than the 16 px icon it replaces, in a 26 px row (crates/app/src/app.rs THUMBNAIL_PX).
    pub const THUMBNAIL: f32 = 20.0;

    /// The close icon on panel rows and the chooser's filter arrow.
    pub const ICON_SMALL: f32 = 12.0;

    /// The arrow between crumbs.
    pub const CRUMB_ARROW: f32 = 10.0;

    /// The arrow beside the column the list is sorted by.
    pub const SORT_ARROW: f32 = 14.0;

    /// A checkbox's box.
    pub const CHECKBOX: f32 = 14.0;

    /// A choice's round button among others, like the format dialog's formats: its outline.
    pub const RADIO: f32 = 14.0;

    /// The dot in the round button of the choice picked.
    pub const RADIO_DOT: f32 = 6.0;

    /// The small mark on a file's icon (a link).
    pub const EMBLEM: f32 = 12.0;

    /// The thinnest an icon's stroke gets, in device pixels, so chevrons drawn at 10 or 14 px don't fade (crates/app/src/icons.rs).
    pub const ICON_STROKE_MIN: f32 = 1.25;

    /// A scroll bar thumb's width in the list and the sidebar.
    pub const SCROLLBAR: f32 = 5.0;

    /// The strip at the list's or sidebar's right that grabs the scroll bar, and the room the list keeps for it.
    pub const SCROLLBAR_ROOM: f32 = 12.0;

    /// What the sidebar's places give up at their right while its scroll bar shows.
    pub const SIDEBAR_SCROLLBAR_ROOM: f32 = 6.0;

    /// The shortest a scroll bar thumb gets, in the list and in Quick View's documents.
    pub const SCROLL_THUMB_MIN: f32 = 24.0;

    /// The rename dialog's list's scroll bar width.
    pub const THIN_SCROLLBAR: f32 = 3.0;

    /// The shortest the rename dialog's scroll bar thumb gets.
    pub const THIN_SCROLL_THUMB_MIN: f32 = 16.0;

    /// A job's progress bar's width.
    pub const PROGRESS_WIDTH: f32 = 200.0;

    /// A job's progress bar's height.
    pub const PROGRESS_HEIGHT: f32 = 6.0;

    /// The line a message in an empty list sits in, a third of the way down (This folder is empty).
    pub const MESSAGE_LINE: f32 = 30.0;

    /// The new folder's name field in an empty folder.
    pub const NEW_FOLDER_FIELD: f32 = 300.0;

    /// The least room a rename's error box takes.
    pub const NAME_FIELD_MIN: f32 = 360.0;

    /// The narrowest the Location column (Trash, Recent, search) gets before it's dropped.
    pub const ORIGIN_MIN: f32 = 60.0;

    /// The widest the Location column gets: two fifths of the room, at most this.
    pub const ORIGIN_MAX: f32 = 320.0;

    /// The filter box's width in the toolbar.
    pub const FILTER_WIDTH: f32 = 220.0;

    /// The narrowest the path bar's suggestions get.
    pub const SUGGEST_MIN_WIDTH: f32 = 320.0;

    /// A menu's width, or the list menu's wider where a row's name, Delete for good's alert icon (icon, after a space-8 gap), a space-16 gap and its shortcut need more, as in a wider font (ALI-3112).
    pub const MENU_WIDTH: f32 = 250.0;

    /// The width of a submenu opened from a menu's item: the list menu's Sort by (Name, Size, Modified or Date deleted), with a check mark before the current one and the shortcut at the right, wider where a row needs it as menu-width is (ALI-3112).
    pub const SUBMENU_WIDTH: f32 = 200.0;

    /// A question's dialog width (Delete, Empty Trash, Replace).
    pub const DIALOG_WIDTH: f32 = 520.0;

    /// A question's dialog height as if its buttons were control-height tall and a conflict's line above them check-row: button-height, and check-target or field-height on that line, add to it.
    pub const DIALOG_HEIGHT: f32 = 170.0;

    /// The Connect to Server dialog's and a share's password dialog's width.
    pub const SERVER_DIALOG_WIDTH: f32 = 560.0;

    /// A line of a dialog's text, and its title's row: the title is dialog-title, the lines under it body.
    pub const DIALOG_LINE: f32 = 26.0;

    /// A dialog's field label column (Find, Replace with, User, Password).
    pub const FORM_LABEL: f32 = 104.0;

    /// The Format dialog's width (crates/app/src/format_drive.rs).
    pub const FORMAT_DIALOG_WIDTH: f32 = 560.0;

    /// A format's row in the Format dialog: its name, and what it's for under it. A 44 px target.
    pub const FORMAT_OPTION_ROW: f32 = 44.0;

    /// The Rename many dialog's width.
    pub const RENAME_MANY_WIDTH: f32 = 680.0;

    /// The Rename many dialog's height apart from its list of names, with control-height fields and buttons: button-height and field-height add to it.
    pub const RENAME_MANY_FIXED: f32 = 228.0;

    /// The tallest the Rename many dialog gets.
    pub const RENAME_MANY_MAX_HEIGHT: f32 = 560.0;

    /// A name's row in the Rename many dialog.
    pub const RENAME_ROW: f32 = 24.0;

    /// The Rename many dialog's column headings (Now, After).
    pub const RENAME_HEADINGS: f32 = 22.0;

    /// The narrowest a bottom bar's button gets (Open, Save, Cancel).
    pub const BUTTON_MIN_WIDTH: f32 = 92.0;

    /// The chooser's file type button's width beyond its widest label: padding and the arrow.
    pub const CHOOSER_FILTER_ROOM: f32 = 44.0;

    /// The narrowest the chooser's file type button gets.
    pub const CHOOSER_FILTER_MIN: f32 = 120.0;

    /// The widest the chooser's file type button gets.
    pub const CHOOSER_FILTER_MAX: f32 = 260.0;

    /// The narrowest the chooser's name field gets.
    pub const CHOOSER_NAME_MIN: f32 = 80.0;

    /// The widest the chooser's name field gets.
    pub const CHOOSER_NAME_MAX: f32 = 520.0;

    /// Quick View's title bar (crates/app/src/preview.rs TITLE_H).
    pub const PREVIEW_TITLE: f32 = 38.0;

    /// Quick View's controls bar under a video or song, before larger targets grow it (crates/app/src/preview.rs FOOT_H).
    pub const PREVIEW_FOOT: f32 = 32.0;

    /// Quick View's volume bar.
    pub const VOLUME_WIDTH: f32 = 70.0;

    /// Room for Quick View's time (1:23 / 4:56) before the seek bar.
    pub const TIME_WIDTH: f32 = 104.0;

    /// Quick View's seek and volume bars' thickness, at least 2 device pixels.
    pub const SEEK_TRACK: f32 = 4.0;

    /// The round handle on Quick View's seek and volume bars.
    pub const SEEK_KNOB: f32 = 10.0;

    /// The smallest the big icon in Quick View's view for any file gets.
    pub const INFO_ICON_MIN: f32 = 48.0;

    /// The largest the big icon gets.
    pub const INFO_ICON_MAX: f32 = 256.0;

    /// A line of text under the big icon (its type, then size and date).
    pub const INFO_LINE: f32 = 24.0;

    /// The Open button's width under the big icon. It's button-height tall.
    pub const INFO_OPEN_WIDTH: f32 = 104.0;

    /// A document's line height before its fonts are found, for scrolling by lines.
    pub const DOC_LINE_FALLBACK: f32 = 20.0;

    /// Quick View's documents: a quote's bar, at least one device pixel.
    pub const QUOTE_BAR: f32 = 3.0;

    /// Quick View's documents: a horizontal rule and table lines, at least one device pixel.
    pub const RULE: f32 = 1.0;

    /// Quick View's text: how far a selection reaches past a line's end to show it takes the line break, at least 2 device pixels.
    pub const LINE_END_MARK: f32 = 6.0;

    /// Quick View's caret in caret mode (F7), at least 2 device pixels: it doesn't blink, so it's twice a text field's caret to be found at a glance. Drawn in foreground on the background and in on-selection on the selection; at the selection's edge, half in each, so each half has its own background's contrast.
    pub const DOC_CARET: f32 = 2.0;

    /// Quick View's documents: the scroll bar's width, at least 2 device pixels.
    pub const DOC_SCROLLBAR: f32 = 4.0;

    /// The smallest a Gannet window gets (crates/app/src/wl.rs MIN_SIZE).
    pub const MIN_WINDOW_WIDTH: f32 = 480.0;

    /// The smallest a Gannet window gets (crates/app/src/wl.rs MIN_SIZE).
    pub const MIN_WINDOW_HEIGHT: f32 = 320.0;

    /// A file chooser window's width when it opens (crates/app/src/chooser.rs SIZE).
    pub const CHOOSER_WIDTH: f32 = 980.0;

    /// A file chooser window's height when it opens.
    pub const CHOOSER_HEIGHT: f32 = 640.0;

    /// The Open With window's width (crates/app/src/openwith.rs SIZE).
    pub const OPEN_WITH_WIDTH: f32 = 520.0;

    /// The Open With window's height.
    pub const OPEN_WITH_HEIGHT: f32 = 560.0;
}

/// Durations, and easings as cubic Béziers `[x1, y1, x2, y2]`.
pub mod motion {
    use std::time::Duration;

    /// Two clicks this close together are a double-click: in the list, in Open With and in Quick View (crates/app/src/app.rs DOUBLE_CLICK).
    pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

    /// After a dialog opens, how long Enter and clicks are ignored, so a key or click meant for what was there before doesn't answer it.
    pub const DIALOG_GUARD: Duration = Duration::from_millis(400);

    /// A pause this long between letters starts a new type-ahead search in the list.
    pub const TYPE_AHEAD_RESET: Duration = Duration::from_millis(900);

    /// How long the pointer rests on an icon or a cut name before its tooltip shows, the same as the aliasOS bar's. While one is up, the next shows at once.
    pub const TOOLTIP_AFTER: Duration = Duration::from_millis(400);

    /// A copy, move or delete shows in the panel only once it has run this long, so quick ones never flicker.
    pub const JOB_SHOW_AFTER: Duration = Duration::from_millis(200);

    /// After going to a folder, how long drawing waits for its first rows, so the old folder doesn't flash empty.
    pub const HOLD_FOR_LOAD: Duration = Duration::from_millis(16);

    /// Preview pane: how long the last picture stays up while the next is read, before a small blurry one or Loading takes its place. Long enough for most photos to come sharp, and too short to feel like a wait (crates/app/src/preview/pane.rs HOLD).
    pub const PANE_HOLD: Duration = Duration::from_millis(100);

    /// Quick View: a file arriving this fast never shows its thumbnail first (crates/app/src/preview.rs THUMBNAIL_AFTER).
    pub const THUMBNAIL_AFTER: Duration = Duration::from_millis(30);

    /// Quick View: how long before "Loading" shows, so it never blinks.
    pub const LOADING_AFTER: Duration = Duration::from_millis(120);

    /// Quick View: holding an arrow runs through files; only stopping on one this long starts its preview.
    pub const MOVE_SETTLE: Duration = Duration::from_millis(40);
}

/// Unitless multiples.
pub mod scale {
    /// How strongly the rubber band (a drag across empty space to select) tints what's under it with accent: 48 of 255, under its accent-mark outline (crates/app/src/paint.rs).
    pub const BAND_TINT: f32 = 48.0;
}

/// The colours of every theme aliasOS ships, as its colors.toml gives them (aliasproject/aliasos, themes/*/colors.toml, at c3e9f60), with only the keys Gannet reads. Gannet derives its colour roles from these at run time; a test in crates/core/src/theme.rs checks that what it derives matches each theme's tokens above, so the contrast list checks what's really drawn. A new aliasOS theme needs a row here, a theme above, and a line in that test.
pub mod shipped_themes {
    /// One row of the table.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Row {
        /// The row's name in tokens.json.
        pub name: &'static str,
        /// background.
        pub background: &'static str,
        /// foreground.
        pub foreground: &'static str,
        /// accent.
        pub accent: &'static str,
        /// selection_background, or selection where the theme names it so. Empty where the theme gives none.
        pub selection: &'static str,
        /// selection_foreground. Empty where the theme gives none.
        pub selection_foreground: &'static str,
        /// color1, or red where the theme names its colours.
        pub danger: &'static str,
        /// color3, or yellow where the theme names its colours.
        pub warning: &'static str,
        /// color2, or green where the theme names its colours: the seed for syntax-string.
        pub string: &'static str,
        /// color5, or magenta where the theme names its colours: the seed for syntax-keyword.
        pub keyword: &'static str,
        /// color8, or bright_black where the theme names its colours: the seed for syntax-comment. Empty where the theme gives none.
        pub comment: &'static str,
        /// mode = "dark" or "light" where the theme says outright. Empty where it doesn't.
        pub mode: &'static str,
    }

    /// themes/aliasos/colors.toml.
    pub const ALIASOS: Row = Row {
        name: "aliasos",
        background: "#131A1F",
        foreground: "#D8DDE0",
        accent: "#7F96A1",
        selection: "#1B2328",
        selection_foreground: "#D8DDE0",
        danger: "#B9827B",
        warning: "#C8B893",
        string: "#93A58D",
        keyword: "#A398AA",
        comment: "#46525A",
        mode: "",
    };

    /// themes/aliasos-amber/colors.toml.
    pub const ALIASOS_AMBER: Row = Row {
        name: "aliasos-amber",
        background: "#14100C",
        foreground: "#E6DFD3",
        accent: "#E0B36A",
        selection: "#261F17",
        selection_foreground: "#E6DFD3",
        danger: "#C97B72",
        warning: "#D3BD8E",
        string: "#93A986",
        keyword: "#AC9BB0",
        comment: "#5A4B3A",
        mode: "",
    };

    /// themes/aliasos-azure/colors.toml.
    pub const ALIASOS_AZURE: Row = Row {
        name: "aliasos-azure",
        background: "#06121A",
        foreground: "#DCE2E6",
        accent: "#5E9AC4",
        selection: "#11222E",
        selection_foreground: "#DCE2E6",
        danger: "#C97B72",
        warning: "#D3BD8E",
        string: "#93A986",
        keyword: "#AC9BB0",
        comment: "#32485A",
        mode: "",
    };

    /// themes/aliasos-teal/colors.toml.
    pub const ALIASOS_TEAL: Row = Row {
        name: "aliasos-teal",
        background: "#06161A",
        foreground: "#DCE2E6",
        accent: "#5EC4B6",
        selection: "#11282E",
        selection_foreground: "#DCE2E6",
        danger: "#C97B72",
        warning: "#D3BD8E",
        string: "#93A986",
        keyword: "#AC9BB0",
        comment: "#32505A",
        mode: "",
    };

    /// themes/ayu-dark/colors.toml.
    pub const AYU_DARK: Row = Row {
        name: "ayu-dark",
        background: "#0b0e14",
        foreground: "#bfbdb6",
        accent: "#53bdfa",
        selection: "#1b3a5b",
        selection_foreground: "",
        danger: "#ea6c73",
        warning: "#f9af4f",
        string: "#7fd962",
        keyword: "#cda1fa",
        comment: "#686868",
        mode: "",
    };

    /// themes/last-horizon/colors.toml.
    pub const LAST_HORIZON: Row = Row {
        name: "last-horizon",
        background: "#0c0b0c",
        foreground: "#FAFCFB",
        accent: "#b59790",
        selection: "#584e51",
        selection_foreground: "",
        danger: "#c38b7b",
        warning: "#6B5E73",
        string: "#87a9b0",
        keyword: "#c4d8e2",
        comment: "",
        mode: "dark",
    };

    /// themes/matte-black/colors.toml.
    pub const MATTE_BLACK: Row = Row {
        name: "matte-black",
        background: "#121212",
        foreground: "#bebebe",
        accent: "#e68e0d",
        selection: "#333333",
        selection_foreground: "#bebebe",
        danger: "#D35F5F",
        warning: "#b91c1c",
        string: "#FFC107",
        keyword: "#D35F5F",
        comment: "#8a8a8d",
        mode: "",
    };

    /// themes/osaka-jade/colors.toml.
    pub const OSAKA_JADE: Row = Row {
        name: "osaka-jade",
        background: "#111c18",
        foreground: "#C1C497",
        accent: "#509475",
        selection: "#C1C497",
        selection_foreground: "#111C18",
        danger: "#FF5345",
        warning: "#459451",
        string: "#549e6a",
        keyword: "#D2689C",
        comment: "#53685B",
        mode: "",
    };

    /// themes/retro-82/colors.toml.
    pub const RETRO_82: Row = Row {
        name: "retro-82",
        background: "#05182e",
        foreground: "#f6dcac",
        accent: "#faa968",
        selection: "#134e5a",
        selection_foreground: "",
        danger: "#f85525",
        warning: "#e97b3c",
        string: "#028391",
        keyword: "#3f8f8a",
        comment: "",
        mode: "dark",
    };

    /// Every row, in tokens.json's order.
    pub const ALL: [Row; 9] = [
        ALIASOS,
        ALIASOS_AMBER,
        ALIASOS_AZURE,
        ALIASOS_TEAL,
        AYU_DARK,
        LAST_HORIZON,
        MATTE_BLACK,
        OSAKA_JADE,
        RETRO_82,
    ];
}
