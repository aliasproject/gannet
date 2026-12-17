//! Quick View's code colours: a small tokenizer for each family of languages, finding comments,
//! strings, keywords and numbers in one line at a time. Everything else stays the text's colour.
//!
//! A line is tokenized from the state its line starts in (inside a block comment, a string that
//! runs on, a heredoc, or HTML rather than PHP), and gives the state the next line starts in, so
//! a viewer can remember each line's start and colour only the lines it shows (see `docview`).
//! Colour is decoration: the text and its offsets never change.

/// A language Gannet colours, by file name, shebang or a Markdown fence's info string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Rust,
    /// C and C++.
    C,
    Python,
    /// JavaScript and TypeScript.
    Js,
    Shell,
    Go,
    Php,
    Json,
    Toml,
    Yaml,
    /// HTML, and XML, which reads the same here.
    Html,
    Css,
}

impl Lang {
    /// The name the decoder writes for a code block's language, and reads back with `from_name`.
    pub fn name(self) -> &'static str {
        match self {
            Lang::Rust => "rust",
            Lang::C => "c",
            Lang::Python => "python",
            Lang::Js => "js",
            Lang::Shell => "sh",
            Lang::Go => "go",
            Lang::Php => "php",
            Lang::Json => "json",
            Lang::Toml => "toml",
            Lang::Yaml => "yaml",
            Lang::Html => "html",
            Lang::Css => "css",
        }
    }

    /// A language by a name for it or a file extension, in any case.
    pub fn from_name(name: &str) -> Option<Lang> {
        if name.len() > 16 {
            return None;
        }
        Some(match name.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Lang::Rust,
            "c" | "h" | "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "ino" => Lang::C,
            "python" | "python3" | "py" | "py3" | "pyw" | "pyi" => Lang::Python,
            "javascript" | "js" | "mjs" | "cjs" | "jsx" | "typescript" | "ts" | "tsx" | "mts"
            | "cts" => Lang::Js,
            "sh" | "bash" | "shell" | "zsh" | "ksh" | "dash" => Lang::Shell,
            "go" | "golang" => Lang::Go,
            "php" | "phtml" | "php3" | "php4" | "php5" | "php7" | "php8" => Lang::Php,
            "json" | "jsonc" | "json5" => Lang::Json,
            "toml" => Lang::Toml,
            "yaml" | "yml" => Lang::Yaml,
            "html" | "htm" | "xhtml" | "xml" => Lang::Html,
            "css" => Lang::Css,
            _ => return None,
        })
    }

    /// A Markdown fence's language: the first word of its info string (`rust,ignore` is Rust).
    pub fn for_fence(info: &str) -> Option<Lang> {
        let word = info
            .trim()
            .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
            .next()?;
        Lang::from_name(word.trim_start_matches('.'))
    }

    /// A file's language, by its name, or for a script with no extension, by its shebang.
    pub fn for_file(name: &str, text: &str) -> Option<Lang> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "pkgbuild" | ".bashrc" | ".bash_profile" | ".bash_logout" | ".profile" | ".zshrc"
            | ".zprofile" | ".zshenv" => return Some(Lang::Shell),
            "cargo.lock" => return Some(Lang::Toml),
            _ => {}
        }
        if let Some((stem, ext)) = lower.rsplit_once('.')
            && !stem.is_empty()
            && let Some(lang) = Lang::from_name(ext)
        {
            return Some(lang);
        }
        let first = text.lines().next()?.strip_prefix("#!")?;
        let mut words = first.split_whitespace();
        let mut program = words.next()?.rsplit('/').next()?;
        if program == "env" {
            program = words.find(|w| !w.starts_with('-') && !w.contains('='))?;
        }
        let program = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        match program {
            "sh" | "bash" | "zsh" | "ksh" | "dash" | "ash" => Some(Lang::Shell),
            "python" => Some(Lang::Python),
            "node" | "deno" | "bun" => Some(Lang::Js),
            "php" => Some(Lang::Php),
            _ => None,
        }
    }
}

/// What a coloured run of a line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Comment,
    String,
    Keyword,
    Number,
}

/// A coloured run of a line, as bytes from its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub from: u32,
    pub to: u32,
    pub tok: Tok,
}

