//! The order of a line that has right-to-left text in it, by the Unicode bidirectional algorithm:
//! https://www.unicode.org/reports/tr9/, which names the rules (P2, X1, W1 and so on).
//!
//! Gannet's own, on the Unicode data swash has anyway. `bench/bidi` compared it with the
//! `unicode-bidi` crate and checks it against all of Unicode's tests; see bench/README.md.
//! Only a line with a right-to-left letter comes here (`gannet_core::bidi::has_rtl`).

use swash::text::BidiClass::{self, *};
use swash::text::{BracketType, Codepoint, Script};

/// The level of a character rule X9 takes out.
pub const REMOVED: u8 = u8::MAX;
/// How deep embeddings and isolates go (BD2).
const MAX_DEPTH: u8 = 125;

fn is_initiator(c: BidiClass) -> bool {
    matches!(c, LRI | RLI | FSI)
}

fn is_removed(c: BidiClass) -> bool {
    matches!(c, RLE | LRE | RLO | LRO | PDF | BN)
}

/// P2 and P3: the level the first strong character from `from` gives, up to the PDI that
/// closes it when `isolate`.
fn first_strong(cs: &[BidiClass], isolate: bool) -> u8 {
    let mut depth = 0;
    for &c in cs {
        match c {
            LRI | RLI | FSI => depth += 1,
            PDI if depth > 0 => depth -= 1,
            PDI if isolate => return 0,
            L if depth == 0 => return 0,
            R | AL if depth == 0 => return 1,
            _ => {}
        }
    }
    0
}

/// A character's class. swash's data is Unicode 13's. One added since takes the class Unicode 17
/// gives it, or that it sets aside for the block, so a name with a newer emoji or Arabic letter
/// is ordered right too. The accents added to scripts read from left to right are taken as
/// letters, which puts them in the same place.
pub fn class(c: char) -> BidiClass {
    let class = c.bidi_class();
    if class != L || (c as u32) < 0x590 || c.script() != Script::Unknown {
        return class;
    }
    match c as u32 {
        0x890..=0x891 | 0x10d40..=0x10d49 => AN,
        0x897..=0x89f | 0x8ca..=0x8d2 | 0x10d69..=0x10d6d | 0x10efa..=0x10eff | 0x10f82..=0x10f85 => NSM,
        0x180f | 0x1ac1..=0x1aeb | 0x1dfa | 0x1cf00..=0x1cf46 => NSM,
        0x20c0..=0x20c1 => ET,
        0x1ccf0..=0x1ccf9 => EN,
        0x2427..=0x2429 | 0x2b96 | 0x2e53..=0x2e5d | 0x2ffc..=0x2fff | 0x31e4..=0x31ef => ON,
        0xfbc3..=0xfbd2 | 0xfd40..=0xfd4f | 0xfd90..=0xfd91 | 0xfdc8..=0xfdcf | 0xfdfe..=0xfdff => ON,
        0x10d6e | 0x10ed0..=0x10ed8 | 0x1cc00..=0x1ceff | 0x1d1e9..=0x1d1ea => ON,
        // Emoji and other pictures.
        0x1f000..=0x1fbff => ON,
        0x600..=0x7bf | 0x860..=0x8ff | 0xfb50..=0xfdcf | 0xfdf0..=0xfdff | 0xfe70..=0xfeff => AL,
        0x10d00..=0x10d3f | 0x10ec0..=0x10eff | 0x10f30..=0x10f6f | 0x1ec70..=0x1ecbf | 0x1ed00..=0x1ed4f | 0x1ee00..=0x1eeff => AL,
        0x590..=0x8ff | 0xfb1d..=0xfb4f | 0x10800..=0x10fff | 0x1e800..=0x1efff => R,
        // Places for no character, and for more that only change the one before.
        0xfdd0..=0xfdef | 0xfff0..=0xffff | 0xe0000..=0xe0fff => BN,
        _ => L,
    }
}

