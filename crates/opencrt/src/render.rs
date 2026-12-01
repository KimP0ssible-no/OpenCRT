//! CPU rasteriser for the terminal grid: a system monospace font through
//! fontdue (metrics) and swash (the main font's glyphs, hinted, and the glyphs
//! of the fallback fonts), a glyph cache, and an RGBA pixel buffer as output.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use fontdue::{Font, FontSettings, Metrics};
use swash::scale::{Render, ScaleContext, Source};
use swash::zeno::Format;

use crate::terminal::{CursorMark, Rgb, Terminal};
use crate::tr;

/// Logical pixels per point of terminal font size: a point is 1/72 inch and a
/// logical pixel 1/96 inch, except on macOS, where the system's point is the
/// logical pixel.
pub const PX_PER_POINT: f32 = if cfg!(target_os = "macos") { 1.0 } else { 96.0 / 72.0 };

struct Glyph {
    metrics: Metrics,
    coverage: Vec<u8>,
}

/// A face of the terminal's main font: fontdue's view of it, and the file's
/// bytes for swash, which draws its glyphs with the font's hinting.
struct Face {
    font: Font,
    data: Vec<u8>,
}

impl std::ops::Deref for Face {
    type Target = Font;

    fn deref(&self) -> &Font {
        &self.font
    }
}

/// A fallback font, which swash reads straight from the file's bytes: a glyph is
/// decoded only when drawn, where fontdue decodes every glyph on loading (about
/// 230 MB for Noto Sans CJK).
struct Fallback {
    data: FontBytes,
}

/// A font's bytes: built in, or a font file mapped into memory, so only the
/// parts swash reads take memory.
enum FontBytes {
    Bundled(&'static [u8]),
    Mapped(memmap2::Mmap),
}

impl std::ops::Deref for FontBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            FontBytes::Bundled(bytes) => bytes,
            FontBytes::Mapped(map) => map,
        }
    }
}

impl Fallback {
    fn new(data: FontBytes) -> Option<Self> {
        let fallback = Self { data };
        fallback.font()?;
        Some(fallback)
    }

    fn open(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        // SAFETY: system font files are replaced, not rewritten in place, when they are
        // updated, so the mapping stays readable for the rest of the run.
        let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
        Self::new(FontBytes::Mapped(map))
    }

    fn font(&self) -> Option<swash::FontRef<'_>> {
        swash::FontRef::from_index(&self.data, 0)
    }

    fn has(&self, c: char) -> bool {
        self.font().is_some_and(|font| font.charmap().map(c) != 0)
    }

    fn advance(&self, c: char, px: f32) -> f32 {
        self.font().map_or(0.0, |font| font.glyph_metrics(&[]).scale(px).advance_width(font.charmap().map(c)))
    }

    fn draw(&self, c: char, px: f32, scale: &mut ScaleContext) -> Option<(Metrics, Vec<u8>)> {
        swash_glyph(self.font()?, c, px, false, scale)
    }
}

/// `c` drawn by swash at `px`, as fontdue describes a glyph; None when the font lacks it.
fn swash_glyph(font: swash::FontRef, c: char, px: f32, hint: bool, scale: &mut ScaleContext) -> Option<(Metrics, Vec<u8>)> {
    // fontdue also reads a font's old-style character tables: what only those have is its to draw.
    let id = Some(font.charmap().map(c)).filter(|id| *id != 0)?;
    let mut scaler = scale.builder(font).size(px).hint(hint).build();
    let image = Render::new(&[Source::Outline]).format(Format::Alpha).render(&mut scaler, id)?;
    let at = image.placement;
    let advance_width = font.glyph_metrics(&[]).scale(px).advance_width(id);
    // fontdue's ymin is the bitmap's bottom edge above the baseline; swash gives its top edge.
    let metrics = Metrics { xmin: at.left, ymin: at.top - at.height as i32, width: at.width as usize, height: at.height as usize, advance_width, ..Default::default() };
    Some((metrics, image.data))
}

impl Face {
    fn new(data: Vec<u8>) -> Option<Self> {
        Some(Self { font: Font::from_bytes(&data[..], FontSettings::default()).ok()?, data })
    }

    /// `c` at `px`, hinted, as fontdue describes a glyph; None when swash
    /// cannot read the font or draw the glyph.
    fn hinted(&self, c: char, px: f32, scale: &mut ScaleContext) -> Option<(Metrics, Vec<u8>)> {
        let (m, data) = swash_glyph(swash::FontRef::from_index(&self.data, 0)?, c, px, true, scale)?;
        Some((Metrics { xmin: m.xmin, ymin: m.ymin, width: m.width, height: m.height, ..self.font.metrics(c, px) }, data))
    }
}

pub struct Renderer {
    regular: Face,
    bold: Option<Face>,
    /// swash's scaling state, kept between glyphs.
    scale: ScaleContext,
    /// Searched in order for glyphs the main font lacks (CJK, symbols); taken
    /// from `fallback_fonts` on the first missing glyph.
    fallbacks: Option<&'static [Fallback]>,
    /// The bundled prompt icons, searched first.
    symbols: Fallback,
    px: f32,
    pub cell_w: usize,
    pub cell_h: usize,
    ascent: i32,
    cache: HashMap<(char, bool), Glyph>,
    /// Keyword sets by name ("" is the default set), and the ad hoc words
    /// highlighted on top of every set.
    keywords: HashMap<String, Vec<Keyword>>,
    adhoc: Vec<Keyword>,
    /// The Find bar's text and whether case must match, while it is open.
    find: Option<(Vec<char>, bool)>,
}

/// Keyword highlight colours: dark text on amber, readable on every scheme.
const HIGHLIGHT_FG: Rgb = [0x1a, 0x1a, 0x1a];
const HIGHLIGHT_BG: Rgb = [0xff, 0xc8, 0x3d];

/// Other keyword colours (`error = red`): name, text, background, and the
/// colour for `text` style (letters only), mid-tone so it reads on dark and light.
const KEYWORD_COLORS: [(&str, Rgb, Rgb, Rgb); 5] = [
    ("red", [0xff, 0xff, 0xff], [0xd1, 0x34, 0x38], [0xe5, 0x48, 0x4d]),
    ("orange", [0x1a, 0x1a, 0x1a], [0xf7, 0x8c, 0x30], [0xe8, 0x7b, 0x1e]),
    ("green", [0xff, 0xff, 0xff], [0x10, 0x7c, 0x10], [0x2e, 0xa0, 0x43]),
    ("blue", [0xff, 0xff, 0xff], [0x00, 0x78, 0xd4], [0x3b, 0x8e, 0xea]),
    ("purple", [0xff, 0xff, 0xff], [0x88, 0x17, 0x98], [0xa3, 0x71, 0xf7]),
];
/// The default amber, for `text` style.
const HIGHLIGHT_TEXT: Rgb = [0xd2, 0x99, 0x22];

/// `#rrggbb` as a colour.
pub fn hex_colour(word: &str) -> Option<Rgb> {
    let hex = word.strip_prefix('#').filter(|h| h.len() == 6 && h.is_ascii())?;
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

/// `rgb` as `#rrggbb`.
pub fn hex_text([r, g, b]: Rgb) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

#[derive(Clone, Debug)]
enum Pattern {
    /// Lowercased; matched ignoring case.
    Word(Vec<char>),
    Regex(regex::Regex),
}

/// How a match is drawn: its letters, its background (None keeps the cell's), bold.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Paint {
    fg: Rgb,
    bg: Option<Rgb>,
    bold: bool,
}