/// What a line starts inside: the state the line before it left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    code: Inner,
    /// For PHP, where the HTML around the code was when it started, to go back to at `?>`.
    html: Html,
    /// For PHP, inside `<?php … ?>`; outside it, the file is HTML.
    php: bool,
    /// For CSS, how many `{` deep, so a `:` starts a value only inside a block, not in a
    /// selector's `a:hover`.
    css: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Inner {
    #[default]
    Code,
    /// A block comment, and how deeply nested (Rust's nest).
    Block(u8),
    /// A string that runs on: what closes it, whether a backslash escapes, whether it's tripled
    /// (Python and TOML), and for a Rust raw string, how many `#` follow its closing quote.
    Str {
        quote: u8,
        escapes: bool,
        triple: bool,
        hashes: u8,
    },
    /// A heredoc's lines, until one that is its label.
    Heredoc { label: u16, kind: Here },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Here {
    /// `<<EOF`: the label alone on its line.
    Shell,
    /// `<<-EOF`: the label after tabs.
    ShellTabs,
    /// `<<<EOT` or nowdoc `<<<'EOT'`: the label after any indent, then anything that isn't part
    /// of a name.
    Php,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Html {
    #[default]
    Text,
    /// Inside a tag, among its attributes. For `<script` and `<style`, which of them (see
    /// `RAW`), as their text runs raw to their closing tag.
    Tag(u8),
    /// In a quoted attribute value, in a tag as above.
    Attr(u8, u8),
    /// In `<!-- … -->`.
    Comment,
    /// In a `<script>` or `<style>` element's text, until its closing tag: not HTML at all, so
    /// a `<` in it starts no tag.
    Raw(u8),
}

/// The elements whose text is raw, by their number in `Html::Tag`, from 1.
const RAW: [&[u8]; 2] = [b"script", b"style"];

/// The longest JavaScript regex looked for, in bytes.
const REGEX_MAX: usize = 1024;

/// The heredoc labels a file has used, so a state can name one in two bytes.
#[derive(Default)]
pub struct Labels(Vec<Box<str>>);

impl Labels {
    fn id(&mut self, label: &str) -> u16 {
        if let Some(i) = self.0.iter().position(|l| &**l == label) {
            return i as u16;
        }
        if self.0.len() >= u16::MAX as usize {
            return 0;
        }
        self.0.push(label.into());
        (self.0.len() - 1) as u16
    }

    fn get(&self, id: u16) -> &str {
        self.0.get(id as usize).map_or("", |l| l)
    }
}

/// Tokenizes one line (without its line break), from the state the line starts in, adding its
/// coloured runs to `out` in order. Returns the state the next line starts in.
pub fn line(
    lang: Lang,
    state: State,
    text: &str,
    labels: &mut Labels,
    out: &mut Vec<Span>,
) -> State {
    // A Windows line end isn't part of the line. (Quick View's text has none, as the decoder
    // turns them into plain line breaks, but a line given with one reads the same.)
    let text = text.strip_suffix('\r').unwrap_or(text);
    let mut s = Scan {
        b: text.as_bytes(),
        i: 0,
        out,
        prev: 0,
        arith: 0,
        depth: state.css,
        last_slash: None,
    };
    let mut state = state;
    match lang {
        Lang::Php => {
            loop {
                if state.php {
                    let (code, left) = s.code(lang, state.code, labels);
                    state.code = code;
                    if !left {
                        break;
                    }
                    state.php = false;
                    state.code = Inner::Code;
                } else {
                    let (html, entered) = s.html(state.html, true);
                    state.html = html;
                    if !entered {
                        break;
                    }
                    state.php = true;
                }
            }
            state
        }
        Lang::Html => {
            state.html = s.html(state.html, false).0;
            state
        }
        _ => {
            state.code = s.code(lang, state.code, labels).0;
            state.css = s.depth;
            state
        }
    }
}

struct Scan<'a> {
    b: &'a [u8],
    i: usize,
    out: &'a mut Vec<Span>,
    /// The last byte that wasn't a space, for telling a JavaScript regex from a division.
    prev: u8,
    /// How many shell `((` the scan is in, where `<<` is a shift, not a heredoc.
    arith: u32,
    /// CSS's `{` depth (`State::css`).
    depth: u8,
    /// Where the line's last `/` is, once a JavaScript regex has looked: none can close past it.
    last_slash: Option<Option<usize>>,
}

/// Part of a name: letters, digits, `_`, and anything not ASCII.
fn ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

impl Scan<'_> {
    fn at(&self, k: usize) -> u8 {
        self.b.get(k).copied().unwrap_or(0)
    }

    fn starts(&self, k: usize, with: &[u8]) -> bool {
        self.b.get(k..).is_some_and(|r| r.starts_with(with))
    }

    fn push(&mut self, from: usize, to: usize, tok: Tok) {
        if to <= from {
            return;
        }
        match self.out.last_mut() {
            Some(last) if last.tok == tok && last.to as usize == from => last.to = to as u32,
            _ => self.out.push(Span {
                from: from as u32,
                to: to as u32,
                tok,
            }),
        }
    }

    /// The end of the name starting at `k`.
    fn name_end(&self, mut k: usize) -> usize {
        while k < self.b.len() && ident(self.b[k]) {
            k += 1;
        }
        k
    }

    /// Code, from where the scan is to the line's end, or for PHP to just past `?>`, which
    /// returns `true` with the HTML to go on.
    fn code(&mut self, lang: Lang, mut inner: Inner, labels: &mut Labels) -> (Inner, bool) {
        // A heredoc, block comment or string the line before left open goes on first.
        if inner != Inner::Code {
            inner = self.resume(lang, inner, labels);
            if inner != Inner::Code {
                return (inner, false);
            }
        }
        let php = lang == Lang::Php;
        // A heredoc that starts on this line starts on the next one.
        let mut pending: Option<Inner> = None;
        let line_start = self.i;
        // The first thing on the line, for YAML's keys, TOML's tables and C's directives.
        let first = (line_start..self.b.len())
            .find(|&k| !matches!(self.b[k], b' ' | b'\t'))
            .unwrap_or(self.b.len());
        if lang == Lang::Toml && self.at(first) == b'[' {
            // `[table]` or `[[array]]`.
            let end = self.find(first, b"]").map_or(self.b.len(), |k| {
                k + 1 + usize::from(self.at(k + 1) == b']')
            });
            self.push(first, end, Tok::Keyword);
            self.i = end;
        }
        if lang == Lang::Yaml {
            self.yaml_key(first);
        }
        // CSS's values, after a property's colon, where `#abc` is a colour rather than an id.
        let mut css_value = false;
        while self.i < self.b.len() {
            let i = self.i;
            let c = self.b[i];
            if php && c == b'?' && self.at(i + 1) == b'>' {
                self.push(i, i + 2, Tok::Keyword);
                self.i = i + 2;
                return (Inner::Code, true);
            }
            if c == b' ' || c == b'\t' {
                self.i += 1;
                continue;
            }
            if lang == Lang::Shell {
                // A backslash outside quotes takes the next character as it is: `it\'s`.
                if c == b'\\' {
                    self.i = (i + if self.at(i + 1).is_ascii() { 2 } else { 1 }).min(self.b.len());
                    continue;
                }
                // In `(( … ))` and `$(( … ))`, `<<` shifts.
                if c == b'(' && self.at(i + 1) == b'(' {
                    self.arith += 1;
                    self.i += 2;
                    continue;
                }
                if c == b')' && self.at(i + 1) == b')' && self.arith > 0 {
                    self.arith -= 1;
                    self.i += 2;
                    continue;
                }
            }
            // Comments.
            let slashes = matches!(
                lang,
                Lang::Rust | Lang::C | Lang::Js | Lang::Go | Lang::Php | Lang::Json
            );
            let hash = match lang {
                Lang::Python | Lang::Toml => true,
                Lang::Php => self.at(i + 1) != b'[',
                // Only at a word's start: `$#` and `${#x}` aren't comments.
                Lang::Shell | Lang::Yaml => {
                    i == line_start
                        || matches!(self.b[i - 1], b' ' | b'\t' | b';' | b'(' | b'|' | b'&')
                }
                _ => false,
            };
            if (slashes && c == b'/' && self.at(i + 1) == b'/') || (hash && c == b'#') {
                // PHP's `?>` ends a line comment, and the PHP with it.
                let end = if php {
                    self.find(i, b"?>").unwrap_or(self.b.len())
                } else {
                    self.b.len()
                };
                self.push(i, end, Tok::Comment);
                self.i = end;
                continue;
            }
            if matches!(
                lang,
                Lang::Rust | Lang::C | Lang::Js | Lang::Go | Lang::Php | Lang::Json | Lang::Css
            ) && c == b'/'
                && self.at(i + 1) == b'*'
            {
                self.i = i + 2;
                let open = self.resume_block(lang, 1, i);
                if open != Inner::Code {
                    return (pending.unwrap_or(open), false);
                }
                continue;
            }
            // Strings.
            if let Some(open) = self.string_start(lang, i, labels, &mut pending) {
                if open != Inner::Code {
                    // A heredoc that starts on this line comes first: its lines are next.
                    return (pending.unwrap_or(open), false);
                }
                self.prev = b'"';
                continue;
            }
            // Numbers, not part of a name.
            let after_name = i > 0
                && (ident(self.b[i - 1])
                    || (lang == Lang::Shell && matches!(self.b[i - 1], b'-' | b'.' | b'/')));
            if c.is_ascii_digit() && !after_name {
                let end = self.number_end(lang, i);
                if lang == Lang::Shell
                    && (ident(self.at(end)) || matches!(self.at(end), b'-' | b'/'))
                {
                    // Part of a word, like `2fa` or `x86-64`.
                    self.i = self.name_end(end).max(end + 1);
                    continue;
                }
                self.push(i, end, Tok::Number);
                self.i = end;
                self.prev = b'0';
                continue;
            }
            if lang == Lang::Css {
                match c {
                    b':' => css_value = self.depth > 0,
                    b'{' => {
                        css_value = false;
                        self.depth = self.depth.saturating_add(1);
                    }
                    b'}' => {
                        css_value = false;
                        self.depth = self.depth.saturating_sub(1);
                    }
                    b';' => css_value = false,
                    b'#' if css_value => {
                        let end = self.name_end(i + 1);
                        if matches!(end - i - 1, 3 | 4 | 6 | 8)
                            && self.b[i + 1..end].iter().all(u8::is_ascii_hexdigit)
                        {
                            self.push(i, end, Tok::Number);
                            self.i = end;
                            continue;
                        }
                    }
                    b'@' | b'!' => {
                        let end = self.name_end(i + 1);
                        if end > i + 1 {
                            self.push(i, end, Tok::Keyword);
                            self.i = end;
                            continue;
                        }
                    }
                    b'.' if self.at(i + 1).is_ascii_digit() && !after_name => {
                        let end = self.number_end(lang, i + 1);
                        self.push(i, end, Tok::Number);
                        self.i = end;
                        continue;
                    }
                    _ => {}
                }
            }
            // A C or C++ directive, and an included header.
            if lang == Lang::C && c == b'#' && i == first {
                let mut k = i + 1;
                while matches!(self.at(k), b' ' | b'\t') {
                    k += 1;
                }
                let end = self.name_end(k);
                self.push(i, end, Tok::Keyword);
                self.i = end;
                if &self.b[k..end] == b"include" {
                    let mut k = end;
                    while matches!(self.at(k), b' ' | b'\t') {
                        k += 1;
                    }
                    if self.at(k) == b'<'
                        && let Some(close) = self.find(k, b">")
                    {
                        self.push(k, close + 1, Tok::String);
                        self.i = close + 1;
                    }
                }
                continue;
            }
            // A regex in JavaScript, where a value can start: colour it as a string.
            if lang == Lang::Js
                && c == b'/'
                && (self.prev == 0 || b"(,=:[!&|?{};+-*%<>~^".contains(&self.prev))
                && let Some(end) = self.regex_end(i)
            {
                self.push(i, end, Tok::String);
                self.i = end;
                self.prev = b'/';
                continue;
            }
            if ident(c) || (lang == Lang::Css && c == b'-' && !self.at(i + 1).is_ascii_digit()) {
                let end = self.name_end(i + 1);
                let word = &self.b[i..end];
                // Rust's byte, C and raw strings and byte characters: the prefix goes with it.
                if lang == Lang::Rust
                    && matches!(word, b"r" | b"br" | b"cr" | b"b" | b"c")
                    && let Some(open) = self.rust_prefixed(i, end)
                {
                    if open != Inner::Code {
                        return (pending.unwrap_or(open), false);
                    }
                    continue;
                }
                // Python's string prefixes: r, b, f, u and their pairs.
                if lang == Lang::Python
                    && word.len() <= 2
                    && word.iter().all(|c| b"rbfuRBFU".contains(c))
                    && matches!(self.at(end), b'"' | b'\'')
                {
                    self.i = end;
                    if let Some(open) = self.string_start(lang, end, labels, &mut pending) {
                        if let Some(first) = self.out.last_mut().filter(|s| s.from as usize == end)
                        {
                            first.from = i as u32;
                        }
                        if open != Inner::Code {
                            return (pending.unwrap_or(open), false);
                        }
                    }
                    continue;
                }
                let shell_word = lang != Lang::Shell
                    || (!(i > 0 && matches!(self.b[i - 1], b'$' | b'-' | b'.' | b'/' | b'{'))
                        && !matches!(self.at(end), b'-' | b'.' | b'/' | b'='));
                // A member or a variable is a name, whatever it's called: PHP's `$list`,
                // `->class` and `Foo::new`, JavaScript's `obj.type`. Not after a range or a
                // spread (`0..self.n`, `...this`), nor after `->` or `::` where those don't lead
                // to a member (Rust's `-> Self` and `Self::new`, Python's `-> None`). Rust's
                // `.await` is a keyword wherever it is.
                let dot = |n: usize| i >= n && self.b[i - n] == b'.';
                let member = i > 0
                    && (self.b[i - 1] == b'$'
                        || (dot(1) && !dot(2))
                        || (matches!(lang, Lang::Php | Lang::Js)
                            && i > 1
                            && matches!(&self.b[i - 2..i], b"->" | b"::")));
                let member = member && !(lang == Lang::Rust && word == b"await");
                if shell_word && !member && keyword(lang, word) {
                    self.push(i, end, Tok::Keyword);
                }
                self.i = end;
                self.prev = b'a';
                continue;
            }
            // Bytes past ASCII are part of a name, above, so this is a whole character.
            self.prev = c;
            self.i += 1;
        }
        (pending.unwrap_or(Inner::Code), false)
    }

    /// Where `what` next starts, from `k`.
    fn find(&self, k: usize, what: &[u8]) -> Option<usize> {
        self.b
            .get(k..)?
            .windows(what.len())
            .position(|w| w == what)
            .map(|p| k + p)
    }

    /// The end of a number starting at `k`: digits and letters (for `0x1f`, `10u8`, `1e3` and
    /// units), a point followed by a digit, and an exponent's sign. TOML's dates and times go on
    /// through `-` and `:`.
    fn number_end(&self, lang: Lang, start: usize) -> usize {
        let mut k = start;
        while k < self.b.len() {
            let c = self.b[k];
            let next = self.at(k + 1);
            let ok = c.is_ascii_alphanumeric()
                || c == b'_'
                || (c == b'.' && next.is_ascii_digit())
                || (matches!(c, b'+' | b'-') && matches!(self.b[k - 1], b'e' | b'E') && next.is_ascii_digit() && !self.b[start..].starts_with(b"0x"))
                || (lang == Lang::Toml && matches!(c, b'-' | b':') && next.is_ascii_digit())
                || (lang == Lang::Css && c == b'%')
                // C++14's digit separators: `1'000'000`.
                || (lang == Lang::C && c == b'\'' && next.is_ascii_hexdigit() && self.b[k - 1].is_ascii_hexdigit());
            if !ok {
                break;
            }
            k += 1;
        }
        k
    }

    /// The end of a JavaScript regex starting at `k`, if it closes on this line.
    fn regex_end(&mut self, k: usize) -> Option<usize> {
        if matches!(self.at(k + 1), b'/' | b'*' | 0) {
            return None;
        }
        // Only as far as the line's last `/`, and no further than any real regex runs, so a
        // long line of divisions (minified code) can't take as long as its length squared.
        let b = self.b;
        let last = *self
            .last_slash
            .get_or_insert_with(|| b.iter().rposition(|&c| c == b'/'));
        let stop = last.map_or(0, |l| l + 1).min(k + 1 + REGEX_MAX);
        let (mut j, mut class) = (k + 1, false);
        while j < stop {
            match self.b[j] {
                b'\\' => j += 1,
                b'[' => class = true,
                b']' => class = false,
                b'/' if !class => return Some(self.name_end(j + 1)),
                _ => {}
            }
            j += 1;
        }
        None
    }

    /// A string starting at `k`, if one does: coloured to its end on this line, and `Some` with
    /// the state if it runs on (or `Inner::Code` if it closed). `None` if nothing starts there.
    fn string_start(
        &mut self,
        lang: Lang,
        k: usize,
        labels: &mut Labels,
        pending: &mut Option<Inner>,
    ) -> Option<Inner> {
        let c = self.b[k];
        // Heredocs: PHP's `<<<`, the shell's `<<` (not its `<<<` here-string).
        if c == b'<' && self.starts(k, b"<<") {
            let (here, mut j) = match lang {
                Lang::Php if self.starts(k, b"<<<") => (Here::Php, k + 3),
                Lang::Shell if !self.starts(k, b"<<<") && self.arith == 0 => (
                    if self.at(k + 2) == b'-' {
                        Here::ShellTabs
                    } else {
                        Here::Shell
                    },
                    k + 2 + usize::from(self.at(k + 2) == b'-'),
                ),
                _ => return None,
            };
            while matches!(self.at(j), b' ' | b'\t') {
                j += 1;
            }
            let quote = matches!(self.at(j), b'\'' | b'"').then(|| self.at(j));
            let from = j + usize::from(quote.is_some());
            let end = self.name_end(from);
            if end == from || self.at(from).is_ascii_digit() {
                return None;
            }
            let label = std::str::from_utf8(&self.b[from..end]).unwrap_or("");
            let id = labels.id(label);
            let close = end + usize::from(quote.is_some_and(|q| self.at(end) == q));
            self.push(k, close, Tok::String);
            self.i = close;
            *pending = Some(Inner::Heredoc {
                label: id,
                kind: here,
            });
            return Some(Inner::Code);
        }
        let (quote, escapes, multi) = match (lang, c) {
            (Lang::Rust, b'"') => (b'"', true, true),
            (Lang::Rust, b'\'') => return self.rust_char(k),
            // In YAML a quote starts a string only where a value or an item does: in `don't`
            // it's just a letter.
            (Lang::Yaml, _)
                if !self.b[..k]
                    .iter()
                    .rev()
                    .find(|&&c| c != b' ' && c != b'\t')
                    .is_none_or(|c| b":-[{,?".contains(c)) =>
            {
                return None;
            }
            (Lang::C | Lang::Json | Lang::Css | Lang::Yaml, b'"') => (b'"', true, false),
            (Lang::C | Lang::Css | Lang::Yaml, b'\'') => (b'\'', lang != Lang::Yaml, false),
            (Lang::Python | Lang::Toml, b'"' | b'\'') => {
                if self.starts(k, &[c, c, c]) {
                    self.i = k + 3;
                    return Some(self.resume_str(
                        Inner::Str {
                            quote: c,
                            escapes: c == b'"' || lang == Lang::Python,
                            triple: true,
                            hashes: 0,
                        },
                        k,
                    ));
                }
                (c, c == b'"' || lang == Lang::Python, false)
            }
            (Lang::Js, b'"' | b'\'') => (c, true, false),
            (Lang::Js, b'`') => (b'`', true, true),
            (Lang::Go, b'"') => (b'"', true, false),
            (Lang::Go, b'\'') => (b'\'', true, false),
            (Lang::Go, b'`') => (b'`', false, true),
            (Lang::Php, b'"' | b'\'') => (c, true, true),
            (Lang::Shell, b'\'') => (b'\'', false, true),
            (Lang::Shell, b'"') => (b'"', true, true),
            _ => return None,
        };
        self.i = k + 1;
        let open = self.resume_str(
            Inner::Str {
                quote,
                escapes,
                triple: false,
                hashes: 0,
            },
            k,
        );
        // One that only lasts a line ends with it.
        Some(if multi { open } else { Inner::Code })
    }

    /// Rust's `'a'`, `'\n'` and `'\u{1f600}'`, or a lifetime (`'a`), which is left as it is.
    fn rust_char(&mut self, k: usize) -> Option<Inner> {
        if self.at(k + 1) == b'\\' {
            let close = (k + 3..self.b.len().min(k + 14)).find(|&j| self.b[j] == b'\'')?;
            self.push(k, close + 1, Tok::String);
            self.i = close + 1;
            return Some(Inner::Code);
        }
        // The character after the quote, by its first byte's length.
        let len = match self.at(k + 1) {
            0xf0.. => 4,
            0xe0.. => 3,
            0xc0.. => 2,
            _ => 1,
        };
        let close = k + 1 + len;
        if self.at(close) == b'\'' {
            self.push(k, close + 1, Tok::String);
            self.i = close + 1;
        } else {
            // A lifetime or a label.
            self.i = self.name_end(k + 1).max(k + 1);
        }
        Some(Inner::Code)
    }

    /// Rust's `r"…"`, `r#"…"#`, `b"…"`, `br"…"`, `c"…"` and `b'x'`, with the prefix `[k, end)`.
    fn rust_prefixed(&mut self, k: usize, end: usize) -> Option<Inner> {
        let word = &self.b[k..end];
        let raw = word.ends_with(b"r");
        if raw {
            let hashes = self.b[end..].iter().take_while(|&&c| c == b'#').count();
            if self.at(end + hashes) != b'"' || hashes > 255 {
                return None;
            }
            self.i = end + hashes + 1;
            return Some(self.resume_str(
                Inner::Str {
                    quote: b'"',
                    escapes: false,
                    triple: false,
                    hashes: hashes as u8,
                },
                k,
            ));
        }
        match self.at(end) {
            b'"' => {
                self.i = end + 1;
                Some(self.resume_str(
                    Inner::Str {
                        quote: b'"',
                        escapes: true,
                        triple: false,
                        hashes: 0,
                    },
                    k,
                ))
            }
            b'\'' if word == b"b" => {
                let start = self.out.len();
                let got = self.rust_char(end);
                if let Some(s) = self.out.get_mut(start).filter(|s| s.from as usize == end) {
                    s.from = k as u32;
                }
                got
            }
            _ => None,
        }
    }

    /// Goes on with what the line before left open.
    fn resume(&mut self, lang: Lang, inner: Inner, labels: &Labels) -> Inner {
        match inner {
            Inner::Code => Inner::Code,
            Inner::Block(depth) => self.resume_block(lang, depth, self.i),
            Inner::Str { .. } => self.resume_str(inner, self.i),
            Inner::Heredoc { label, kind } => {
                let name = labels.get(label).as_bytes();
                let rest = &self.b[self.i..];
                let indent = match kind {
                    Here::Shell => 0,
                    Here::ShellTabs => rest.iter().take_while(|&&c| c == b'\t').count(),
                    Here::Php => rest
                        .iter()
                        .take_while(|&&c| matches!(c, b' ' | b'\t'))
                        .count(),
                };
                let after = indent + name.len();
                let closes = !name.is_empty()
                    && rest[indent..].starts_with(name)
                    && match kind {
                        Here::Php => rest.get(after).is_none_or(|&c| !ident(c)),
                        _ => after == rest.len(),
                    };
                let end = if closes { self.i + after } else { self.b.len() };
                self.push(self.i, end, Tok::String);
                self.i = end;
                if closes { Inner::Code } else { inner }
            }
        }
    }

    /// A block comment from `from` (where it started on this line, or the line's start), the
    /// scan being inside it `depth` deep.
    fn resume_block(&mut self, lang: Lang, mut depth: u8, from: usize) -> Inner {
        let mut k = self.i;
        while k < self.b.len() {
            if self.starts(k, b"*/") {
                depth -= 1;
                k += 2;
                if depth == 0 {
                    self.push(from, k, Tok::Comment);
                    self.i = k;
                    return Inner::Code;
                }
                continue;
            }
            if lang == Lang::Rust && self.starts(k, b"/*") {
                depth = depth.saturating_add(1);
                k += 2;
                continue;
            }
            k += 1;
        }
        self.push(from, self.b.len(), Tok::Comment);
        self.i = self.b.len();
        Inner::Block(depth)
    }

    /// A string from `from`, the scan being inside it. `Inner::Code` once it closes.
    fn resume_str(&mut self, inner: Inner, from: usize) -> Inner {
        let Inner::Str {
            quote,
            escapes,
            triple,
            hashes,
        } = inner
        else {
            return inner;
        };
        let mut k = self.i;
        while k < self.b.len() {
            let c = self.b[k];
            if escapes && c == b'\\' {
                k += 2;
                continue;
            }
            if c == quote {
                let end = k + if triple { 3 } else { 1 } + hashes as usize;
                let closes = end <= self.b.len()
                    && self.b[k..end].iter().enumerate().all(|(n, &x)| {
                        x == if n < end - k - hashes as usize {
                            quote
                        } else {
                            b'#'
                        }
                    });
                if closes {
                    self.push(from, end, Tok::String);
                    self.i = end;
                    return Inner::Code;
                }
            }
            k += 1;
        }
        self.push(from, self.b.len(), Tok::String);
        self.i = self.b.len();
        inner
    }

    /// A YAML mapping key at the line's start (after any `- `), coloured as a keyword.
    fn yaml_key(&mut self, first: usize) {
        let mut k = first;
        while self.at(k) == b'-' && matches!(self.at(k + 1), b' ' | b'\t') {
            k += 2;
            while matches!(self.at(k), b' ' | b'\t') {
                k += 1;
            }
        }
        if matches!(
            self.at(k),
            b'#' | b'\''
                | b'"'
                | b'{'
                | b'['
                | b'&'
                | b'*'
                | b'!'
                | b'|'
                | b'>'
                | b'%'
                | b'@'
                | b'`'
                | 0
        ) {
            return;
        }
        let Some(colon) = (k..self.b.len())
            .find(|&j| self.b[j] == b':' && matches!(self.at(j + 1), b' ' | b'\t' | 0))
        else {
            return;
        };
        if self.b[k..colon].contains(&b'#') {
            return;
        }
        self.push(k, colon, Tok::Keyword);
        self.i = colon;
    }

    /// HTML from where the scan is, to the line's end, or for PHP to just past `<?php`, `<?=` or
    /// `<?`, which returns `true` with the PHP to go on.
    fn html(&mut self, mut st: Html, php: bool) -> (Html, bool) {
        while self.i < self.b.len() {
            let i = self.i;
            if php && self.starts(i, b"<?") {
                let end = if self.b[i..].len() >= 5
                    && self.b[i + 2..i + 5].eq_ignore_ascii_case(b"php")
                {
                    i + 5
                } else if self.at(i + 2) == b'=' {
                    i + 3
                } else {
                    i + 2
                };
                self.push(i, end, Tok::Keyword);
                self.i = end;
                return (st, true);
            }
            let c = self.b[i];
            match st {
                Html::Comment => {
                    // To its end, or to PHP starting inside it, or to the line's end.
                    let close = self.find(i, b"-->");
                    let code = if php { self.find(i, b"<?") } else { None };
                    match (close, code) {
                        (Some(k), c) if c.is_none_or(|c| k < c) => {
                            self.push(i, k + 3, Tok::Comment);
                            self.i = k + 3;
                            st = Html::Text;
                        }
                        (_, c) => {
                            let stop = c.unwrap_or(self.b.len());
                            self.push(i, stop, Tok::Comment);
                            self.i = stop;
                        }
                    }
                }
                Html::Raw(r) => {
                    // To its closing tag, which Text then colours, or to PHP inside it.
                    let name = RAW[(r as usize - 1).min(RAW.len() - 1)];
                    let close = (i..self.b.len()).find(|&k| {
                        (self.b[k] == b'<'
                            && self.at(k + 1) == b'/'
                            && self
                                .b
                                .get(k + 2..k + 2 + name.len())
                                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                            && !ident(self.at(k + 2 + name.len())))
                            || (php && self.starts(k, b"<?"))
                    });
                    match close {
                        Some(k) if !self.starts(k, b"<?") => {
                            self.i = k;
                            st = Html::Text;
                        }
                        Some(k) => self.i = k,
                        None => self.i = self.b.len(),
                    }
                }
                Html::Attr(q, r) => {
                    let stop = (i..self.b.len())
                        .find(|&k| self.b[k] == q || (php && self.starts(k, b"<?")))
                        .unwrap_or(self.b.len());
                    if self.at(stop) == q {
                        self.push(i, stop + 1, Tok::String);
                        self.i = stop + 1;
                        st = Html::Tag(r);
                    } else {
                        self.push(i, stop, Tok::String);
                        self.i = stop;
                    }
                }
                Html::Tag(r) => match c {
                    b'>' => {
                        self.push(i, i + 1, Tok::Keyword);
                        self.i += 1;
                        st = if r > 0 { Html::Raw(r) } else { Html::Text };
                    }
                    b'/' if self.at(i + 1) == b'>' => {
                        self.push(i, i + 2, Tok::Keyword);
                        self.i += 2;
                        st = Html::Text;
                    }
                    b'"' | b'\'' => {
                        self.push(i, i + 1, Tok::String);
                        self.i += 1;
                        st = Html::Attr(c, r);
                    }
                    _ => self.i += 1,
                },
                Html::Text => {
                    if self.starts(i, b"<!--") {
                        self.push(i, i + 4, Tok::Comment);
                        self.i = i + 4;
                        st = Html::Comment;
                    } else if c == b'<'
                        && (self.at(i + 1).is_ascii_alphabetic()
                            || matches!(self.at(i + 1), b'/' | b'!'))
                    {
                        let from = i + 1 + usize::from(matches!(self.at(i + 1), b'/' | b'!'));
                        let mut end = self.name_end(from);
                        while matches!(self.at(end), b'-' | b':' | b'.') {
                            end = self.name_end(end + 1);
                        }
                        self.push(i, end, Tok::Keyword);
                        self.i = end;
                        // An opening `<script` or `<style`, whose text is raw.
                        let raw = if self.at(i + 1) == b'/' {
                            None
                        } else {
                            RAW.iter()
                                .position(|n| self.b[from..end].eq_ignore_ascii_case(n))
                        };
                        st = Html::Tag(raw.map_or(0, |n| n as u8 + 1));
                    } else {
                        self.i += 1;
                    }
                }
            }
        }
        (st, false)
    }
}