/// The opening bracket of the pair `c` is in, and whether it's that one (BD14, BD15).
fn bracket(c: char) -> Option<(char, bool)> {
    // The two with a canonical equivalent count as that one.
    let c = match c {
        '\u{2329}' => '\u{3008}',
        '\u{232a}' => '\u{3009}',
        // swash doesn't find the openings of these two, or know the four pairs added since.
        '\u{298e}' => return Some(('\u{298f}', false)),
        '\u{2990}' => return Some(('\u{298d}', false)),
        '\u{2e55}'..='\u{2e5c}' => return mirror(c).map(|other| (c.min(other), c < other)),
        c => c,
    };
    match c.bracket_type() {
        BracketType::Open(_) => Some((c, true)),
        BracketType::Close(open) => Some((open, false)),
        BracketType::None => None,
    }
}

/// What `c` is drawn as in text read from right to left, if that's something else (L4).
pub fn mirror(c: char) -> Option<char> {
    match c {
        // Added since swash's data: each opening one, then its closing one.
        '\u{2e55}'..='\u{2e5c}' => char::from_u32(((c as u32 - 0x2e55) ^ 1) + 0x2e55),
        c => c.mirror(),
    }
}

/// The level of the whole line, and of each character after L1: odd ones read right to left.
/// `base` is the line's, or `None` for the first strong character to say. This is all of the
/// algorithm, as Unicode's tests ask for it; what Gannet draws goes through [`line`].
#[allow(dead_code)] // Only bench/bidi and the tests ask for it.
pub fn levels(chars: &[char], base: Option<u8>) -> (u8, Vec<u8>) {
    let classes: Vec<BidiClass> = chars.iter().map(|&c| class(c)).collect();
    resolve(&classes, base, |i| bracket(chars[i]))
}

/// Where each place in a line goes, left to right, from their levels (L2).
pub fn order(levels: &[u8]) -> Vec<usize> {
    let mut at: Vec<usize> = (0..levels.len()).collect();
    for l in (1..=levels.iter().copied().max().unwrap_or(0)).rev() {
        let mut k = 0;
        while k < at.len() {
            let from = k;
            while k < at.len() && levels[at[k]] >= l {
                k += 1;
            }
            at[from..k].reverse();
            k += 1;
        }
    }
    at
}

/// A line of text ready to draw, as Gannet orders it.
pub struct Line {
    /// The text, with any control a file's name holds as a mark that shows. Every character is
    /// where it was.
    pub text: String,
    /// The level of the whole line.
    pub base: u8,
    /// Each character's level, or [`REMOVED`] for what isn't drawn at all: the app's own marks
    /// around a name.
    pub levels: Vec<u8>,
}

/// Orders a line. A `name` is taken as it is, but for a path, where each folder's is ordered by
/// itself and the outermost is on the left: a name can't have a / in it. Anything else is words the app put together, where
/// each name, in “” or marked by [`gannet_core::bidi::isolate`], is ordered by itself, so it
/// looks as it does on its own and doesn't pull the words around it out of place.
pub fn line(text: &str, name: bool) -> Line {
    let chars: Vec<char> = text.chars().collect();
    let path = name && chars.contains(&'/');
    let parts = match name {
        true if path => folders(&chars),
        true => Vec::new(),
        false => parts(&chars),
    };
    // What the algorithm sees: the line, with an isolate around each part.
    let mut seen: Vec<(BidiClass, Option<usize>)> = Vec::with_capacity(chars.len() + 2 * parts.len());
    let mut shown = String::with_capacity(text.len());
    let mut part = parts.iter().peekable();
    for (i, &c) in chars.iter().enumerate() {
        if part.peek().is_some_and(|p| p.to == i) {
            seen.push((PDI, None));
            part.next();
        }
        if part.peek().is_some_and(|p| p.from == i) {
            seen.push((FSI, None));
        }
        let ours = parts.iter().any(|p| p.marks.contains(&Some(i)));
        let c = if gannet_core::bidi::is_control(c) && !ours { gannet_core::bidi::MARK } else { c };
        shown.push(c);
        if !ours {
            // A name can hold a line break, but it's one line all the same.
            let class = class(c);
            seen.push((if class == B { WS } else { class }, Some(i)));
        }
    }
    let classes: Vec<BidiClass> = seen.iter().map(|s| s.0).collect();
    let (base, got) = resolve(&classes, path.then_some(0), |k| seen[k].1.and_then(|i| bracket(chars[i])));
    let mut levels = vec![REMOVED; chars.len()];
    let mut last = base;
    for ((_, i), level) in seen.iter().zip(got) {
        let Some(i) = *i else { continue };
        // One X9 takes out, like the joiner in a Persian word, goes with the one before it.
        if level != REMOVED {
            last = level;
        }
        levels[i] = last;
    }
    Line { text: shown, base, levels }
}