/// Something to highlight, how, whether the whole line is marked, and
/// whether only whole words match.
#[derive(Clone, Debug)]
pub struct Keyword {
    pattern: Pattern,
    paint: Paint,
    line: bool,
    word: bool,
}

/// A keyword line: `word` or `/regex/` (both ignore case), optionally
/// followed by `=` and options: a colour (from KEYWORD_COLORS), `text` to
/// colour the letters instead of the background, `bold`, `word` to match
/// whole words only, `line` to mark the whole line:
/// `/link (down|flap)/ = red line`, `error = red text bold word`.
/// Invalid regexes are skipped.
fn parse_keyword(line: &str) -> Option<Keyword> {
    let row = KeywordRow::parse(line)?;
    let pattern = match row.regex {
        true => Pattern::Regex(regex::RegexBuilder::new(&row.pattern).case_insensitive(true).build().ok()?),
        false => Pattern::Word(row.pattern.chars().flat_map(char::to_lowercase).collect()),
    };
    let (fg, bg) = row.colours();
    Some(Keyword { pattern, paint: Paint { fg, bg, bold: row.bold }, line: row.line, word: row.word })
}

/// Keyword list lines (see `parse_keyword`) by set: a `[name]` line starts a
/// named set; lines before any are the default set, "".
pub fn keyword_sets(lines: &[String]) -> HashMap<String, Vec<Keyword>> {
    let mut sets = HashMap::from([(String::new(), Vec::new())]);
    let mut current = String::new();
    for line in lines {
        match line.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            Some(name) => {
                current = name.trim().to_string();
                sets.entry(current.clone()).or_default();
            }
            None => sets.entry(current.clone()).or_default().extend(parse_keyword(line)),
        }
    }
    sets
}

/// A keyword line's pattern and its options after `=` ("" when none are valid).
fn split_keyword(line: &str) -> (&str, &str) {
    let known = |w: &str| ["line", "text", "bold", "word"].iter().chain(KEYWORD_COLORS.iter().map(|(n, ..)| n)).any(|k| k.eq_ignore_ascii_case(w)) || hex_colour(w).is_some();
    match line.rsplit_once('=') {
        Some((p, o)) if !o.trim().is_empty() && o.split_whitespace().all(known) => (p, o),
        _ => (line, ""),
    }
}

/// The named keyword colours for the editor, with their highlight background:
/// the default amber, then KEYWORD_COLORS. The editor adds Custom after them.
pub fn keyword_colours() -> Vec<(String, Rgb)> {
    let title = |n: &str| n[..1].to_uppercase() + &n[1..];
    std::iter::once(("Amber".to_string(), HIGHLIGHT_BG)).chain(KEYWORD_COLORS.iter().map(|(n, _, bg, _)| (title(n), *bg))).collect()
}

/// One keyword line as the keyword editor shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeywordRow {
    /// The word, or the regex without its slashes.
    pub pattern: String,
    pub regex: bool,
    /// An index into `keyword_colours` (0: amber); ignored while `custom` is set.
    pub colour: usize,
    /// An exact colour (`#rrggbb`), e.g. from a SecureCRT keyword list.
    pub custom: Option<Rgb>,
    pub text: bool,
    pub bold: bool,
    pub word: bool,
    pub line: bool,
}

impl KeywordRow {
    fn parse(line: &str) -> Option<Self> {
        let (pattern, options) = split_keyword(line);
        let has = |f: &str| options.split_whitespace().any(|w| w.eq_ignore_ascii_case(f));
        let colour = options.split_whitespace().find_map(|w| KEYWORD_COLORS.iter().position(|(n, ..)| n.eq_ignore_ascii_case(w))).map_or(0, |i| i + 1);
        let custom = options.split_whitespace().find_map(hex_colour);
        let pattern = pattern.trim();
        let (pattern, regex) = match pattern.strip_prefix('/').and_then(|p| p.strip_suffix('/')) {
            Some(re) if !re.is_empty() => (re, true),
            _ => (pattern, false),
        };
        let row = KeywordRow { pattern: pattern.to_string(), regex, colour, custom, text: has("text"), bold: has("bold"), word: has("word"), line: has("line") };
        (!pattern.is_empty()).then_some(row)
    }

    /// The keyword line; a word that would read as a `[list]` or a `/regex/`
    /// line is written as an escaped regex.
    pub fn to_line(&self) -> String {
        let p = self.pattern.trim();
        let lookalike = |a: char, b: char| p.len() > 1 && p.starts_with(a) && p.ends_with(b);
        let pattern = match self.regex {
            true => format!("/{p}/"),
            false if lookalike('[', ']') || lookalike('/', '/') => format!("/{}/", regex::escape(p)),
            false => p.to_string(),
        };
        let colour = match self.custom {
            Some(rgb) => Some(hex_text(rgb)),
            None => self.colour.checked_sub(1).and_then(|i| KEYWORD_COLORS.get(i)).map(|(n, ..)| n.to_string()),
        };
        let flags = [("text", self.text), ("bold", self.bold), ("word", self.word), ("line", self.line)];
        let options: Vec<String> = colour.into_iter().chain(flags.iter().filter(|(_, on)| *on).map(|(f, _)| f.to_string())).collect();
        if options.is_empty() { pattern } else { format!("{pattern} = {}", options.join(" ")) }
    }

    /// The letters' colour and the background (None keeps the cell's): text
    /// style puts the colour on the letters.
    pub fn colours(&self) -> (Rgb, Option<Rgb>) {
        let named = self.colour.checked_sub(1).and_then(|i| KEYWORD_COLORS.get(i));
        let (fg, bg, text) = match self.custom {
            // Dark or white letters, whichever reads on the colour.
            Some(c @ [r, g, b]) => (if u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114 > 140_000 { HIGHLIGHT_FG } else { [0xff; 3] }, c, c),
            None => named.map_or((HIGHLIGHT_FG, HIGHLIGHT_BG, HIGHLIGHT_TEXT), |(_, fg, bg, text)| (*fg, *bg, *text)),
        };
        if self.text { (text, None) } else { (fg, Some(bg)) }
    }

    /// The editor's Style column.
    pub fn style(&self) -> String {
        let flags = [(self.regex, "regex"), (self.text, "text only"), (self.bold, "bold"), (self.word, "whole words"), (self.line, "whole line")];
        flags.iter().filter(|(on, _)| *on).map(|(_, f)| *f).collect::<Vec<_>>().join(", ")
    }
}

/// A keyword list in the editor: "" is the Default list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeywordList {
    pub name: String,
    /// Its name when the editor opened; None for a list made since.
    pub was: Option<String>,
    pub rows: Vec<KeywordRow>,
}

/// Keyword lines as lists, the Default list first; a repeated `[name]` adds to that list.
pub fn keyword_lists(lines: &[String]) -> Vec<KeywordList> {
    let mut lists = vec![KeywordList { was: Some(String::new()), ..Default::default() }];
    let mut current = 0;
    for line in lines {
        match line.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')).map(str::trim) {
            Some(name) => {
                current = lists.iter().position(|l| l.name == name).unwrap_or_else(|| {
                    lists.push(KeywordList { name: name.to_string(), was: Some(name.to_string()), rows: Vec::new() });
                    lists.len() - 1
                });
            }
            None => lists[current].rows.extend(KeywordRow::parse(line)),
        }
    }
    lists
}

