//! One number for what an implementation makes of 20,000 made-up lines, the same ones every
//! time. `compare conformance` prints it for each option, after Unicode's own tests, and a unit
//! test in crates/app/src/bidi.rs holds Gannet's to it without needing Unicode's files.

/// Characters of every class, and brackets of each kind, with the two that have a canonical
/// equivalent, and the ones swash's data gets wrong or doesn't have.
const FROM: [char; 42] = [
    'a', 'b', '\u{5d0}', '\u{5d1}', '\u{627}', '\u{628}', '1', '2', '\u{661}', '+', '#', ',', '\u{300}', '\u{ad}', '\t', ' ', '!', '(', ')', '[', ']', '\u{2329}', '\u{232a}', '\u{3008}', '\u{3009}', '\u{202a}',
    '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{298d}', '\u{2990}', '\u{298f}', '\u{298e}', '\u{2e55}', '\u{2e56}', '\u{2e5b}', '\u{2e5c}',
];

pub fn digest(levels: impl Fn(&[char], Option<u8>) -> (u8, Vec<u8>)) -> u64 {
    // xorshift64, and FNV-1a for the sum.
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 32) as usize % n
    };
    let mut sum = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..20_000 {
        let line: Vec<char> = (0..1 + random(24)).map(|_| FROM[random(FROM.len())]).collect();
        let (base, got) = levels(&line, [None, Some(0), Some(1)][random(3)]);
        // What X9 takes out has no level.
        let kept = line.iter().zip(&got).filter(|(c, _)| !matches!(c, '\u{ad}' | '\u{202a}'..='\u{202e}')).map(|(_, l)| *l);
        for b in [base].into_iter().chain(kept) {
            sum = (sum ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    sum
}