/// A part of a line ordered by itself, in characters, and where its marks are if it has them.
struct Part {
    from: usize,
    to: usize,
    marks: [Option<usize>; 2],
}

/// The folders in a path.
fn folders(chars: &[char]) -> Vec<Part> {
    let mut from = 0;
    let parts = chars.split(|&c| c == '/').map(|f| {
        let part = Part { from, to: from + f.len(), marks: [None; 2] };
        from = part.to + 1;
        part
    });
    parts.filter(|p| p.from < p.to).collect()
}

/// Where the mark that closes the one at `at` is, if the one there is the app's. A name in “”
/// can have a ” and then marks of its own, which mustn't reach the words after it. What
/// [`gannet_core::bidi::isolate`] marks has no other control in it, so one from a name that isn't
/// closed is told apart by the next one, and by the quotes when there's no next one.
fn closes(chars: &[char], at: usize) -> Option<Option<usize>> {
    use gannet_core::bidi::{CLOSE, is_control};
    let rest = &chars[at + 1..];
    match rest.iter().position(|&c| is_control(c)) {
        Some(n) if rest[n] == CLOSE => {
            // From one name in “” to another takes in the words between them.
            let ends = rest[..n].iter().position(|&c| c == '”');
            let crosses = ends.is_some_and(|e| rest[e..n].contains(&'“'));
            (!crosses).then_some(Some(at + 1 + n))
        }
        Some(_) => None,
        // The rest of it is on the next line.
        None => (!chars[..at].contains(&'”')).then_some(None),
    }
}

/// The names in the app's words. A title or message is drawn a line at a time, so one can start
/// or end on another line. Names can have any of these characters in them too. The worst that
/// does is to order parts of the name by themselves, or two names in “” as one.
fn parts(chars: &[char]) -> Vec<Part> {
    use gannet_core::bidi::{CLOSE, OPEN};
    let mut out: Vec<Part> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let floor = out.last().map_or(0, |p| p.to);
        match chars[i] {
            OPEN => {
                let Some(end) = closes(chars, i) else {
                    i += 1;
                    continue;
                };
                let to = end.unwrap_or(chars.len());
                out.push(Part { from: i + 1, to, marks: [Some(i), end] });
                i = to;
            }
            // Opened on the line before. One in a name in “” still has its ” to come.
            CLOSE if !chars[i..].contains(&'”') => out.push(Part { from: floor, to: i, marks: [None, Some(i)] }),
            '“' => {
                // To the last one that closes it, so a name with its own is taken whole.
                let (mut depth, mut end) = (1, None);
                for (k, &c) in chars.iter().enumerate().skip(i + 1) {
                    match c {
                        '“' => depth += 1,
                        '”' => {
                            depth -= 1;
                            end = Some(k);
                        }
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                }
                let to = end.unwrap_or(chars.len());
                out.push(Part { from: i + 1, to, marks: [None; 2] });
                i = to;
            }
            // One more than was opened is the name's own, when there was a name before it.
            '”' => match out.last_mut().filter(|p| p.marks == [None; 2]) {
                Some(p) => p.to = i,
                None => out.push(Part { from: floor, to: i, marks: [None; 2] }),
            },
            _ => {}
        }
        i += 1;
    }
    out.retain(|p| p.from < p.to || p.marks != [None; 2]);
    out
}