/// The keyword lines for `lists` (see `keyword_sets`).
pub fn keyword_lines(lists: &[KeywordList]) -> Vec<String> {
    let mut lines = Vec::new();
    for list in lists {
        if !list.name.is_empty() {
            lines.push(format!("[{}]", list.name));
        }
        lines.extend(list.rows.iter().filter(|r| !r.pattern.trim().is_empty()).map(KeywordRow::to_line));
    }
    lines
}

/// The named keyword sets in `lines`, in order (for the session's choice).
pub fn keyword_set_names(lines: &[String]) -> Vec<String> {
    lines.iter().filter_map(|l| l.trim().strip_prefix('[')?.strip_suffix(']').map(|n| n.trim().to_string())).collect()
}

/// Find highlight colours: dark text on light blue, apart from keyword amber.
const FIND_FG: Rgb = [0x10, 0x10, 0x10];
const FIND_BG: Rgb = [0x8c, 0xc8, 0xff];

/// Column ranges in `line` where `needle` appears, ignoring case unless `exact`.
fn find_spans(line: &[char], needle: &[char], exact: bool) -> Vec<(usize, usize)> {
    let fold = |c: &char| if exact { *c } else { c.to_lowercase().next().unwrap_or(*c) };
    let (line, needle): (Vec<char>, Vec<char>) = (line.iter().map(fold).collect(), needle.iter().map(fold).collect());
    if needle.is_empty() {
        return Vec::new();
    }
    (0..line.len()).filter(|&i| line[i..].starts_with(&needle)).map(|i| (i, i + needle.len())).collect()
}

/// Column ranges in `line` where any keyword matches (case-insensitive), with
/// how to draw them; whole-line marks come first so matches show over them.
fn keyword_spans<'a>(line: &[char], keywords: impl IntoIterator<Item = &'a Keyword>) -> Vec<((usize, usize), Paint)> {
    let in_word = |i: usize| line.get(i).is_some_and(|c| c.is_alphanumeric() || *c == '_');
    let lower: Vec<char> = line.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    let text: String = line.iter().collect();
    let (mut lines, mut spans) = (Vec::new(), Vec::new());
    for k in keywords {
        let found: Vec<(usize, usize)> = match &k.pattern {
            Pattern::Word(word) => {
                (0..lower.len()).filter(|&i| lower[i..].starts_with(word)).map(|i| (i, i + word.len())).collect()
            }
            Pattern::Regex(re) => re
                .find_iter(&text)
                .filter(|m| !m.is_empty())
                .map(|m| (text[..m.start()].chars().count(), text[..m.end()].chars().count()))
                .collect(),
        };
        let found: Vec<(usize, usize)> = if k.word {
            found.into_iter().filter(|&(s, e)| !(s > 0 && in_word(s - 1)) && !in_word(e)).collect()
        } else {
            found
        };
        if k.line && !found.is_empty() {
            lines.push(((0, line.len()), k.paint));
        } else {
            spans.extend(found.into_iter().map(|s| (s, k.paint)));
        }
    }
    spans.sort_by_key(|(s, ..)| *s);
    lines.extend(spans);
    lines
}

impl Renderer {
    /// Load the named system font (or the first one installed) at `px` physical pixels.
    pub fn new(font: &str, px: f32) -> anyhow::Result<Self> {
        let (regular, bold) = load_mono(font).ok_or_else(|| {
            let names: Vec<&str> = MONO_FONTS.iter().map(|f| f.name).collect();
            anyhow!("no monospace font found; looked for {}", names.join(", "))
        })?;
        let mut renderer = Self {
            regular,
            bold,
            scale: ScaleContext::new(),
            fallbacks: None,
            symbols: Fallback::new(FontBytes::Bundled(NERD_SYMBOLS)).ok_or_else(|| anyhow!("the bundled symbols font is unreadable"))?,
            keywords: HashMap::new(),
            adhoc: Vec::new(),
            find: None,
            px: 0.0,
            cell_w: 1,
            cell_h: 1,
            ascent: 0,
            cache: HashMap::new(),
        };
        renderer.set_px(px);
        Ok(renderer)
    }

    /// The keyword list (see `keyword_sets`); blank entries are ignored.
    pub fn set_keywords(&mut self, lines: &[String]) {
        self.keywords = keyword_sets(lines);
    }

    /// Words highlighted in blue over every keyword set.
    pub fn set_adhoc(&mut self, words: &[String]) {
        self.adhoc = words.iter().filter_map(|w| parse_keyword(&format!("{w} = blue"))).collect();
    }

    /// Highlight every visible match of the Find text; None turns it off.
    /// Returns whether anything changed (the screen then needs repainting).
    pub fn set_find(&mut self, find: Option<(&str, bool)>) -> bool {
        let find = find.filter(|(text, _)| !text.is_empty()).map(|(text, exact)| (text.chars().collect(), exact));
        std::mem::replace(&mut self.find, find.clone()) != find
    }

    /// Switch to another installed terminal font, keeping the size.
    pub fn set_font(&mut self, font: &str) {
        if let Some((regular, bold)) = load_mono(font) {
            (self.regular, self.bold) = (regular, bold);
            let px = std::mem::take(&mut self.px);
            self.set_px(px);
        }
    }

    /// Change the font size (e.g. on a DPI change); clears the glyph cache.
    pub fn set_px(&mut self, px: f32) {
        if px == self.px {
            return;
        }
        self.px = px;
        self.cache.clear();
        let line = self.regular.horizontal_line_metrics(px);
        let (ascent, descent, gap) = line.map_or((px * 0.8, -px * 0.2, 0.0), |l| (l.ascent, l.descent, l.line_gap));
        self.ascent = ascent.round() as i32;
        self.cell_h = (ascent - descent + gap).ceil().max(1.0) as usize;
        self.cell_w = self.regular.metrics('M', px).advance_width.round().max(1.0) as usize;
    }

    fn glyph(&mut self, c: char, bold: bool) -> &Glyph {
        let px = self.px;
        let (cw, ch, ascent) = (self.cell_w, self.cell_h, self.ascent);
        if let Some(coverage) = powerline(c, cw, ch) {
            let metrics = Metrics { ymin: ascent - ch as i32, width: cw, height: ch, advance_width: cw as f32, ..Default::default() };
            return self.cache.entry((c, bold)).or_insert(Glyph { metrics, coverage });
        }
        let in_regular = self.regular.lookup_glyph_index(c) != 0;
        if !in_regular && self.fallbacks.is_none() && !self.cache.contains_key(&(c, bold)) {
            self.fallbacks = Some(fallback_fonts());
        }
        let cell = self.cell_w as f32;
        let face = match &self.bold {
            Some(b) if bold && in_regular => b,
            _ => &self.regular,
        };
        // A font other than the main one that has `c`, at the size to draw it.
        let fallback = if in_regular {
            None
        } else if self.symbols.has(c) {
            // Its icons are an em wide: shrink them into one cell.
            let advance = self.symbols.advance(c, px);
            Some((&self.symbols, if advance > cell { px * cell / advance } else { px }))
        } else {
            self.fallbacks.unwrap_or_default().iter().find(|f| f.has(c)).map(|f| (f, px))
        };
        let scale = &mut self.scale;
        self.cache.entry((c, bold)).or_insert_with(|| {
            // The main font with its hinting; what swash cannot draw, as fontdue draws it.
            let drawn = match fallback {
                Some((font, px)) => font.draw(c, px, scale),
                None => face.hinted(c, px, scale),
            };
            let (metrics, coverage) = drawn.unwrap_or_else(|| face.rasterize(c, px));
            Glyph { metrics, coverage }
        })
    }