/// Whether a word is one of a language's keywords (and its constants, like `true`).
fn keyword(lang: Lang, word: &[u8]) -> bool {
    let list: &[&str] = match lang {
        Lang::Rust => RUST,
        Lang::C => C,
        Lang::Python => PYTHON,
        Lang::Js => JS,
        Lang::Shell => SHELL,
        Lang::Go => GO,
        Lang::Php => {
            // PHP's keywords are the same in any case.
            if word.len() > 16 {
                return false;
            }
            let mut buf = [0u8; 16];
            let lower = &mut buf[..word.len()];
            lower.copy_from_slice(word);
            lower.make_ascii_lowercase();
            return PHP.binary_search_by(|k| k.as_bytes().cmp(lower)).is_ok();
        }
        Lang::Json | Lang::Toml => LITERALS,
        Lang::Yaml => YAML,
        Lang::Html | Lang::Css => return false,
    };
    list.binary_search_by(|k| k.as_bytes().cmp(word)).is_ok()
}

// Each list is sorted, for a binary search.
const RUST: &[&str] = &[
    "Self", "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type",
    "union", "unsafe", "use", "where", "while",
];
const C: &[&str] = &[
    "NULL",
    "auto",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "constexpr",
    "continue",
    "default",
    "delete",
    "do",
    "double",
    "else",
    "enum",
    "explicit",
    "extern",
    "false",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "namespace",
    "new",
    "noexcept",
    "nullptr",
    "operator",
    "override",
    "private",
    "protected",
    "public",
    "register",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "template",
    "this",
    "throw",
    "true",
    "try",
    "typedef",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "while",
];
const PYTHON: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];
const JS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "declare",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "with",
    "yield",
];
const SHELL: &[&str] = &[
    "case", "declare", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function",
    "if", "in", "local", "readonly", "return", "select", "then", "until", "while",
];
const GO: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "false",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "iota",
    "map",
    "nil",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "true",
    "type",
    "var",
];
const PHP: &[&str] = &[
    "abstract",
    "and",
    "array",
    "as",
    "break",
    "callable",
    "case",
    "catch",
    "class",
    "clone",
    "const",
    "continue",
    "declare",
    "default",
    "do",
    "echo",
    "else",
    "elseif",
    "empty",
    "enddeclare",
    "endfor",
    "endforeach",
    "endif",
    "endswitch",
    "endwhile",
    "enum",
    "extends",
    "false",
    "final",
    "finally",
    "fn",
    "for",
    "foreach",
    "function",
    "global",
    "goto",
    "if",
    "implements",
    "include",
    "include_once",
    "instanceof",
    "insteadof",
    "interface",
    "isset",
    "list",
    "match",
    "namespace",
    "new",
    "null",
    "or",
    "parent",
    "print",
    "private",
    "protected",
    "public",
    "readonly",
    "require",
    "require_once",
    "return",
    "self",
    "static",
    "switch",
    "throw",
    "trait",
    "true",
    "try",
    "unset",
    "use",
    "var",
    "while",
    "xor",
    "yield",
];
const LITERALS: &[&str] = &["false", "null", "true"];
const YAML: &[&str] = &[
    "False", "NO", "No", "Null", "TRUE", "True", "YES", "Yes", "false", "no", "null", "off", "on",
    "true", "yes",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Each line's coloured runs, as (text, kind), tokenized from the first line's start.
    fn colour(lang: Lang, text: &str) -> Vec<Vec<(String, Tok)>> {
        let mut labels = Labels::default();
        let mut state = State::default();
        text.split('\n')
            .map(|l| {
                let mut out = Vec::new();
                state = line(lang, state, l, &mut labels, &mut out);
                out.iter()
                    .map(|s| (l[s.from as usize..s.to as usize].to_string(), s.tok))
                    .collect()
            })
            .collect()
    }

    fn of(runs: &[Vec<(String, Tok)>], tok: Tok) -> Vec<&str> {
        runs.iter()
            .flatten()
            .filter(|(_, t)| *t == tok)
            .map(|(s, _)| s.as_str())
            .collect()
    }

    use Tok::{Comment, Keyword, Number, String as Str};

    #[test]
    fn every_keyword_list_is_sorted() {
        for list in [RUST, C, PYTHON, JS, SHELL, GO, PHP, LITERALS, YAML] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "{list:?}");
        }
    }

    #[test]
    fn languages_come_from_names_shebangs_and_fences() {
        assert_eq!(Lang::for_file("main.rs", ""), Some(Lang::Rust));
        assert_eq!(Lang::for_file("Index.PHP", ""), Some(Lang::Php));
        assert_eq!(Lang::for_file("app.tsx", ""), Some(Lang::Js));
        assert_eq!(Lang::for_file("PKGBUILD", ""), Some(Lang::Shell));
        assert_eq!(Lang::for_file("notes.txt", ""), None);
        assert_eq!(Lang::for_file("README.md", ""), None);
        assert_eq!(
            Lang::for_file(".rs", ""),
            None,
            "a hidden file named for an extension isn't one"
        );
        assert_eq!(
            Lang::for_file("deploy", "#!/usr/bin/env bash\nset -e\n"),
            Some(Lang::Shell)
        );
        assert_eq!(
            Lang::for_file("tool", "#!/usr/bin/env -S python3.12 -u\n"),
            Some(Lang::Python)
        );
        assert_eq!(Lang::for_file("tool", "#!/bin/sh\n"), Some(Lang::Shell));
        assert_eq!(Lang::for_file("tool", "no shebang\n"), None);
        assert_eq!(Lang::for_fence("rust,ignore"), Some(Lang::Rust));
        assert_eq!(Lang::for_fence("  TypeScript title=\"x\""), Some(Lang::Js));
        assert_eq!(Lang::for_fence("{.python}"), None);
        assert_eq!(Lang::for_fence("mermaid"), None);
        assert_eq!(Lang::for_fence(""), None);
        for lang in [
            Lang::Rust,
            Lang::C,
            Lang::Python,
            Lang::Js,
            Lang::Shell,
            Lang::Go,
            Lang::Php,
            Lang::Json,
            Lang::Toml,
            Lang::Yaml,
            Lang::Html,
            Lang::Css,
        ] {
            assert_eq!(
                Lang::from_name(lang.name()),
                Some(lang),
                "names go between the processes and back"
            );
        }
    }

    #[test]
    fn rust() {
        let r = colour(
            Lang::Rust,
            "fn main() -> u8 { // the start\n    let s = \"a \\\" b\"; let c = 'x'; let l: &'a str = r#\"raw \"quoted\"\"#;\n    /* outer /* nested */ still\n    comment */ 0x1f + 1_000 + 2.5e-3 + 7u8\n}",
        );
        assert_eq!(of(&r, Keyword), ["fn", "let", "let", "let"]);
        assert_eq!(
            of(&r, Str),
            ["\"a \\\" b\"", "'x'", "r#\"raw \"quoted\"\"#"],
            "a lifetime isn't a character"
        );
        assert_eq!(
            of(&r, Comment),
            [
                "// the start",
                "/* outer /* nested */ still",
                "    comment */"
            ]
        );
        assert_eq!(of(&r, Number), ["0x1f", "1_000", "2.5e-3", "7u8"]);
        // Byte strings, and a string that runs over lines.
        let r = colour(Lang::Rust, "let b = b'\\n'; let s = b\"one\ntwo\"; x1 1..2");
        assert_eq!(of(&r, Str), ["b'\\n'", "b\"one", "two\""]);
        assert_eq!(
            of(&r, Number),
            ["1", "2"],
            "a name's digits aren't a number, and a range isn't a point"
        );
    }

    #[test]
    fn c_and_cpp() {
        let r = colour(
            Lang::C,
            "#include <stdio.h>\n  # define MAX 10\nint main(void) { /* a\n b */ return printf(\"%d\\n\", 'c'); } // done",
        );
        assert_eq!(
            of(&r, Keyword),
            ["#include", "# define", "int", "void", "return"]
        );
        assert_eq!(of(&r, Str), ["<stdio.h>", "\"%d\\n\"", "'c'"]);
        assert_eq!(of(&r, Comment), ["/* a", " b */", "// done"]);
        assert_eq!(of(&r, Number), ["10"]);
        // An unclosed string ends with its line.
        let r = colour(Lang::C, "char *s = \"open\nint x;");
        assert_eq!(of(&r, Keyword), ["char", "int"]);
    }

    #[test]
    fn python() {
        let r = colour(
            Lang::Python,
            "def f(x):  # note\n    s = f'{x}' + rb\"raw\"\n    doc = \"\"\"one\n    two # not a comment\n    \"\"\"\n    return None if x else 3.14",
        );
        assert_eq!(of(&r, Keyword), ["def", "return", "None", "if", "else"]);
        assert_eq!(
            of(&r, Str),
            [
                "f'{x}'",
                "rb\"raw\"",
                "\"\"\"one",
                "    two # not a comment",
                "    \"\"\""
            ]
        );
        assert_eq!(of(&r, Comment), ["# note"]);
        assert_eq!(of(&r, Number), ["3.14"]);
    }

    #[test]
    fn javascript_and_typescript() {
        let r = colour(
            Lang::Js,
            "const re = /\"[/]x/g; // a regex\nlet t = `one\n${two}` / 2;\ninterface A { b: number }",
        );
        assert_eq!(of(&r, Keyword), ["const", "let", "interface"]);
        assert_eq!(
            of(&r, Str),
            ["/\"[/]x/g", "`one", "${two}`"],
            "a regex with a quote in it doesn't start a string"
        );
        assert_eq!(of(&r, Comment), ["// a regex"]);
        assert_eq!(of(&r, Number), ["2"], "after a value, a slash divides");
    }

    #[test]
    fn shell() {
        let r = colour(
            Lang::Shell,
            "if [ $# -gt 0 ]; then # args\n  echo \"${#x} it's\" 'one\ntwo' x2 3\nfi\ncat <<-EOF > out\n\tif not a keyword\n\tEOF\ndone",
        );
        assert_eq!(of(&r, Keyword), ["if", "then", "fi", "done"]);
        assert_eq!(
            of(&r, Comment),
            ["# args"],
            "$# and ${{#x}} aren't comments"
        );
        assert_eq!(
            of(&r, Str),
            [
                "\"${#x} it's\"",
                "'one",
                "two'",
                "<<-EOF",
                "\tif not a keyword",
                "\tEOF"
            ]
        );
        assert_eq!(of(&r, Number), ["0", "3"]);
        let r = colour(Lang::Shell, "cat <<'END'\n$x\n  END\nEND\nexport A=1");
        assert_eq!(
            of(&r, Str),
            ["<<'END'", "$x", "  END", "END"],
            "only the label alone ends it"
        );
        assert_eq!(of(&r, Keyword), ["export"]);
    }

    #[test]
    fn go() {
        let r = colour(
            Lang::Go,
            "package main\nfunc f() rune { s := `raw\nstill` /* c */ ; return 'x' + 0o17 }",
        );
        assert_eq!(of(&r, Keyword), ["package", "func", "return"]);
        assert_eq!(of(&r, Str), ["`raw", "still`", "'x'"]);
        assert_eq!(of(&r, Comment), ["/* c */"]);
        assert_eq!(of(&r, Number), ["0o17"]);
    }

    #[test]
    fn json_toml_and_yaml() {
        let r = colour(
            Lang::Json,
            "{\"a\": [1, -2.5e3, true, null], \"b\": \"x\\\"y\"} // jsonc",
        );
        assert_eq!(of(&r, Str), ["\"a\"", "\"b\"", "\"x\\\"y\""]);
        assert_eq!(of(&r, Number), ["1", "2.5e3"]);
        assert_eq!(of(&r, Keyword), ["true", "null"]);
        assert_eq!(of(&r, Comment), ["// jsonc"]);
        let r = colour(
            Lang::Toml,
            "[package] # the crate\nname = \"gannet\"\nwhen = 1979-05-27T07:32:00Z\ntext = '''\none\n'''\nok = true",
        );
        assert_eq!(of(&r, Keyword), ["[package]", "true"]);
        assert_eq!(of(&r, Str), ["\"gannet\"", "'''", "one", "'''"]);
        assert_eq!(of(&r, Comment), ["# the crate"]);
        assert_eq!(of(&r, Number), ["1979-05-27T07:32:00Z"]);
        let r = colour(
            Lang::Yaml,
            "# top\nname: \"x\" # note\n- run: echo a#b\n  with: yes\nurl: http://x\nport: 8080",
        );
        assert_eq!(
            of(&r, Keyword),
            ["name", "run", "with", "yes", "url", "port"]
        );
        assert_eq!(
            of(&r, Comment),
            ["# top", "# note"],
            "a # inside a word isn't a comment"
        );
        assert_eq!(of(&r, Number), ["8080"]);
    }

    #[test]
    fn html_and_css() {
        let r = colour(
            Lang::Html,
            "<!DOCTYPE html>\n<a href=\"x\n y\" class='z'>link</a> <!-- one\ntwo -->",
        );
        assert_eq!(of(&r, Keyword), ["<!DOCTYPE", ">", "<a", ">", "</a>"]);
        assert_eq!(of(&r, Str), ["\"x", " y\"", "'z'"]);
        assert_eq!(of(&r, Comment), ["<!-- one", "two -->"]);
        let r = colour(
            Lang::Css,
            "@media (min-width: 40em) { /* wide\n */ #main { color: #fff !important; width: 50%; margin: .5rem } }",
        );
        assert_eq!(of(&r, Keyword), ["@media", "!important"]);
        assert_eq!(
            of(&r, Number),
            ["40em", "#fff", "50%", ".5rem"],
            "#main is an id, not a colour"
        );
        assert_eq!(of(&r, Comment), ["/* wide", " */"]);
    }

    #[test]
    fn php_switches_between_html_and_code() {
        let r = colour(
            Lang::Php,
            "<h1 class=\"<?= $cls ?>\">if</h1>\n<?php\necho 'hi'; // to ?> <b>out</b>\n<?php IF ($x) { # hash\n  #[Attribute(\"a\")]\n  $s = \"one\ntwo\"; /* c */ ?>\n<p>done</p>",
        );
        assert_eq!(
            of(&r, Keyword),
            [
                "<h1", "<?=", "?>", ">", "</h1>", "<?php", "echo", "?>", "<b>", "</b>", "<?php",
                "IF", "?>", "<p>", "</p>"
            ],
            "if in HTML is a word; PHP's keywords are in any case"
        );
        assert_eq!(
            of(&r, Str),
            ["\"", "\"", "'hi'", "\"a\"", "\"one", "two\""],
            "the attribute's string goes on around the PHP"
        );
        assert_eq!(
            of(&r, Comment),
            ["// to ", "# hash", "/* c */"],
            "?> ends a line comment, and #[ isn't one"
        );
    }

    #[test]
    fn php_heredocs_and_nowdocs_run_on_until_their_label() {
        let r = colour(
            Lang::Php,
            "<?php\n$a = <<<EOT\n  Hello $name\n  EOTX not yet\n  EOT;\n$b = <<<'NOW'\nraw {$x}\nNOW . 'x';\nreturn 1;",
        );
        assert_eq!(
            of(&r, Str),
            [
                "<<<EOT",
                "  Hello $name",
                "  EOTX not yet",
                "  EOT",
                "<<<'NOW'",
                "raw {$x}",
                "NOW",
                "'x'"
            ]
        );
        assert_eq!(of(&r, Keyword), ["<?php", "return"]);
        assert_eq!(of(&r, Number), ["1"]);
    }

    #[test]
    fn a_shift_in_shell_arithmetic_isnt_a_heredoc() {
        let r = colour(
            Lang::Shell,
            "echo $(( 1<<n )) && (( x << y ))\nif true; then cat << EOF\nbody\nEOF\nfi",
        );
        assert_eq!(
            of(&r, Str),
            ["<< EOF", "body", "EOF"],
            "a heredoc's label may follow a space"
        );
        assert_eq!(
            of(&r, Keyword),
            ["if", "then", "fi"],
            "the arithmetic left the rest of the file alone"
        );
        assert_eq!(of(&r, Number), ["1"]);
    }

    #[test]
    fn a_backslash_in_shell_escapes_a_quote() {
        let r = colour(
            Lang::Shell,
            "echo it\\'s and \\\"so\\\" # note\nif x; then 'real'\nfi",
        );
        assert_eq!(of(&r, Str), ["'real'"]);
        assert_eq!(of(&r, Comment), ["# note"]);
        assert_eq!(of(&r, Keyword), ["if", "then", "fi"]);
    }

    #[test]
    fn windows_line_ends_are_ignored() {
        let r = colour(Lang::Shell, "cat <<EOF\r\nbody\r\nEOF\r\nif x\r");
        assert_eq!(of(&r, Str), ["<<EOF", "body", "EOF"]);
        assert_eq!(of(&r, Keyword), ["if"]);
        let r = colour(Lang::Yaml, "name: x\r\nport: 80\r");
        assert_eq!(of(&r, Keyword), ["name", "port"]);
        let r = colour(Lang::Php, "<?php $a = <<<EOT\r\nx\r\nEOT;\r\nreturn 1;\r");
        assert_eq!(of(&r, Keyword), ["<?php", "return"]);
    }

    #[test]
    fn script_and_style_text_is_raw_until_its_closing_tag() {
        let r = colour(
            Lang::Html,
            "<script type=\"x\">if (a <b && c) {}\n  x = '<div>';\n</SCRIPT><p class=\"y\">t</p>\n<style>a<b{}</style><i>",
        );
        assert_eq!(
            of(&r, Keyword),
            [
                "<script",
                ">",
                "</SCRIPT><p",
                ">",
                "</p>",
                "<style>",
                "</style><i>"
            ]
        );
        assert_eq!(
            of(&r, Str),
            ["\"x\"", "\"y\""],
            "a quote in a script starts no attribute"
        );
        let r = colour(
            Lang::Php,
            "<script>var a = 1 <x;<?php echo 'hi' ?> b</script><b>",
        );
        assert_eq!(
            of(&r, Keyword),
            ["<script>", "<?php", "echo", "?>", "</script><b>"]
        );
    }

    #[test]
    fn a_long_line_of_slashes_stays_fast() {
        let line = "x = a / b / c ".repeat(10_000) + "= /";
        let start = std::time::Instant::now();
        let r = colour(Lang::Js, &line);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "{:?}",
            start.elapsed()
        );
        assert!(of(&r, Str).is_empty());
        let mut long = String::from("x = (/");
        long += &"a".repeat(5000);
        long += "/)";
        assert!(
            of(&colour(Lang::Js, &long), Str).is_empty(),
            "a regex longer than any real one isn't looked for"
        );
        assert_eq!(
            of(&colour(Lang::Js, "f(/a\\/b[/]/g, 1 / 2)"), Str),
            ["/a\\/b[/]/g"]
        );
    }

    #[test]
    fn a_quote_inside_a_word_isnt_a_string() {
        let r = colour(
            Lang::Yaml,
            "msg: don't stop # c\nnext: 'quoted'\n- \"item\"\nflow: [a, 'b']",
        );
        assert_eq!(of(&r, Str), ["'quoted'", "\"item\"", "'b'"]);
        assert_eq!(of(&r, Comment), ["# c"]);
        let r = colour(Lang::C, "int n = 1'000'000; char c = 'x';");
        assert_eq!(of(&r, Number), ["1'000'000"]);
        assert_eq!(of(&r, Str), ["'x'"]);
    }

    #[test]
    fn members_and_variables_are_names_not_keywords() {
        let r = colour(
            Lang::Php,
            "<?php $list = $this->class; static::new(); return $x;",
        );
        assert_eq!(of(&r, Keyword), ["<?php", "static", "return"]);
        let r = colour(Lang::Js, "if (obj.type || a?.class) return this;");
        assert_eq!(of(&r, Keyword), ["if", "return", "this"]);
        let r = colour(
            Lang::Rust,
            "let f = x.await; Foo::type_of(); self.match_it();",
        );
        assert_eq!(of(&r, Keyword), ["let", "await", "self"]);
    }

    #[test]
    fn keywords_after_a_range_a_spread_or_a_path_stay_keywords() {
        assert_eq!(
            of(
                &colour(
                    Lang::Rust,
                    "for i in 0..self.n {} fn f() -> Self { Self::new() } x.await"
                ),
                Keyword
            ),
            ["for", "in", "self", "fn", "Self", "Self", "await"]
        );
        assert_eq!(
            of(&colour(Lang::Js, "f(...this.args); a.this"), Keyword),
            ["this"]
        );
        assert_eq!(
            of(&colour(Lang::Go, "func f(a ...interface{}) {}"), Keyword),
            ["func", "interface"]
        );
        assert_eq!(
            of(
                &colour(Lang::Python, "def f() -> None: return x.None"),
                Keyword
            ),
            ["def", "None", "return"]
        );
        assert_eq!(
            of(
                &colour(Lang::C, "auto f() -> int { return std::nullptr; }"),
                Keyword
            ),
            ["auto", "int", "return", "nullptr"]
        );
        assert_eq!(
            of(
                &colour(
                    Lang::Php,
                    "<?php $a->class; Foo::new; ...$args; [...self::X];"
                ),
                Keyword
            ),
            ["<?php", "self"]
        );
    }

    #[test]
    fn a_css_id_in_a_selector_isnt_a_colour() {
        let r = colour(
            Lang::Css,
            "a:hover #add, #fff {\n  color: #add;\n}\n#bad:focus { x: 1 }",
        );
        assert_eq!(of(&r, Number), ["#add", "1"]);
    }

    #[test]
    fn a_python_prefix_right_after_a_string_goes_with_its_own() {
        let r = colour(Lang::Python, "x = \"a\"f\"b\" 'c' rb'd'");
        assert_eq!(of(&r, Str), ["\"a\"", "f\"b\"", "'c'", "rb'd'"]);
    }

    #[test]
    fn a_heredoc_comes_first_when_a_string_opens_after_it() {
        let r = colour(Lang::Shell, "cat <<EOF; echo \"open\nbody\nEOF\nif x");
        assert_eq!(of(&r, Str), ["<<EOF", "\"open", "body", "EOF"]);
        assert_eq!(of(&r, Keyword), ["if"]);
        let r = colour(Lang::Php, "<?php $a = <<<EOT . 'run\nbody\nEOT;\nreturn 1;");
        assert_eq!(of(&r, Str), ["<<<EOT", "'run", "body", "EOT"]);
        assert_eq!(of(&r, Keyword), ["<?php", "return"]);
    }

    #[test]
    fn a_line_resumes_from_the_state_the_line_before_left() {
        // What a viewer does when it jumps: tokenize from a remembered line start.
        let mut labels = Labels::default();
        let mut out = Vec::new();
        let open = line(
            Lang::Rust,
            State::default(),
            "let a = 1; /* starts",
            &mut labels,
            &mut out,
        );
        assert_ne!(open, State::default());
        out.clear();
        let after = line(Lang::Rust, open, "ends */ let b", &mut labels, &mut out);
        assert_eq!(after, State::default());
        assert_eq!(
            out,
            [
                Span {
                    from: 0,
                    to: 7,
                    tok: Comment
                },
                Span {
                    from: 8,
                    to: 11,
                    tok: Keyword
                }
            ]
        );
    }

    #[test]
    fn runs_are_in_order_and_on_character_boundaries() {
        let text = "é = \"ü\" + 'ß' // ✓\n<?php /* ✓ */ 'é' ?> ü";
        for lang in [
            Lang::Rust,
            Lang::C,
            Lang::Python,
            Lang::Js,
            Lang::Shell,
            Lang::Go,
            Lang::Php,
            Lang::Json,
            Lang::Toml,
            Lang::Yaml,
            Lang::Html,
            Lang::Css,
        ] {
            let mut labels = Labels::default();
            let mut state = State::default();
            for l in text.split('\n') {
                let mut out = Vec::new();
                state = line(lang, state, l, &mut labels, &mut out);
                let mut at = 0;
                for s in &out {
                    assert!(
                        s.from >= at && s.from < s.to && s.to as usize <= l.len(),
                        "{lang:?}: {out:?}"
                    );
                    assert!(
                        l.is_char_boundary(s.from as usize) && l.is_char_boundary(s.to as usize),
                        "{lang:?}: {out:?}"
                    );
                    at = s.to;
                }
            }
        }
    }
}