/// [`levels`], from classes. `bracket` is asked about a character by its place.
fn resolve(orig: &[BidiClass], base: Option<u8>, bracket: impl Fn(usize) -> Option<(char, bool)>) -> (u8, Vec<u8>) {
    let para = base.unwrap_or_else(|| first_strong(orig, false));
    let mut cls = orig.to_vec();
    let mut lv = vec![para; orig.len()];
    // X1 to X8.
    let mut stack: Vec<(u8, Option<BidiClass>, bool)> = vec![(para, None, false)];
    let (mut over_iso, mut over_emb, mut valid_iso) = (0u32, 0u32, 0u32);
    for i in 0..orig.len() {
        let (level, over, _) = *stack.last().unwrap();
        let next = |rtl: bool| if rtl { (level + 1) | 1 } else { (level + 2) & !1 };
        match orig[i] {
            c @ (RLE | LRE | RLO | LRO) => {
                lv[i] = REMOVED;
                let n = next(matches!(c, RLE | RLO));
                if n <= MAX_DEPTH && over_iso == 0 && over_emb == 0 {
                    stack.push((n, match c { RLO => Some(R), LRO => Some(L), _ => None }, false));
                } else if over_iso == 0 {
                    over_emb += 1;
                }
            }
            c @ (RLI | LRI | FSI) => {
                lv[i] = level;
                if let Some(o) = over {
                    cls[i] = o;
                }
                let rtl = match c { RLI => true, LRI => false, _ => first_strong(&orig[i + 1..], true) == 1 };
                let n = next(rtl);
                if n <= MAX_DEPTH && over_iso == 0 && over_emb == 0 {
                    valid_iso += 1;
                    stack.push((n, None, true));
                } else {
                    over_iso += 1;
                }
            }
            PDI => {
                if over_iso > 0 {
                    over_iso -= 1;
                } else if valid_iso > 0 {
                    over_emb = 0;
                    while !stack.last().unwrap().2 {
                        stack.pop();
                    }
                    stack.pop();
                    valid_iso -= 1;
                }
                let (level, over, _) = *stack.last().unwrap();
                lv[i] = level;
                if let Some(o) = over {
                    cls[i] = o;
                }
            }
            PDF => {
                lv[i] = REMOVED;
                if over_iso > 0 {
                } else if over_emb > 0 {
                    over_emb -= 1;
                } else if !stack.last().unwrap().2 && stack.len() >= 2 {
                    stack.pop();
                }
            }
            BN => lv[i] = REMOVED,
            B => lv[i] = para,
            _ => {
                lv[i] = level;
                if let Some(o) = over {
                    cls[i] = o;
                }
            }
        }
    }
    // X10: the level runs, joined into isolating run sequences. `open` holds the sequences
    // waiting for the PDI that continues them.
    let mut seqs: Vec<Vec<usize>> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut cur: Option<(usize, u8)> = None;
    let mut last: Option<usize> = None;
    for i in (0..orig.len()).filter(|&i| lv[i] != REMOVED) {
        let after_initiator = last.is_some_and(|l| is_initiator(orig[l]));
        let same = cur.is_some_and(|(_, l)| l == lv[i]);
        let seq = if orig[i] == PDI && !open.is_empty() && matched(orig, i) {
            // Back to the sequence of the initiator it closes.
            open.pop().unwrap()
        } else if same && !(after_initiator && has_pdi(orig, last.unwrap())) {
            cur.unwrap().0
        } else {
            seqs.push(Vec::new());
            seqs.len() - 1
        };
        seqs[seq].push(i);
        if is_initiator(orig[i]) && has_pdi(orig, i) {
            open.push(seq);
        }
        cur = Some((seq, lv[i]));
        last = Some(i);
    }
    let kept = |i: &usize| lv[*i] != REMOVED;
    let bounds: Vec<(BidiClass, BidiClass)> = seqs
        .iter()
        .map(|s| {
            let (a, z) = (s[0], *s.last().unwrap());
            let l = lv[a];
            let before = (0..a).rev().find(kept).map_or(para, |i| lv[i]);
            let after = if is_initiator(orig[z]) && !has_pdi(orig, z) { para } else { (z + 1..orig.len()).find(kept).map_or(para, |i| lv[i]) };
            (dir(l.max(before)), dir(l.max(after)))
        })
        .collect();
    for (s, (sos, eos)) in seqs.iter().zip(bounds) {
        weak(s, &mut cls, sos);
        brackets(s, &mut cls, orig, sos, lv[s[0]], &bracket);
        neutral(s, &mut cls, sos, eos, lv[s[0]]);
        // I1 and I2.
        for &i in s {
            lv[i] += match (lv[i] & 1, cls[i]) {
                (0, R) => 1,
                (0, AN | EN) => 2,
                (1, L | AN | EN) => 1,
                _ => 0,
            };
        }
    }
    // L1.
    let mut trailing = true;
    for i in (0..orig.len()).rev() {
        match orig[i] {
            B | S => {
                lv[i] = para;
                trailing = true;
            }
            WS | LRI | RLI | FSI | PDI if trailing => lv[i] = para,
            c if is_removed(c) => {}
            _ => trailing = false,
        }
    }
    (para, lv)
}