    /// Paint `term` into `pixels` (RGBA, `width` x `height`). Cells outside the
    /// buffer are clipped; the area past the last cell is filled with the background.
    /// Draw `term`, highlighting the keyword set named `keyword_set` (the default set if unknown).
    pub fn render(&mut self, term: &Terminal, keyword_set: &str, focused: bool, pixels: &mut [u8], width: usize, height: usize) {
        let mut canvas = Canvas { pixels, width, height };
        let (fg, bg) = (term.colours().fg, term.colours().bg);
        canvas.fill(0, 0, width, height, bg);
        let (cw, ch) = (self.cell_w, self.cell_h);
        let has_synthetic_bold = self.bold.is_none();

        let mut cells = Vec::new();
        term.for_each_cell(focused, |cell| cells.push(cell.clone()));
        let keywords = self.keywords.get(keyword_set).or_else(|| self.keywords.get("")).map_or(&[][..], Vec::as_slice);
        if !keywords.is_empty() || !self.adhoc.is_empty() || self.find.is_some() {
            let width = term.size().0;
            let mut line = vec![' '; width];
            for row in cells.chunk_by_mut(|a, b| a.row == b.row) {
                line.fill(' ');
                for cell in row.iter().filter(|c| c.col < width) {
                    line[cell.col] = cell.c;
                }
                let found = self.find.as_ref().map(|(needle, exact)| find_spans(&line, needle, *exact)).unwrap_or_default();
                let marks = keyword_spans(&line, keywords.iter().chain(&self.adhoc));
                let find = Paint { fg: FIND_FG, bg: Some(FIND_BG), bold: false };
                for ((start, end), paint) in marks.into_iter().chain(found.into_iter().map(|s| (s, find))) {
                    // The selection (e.g. the current Find match) keeps its own colours.
                    for cell in row.iter_mut().filter(|c| (start..end).contains(&c.col) && !c.selected) {
                        cell.fg = paint.fg;
                        cell.bg = paint.bg.unwrap_or(cell.bg);
                        cell.bold |= paint.bold;
                    }
                }
            }
        }

        for cell in &cells {
            let x = cell.col * cw;
            let y = cell.row * ch;
            let w = if cell.wide { cw * 2 } else { cw };
            if cell.bg != bg {
                canvas.fill(x, y, w, ch, cell.bg);
            }
            // The cell where a tab starts holds the tab character.
            if cell.c != ' ' && cell.c != '\t' {
                let baseline = y as i32 + self.ascent;
                let glyph = self.glyph(cell.c, cell.bold);
                canvas.blit(glyph, x as i32, baseline, cell.fg, cell.italic);
                if cell.bold && has_synthetic_bold {
                    canvas.blit(glyph, x as i32 + 1, baseline, cell.fg, cell.italic);
                }
            }
            let line = (self.px / 14.0).round().max(1.0) as usize;
            if cell.underline {
                canvas.fill(x, (y + ch).saturating_sub(line + 1), w, line, cell.fg);
            }
            if cell.strike {
                canvas.fill(x, y + ch / 2, w, line, cell.fg);
            }
        }

        if let Some((row, col, mark)) = term.cursor_mark(focused) {
            let fg = term.colours().cursor.unwrap_or(fg);
            let (x, y) = (col * cw, row * ch);
            let t = (self.px / 8.0).round().max(1.0) as usize;
            match mark {
                CursorMark::Beam => canvas.fill(x, y, t, ch, fg),
                CursorMark::Underline => canvas.fill(x, y + ch - t, cw, t, fg),
                CursorMark::Hollow => {
                    canvas.fill(x, y, cw, 1, fg);
                    canvas.fill(x, y + ch - 1, cw, 1, fg);
                    canvas.fill(x, y, 1, ch, fg);
                    canvas.fill(x + cw - 1, y, 1, ch, fg);
                }
            }
        }
    }
}

struct Canvas<'a> {
    pixels: &'a mut [u8],
    width: usize,
    height: usize,
}

impl Canvas<'_> {
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: Rgb) {
        let x1 = (x + w).min(self.width);
        for row in y.min(self.height)..(y + h).min(self.height) {
            for col in x.min(x1)..x1 {
                let i = (row * self.width + col) * 4;
                self.pixels[i..i + 4].copy_from_slice(&[color[0], color[1], color[2], 255]);
            }
        }
    }

    /// Alpha-blend a glyph's coverage in `color`, origin at (`x`, `baseline`).
    /// `slant` fakes italics by shearing rows above the baseline to the right.
    fn blit(&mut self, glyph: &Glyph, x: i32, baseline: i32, color: Rgb, slant: bool) {
        let m = &glyph.metrics;
        let left = x + m.xmin;
        let top = baseline - m.ymin - m.height as i32;
        for gy in 0..m.height {
            let py = top + gy as i32;
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            let shear = if slant { ((baseline - py) as f32 * 0.2).round() as i32 } else { 0 };
            for gx in 0..m.width {
                let px = left + gx as i32 + shear;
                let a = glyph.coverage[gy * m.width + gx] as u16;
                if a == 0 || px < 0 || px >= self.width as i32 {
                    continue;
                }
                let i = (py as usize * self.width + px as usize) * 4;
                for (dst, &src) in self.pixels[i..i + 3].iter_mut().zip(&color) {
                    *dst = ((src as u16 * a + *dst as u16 * (255 - a)) / 255) as u8;
                }
            }
        }
    }
}

/// A terminal font choice: its name and where its regular and bold faces live.
struct MonoFont {
    name: &'static str,
    regular: &'static [&'static str],
    bold: &'static [&'static str],
}

/// Terminal fonts offered in Global Options, in order of preference.
#[cfg(windows)]
const MONO_FONTS: &[MonoFont] = &[
    MonoFont { name: "Consolas", regular: &["consola.ttf"], bold: &["consolab.ttf"] },
    MonoFont { name: "Cascadia Mono", regular: &["CascadiaMono.ttf"], bold: &[] },
    MonoFont { name: "Lucida Console", regular: &["lucon.ttf"], bold: &[] },
    MonoFont { name: "Courier New", regular: &["cour.ttf"], bold: &["courbd.ttf"] },
];
#[cfg(windows)]
const FALLBACKS: &[&str] = &["msgothic.ttc", "msyh.ttc", "malgun.ttf", "seguisym.ttf", "segoeui.ttf"];

#[cfg(target_os = "macos")]
const MONO_FONTS: &[MonoFont] = &[
    MonoFont { name: "Menlo", regular: &["/System/Library/Fonts/Menlo.ttc"], bold: &[] },
    MonoFont { name: "Monaco", regular: &["/System/Library/Fonts/Monaco.ttf"], bold: &[] },
    MonoFont {
        name: "Courier New",
        regular: &["/System/Library/Fonts/Supplemental/Courier New.ttf"],
        bold: &["/System/Library/Fonts/Supplemental/Courier New Bold.ttf"],
    },
];
#[cfg(target_os = "macos")]
const FALLBACKS: &[&str] = &[
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    "/System/Library/Fonts/Apple Symbols.ttf",
];

