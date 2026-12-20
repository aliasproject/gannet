//! `compare conformance FOLDER` runs Unicode's own tests, from a folder holding BidiTest.txt,
//! BidiCharacterTest.txt, BidiBrackets.txt and DerivedBidiClass.txt. `compare speed ROUNDS` times the options on
//! names, one after the other in each round, and prints a line of JSON for each option and set.
use std::hint::black_box;
use std::time::Instant;

use bidi_bench::{by_crate, by_crate_on_swash, by_ours};

type Option_ = (&'static str, fn(&str, Option<u8>) -> (u8, Vec<u8>));
const OPTIONS: [Option_; 3] = [("unicode-bidi", by_crate), ("unicode-bidi on swash's data", by_crate_on_swash), ("ours", by_ours)];

/// Known to be wrong, so the tests are seen to tell right from wrong: everything left to right.
fn never(text: &str, _: Option<u8>) -> (u8, Vec<u8>) {
    (0, vec![0; text.chars().count()])
}

/// L2: where each character goes, left to right, leaving out those X9 removes. Written apart
/// from Gannet's, so it checks the levels and not itself.
fn order(levels: &[u8], removed: &[bool]) -> Vec<usize> {
    let mut at: Vec<usize> = (0..levels.len()).filter(|&i| !removed[i]).collect();
    let max = at.iter().map(|&i| levels[i]).max().unwrap_or(0);
    for l in (1..=max).rev() {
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

struct Case {
    text: String,
    base: Option<u8>,
    para: Option<u8>,
    levels: Vec<Option<u8>>,
    order: Vec<usize>,
}

fn right(f: fn(&str, Option<u8>) -> (u8, Vec<u8>), c: &Case) -> bool {
    let (para, got) = f(&c.text, c.base);
    let removed: Vec<bool> = c.levels.iter().map(|l| l.is_none()).collect();
    c.para.is_none_or(|p| p == para) && got.len() == c.levels.len() && c.levels.iter().zip(&got).all(|(w, g)| w.is_none_or(|w| w == *g)) && order(&got, &removed) == c.order
}

fn numbers<T: std::str::FromStr>(s: &str) -> Vec<Option<T>> {
    s.split_whitespace().map(|x| x.parse().ok()).collect()
}

fn character_cases(text: &str) -> Vec<Case> {
    let lines = text.lines().filter(|l| !l.is_empty() && !l.starts_with('#'));
    lines
        .map(|l| {
            let f: Vec<&str> = l.split(';').collect();
            Case {
                text: f[0].split(' ').map(|h| char::from_u32(u32::from_str_radix(h, 16).unwrap()).unwrap()).collect(),
                base: [Some(0), Some(1), None][f[1].parse::<usize>().unwrap()],
                para: f[2].parse().ok(),
                levels: numbers(f[3]),
                order: numbers(f[4]).into_iter().flatten().collect(),
            }
        })
        .collect()
}

/// A character of each class, all in Unicode since before any of the data here.
fn of_class(c: &str) -> char {
    match c {
        "L" => 'a',
        "R" => '\u{5d0}',
        "AL" => '\u{627}',
        "EN" => '1',
        "ES" => '+',
        "ET" => '#',
        "AN" => '\u{661}',
        "CS" => ',',
        "NSM" => '\u{300}',
        "BN" => '\u{ad}',
        "B" => '\u{2029}',
        "S" => '\t',
        "WS" => ' ',
        "ON" => '!',
        "LRE" => '\u{202a}',
        "RLE" => '\u{202b}',
        "PDF" => '\u{202c}',
        "LRO" => '\u{202d}',
        "RLO" => '\u{202e}',
        "LRI" => '\u{2066}',
        "RLI" => '\u{2067}',
        "FSI" => '\u{2068}',
        "PDI" => '\u{2069}',
        _ => panic!("no class {c}"),
    }
}

/// Every class in every order up to four long.
fn class_cases(text: &str) -> Vec<Case> {
    let (mut levels, mut order, mut out) = (Vec::new(), Vec::new(), Vec::new());
    for l in text.lines() {
        if let Some(v) = l.strip_prefix("@Levels:") {
            levels = numbers(v);
        } else if let Some(v) = l.strip_prefix("@Reorder:") {
            order = numbers(v).into_iter().flatten().collect();
        } else if !l.is_empty() && !l.starts_with(['#', '@']) {
            let (classes, bits) = l.split_once(';').unwrap();
            let classes: Vec<&str> = classes.split_whitespace().collect();
            let bits = u8::from_str_radix(bits.trim(), 16).unwrap();
            for (bit, base) in [(1, None), (2, Some(0)), (4, Some(1))] {
                if bits & bit != 0 {
                    out.push(Case { text: classes.iter().map(|c| of_class(c)).collect(), base, para: None, levels: levels.clone(), order: order.clone() });
                }
            }
        }
    }
    out
}

/// What each character's class is, from Unicode's own list, by its short name.
fn derived(text: &str) -> Vec<(u32, u32, String)> {
    text.lines()
        .filter(|l| !l.starts_with('#') && l.contains(';'))
        .map(|l| {
            let (range, rest) = l.split_once(';').unwrap();
            let (a, b) = range.trim().split_once("..").unwrap_or((range.trim(), range.trim()));
            let hex = |s: &str| u32::from_str_radix(s, 16).unwrap();
            (hex(a), hex(b), rest.split('#').next().unwrap().trim().to_string())
        })
        .collect()
}

/// How many openings and closings an option pairs, or fails to, against Unicode's list. Its other
/// tests use only ten of the 128. In a line read from the right, a pair goes with the letter in
/// it (N0), and a closing one with no partner goes with the line.
fn brackets_wrong(f: fn(&str, Option<u8>) -> (u8, Vec<u8>), text: &str) -> (usize, usize) {
    let hex = |s: &str| char::from_u32(u32::from_str_radix(s.trim(), 16).unwrap()).unwrap();
    let open: Vec<(char, char)> = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| l.split('#').next().unwrap().split(';').collect::<Vec<_>>())
        .filter(|f| f[2].trim() == "o")
        .map(|f| (hex(f[0]), hex(f[1])))
        .collect();
    // U+2329 and U+232A are canonically the same as U+3008 and U+3009.
    let same = |c: char| if c == '\u{232a}' { '\u{3009}' } else { c };
    let (mut wrong, mut total) = (0, 0);
    for &(o, partner) in &open {
        for &(_, c) in &open {
            let (_, got) = f(&format!("a{o}b{c}\u{5d0}"), Some(1));
            let pair = same(partner) == same(c);
            total += 1;
            wrong += (got != [2, 2, 2, if pair { 2 } else { 1 }, 1]) as usize;
        }
    }
    (wrong, total)
}

fn conformance(folder: &str) {
    let read = |n: &str| std::fs::read_to_string(format!("{folder}/{n}")).unwrap();
    let characters = character_cases(&read("BidiCharacterTest.txt"));
    let classes = class_cases(&read("BidiTest.txt"));
    let brackets = read("BidiBrackets.txt");
    println!("BidiCharacterTest: {} cases. BidiTest: {} cases.", characters.len(), classes.len());
    for (name, f) in OPTIONS.into_iter().chain([("(nothing: left to right)", never as fn(&str, Option<u8>) -> (u8, Vec<u8>))]) {
        let count = |cases: &[Case]| cases.iter().filter(|c| !right(f, c)).count();
        let digest = bidi_bench::digest::digest(|c, base| f(&c.iter().collect::<String>(), base));
        let (wrong, pairs) = brackets_wrong(f, &brackets);
        println!("{name}: {} of BidiCharacterTest wrong, {} of BidiTest wrong, {wrong} of {pairs} bracket pairings wrong, digest {digest:#x}", count(&characters), count(&classes));
    }
    let derived = derived(&read("DerivedBidiClass.txt"));
    let mut wrong = [(0, Vec::new()), (0, Vec::new()), (0, Vec::new())];
    let mut total = 0;
    for (a, b, class) in &derived {
        for c in (*a..=*b).filter_map(char::from_u32) {
            total += 1;
            let got = [format!("{:?}", unicode_bidi::bidi_class(c)), format!("{:?}", swash::text::Codepoint::bidi_class(c)), format!("{:?}", bidi_bench::ours::class(c))];
            for (w, g) in wrong.iter_mut().zip(got) {
                if g != *class {
                    w.0 += 1;
                    if matches!(class.as_str(), "R" | "AL" | "AN") {
                        w.1.push(c as u32);
                    }
                }
            }
        }
    }
    for (name, (n, rtl)) in ["unicode-bidi's data", "swash's data", "ours, swash's data and what's been added since"].into_iter().zip(&wrong) {
        let mut blocks: Vec<String> = rtl.iter().map(|c| format!("{:X}xx", c >> 8)).collect();
        blocks.dedup();
        println!("{name}: {n} of the {total} characters DerivedBidiClass lists have another class there, {} of them right-to-left: {}", rtl.len(), blocks.join(" "));
    }
}

/// Names as a folder might hold them.
fn names() -> [(&'static str, Vec<String>); 3] {
    let many = |of: &[&str]| (0..1000).map(|i| of[i % of.len()].replace('#', &i.to_string())).collect();
    [
        ("Arabic and Hebrew", many(&["تقرير سنوي", "صور العائلة", "סיכום פגישה", "תמונות מהטיול", "الميزانية النهائية"])),
        ("mixed", many(&["تقرير #.pdf", "סיכום (#) final.docx", "IMG_# من الرحلة.jpg", "Budget תקציב #-2026.xlsx", "عقد [نسخة #] v2.1.txt"])),
        ("long and mixed", many(&["تقرير سنوي عن أعمال الشركة للسنة المالية # (النسخة النهائية) annual report for the board, final version 2.1.pdf"])),
    ]
}

fn speed(rounds: usize) {
    let sets = names();
    for round in 0..rounds + 1 {
        for (set, names) in &sets {
            // Each option goes first in its turn.
            for k in 0..OPTIONS.len() {
                let (name, f) = OPTIONS[(k + round) % OPTIONS.len()];
                let start = Instant::now();
                for _ in 0..20 {
                    for n in names {
                        black_box(f(black_box(n), None));
                    }
                }
                let ns = start.elapsed().as_nanos() as f64 / (20 * names.len()) as f64;
                // The first round only warms up.
                if round > 0 {
                    println!("{{\"option\":\"{name}\",\"set\":\"{set}\",\"ns\":{ns:.1}}}");
                }
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["conformance", folder] => conformance(folder),
        ["speed", rounds] => speed(rounds.parse().unwrap()),
        _ => panic!("compare conformance FOLDER | compare speed ROUNDS"),
    }
}