fn dir(level: u8) -> BidiClass {
    if level & 1 == 1 { R } else { L }
}

/// Whether the isolate initiator at `i` has a PDI that closes it (BD9).
fn has_pdi(cs: &[BidiClass], i: usize) -> bool {
    let mut depth = 0;
    for &c in &cs[i + 1..] {
        match c {
            LRI | RLI | FSI => depth += 1,
            PDI if depth == 0 => return true,
            PDI => depth -= 1,
            _ => {}
        }
    }
    false
}

/// Whether the PDI at `i` closes an initiator.
fn matched(cs: &[BidiClass], i: usize) -> bool {
    let mut depth = 0;
    for &c in cs[..i].iter().rev() {
        match c {
            PDI => depth += 1,
            LRI | RLI | FSI if depth == 0 => return true,
            LRI | RLI | FSI => depth -= 1,
            _ => {}
        }
    }
    false
}

/// W1 to W7.
fn weak(s: &[usize], cls: &mut [BidiClass], sos: BidiClass) {
    let mut prev = sos;
    let mut strong = sos;
    for &i in s {
        if cls[i] == NSM {
            cls[i] = if is_initiator(prev) || prev == PDI { ON } else { prev };
        }
        prev = cls[i];
        match cls[i] {
            R | L | AL => strong = cls[i],
            EN if strong == AL => cls[i] = AN,
            _ => {}
        }
    }
    for &i in s {
        if cls[i] == AL {
            cls[i] = R;
        }
    }
    for k in 1..s.len().saturating_sub(1) {
        let (a, b, c) = (cls[s[k - 1]], cls[s[k]], cls[s[k + 1]]);
        if a == c && ((b == ES && a == EN) || (b == CS && matches!(a, EN | AN))) {
            cls[s[k]] = a;
        }
    }
    let mut k = 0;
    while k < s.len() {
        if cls[s[k]] != ET {
            k += 1;
            continue;
        }
        let from = k;
        while k < s.len() && cls[s[k]] == ET {
            k += 1;
        }
        if (from > 0 && cls[s[from - 1]] == EN) || (k < s.len() && cls[s[k]] == EN) {
            s[from..k].iter().for_each(|&i| cls[i] = EN);
        }
    }
    let mut strong = sos;
    for &i in s {
        match cls[i] {
            ET | ES | CS => cls[i] = ON,
            R | L => strong = cls[i],
            EN if strong == L => cls[i] = L,
            _ => {}
        }
    }
}

/// A resolved class as N0 to N2 see it: numbers count as R.
fn strong(c: BidiClass) -> Option<BidiClass> {
    match c {
        L => Some(L),
        R | EN | AN => Some(R),
        _ => None,
    }
}