#[cfg(all(unix, not(target_os = "macos")))]
const MONO_FONTS: &[MonoFont] = &[
    MonoFont {
        name: "DejaVu Sans Mono",
        regular: &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono.ttf",
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        ],
        bold: &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
            "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono-Bold.ttf",
            "/usr/share/fonts/TTF/DejaVuSansMono-Bold.ttf",
        ],
    },
    MonoFont {
        name: "Liberation Mono",
        regular: &[
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/liberation-mono/LiberationMono-Regular.ttf",
        ],
        bold: &[
            "/usr/share/fonts/truetype/liberation/LiberationMono-Bold.ttf",
            "/usr/share/fonts/liberation-mono/LiberationMono-Bold.ttf",
        ],
    },
    MonoFont {
        name: "Ubuntu Mono",
        regular: &["/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf"],
        bold: &["/usr/share/fonts/truetype/ubuntu/UbuntuMono-B.ttf"],
    },
];
#[cfg(all(unix, not(target_os = "macos")))]
const FALLBACKS: &[&str] = &[
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];


/// Scale an image of `w` x `h` pixels (`channels` bytes each, starting with
/// red, green and blue) down to `out_w` x `out_h` as RGB: each pixel is the
/// average of the block it covers.
pub fn scale_down(src: &[u8], w: usize, h: usize, channels: usize, out_w: usize, out_h: usize) -> Vec<u8> {
    let span = |o: usize, full: usize, out: usize| (o * full / out, ((o + 1) * full / out).max(o * full / out + 1).min(full));
    let mut scaled = Vec::with_capacity(out_w * out_h * 3);
    for oy in 0..out_h {
        let (y0, y1) = span(oy, h, out_h);
        for ox in 0..out_w {
            let (x0, x1) = span(ox, w, out_w);
            let mut sum = [0u32; 3];
            for y in y0..y1 {
                for pixel in src[(y * w + x0) * channels..(y * w + x1) * channels].chunks_exact(channels) {
                    sum = [sum[0] + u32::from(pixel[0]), sum[1] + u32::from(pixel[1]), sum[2] + u32::from(pixel[2])];
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            scaled.extend(sum.map(|s| (s / count) as u8));
        }
    }
    scaled
}

/// Render `text` in the UI font (the bundled IBM Plex Sans, so it never depends
/// on what is installed) rotated 90° clockwise (reading top to bottom), as
/// (width, height, RGBA) with a transparent background. The software renderer
/// cannot rotate text itself; this feeds the vertical dock tabs.
pub fn vertical_label(text: &str, px: f32, color: Rgb) -> Option<(usize, usize, Vec<u8>)> {
    let font = Font::from_bytes(include_bytes!("../ui/fonts/IBMPlexSans-Regular.ttf") as &[u8], FontSettings::default()).ok()?;
    // Characters the UI font lacks (Chinese, for one) come from the system's fallback fonts.
    let missing = |c: char| font.lookup_glyph_index(c) == 0;
    let fallbacks: &[Fallback] = if text.chars().any(missing) { fallback_fonts() } else { &[] };
    let mut scale = ScaleContext::new();
    let mut draw = |c: char| {
        let fallback = fallbacks.iter().find(|f| missing(c) && f.has(c));
        fallback.and_then(|f| f.draw(c, px, &mut scale)).unwrap_or_else(|| font.rasterize(c, px))
    };
    if text.chars().any(upright) {
        return Some(stacked_label(text, px, color, draw));
    }
    let line = font.horizontal_line_metrics(px)?;
    let ascent = line.ascent.round() as i32;
    let h = (line.ascent - line.descent).ceil() as usize;
    let glyphs: Vec<_> = text.chars().map(&mut draw).collect();
    let w = glyphs.iter().map(|(m, _)| m.advance_width).sum::<f32>().ceil() as usize + 1;

    // Lay the text out horizontally as coverage, then rotate while colouring.
    let mut coverage = vec![0u8; w * h];
    let mut pen = 0.0f32;
    for (m, bitmap) in &glyphs {
        let left = pen.round() as i32 + m.xmin;
        let top = ascent - m.ymin - m.height as i32;
        for gy in 0..m.height {
            for gx in 0..m.width {
                let (x, y) = (left + gx as i32, top + gy as i32);
                if (0..w as i32).contains(&x) && (0..h as i32).contains(&y) {
                    let dst = &mut coverage[y as usize * w + x as usize];
                    *dst = (*dst).max(bitmap[gy * m.width + gx]);
                }
            }
        }
        pen += m.advance_width;
    }
    // Clockwise: output pixel (x, y) comes from input (y, h - 1 - x).
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..w {
        for x in 0..h {
            let a = coverage[(h - 1 - x) * w + y];
            let i = (y * h + x) * 4;
            rgba[i..i + 4].copy_from_slice(&[color[0], color[1], color[2], a]);
        }
    }
    Some((h, w, rgba))
}

/// Chinese, Japanese and Korean characters, which vertical text keeps upright.
fn upright(c: char) -> bool {
    matches!(c as u32, 0x1100..=0x11FF | 0x2E80..=0xA4CF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

/// A CJK label as CJK vertical text: each character upright, top to bottom,
/// centred in a square cell, as (width, height, RGBA).
fn stacked_label(text: &str, px: f32, color: Rgb, mut draw: impl FnMut(char) -> (Metrics, Vec<u8>)) -> (usize, usize, Vec<u8>) {
    let cell = (px * 1.2).ceil() as usize;
    let (w, h) = (cell, cell * text.chars().count());
    let mut rgba = vec![0u8; w * h * 4];
    for (i, c) in text.chars().enumerate() {
        let (m, bitmap) = draw(c);
        let left = (cell as i32 - m.width as i32) / 2;
        let top = (i * cell) as i32 + (cell as i32 - m.height as i32) / 2;
        for gy in 0..m.height {
            for gx in 0..m.width {
                let (x, y) = (left + gx as i32, top + gy as i32);
                if (0..w as i32).contains(&x) && (0..h as i32).contains(&y) {
                    let at = (y as usize * w + x as usize) * 4;
                    rgba[at..at + 3].copy_from_slice(&color);
                    rgba[at + 3] = rgba[at + 3].max(bitmap[gy * m.width + gx]);
                }
            }
        }
    }
    (w, h, rgba)
}

/// Resolve a font name: absolute paths as-is, bare names in the Windows font folder.
fn font_path(name: &str) -> PathBuf {
    let path = PathBuf::from(name);
    if path.is_absolute() {
        return path;
    }
    let windir = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    windir.join("Fonts").join(name)
}

/// Powerline's separators drawn to fill the cell exactly, so coloured prompt
/// segments join up: solid triangles (E0B0 right, E0B2 left) and their thin
/// outlines (E0B1, E0B3). Coverage rows of `w`; None for other characters.
fn powerline(c: char, w: usize, h: usize) -> Option<Vec<u8>> {
    let (solid, right) = match c {
        '\u{e0b0}' => (true, true),
        '\u{e0b1}' => (false, true),
        '\u{e0b2}' => (true, false),
        '\u{e0b3}' => (false, false),
        _ => return None,
    };
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        // How far the triangle reaches across this row, from its flat side.
        let reach = w as f32 * (1.0 - ((y as f32 + 0.5) / h as f32 * 2.0 - 1.0).abs());
        for x in 0..w {
            let from_flat = if right { x as f32 + 0.5 } else { w as f32 - x as f32 - 0.5 };
            let a = if solid { reach - from_flat + 0.5 } else { 1.0 - (reach - from_flat).abs() };
            out[y * w + x] = (a.clamp(0.0, 1.0) * 255.0) as u8;
        }
    }
    Some(out)
}

/// Prompt icons (powerlevel10k, Starship, oh-my-zsh) without a Nerd Font installed:
/// Nerd Fonts' Symbols Nerd Font Mono 3.5.1, searched before the system fallbacks
/// (MIT, with each icon set's licence listed in NOTICE).
const NERD_SYMBOLS: &[u8] = include_bytes!("../ui/fonts/SymbolsNerdFontMono-Regular.ttf");

/// The default terminal font, built into OpenCRT (SIL OFL 1.1, see ui/fonts/OFL.txt).
const BUILT_IN_FONT: &str = "IBM Plex Mono";

fn built_in_font() -> Option<(Face, Option<Face>)> {
    let face = |bytes: &[u8]| Face::new(bytes.to_vec());
    let regular = face(include_bytes!("../ui/fonts/IBMPlexMono-Regular.ttf"))?;
    Some((regular, face(include_bytes!("../ui/fonts/IBMPlexMono-Bold.ttf"))))
}

/// The built-in terminal font, then the ones installed on this machine.
pub fn available_fonts() -> Vec<String> {
    let mut fonts: Vec<String> = std::iter::once(BUILT_IN_FONT)
        .chain(MONO_FONTS.iter().filter(|f| f.regular.iter().any(|p| font_path(p).is_file())).map(|f| f.name))
        .map(String::from)
        .collect();
    for (name, ..) in installed_fonts() {
        if !fonts.iter().any(|f| f.eq_ignore_ascii_case(name)) {
            fonts.push(name.clone());
        }
    }
    fonts
}

/// Folders whose fixed-width fonts join the font list. Windows only: the file
/// dialog shows C:\Windows\Fonts as the shell's Fonts view, which hides the files.
#[cfg(windows)]
fn font_dirs() -> Vec<PathBuf> {
    let windir = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let user = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join(r"Microsoft\Windows\Fonts"));
    std::iter::once(windir.join("Fonts")).chain(user).collect()
}
#[cfg(not(windows))]
fn font_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// The installed fixed-width font families (name, regular file, bold file), read once per run
/// so the list keeps its order between showing Global Options and saving it.
fn installed_fonts() -> &'static [(String, PathBuf, Option<PathBuf>)] {
    static FONTS: std::sync::OnceLock<Vec<(String, PathBuf, Option<PathBuf>)>> = std::sync::OnceLock::new();
    FONTS.get_or_init(|| scan_fonts(&font_dirs()))
}

/// The fixed-width font families in `dirs` that have an upright regular face, by name.
fn scan_fonts(dirs: &[PathBuf]) -> Vec<(String, PathBuf, Option<PathBuf>)> {
    use swash::{Style, Weight, StringId};
    let (mut regular, mut bold) = (Vec::new(), HashMap::new());
    for path in dirs.iter().filter_map(|d| std::fs::read_dir(d).ok()).flatten().filter_map(|e| Some(e.ok()?.path())) {
        let Ok(file) = std::fs::File::open(&path) else { continue };
        // SAFETY: as in Fallback::open; the mapping only lives for this loop step.
        let Ok(map) = (unsafe { memmap2::Mmap::map(&file) }) else { continue };
        // Mapped, so only the tables read below come from the disk.
        let Some(font) = swash::FontRef::from_index(&map, 0) else { continue };
        let attributes = font.attributes();
        // Emoji and symbol fonts can be fixed-width too, but have no letters.
        if !font.metrics(&[]).is_monospace || attributes.style() != Style::Normal || font.charmap().map('M') == 0 {
            continue;
        }
        let Some(family) = font.localized_strings().find_by_id(StringId::Family, Some("en")).map(|s| s.to_string()) else { continue };
        match attributes.weight() {
            Weight::NORMAL => regular.push((family, path)),
            Weight::BOLD => drop(bold.insert(family, path)),
            _ => {}
        }
    }
    regular.sort();
    regular.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    regular.into_iter().map(|(name, path)| { let b = bold.remove(&name); (name, path, b) }).collect()
}

/// A font file (.ttf, .otf, .ttc) as a terminal font: its name, or why it cannot be one.
pub fn font_file_name(path: &Path) -> Result<String, String> {
    let unreadable = |e: String| tr!("Cannot read {}: {}", path.display(), e);
    let bytes = std::fs::read(path).map_err(|e| unreadable(e.to_string()))?;
    let font = Font::from_bytes(bytes, FontSettings::default()).map_err(|e| unreadable(e.to_string()))?;
    let name = font.name().map_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned(), str::to_string);
    // The terminal draws every character in a cell of one width.
    if font.metrics('i', 16.0).advance_width != font.metrics('M', 16.0).advance_width {
        return Err(tr!("{} is not a fixed-width font.", name));
    }
    Ok(name)
}

