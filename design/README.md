# Design tokens

`tokens.json` is the only place a Gannet design value is defined: the colour roles, the fonts and text sizes, spacing, corner radii, motion (durations) and fixed sizes, including the 44 px target, row and bar heights, icon sizes, line widths (the 1 px hairline, the 2 px focus outline, the 3 px selection bar) and the window sizes. Each value has a note on where it's used. It uses the Design System artifact format: lists of `{name, value, usage}`, with colours given per theme.

**Colours come from the theme.** Gannet reads the aliasOS theme at run time (or, off aliasOS, the desktop's light or dark preference and a built-in palette) and derives its colour roles from it in `crates/core/src/theme.rs`, holding every pair to WCAG 2.2 AA. So the colour tokens are roles (`base`, `surface`, `foreground`, `muted`, `accent`, `selection`, `danger` and the rest), each with how it's derived and what it's for, and their values are what Gannet derives in each theme aliasOS ships, plus the built-in `light` and `dark`. The `shipped-themes` table holds each aliasOS theme's own colours, copied from `aliasproject/aliasos` (`themes/*/colors.toml`). A test in `crates/core/src/theme.rs` checks that deriving from each row gives that theme's tokens, and that the built-in palettes give `light` and `dark`, so the contrast check below checks what's really drawn; the same file's tests hold every derived pair to AA for any readable theme, and fail on a pair set under it. When aliasOS adds or changes a theme, add or change its row and theme here and the test's list.

`build` writes one file, which starts with a "Generated from design/tokens.json by design/build (design-gen 2.2.0) — don't edit" header:

| File | What it is |
|---|---|
| `crates/core/src/tokens.rs` | The colours as `0xRRGGBB` constants (one module per theme), `FONT_UI`, and modules `type_scale`, `spacing`, `radius`, `size` (px as `f32`), `motion` (`Duration`s) and `shipped_themes`. The app (`crates/app`) takes its sizes, timings and fonts from it as `gannet_core::tokens`. |

## Changing a value

1. Edit `tokens.json`. Every token needs a `usage` note. Names are lowercase words joined by hyphens, and unique across all families (`name-inset` becomes `size::NAME_INSET`). Theme ids are Rust identifiers (`aliasos_amber`). Units:
   - colours: a `#rrggbb` per theme;
   - spacing, radius, size and type sizes: logical px (`"16px"`), times the window's scale where they're drawn (`App::px`, or `App::target` for something pressed). `hairline` is the exception: one device pixel, drawn unscaled;
   - motion: whole milliseconds (`"400ms"`).
2. Run `design/build` from anywhere in the repo. It needs only Cargo.
3. Commit `tokens.json` and `crates/core/src/tokens.rs` together. A colour changes in `crates/core/src/theme.rs`, not here: change the derivation, then copy what it gives into the tokens (the test says which theme differs).

In the code, use the constants (`self.px(size::ROW)`, `radius::CONTROL`, `motion::DOUBLE_CLICK`) instead of a literal value. A size made from others stays a sum (`self.px(spacing::SPACE_14 * 2.0)`), so it rounds as it did. The `space-*` steps are the scale for paddings and gaps; a size with a meaning of its own gets its own token. Behaviour stays in the code: how far a key, the wheel or a drag's or menu's autoscroll moves, Quick View's pan, zoom, seek and volume steps, how far the pointer moves before a press becomes a drag, and timings that pace work rather than what's seen (a drag's grace period, how often the rubber band scrolls, how long Quick View waits for a document's reports to catch up, and how soon and how often a folder that changed has its items counted again). So do nudges of a device pixel (a text field's 1 px caret and inset, the caret's scroll slack, a code span's padding) and the white of a PDF page.

## The check

`design/build --check` changes nothing. Any other argument is a usage error (exit 2), so a typo never writes files. It exits 1 when:

- `crates/core/src/tokens.rs` differs from what `tokens.json` produces (edited by hand, or the build wasn't run), or
- a pair in `contrast` falls below its `min` in any theme: 4.5 for text; 3 for a control's outline, the focus outline and other marks. It uses the WCAG 2.2 relative-luminance formula and prints every pair with its ratio.

Lines between parts of the window (`border`) are decorative, not controls, so they aren't in the list; nor is `warning`, which isn't drawn yet.

CI runs the check, and the generator's own fmt, clippy and tests, in the `design` job of `.github/workflows/ci.yml`.

## The generator

**design-gen 2.2.0.** That's the `version` in `design/Cargo.toml`; `design/build --help` prints it, and every generated file's header names it.

The generator has nothing app-specific: the outputs, their paths and every value come from `tokens.json`. It's its own Cargo workspace with no dependencies, so it builds the same inside any repo. Nitrate, Daybreak, Alias Notes and bosun run the same source (ALI-2142). What it reads, in full:

- `outputs.rust.path`: where the Rust module goes. Add `mod tokens;` (or whatever the file is called) and build the theme from its constants.
- `outputs.css`: optional (`path`). CSS custom properties for web pages. The first theme's colours, and every other family, go on `:root`; each other theme's colours on `:root[data-theme="<id>"]`. A theme whose id is `dark` or `light` also sets `color-scheme`. Translucent colours are `rgb(r g b / alpha)`, shadows the `box-shadow` shorthand, easings `cubic-bezier()`. Type styles give their size and weight; a font family is its name alone, so a page writes its own fallback after it (`font-family: var(--font-ui), system-ui, sans-serif`). A shadow drawn in a theme colour is written in each theme. Numbers are written exactly. The names must come out unique (the build says which token to rename), and font family names can't contain quotes, backslashes or line breaks.
- `outputs.swift`: optional (`path`, `enum`, `note`, and `enums` to rename `type`, `spacing`, `radius`, `size`, `shadow`, `motion` or `scale`). With one theme, colours are SwiftUI `Color`s. With `colorType` (the app's typealias for UIColor/NSColor) and `appearance` (`{"dark": "<theme>", "light": "<theme>"}`), they're UIKit/AppKit colours that follow the appearance, through a helper named `dynamic` (so no colour can take that Swift name); an app with more than one theme needs these.
- Any family can be left out; an empty one isn't written. `type.families[].rust` names a font family's constant (default `FONT_<NAME>`).
- `"only": "rust"`, `"swift"` or `"css"` on a colour, another family's token or a type group writes it for that platform alone. A group with a `swift` name can't be limited to another platform.
- A colour's `alpha`: one number (above 0, up to 1) for every theme, or an object with one per theme (`{"light": 0.12, "dark": 0.18}`; `1` where it's opaque in that theme). Rust writes `<NAME>_ALPHA` beside the colour in every theme, Swift an `.opacity()` (or the UIKit/AppKit colour's alpha), and the contrast check composites it, multiplied by the pair's own alpha. A pair whose background (`bg`) is a translucent colour needs `bgOver`; a translucent foreground doesn't.
- `shadow`: `{"x", "y", "blur"}` in px, an optional `spread` in px (which may be negative), and either an `opacity` for the black or a `color` naming a colour token, drawn at that colour's own alpha (its `opacity` in Rust is then 1). SwiftUI shadows take neither a spread nor a colour, so with a Swift output such a shadow needs `"only": "rust"`.
- `scale`: unitless multiples, a number above 0 (`1.75`).
- `tables`: a list of an app's own families that the others can't express, each `{"name", "usage", "columns", "rows"}`. `columns` is a list of `{"name", "type", "usage"}`; `rows` is a list of `{"name", "value", "usage"}`, with `value` an object of column name to cell. Column types:
  - `color`: a colour token's name, written as that token's constant, so the contrast list checks the same value. It needs exactly one theme, and the colour must be opaque (no `alpha`; put an alpha in a `number` column) and written to Rust.
  - `time`: `"HH:MM"`, 00:00 to 23:59, written as minutes since midnight (`u16`).
  - `px`: `"16px"`, as `f32`.
  - `number`: any number, as `f32`.
  - `text`: a string without quotes, backslashes or control characters, as `&'static str`.

  A table is written to Rust only, as a module named after it with a `Row` struct (`name`, then a field per column), one constant per row and `ALL` in the file's order, each laid out as rustfmt lays it out, so `cargo fmt --check` passes on the generated file. Table names share the token names' space; rows and columns are unique within their table. A contrast pair's `fgAlpha` or `bgAlpha` can name a `number` cell as `"table.row.column"`.
- Numbers must fit an `f32` (`1e39px` is an error). Durations are whole milliseconds, written as digits with an optional decimal point (`"260ms"`, `"1.001s"`) and read exactly, not as floating point: any fraction of a millisecond is an error, however small (`"0.5ms"`, `"0.0000001ms"`) and however large the value.
- `tokens.json` is UTF-8 without a byte order mark; the build says so if it has one.

The check prints each ratio rounded to two decimals, except that a ratio just under its pair's `min` is cut instead (4.499:1 prints as 4.49, not 4.50). The printed number is the one compared with `min`, so a pair never passes by rounding up, as WCAG has it, and pending pairs compare the shown ratio with `was`: a pair at 2.996:1 with `min` 3 shows 2.99, so its `was` is 2.99.

## Keeping copies in step

Nitrate's copy (`aliasproject/nitrate`, `design/`) is the reference. Gannet's `build`, `Cargo.toml`, `Cargo.lock` and `src/` are its 2.2.0, unchanged, as Alias View's are. Daybreak, Alias Notes and bosun copy its `build`, `Cargo.toml`, `Cargo.lock` and `src/` unchanged; only `tokens.json`, the generated files and the app's own sections of this README differ. To change the generator:

1. Change Nitrate's copy first, with tests, and raise the version in `design/Cargo.toml`, `design/Cargo.lock` and the line above: a patch for a fix, a minor version for a new feature, a major one for a change to the token syntax or to an existing app's generated files.
2. Copy `src/`, `Cargo.toml` and `Cargo.lock` into the other three, update the generator sections of their READMEs to match, run `design/build` in each and commit the regenerated files, whose header line names the new version.
3. To see whether a copy is in step, compare the version in its `design/Cargo.toml` with Nitrate's, or `diff -r` the two `design/src` folders.