/// N0.
fn brackets(s: &[usize], cls: &mut [BidiClass], orig: &[BidiClass], sos: BidiClass, level: u8, bracket: &impl Fn(usize) -> Option<(char, bool)>) {
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (k, &i) in s.iter().enumerate() {
        if cls[i] != ON {
            continue;
        }
        match bracket(i) {
            Some((c, true)) => {
                if stack.len() == 63 {
                    pairs.clear();
                    break;
                }
                stack.push((c, k));
            }
            Some((c, false)) => {
                if let Some(at) = stack.iter().rposition(|o| o.0 == c) {
                    pairs.push((stack[at].1, k));
                    stack.truncate(at);
                }
            }
            None => {}
        }
    }
    pairs.sort_unstable();
    let embed = dir(level);
    for (a, b) in pairs {
        let mut found = None;
        for &i in &s[a + 1..b] {
            match strong(cls[i]) {
                Some(d) if d == embed => {
                    found = Some(d);
                    break;
                }
                Some(d) => found = Some(d),
                None => {}
            }
        }
        let Some(d) = found else { continue };
        let to = if d == embed {
            d
        } else {
            let before = s[..a].iter().rev().find_map(|&i| strong(cls[i])).unwrap_or(sos);
            if before == d { d } else { embed }
        };
        for k in [a, b] {
            cls[s[k]] = to;
            for &i in s[k + 1..].iter().take_while(|&&i| orig[i] == NSM) {
                cls[i] = to;
            }
        }
    }
}