/// The terminal font `name` (regular, bold): a font file by its full path,
/// with the bold face beside it when the two are named ...Regular and
/// ...Bold; else an installed font by name; else the built-in one.
fn load_mono(name: &str) -> Option<(Face, Option<Face>)> {
    let file = Path::new(name);
    if file.is_absolute() && let Some(regular) = load_first(&[name]) {
        let bold = file.file_name().and_then(|f| f.to_str()).filter(|f| f.contains("Regular")).map(|f| file.with_file_name(f.replace("Regular", "Bold")));
        return Some((regular, bold.and_then(|b| load_first(&[&b.to_string_lossy()]))));
    }
    let named = MONO_FONTS.iter().filter(|f| f.name.eq_ignore_ascii_case(name));
    let path = |p: &Path| load_first(&[&p.to_string_lossy()]);
    named.clone().find_map(|f| Some((load_first(f.regular)?, load_first(f.bold))))
        .or_else(|| installed_fonts().iter().filter(|f| f.0.eq_ignore_ascii_case(name)).find_map(|(_, r, b)| Some((path(r)?, b.as_deref().and_then(path)))))
        .or_else(built_in_font)
}

/// Load the first font in `names` that exists and parses (first face of a collection).
/// The system fallback fonts, read once per run and shared.
fn fallback_fonts() -> &'static [Fallback] {
    static FONTS: std::sync::OnceLock<Vec<Fallback>> = std::sync::OnceLock::new();
    FONTS.get_or_init(|| FALLBACKS.iter().filter_map(|name| Fallback::open(&font_path(name))).collect())
}

