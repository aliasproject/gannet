//! The options, each giving a line's level and each character's, after rule L1.

/// Gannet's own code, which takes this from `gannet_core`.
#[cfg(feature = "ours")]
#[path = "../../../crates/app/src/bidi.rs"]
pub mod ours;
#[cfg(feature = "ours")]
#[path = "../../../crates/core/src/bidi.rs"]
pub mod bidi;
#[cfg(feature = "ours")]
extern crate self as gannet_core;
pub mod digest;

/// The `unicode-bidi` crate, with its own Unicode data.
#[cfg(feature = "crate")]
pub fn by_crate(text: &str, base: Option<u8>) -> (u8, Vec<u8>) {
    use unicode_bidi::{Level, ParagraphBidiInfo};
    let p = ParagraphBidiInfo::new(text, base.map(|b| Level::new(b).unwrap()));
    (p.paragraph_level.number(), p.reordered_levels_per_char(0..text.len()).iter().map(|l| l.number()).collect())
}

/// The `unicode-bidi` crate on swash's classes, which Gannet already carries, and its own brackets.
#[cfg(any(all(feature = "crate", feature = "ours"), feature = "crate-swash"))]
pub fn by_crate_on_swash(text: &str, base: Option<u8>) -> (u8, Vec<u8>) {
    use unicode_bidi::{Level, ParagraphBidiInfo};
    let p = ParagraphBidiInfo::new_with_data_source(&Swash, text, base.map(|b| Level::new(b).unwrap()));
    (p.paragraph_level.number(), p.reordered_levels_per_char(0..text.len()).iter().map(|l| l.number()).collect())
}

/// As Gannet takes it from swash, so the two options on swash's data have the same.
#[cfg(all(feature = "ours", any(feature = "crate", feature = "crate-swash")))]
use ours::class as swash_class;
#[cfg(all(feature = "crate-swash", not(feature = "ours")))]
fn swash_class(c: char) -> swash::text::BidiClass {
    swash::text::Codepoint::bidi_class(c)
}

#[cfg(any(all(feature = "crate", feature = "ours"), feature = "crate-swash"))]
struct Swash;

#[cfg(any(all(feature = "crate", feature = "ours"), feature = "crate-swash"))]
impl unicode_bidi::BidiDataSource for Swash {
    fn bidi_class(&self, c: char) -> unicode_bidi::BidiClass {
        use swash::text::BidiClass as S;
        use unicode_bidi::BidiClass as U;
        match swash_class(c) {
            S::AL => U::AL,
            S::AN => U::AN,
            S::B => U::B,
            S::BN => U::BN,
            S::CS => U::CS,
            S::EN => U::EN,
            S::ES => U::ES,
            S::ET => U::ET,
            S::FSI => U::FSI,
            S::L => U::L,
            S::LRE => U::LRE,
            S::LRI => U::LRI,
            S::LRO => U::LRO,
            S::NSM => U::NSM,
            S::ON => U::ON,
            S::PDF => U::PDF,
            S::PDI => U::PDI,
            S::R => U::R,
            S::RLE => U::RLE,
            S::RLI => U::RLI,
            S::RLO => U::RLO,
            S::S => U::S,
            S::WS => U::WS,
        }
    }
}

#[cfg(feature = "ours")]
pub fn by_ours(text: &str, base: Option<u8>) -> (u8, Vec<u8>) {
    let chars: Vec<char> = text.chars().collect();
    ours::levels(&chars, base)
}