/// N1 and N2.
fn neutral(s: &[usize], cls: &mut [BidiClass], sos: BidiClass, eos: BidiClass, level: u8) {
    let mut k = 0;
    let mut before = sos;
    while k < s.len() {
        if let Some(d) = strong(cls[s[k]]) {
            before = d;
            k += 1;
            continue;
        }
        let from = k;
        while k < s.len() && strong(cls[s[k]]).is_none() {
            k += 1;
        }
        let after = if k < s.len() { strong(cls[s[k]]).unwrap() } else { eos };
        let to = if before == after { before } else { dir(level) };
        s[from..k].iter().for_each(|&i| cls[i] = to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line as it looks from left to right, brackets turned to face what they're around, and
    /// without what isn't drawn.
    fn seen(text: &str, name: bool) -> String {
        let l = line(text, name);
        let (chars, levels): (Vec<char>, Vec<u8>) = l.text.chars().zip(l.levels).filter(|c| c.1 != REMOVED).unzip();
        order(&levels).into_iter().map(|i| mirror(chars[i]).filter(|_| levels[i] % 2 == 1).unwrap_or(chars[i])).collect()
    }

    #[test]
    fn it_agrees_with_unicodes_tests() {
        // What `bench/bidi/run.py conformance` prints for each option that passes every one of
        // Unicode's own tests, of which Gannet's was one.
        assert_eq!(crate::bidi_digest::digest(levels), 0x844e40a9c110c0d6);
        // Some of the examples in UAX #9 itself: a pair of brackets goes with what's in it.
        let at = |s: &str, base| levels(&s.chars().collect::<Vec<_>>(), Some(base)).1;
        assert_eq!(at("אב(גד[&ef].)gh", 0), [1, 1, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(at("אב(גד[&ef].)gh", 1), [1, 1, 1, 1, 1, 1, 1, 2, 2, 1, 1, 1, 2, 2]);
    }

    #[test]
    fn names_are_in_the_order_they_are_read() {
        for (name, want) in [
            ("report.pdf", "report.pdf"),
            ("שלום", "םולש"),
            ("تقرير 2026.pdf", "pdf.2026 ريرقت"),
            ("IMG_12 שלום.jpg", "IMG_12 םולש.jpg"),
            ("גרסה 1.2-3.txt", "txt.1.2-3 הסרג"),
            ("א (copy).txt", "txt.(copy) א"),
            // An emoji newer than swash's data, and an Arabic letter newer still.
            ("🫠 שלום", "םולש 🫠"),
            ("\u{870}\u{8c8}", "\u{8c8}\u{870}"),
            // Brackets swash gets wrong, or that are newer.
            ("א \u{298d}a\u{2990}", "\u{298d}a\u{2990} א"),
            ("א \u{2e55}ב\u{2e56}", "\u{2e55}ב\u{2e56} א"),
            // A line break in a name doesn't start another line.
            ("אב\nגד", "דג\nבא"),
        ] {
            assert_eq!(seen(name, true), want, "{name:?}");
        }
    }

    #[test]
    fn a_name_cannot_turn_itself_around() {
        // Each would show another extension if its controls were obeyed.
        assert_eq!(seen("א photo-\u{202e}gpj.exe", true), "photo-\u{fffd}gpj.exe א");
        assert_eq!(seen("a\u{202e}gpj.exe", true), "a\u{fffd}gpj.exe");
        assert_eq!(seen("\u{2067}jpg.\u{2069}exe א", true), "\u{fffd}jpg.\u{fffd}exe א");
        assert_eq!(seen("Delete “a\u{202e}gpj.א”?", false), "Delete “a\u{fffd}gpj.א”?");
        assert_eq!(seen("Delete “א\u{2069}b\u{2068}”?", false), "Delete “\u{fffd}b\u{fffd}א”?");
    }

    #[test]
    fn a_path_has_its_outermost_folder_on_the_left() {
        assert_eq!(seen("/home/אב/גד/", true), "/home/בא/דג/");
        assert_eq!(seen("אב/גד 2", true), "בא/2 דג");
        assert_eq!(seen("~/a\u{202e}b/אב", true), "~/a\u{fffd}b/בא");
        assert_eq!(seen("//אב//", true), "//בא//");
    }

    #[test]
    fn a_name_looks_the_same_inside_a_sentence_and_leaves_the_rest_alone() {
        use gannet_core::bidi::isolate;
        let name = "דוח 7.pdf";
        assert_eq!(seen(name, true), "pdf.7 חוד");
        assert_eq!(seen(&format!("Delete “{name}” for good?"), false), "Delete “pdf.7 חוד” for good?");
        assert_eq!(seen(&format!("“{name}” is already here"), false), "“pdf.7 חוד” is already here");
        assert_eq!(seen(&format!("{}: 3 of 5", isolate(name)), false), "pdf.7 חוד: 3 of 5");
        // Two stay on their own sides.
        assert_eq!(seen("“אב” and “גד” would both be named “הו”", false), "“בא” and “דג” would both be named “וה”");
        assert_eq!(seen(&format!("{} · {}", isolate("אב"), isolate("גד")), false), "בא · דג");
        assert_eq!(seen(&gannet_core::bidi::isolate_path("~/אב/גד"), false), "~/בא/דג");
        // A name that ends its “” early can't order what's after it.
        assert_eq!(seen("Delete “x”\u{2068}א” for good?", false), "Delete “x”\u{fffd}א” for good?");
        assert_eq!(seen("Delete “x”\u{2069}א” for good?", false), "Delete “x”\u{fffd}א” for good?");
        assert_eq!(seen(&format!("Made “x”\u{2068}א” in {}", isolate("גד")), false), "Made “x”\u{fffd}א” in דג");
        assert_eq!(seen("“x”\u{2068}א” and “ב\u{2069}y” are one", false), "“x”\u{fffd}א” and “y\u{fffd}ב” are one");
        // Over two lines, the name starts on one and ends on the other.
        assert_eq!(seen("Delete “דוח שנתי", false), "Delete “יתנש חוד");
        assert_eq!(seen("סופי.pdf” for good?", false), "pdf.יפוס” for good?");
        // With the same marks in the name, or more of them.
        assert_eq!(seen("Delete “תנ”ך.pdf” now?", false), "Delete “pdf.ך”נת” now?");
        for name in ["א “b” c.pdf", "“א” ב.pdf", "א“ב"] {
            assert_eq!(seen(&format!("Delete “{name}” now?"), false), format!("Delete “{}” now?", seen(name, true)));
        }
        assert_eq!(seen(&format!("{} is here", isolate("תנ”ך")), false), "ך”נת is here");
    }

    #[test]
    fn odd_lines_are_ordered_without_trouble() {
        for s in ["", "א", "”", "“", "“”א", "\u{2068}", "\u{2069}א\u{2069}", "\u{2068}\u{2069}א", "“\u{2068}א”\u{2069}", "\u{200d}א\u{200d}"] {
            for name in [false, true] {
                let l = line(s, name);
                assert_eq!((l.text.len(), l.levels.len()), (s.len(), s.chars().count()), "{s:?}");
            }
        }
        // A joiner takes its place from the letter before it, so the two are shaped together.
        assert_eq!(line("می\u{200c}خواهم", true).levels, [1; 8]);
        let deep = format!("א{}", "\u{2067}".repeat(255));
        assert_eq!(line(&deep, true).levels.len(), 256);
    }
}