fn load_first(names: &[&str]) -> Option<Face> {
    names.iter().find_map(|name| Face::new(std::fs::read(font_path(name)).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(buf: &[u8], width: usize, x: usize, y: usize) -> [u8; 3] {
        let i = (y * width + x) * 4;
        [buf[i], buf[i + 1], buf[i + 2]]
    }

    #[test]
    fn switches_between_installed_fonts() {
        let fonts = available_fonts();
        // An unknown name falls back to the first installed font.
        assert_eq!(load_mono("No Such Font").is_some(), !fonts.is_empty());
        let Ok(mut r) = Renderer::new("No Such Font", 16.0) else {
            return; // no fonts on this machine
        };
        for font in &fonts {
            r.set_font(font);
            assert!(r.cell_w > 1 && r.cell_h > 1, "{font}");
            assert!(r.glyph('M', false).metrics.width > 0, "{font}");
        }
    }

    #[test]
    fn main_font_glyphs_are_hinted() {
        let mut hinted = Renderer::new(BUILT_IN_FONT, 13.0).unwrap();
        // Without the file's bytes swash cannot draw: fontdue's unhinted glyphs, as before.
        let mut plain = Renderer::new(BUILT_IN_FONT, 13.0).unwrap();
        plain.regular.data.clear();
        let solid = |r: &mut Renderer| {
            let (mut inked, mut full) = (0, 0);
            for c in "showinterfacestatus0123".chars() {
                let glyph = r.glyph(c, false);
                inked += glyph.coverage.iter().filter(|a| **a > 20).count();
                full += glyph.coverage.iter().filter(|a| **a >= 230).count();
            }
            full as f32 / inked as f32
        };
        let (sharp, soft) = (solid(&mut hinted), solid(&mut plain));
        assert!(sharp > soft * 1.5, "fully solid pixels: {sharp} hinted, {soft} unhinted");
        // The boxes agree within a pixel: text keeps its baseline and its place in the cell.
        for c in "HxgM0|_j".chars() {
            let (a, b) = (hinted.glyph(c, false).metrics, plain.glyph(c, false).metrics);
            let top = |m: Metrics| m.ymin + m.height as i32;
            let apart = [(a.xmin - b.xmin).abs(), (a.ymin - b.ymin).abs(), (top(a) - top(b)).abs(), (a.width as i32 - b.width as i32).abs()];
            assert!(apart.iter().all(|d| *d <= 1), "{c:?}: {a:?} hinted, {b:?} unhinted");
            assert_eq!(a.advance_width, b.advance_width);
        }
    }

    #[test]
    fn a_tab_draws_nothing() {
        let mut r = Renderer::new(BUILT_IN_FONT, 13.0).unwrap();
        // The cell where a tab starts holds the tab character: it is not looked up in any font.
        let mut t = Terminal::new(12, 1);
        t.feed(b"\t|");
        let (w, h) = (r.cell_w * 12, r.cell_h);
        let mut buf = vec![0u8; w * h * 4];
        r.render(&t, "", false, &mut buf, w, h);
        assert!(r.cache.contains_key(&('|', false)) && !r.cache.contains_key(&('\t', false)));
        // fontdue finds the built-in font's blank tab glyph, swash does not: no "missing glyph" box.
        assert_ne!(r.regular.lookup_glyph_index('\t'), 0);
        assert!(r.glyph('\t', false).coverage.iter().all(|a| *a == 0));
    }

    #[test]
    fn powerline_separators_fill_the_cell() {
        let right = powerline('\u{e0b0}', 10, 20).unwrap();
        let row = |cov: &[u8], y: usize| cov[y * 10..(y + 1) * 10].to_vec();
        // Full across the middle row, nearly nothing at the top; the left one mirrors it.
        assert!(row(&right, 10)[..9].iter().all(|&a| a > 200));
        assert!(row(&right, 0)[1..].iter().all(|&a| a == 0));
        let left = powerline('\u{e0b2}', 10, 20).unwrap();
        assert_eq!(row(&left, 4), row(&right, 4).into_iter().rev().collect::<Vec<_>>());
        assert!(powerline('a', 10, 20).is_none());
    }

    #[test]
    fn cjk_draws_from_a_system_fallback() {
        let Ok(mut r) = Renderer::new(BUILT_IN_FONT, 16.0) else { return };
        if !fallback_fonts().iter().any(|f| f.has('日')) {
            return;
        }
        let cell = r.cell_w;
        let m = &r.glyph('日', false).metrics;
        assert!(m.width > cell / 2 && m.height > 0 && m.advance_width > 0.0, "{m:?}");
    }

    #[test]
    fn prompt_icons_draw_without_a_nerd_font() {
        let Ok(mut r) = Renderer::new(BUILT_IN_FONT, 16.0) else { return };
        // Powerline's branch symbol and Font Awesome's folder, both private-use characters.
        for icon in ['\u{e0a0}', '\u{f07b}'] {
            assert_eq!(r.regular.lookup_glyph_index(icon), 0, "the terminal font itself lacks {icon:?}");
            let (width, cell) = (r.glyph(icon, false).metrics.width, r.cell_w);
            assert!(width > 0, "{icon:?} draws from the bundled symbols");
            assert!(width <= cell + 1, "{icon:?} fits its cell: {width} px in {cell} px");
        }
    }

    #[test]
    fn find_spans_honour_match_case() {
        let line: Vec<char> = "Error error ERROR".chars().collect();
        let needle: Vec<char> = "error".chars().collect();
        assert_eq!(find_spans(&line, &needle, false), [(0, 5), (6, 11), (12, 17)]);
        assert_eq!(find_spans(&line, &needle, true), [(6, 11)]);
        assert!(find_spans(&line, &[], false).is_empty());
    }

    fn spans(line: &str, keywords: &[&str]) -> Vec<((usize, usize), Paint)> {
        let line: Vec<char> = line.chars().collect();
        let keywords: Vec<Keyword> = keywords.iter().filter_map(|w| parse_keyword(w)).collect();
        keyword_spans(&line, &keywords)
    }

    #[test]
    fn finds_keywords_case_insensitively() {
        let line = "Link DOWN: error on Gi0/1, error again";
        let found = spans(line, &["error = red", "Down"]);
        let at: Vec<(usize, usize)> = found.iter().map(|(s, ..)| *s).collect();
        assert_eq!(at, [(5, 9), (11, 16), (27, 32)]);
        assert!(spans(line, &[]).is_empty());
        // "error = red" is red; a plain word keeps the default amber.
        assert_eq!((found[1].1.bg, found[0].1.bg), (Some(KEYWORD_COLORS[0].2), Some(HIGHLIGHT_BG)));

        // Regexes and whole lines; the line mark comes first so words show over it.
        let found = spans("é Gi0/12 is down", &[r"/gi\d+/\d+/ = blue", "/DOWN$/ = red line", "/(/"]);
        assert_eq!(found.iter().map(|(s, ..)| *s).collect::<Vec<_>>(), [(0, 16), (2, 8)]);
        assert_eq!((found[0].1.bg, found[1].1.bg), (Some(KEYWORD_COLORS[0].2), Some(KEYWORD_COLORS[3].2)));
    }

    #[test]
    fn text_colour_bold_and_whole_words() {
        let found = spans("error: errors, Error_1 error", &["error = red text bold word"]);
        assert_eq!(found.iter().map(|(s, ..)| *s).collect::<Vec<_>>(), [(0, 5), (23, 28)], "not errors or Error_1");
        assert_eq!(found[0].1, Paint { fg: KEYWORD_COLORS[0].3, bg: None, bold: true });
        // Without `word`, substrings still match; without `text`, the background is painted.
        assert_eq!(spans("errors", &["error = red"])[0].1, Paint { fg: KEYWORD_COLORS[0].1, bg: Some(KEYWORD_COLORS[0].2), bold: false });
    }

    #[test]
    fn keyword_lines_parse_with_optional_colour() {
        let k = parse_keyword("  Error ").unwrap();
        assert!(matches!(k.pattern, Pattern::Word(w) if w == "error".chars().collect::<Vec<_>>()));
        let k = parse_keyword("up = GREEN line").unwrap();
        assert_eq!((k.paint.bg, k.line), (Some(KEYWORD_COLORS[2].2), true));
        // An unknown colour is part of the word; blank lines are skipped.
        assert!(matches!(parse_keyword("a=b").unwrap().pattern, Pattern::Word(w) if w.len() == 3));
        assert!(parse_keyword("   ").is_none() && parse_keyword(" = red").is_none());
    }

    #[test]
    fn keywords_take_exact_colours() {
        let row = KeywordRow::parse("Gi0/1 = #808080 text word").unwrap();
        assert_eq!((row.custom, row.text, row.word), (Some([0x80; 3]), true, true));
        assert_eq!(row.to_line(), "Gi0/1 = #808080 text word");
        assert_eq!(row.colours(), ([0x80; 3], None));
        // On a background the letters are dark or white, whichever reads.
        assert_eq!(KeywordRow::parse("a = #ffffff").unwrap().colours(), (HIGHLIGHT_FG, Some([0xff; 3])));
        assert_eq!(KeywordRow::parse("a = #000080").unwrap().colours(), ([0xff; 3], Some([0, 0, 0x80])));
        // Not a colour: part of the word.
        assert_eq!(KeywordRow::parse("a = #80808").unwrap().pattern, "a = #80808");
        assert!(parse_keyword("x = #00d736 bold").is_some_and(|k| k.paint.bg == Some([0, 0xd7, 0x36]) && k.paint.bold));
    }

    #[test]
    fn keyword_editor_lists_round_trip() {
        let lines: Vec<String> = ["error = red text bold word", "/link (down|flap)/ = line", "[Cisco]", "up = GREEN", "warn", "[Cisco]", "a=b"]
            .map(String::from)
            .to_vec();
        let lists = keyword_lists(&lines);
        assert_eq!(lists.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["", "Cisco"]);
        assert_eq!(lists[0].rows[1], KeywordRow { pattern: "link (down|flap)".into(), regex: true, line: true, ..Default::default() });
        assert_eq!((lists[1].rows[0].colour, lists[1].rows.len()), (3, 3));
        assert_eq!(lists[0].rows[0].style(), "text only, bold, whole words");
        assert_eq!(keyword_lines(&lists), ["error = red text bold word", "/link (down|flap)/ = line", "[Cisco]", "up = green", "warn", "a=b"]);
        // Words that look like a list or a regex stay words.
        let row = KeywordRow { pattern: "[ERROR]".into(), ..Default::default() };
        assert_eq!(KeywordRow::parse(&row.to_line()).unwrap().pattern, r"\[ERROR\]");
        assert!(keyword_lists(&[row.to_line()]).len() == 1 && parse_keyword(&row.to_line()).is_some());
    }

    #[test]
    fn keyword_sets_by_name() {
        let lines: Vec<String> = ["error", "[Network]", "down = red", "up", "[ Empty ]"].map(String::from).to_vec();
        let sets = keyword_sets(&lines);
        assert_eq!((sets[""].len(), sets["Network"].len(), sets["Empty"].len()), (1, 2, 0));
        assert_eq!(keyword_set_names(&lines), ["Network", "Empty"]);
    }

    #[test]
    fn scales_down_by_averaging_blocks() {
        // 4x4 RGBA: the left half black, the right half white, the bottom two rows red.
        let pixel = |x: usize, y: usize| if y >= 2 { [200, 0, 0, 255] } else if x < 2 { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
        let src: Vec<u8> = (0..16).flat_map(|i| pixel(i % 4, i / 4)).collect();
        assert_eq!(scale_down(&src, 4, 4, 4, 2, 2), [0, 0, 0, 255, 255, 255, 200, 0, 0, 200, 0, 0]);
        // One pixel for all of it, and an uneven ratio that still covers every source pixel once.
        assert_eq!(scale_down(&src, 4, 4, 4, 1, 1), [163, 63, 63]);
        assert_eq!(scale_down(&src, 4, 4, 4, 3, 1).len(), 9);
    }

    #[test]
    fn vertical_label_is_taller_than_wide() {
        let (w, h, rgba) = vertical_label("Session Manager", 12.0, [0, 0, 0]).expect("the bundled UI font");
        assert!(h > 3 * w, "rotated label should be tall and thin: {w}x{h}");
        assert_eq!(rgba.len(), w * h * 4);
        assert!(rgba.chunks(4).any(|p| p[3] > 128), "some glyph coverage");
        // Chinese stands upright, one square cell per character.
        let (w, h, rgba) = vertical_label("会话管理器", 12.0, [0, 0, 0]).unwrap();
        assert_eq!((h, rgba.len()), (5 * w, w * h * 4));
    }

    #[test]
    fn font_files_as_terminal_fonts() {
        let fonts = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/fonts");
        let mono = fonts.join("IBMPlexMono-Regular.ttf");
        assert_eq!(font_file_name(&mono).as_deref(), Ok("IBM Plex Mono"));
        // By its path, with the bold face found beside it.
        assert!(matches!(load_mono(&mono.to_string_lossy()), Some((_, Some(_)))));
        // Not fixed-width, not a font, not there (settings from another computer: the built-in font).
        assert!(font_file_name(&fonts.join("IBMPlexSans-Regular.ttf")).is_err_and(|e| e.contains("fixed-width")));
        assert!(font_file_name(&fonts.join("OFL.txt")).is_err() && font_file_name(&fonts.join("none.ttf")).is_err());
        assert!(load_mono(&fonts.join("none.ttf").to_string_lossy()).is_some());
    }

    #[test]
    fn finds_installed_fixed_width_fonts() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/fonts");
        let found = scan_fonts(&[dir.clone(), dir.join("none")]);
        let names: Vec<&str> = found.iter().map(|f| f.0.as_str()).collect();
        // IBM Plex Sans is proportional, the symbols font has no letters, OFL.txt is no font,
        // and a missing folder adds nothing.
        assert_eq!(names, ["IBM Plex Mono"]);
        assert_eq!(found[0].1, dir.join("IBMPlexMono-Regular.ttf"));
        assert_eq!(found[0].2.as_deref(), Some(dir.join("IBMPlexMono-Bold.ttf").as_path()));
    }

    #[cfg(windows)]
    #[test]
    fn finds_consolas_in_the_windows_fonts_folder() {
        let dirs = font_dirs();
        let files: Vec<usize> = dirs.iter().map(|d| std::fs::read_dir(d).map_or(0, |r| r.count())).collect();
        let found: Vec<&str> = installed_fonts().iter().map(|f| f.0.as_str()).collect();
        assert!(found.contains(&"Consolas"), "{dirs:?} has {files:?} files; fixed-width families found: {found:?}");
    }

    #[test]
    fn the_built_in_font_is_always_there() {
        assert_eq!(available_fonts()[0], "IBM Plex Mono");
        assert!(Renderer::new("No Such Font", 16.0).is_ok());
    }

    #[test]
    fn renders_coloured_text_inside_its_cell() {
        // Environment-dependent: needs a system monospace font.
        let Ok(mut r) = Renderer::new("", 16.0) else {
            eprintln!("skipped: no system monospace font");
            return;
        };
        let mut t = Terminal::new(4, 2);
        t.scheme = crate::terminal::scheme_named("Light grey on black");
        t.feed(b"\x1b[31mH\x1b[0m\x1b[44m \x1b[0m");
        let (w, h) = (r.cell_w * 4, r.cell_h * 2);
        let mut buf = vec![0u8; w * h * 4];
        r.render(&t, "", false, &mut buf, w, h);

        // Some pixel of the first cell is reddish; nothing red leaks into row 2.
        let red = |p: [u8; 3]| p[0] > 100 && p[1] < 60 && p[2] < 60;
        let first_cell = (0..r.cell_h).flat_map(|y| (0..r.cell_w).map(move |x| (x, y)));
        assert!(first_cell.into_iter().any(|(x, y)| red(pixel(&buf, w, x, y))));
        assert!((r.cell_h..h).all(|y| (0..w).all(|x| !red(pixel(&buf, w, x, y)))));
        // The second cell has a blue background.
        let blue = pixel(&buf, w, r.cell_w + r.cell_w / 2, r.cell_h / 2);
        assert!(blue[2] > 100 && blue[0] < 80, "expected blue background, got {blue:?}");
    }
}
