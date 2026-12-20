//! A program with one option in it, or none, to see what each adds. It uses swash's Unicode
//! data and shaper either way, as Gannet does.
use swash::text::Codepoint;

fn main() {
    let text = std::env::args().nth(1).unwrap_or_default();
    let mut out: u64 = text.chars().map(|c| c.script() as u64 + c.bidi_class() as u64).sum();
    if let Some(font) = std::env::args().nth(2).and_then(|p| std::fs::read(p).ok()) {
        let mut ctx = swash::shape::ShapeContext::new();
        let mut s = ctx.builder(swash::FontRef::from_index(&font, 0).unwrap()).build();
        s.add_str(&text);
        s.shape_with(|c| out += c.glyphs.len() as u64);
    }
    #[cfg(feature = "crate")]
    let (_, l) = bidi_bench::by_crate(&text, None);
    #[cfg(all(feature = "crate-swash", not(feature = "crate")))]
    let (_, l) = bidi_bench::by_crate_on_swash(&text, None);
    #[cfg(all(feature = "ours", not(feature = "crate"), not(feature = "crate-swash")))]
    let (_, l) = bidi_bench::by_ours(&text, None);
    #[cfg(any(feature = "crate", feature = "crate-swash", feature = "ours"))]
    {
        out += l.iter().map(|&l| l as u64).sum::<u64>();
    }
    println!("{out}");
}
