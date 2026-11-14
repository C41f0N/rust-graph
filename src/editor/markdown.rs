#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentStyle {
    Plain,
    Link,
    Code,
    Bold,
    Italic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub style: SegmentStyle,
    // For Link segments: the raw target without heading/alias (e.g. "alpha"
    // from [[alpha#Heading|see Alpha]]). Empty for non-link segments.
    pub target: Option<String>,
    // For Link segments: the `#heading` / `#^block` part, if any.
    pub anchor: Option<String>,
}

// A parsed wikilink or Markdown link. `target` is the note stem / relative
// path / URL (without the heading), `anchor` is the part after `#`, and
// `alias` is the display override from `|alias`. Embeds keep a numeric width
// (`![[img.png|300]]`) separately from a text alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiLink {
    pub target: String,
    pub anchor: Option<String>,
    pub alias: Option<String>,
    pub embed: bool,
    pub width: Option<String>,
}

impl WikiLink {
    // What the reader sees. Aliases win; otherwise the note name loses its
    // ".md" suffix and keeps the heading after a `#` so two links to the same
    // note read differently.
    pub fn display(&self) -> String {
        if let Some(alias) = self.alias.as_deref() {
            if !alias.is_empty() {
                return alias.to_string();
            }
        }
        let target = self.target.trim_end_matches(".md");
        match self.anchor.as_deref() {
            Some(anchor) if !anchor.is_empty() => {
                if target.is_empty() {
                    format!("#{}", anchor)
                } else {
                    format!("{}#{}", target, anchor)
                }
            }
            _ => target.to_string(),
        }
    }

}

pub fn is_external_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.contains("://")
}

// The pixel width from an image width spec: "300" / "300x200" -> 300.
pub fn parse_image_width(spec: &str) -> Option<i32> {
    spec.split(['x', 'X'])
        .next()
        .and_then(|w| w.trim().parse::<i32>().ok())
        .filter(|w| *w > 0)
}

// `|300` / `|300x200` is an image width, not a text alias.
fn is_width_spec(s: &str) -> bool {
    let mut parts = s.split(['x', 'X']);
    let digits = |v: Option<&str>| {
        v.is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
    };
    match (parts.next(), parts.next(), parts.next()) {
        (a, None, _) => digits(a),
        (a, b, None) => digits(a) && digits(b),
        _ => false,
    }
}

// Parse the text between `[[` and `]]` (or `![[` and `]]`).
pub fn parse_wikilink_inner(inner: &str, embed: bool) -> Option<WikiLink> {
    let inner = inner.trim();
    if inner.is_empty() {
        return None;
    }

    let (body, pipe) = match inner.split_once('|') {
        Some((body, rest)) => (body.trim(), Some(rest.trim())),
        None => (inner, None),
    };
    let (target, anchor) = match body.split_once('#') {
        Some((target, anchor)) => (target.trim(), Some(anchor.trim().to_string())),
        None => (body.trim(), None),
    };
    // `[[#Heading]]` is a same-note link; a completely empty payload is not.
    if target.is_empty() && anchor.as_deref().is_none_or(str::is_empty) {
        return None;
    }

    let (alias, width) = if embed {
        match pipe {
            Some(p) if is_width_spec(p) => (None, Some(p.to_string())),
            Some(p) if !p.is_empty() => (Some(p.to_string()), None),
            _ => (None, None),
        }
    } else {
        (pipe.filter(|p| !p.is_empty()).map(str::to_string), None)
    };

    Some(WikiLink {
        target: target.to_string(),
        anchor: anchor.filter(|a| !a.is_empty()),
        alias,
        embed,
        width,
    })
}

// Parse `[[...]]` or `![[...]]` starting at byte `i`. Returns the link and
// the byte index just past the closing `]]`.
fn parse_bracket_link(line: &str, i: usize) -> Option<(WikiLink, usize)> {
    let bytes = line.as_bytes();
    let (embed, open) = if bytes.get(i) == Some(&b'!')
        && bytes.get(i + 1) == Some(&b'[')
        && bytes.get(i + 2) == Some(&b'[')
    {
        (true, i + 3)
    } else if bytes.get(i) == Some(&b'[') && bytes.get(i + 1) == Some(&b'[') {
        (false, i + 2)
    } else {
        return None;
    };

    let end = find_closer_bytes(bytes, open, b']', b']')?;
    let inner = &line[open..end - 2];
    let link = parse_wikilink_inner(inner, embed)?;
    Some((link, end))
}

// Parse `[text](url)` or `[text]([[target]])` at byte `i`.
fn parse_markdown_link(line: &str, i: usize) -> Option<(WikiLink, usize)> {
    let bytes = line.as_bytes();
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let text_end = find_closer_single(bytes, i + 1, b']')?;
    if bytes.get(text_end + 1) != Some(&b'(') {
        return None;
    }
    let url_end = find_closer_single(bytes, text_end + 2, b')')?;
    let text = &line[i + 1..text_end];
    let url = line[text_end + 2..url_end].trim();
    if url.is_empty() {
        return None;
    }

    // Keep the old `[text]([[target]])` spelling working, with the link text
    // as the display alias.
    if let Some(inner) = url.strip_prefix("[[").and_then(|u| u.strip_suffix("]]")) {
        let mut link = parse_wikilink_inner(inner, false)?;
        if !text.is_empty() {
            link.alias = Some(text.to_string());
        }
        return Some((link, url_end + 1));
    }

    let (target, anchor) = if is_external_url(url) {
        (url.to_string(), None)
    } else {
        match url.split_once('#') {
            Some((target, anchor)) => (target.trim().to_string(), Some(anchor.trim().to_string())),
            None => (url.to_string(), None),
        }
    };
    Some((
        WikiLink {
            target,
            anchor: anchor.filter(|a| !a.is_empty()),
            alias: (!text.is_empty()).then(|| text.to_string()),
            embed: false,
            width: None,
        },
        url_end + 1,
    ))
}

// Parse `![alt](url)` at byte `i`.
fn parse_markdown_image(line: &str, i: usize) -> Option<(WikiLink, usize)> {
    if line.as_bytes().get(i) != Some(&b'!') {
        return None;
    }
    let (mut link, end) = parse_markdown_link(line, i + 1)?;
    link.embed = true;
    Some((link, end))
}

fn link_segment(link: &WikiLink) -> Segment {
    Segment {
        text: link.display(),
        style: SegmentStyle::Link,
        target: Some(link.target.clone()),
        anchor: link.anchor.clone(),
    }
}

// Parse any supported link form starting at byte `i`: `[[...]]`, `![[...]]`,
// `[text](url)`, `[text]([[target]])`, `![alt](url)`. Returns the link and the
// byte index just past it. Used by the tokenizer and by rename propagation.
pub fn parse_link_at(line: &str, i: usize) -> Option<(WikiLink, usize)> {
    parse_bracket_link(line, i)
        .or_else(|| parse_markdown_image(line, i))
        .or_else(|| parse_markdown_link(line, i))
}

// Split a link payload into its target (extension included) and the rest
// (`#anchor`, `|alias` / `|width`). Whitespace around the target is dropped.
pub fn link_target_parts(inner: &str) -> (&str, &str) {
    let inner = inner.trim();
    let cut = inner.find(['#', '|']).unwrap_or(inner.len());
    (inner[..cut].trim(), &inner[cut..])
}


// Visual width of a tab, in columns (one space's width each). Every `\t` is
// displayed as this many spaces — for drawing, measuring, wrapping, indentation
// columns, list depth and the indent guides — so a tab is one fat step that
// never collapses to a missing glyph or four narrow spaces.
pub const TAB_WIDTH: u32 = 8;

// The text `s` renders as: every tab becomes TAB_WIDTH spaces. Applied inside
// render_line so the draw, cursor, selection, wrap and hit-test passes all
// agree on one expanded form (the .md file itself keeps the real tab bytes).
pub fn expand_tabs(s: &str) -> String {
    if s.contains('\t') {
        s.replace('\t', &" ".repeat(TAB_WIDTH as usize))
    } else {
        s.to_string()
    }
}

// Split a line into styled segments. Markers: [[wikilink]] and `inline code`
// (Link/Code) keep their markers where they belong; emphasis (*bold*,
// **bold**, __bold__, _italic_) drops its markers into Bold/Italic segments so
// the content can be drawn with whichever font is available. Unclosed markers
// stay plain. Nested markers inside a link or code span are not parsed.
//
// Links accept every form: [[target]], [[target|alias]], [[target#heading]],
// [[target#heading|alias]], ![[image|300]], [text](target.md#heading),
// [text](https://...), and the older [text]([[target]]). The display text is
// the alias when present, otherwise the target plus "#heading".
pub fn line_segments(line: &str) -> Vec<Segment> {
    let bytes = line.as_bytes();
    let mut segments = Vec::new();
    let mut plain_start = 0;
    let mut i = 0;

    while i < bytes.len() {
        // [[...]] and ![[...]]
        if let Some((link, end)) = parse_bracket_link(line, i) {
            flush_plain(&mut segments, line, plain_start, i);
            segments.push(link_segment(&link));
            plain_start = end;
            i = end;
            continue;
        }

        // ![alt](url)
        if let Some((link, end)) = parse_markdown_image(line, i) {
            flush_plain(&mut segments, line, plain_start, i);
            segments.push(link_segment(&link));
            plain_start = end;
            i = end;
            continue;
        }

        // [text](url) and [text]([[target]])
        if let Some((link, end)) = parse_markdown_link(line, i) {
            flush_plain(&mut segments, line, plain_start, i);
            segments.push(link_segment(&link));
            plain_start = end;
            i = end;
            continue;
        }

        if bytes[i] == b'`' {
            if let Some(ce) = find_closer_single(bytes, i + 1, b'`') {
                flush_plain(&mut segments, line, plain_start, i);
                segments.push(Segment {
                    text: line[i..=ce].to_string(),
                    style: SegmentStyle::Code,
                    target: None,
                    anchor: None,
                });
                plain_start = ce + 1;
                i = ce + 1;
                continue;
            }
            i += 1;
            continue;
        }

        let marker = emphasis_marker(bytes, i);
        if let Some((m_len, style)) = marker {
            if let Some(j) = find_emphasis_close(bytes, i + m_len, &line[i..i + m_len]) {
                flush_plain(&mut segments, line, plain_start, i);
                let inner = strip_inline(&line[i + m_len..j]);
                segments.push(Segment {
                    text: inner,
                    style,
                    target: None,
                    anchor: None,
                });
                let end = j + m_len;
                plain_start = end;
                i = end;
                continue;
            }
            i += 1;
            continue;
        }

        i += 1;
    }

    flush_plain(&mut segments, line, plain_start, bytes.len());
    segments
}

// Visible text of a line: markers stripped, links/code kept as-is.
// Defined via the tokenizer so rendering and measurement stay in sync.
pub fn strip_inline(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for seg in line_segments(line) {
        out.push_str(&seg.text);
    }
    out
}

// Source view: no parsing at all. Used while the cursor is on the line so
// the original markdown is shown untouched for editing.
pub fn raw_segments(line: &str) -> Vec<Segment> {
    vec![Segment {
        text: line.to_string(),
        style: SegmentStyle::Plain,
        target: None,
        anchor: None,
    }]
}

// The segments to draw for `line`. `format` selects markdown rendering
// (cursor off the line); false shows the raw source (cursor on the line).
// Tabs are expanded to TAB_WIDTH spaces before parsing, so every consumer
// that measures through this function agrees with what the draw loop paints.
pub fn render_line(line: &str, format: bool) -> Vec<Segment> {
    if format {
        line_segments(&expand_tabs(line))
    } else {
        raw_segments(&expand_tabs(line))
    }
}

// The text whose measured width matches what render_line draws. Always use
// this (not the raw line) for cursor/selection/wrap measurements.
// Summed measured width of a run of styled segments, mirroring what the draw
// pass paints: a bold segment measures through the bold face (wider glyphs)
// so the wrap, cursor and selection never drift from the drawn text. `measure`
// is injected so wrapping and hit-testing stay unit-testable without raylib.
pub fn segments_width(
    segments: &[Segment],
    font_size: i32,
    measure: impl Fn(&str, i32, SegmentStyle) -> i32,
) -> i32 {
    segments
        .iter()
        .map(|s| measure(&s.text, font_size, s.style))
        .sum()
}

fn flush_plain(segments: &mut Vec<Segment>, line: &str, start: usize, end: usize) {
    if start < end {
        segments.push(Segment {
            text: line[start..end].to_string(),
            style: SegmentStyle::Plain,
            target: None,
            anchor: None,
        });
    }
}

// The display form of a wikilink: the ".md" extension is hidden and aliases /
// headings are honored, so [[alpha.md|A]] draws as A and [[alpha#H]] as
// alpha#H. Non-link text is returned unchanged.
#[cfg(test)]
fn display_link(text: &str) -> String {
    if text.len() >= 4 && text.starts_with("[[") && text.ends_with("]]") {
        if let Some(link) = parse_wikilink_inner(&text[2..text.len() - 2], false) {
            return link.display();
        }
    }
    text.to_string()
}

// Find the position just past a closing pair of `a`..`b`, starting at `from`.
fn find_closer_bytes(bytes: &[u8], from: usize, a: u8, b: u8) -> Option<usize> {
    let mut j = from;
    while j + 1 < bytes.len() {
        if bytes[j] == a && bytes[j + 1] == b {
            return Some(j + 2);
        }
        j += 1;
    }
    None
}

// Find the position of a single closing `c`, starting at `from`.
fn find_closer_single(bytes: &[u8], from: usize, c: u8) -> Option<usize> {
    let mut j = from;
    while j < bytes.len() {
        if bytes[j] == c {
            return Some(j);
        }
        j += 1;
    }
    None
}

// "*" and "**" both -> Bold; "_" -> (1, Italic), "__" -> (2, Bold).
fn emphasis_marker(bytes: &[u8], i: usize) -> Option<(usize, SegmentStyle)> {
    let c = bytes[i];
    if c != b'*' && c != b'_' {
        return None;
    }
    if i + 1 < bytes.len() && bytes[i + 1] == c {
        Some((2, SegmentStyle::Bold))
    } else if c == b'*' {
        Some((1, SegmentStyle::Bold))
    } else {
        Some((1, SegmentStyle::Italic))
    }
}

// For emphasis, find a closer that is not part of a doubled marker.
fn find_emphasis_close(bytes: &[u8], from: usize, marker: &str) -> Option<usize> {
    let c = marker.as_bytes()[0];
    let doubled = marker.len() == 2;
    let mut j = from;
    while j < bytes.len() {
        if bytes[j] == c && (!doubled || (j + 1 < bytes.len() && bytes[j + 1] == c)) {
            return Some(j);
        }
        j += 1;
    }
    None
}

// Line-start structure ("prefix") of a raw line, parsed once and reduced to
// ordered marker units so every consumer (wrap, layout, draw, classification)
// sees the same answer. Units are display-only in view mode: blockquote
// rails, list markers and ATX heading markers are replaced or stripped when
// drawn. Adding a new line-start style means adding a unit + one consume arm
// here; every downstream layer picks it up automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefixUnit {
    // Leading indentation, only counted as a marker when a block marker
    // follows it (otherwise it is plain content).
    Indent { cols: u32, len: usize },
    // A `>` rail run; each `>` optionally swallowed one following space.
    Quote { len: usize },
    // A list item marker (plus any whitespace before it).
    ListItem { len: usize },
    // An ATX heading marker: "#..." plus one optional space.
    Heading { level: u32, len: usize },
}

impl PrefixUnit {
    fn len(&self) -> usize {
        match self {
            PrefixUnit::Indent { len, .. }
            | PrefixUnit::Quote { len }
            | PrefixUnit::ListItem { len }
            | PrefixUnit::Heading { len, .. } => *len,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinePrefix {
    units: Vec<PrefixUnit>,
    indent_cols: u32,
    pub is_hr: bool,
}

impl LinePrefix {
    // Byte offset where visible content begins: past all leading display-only
    // markers (indent, quote rails, list marker, heading marker).
    pub fn content(&self) -> usize {
        self.units.iter().map(|u| u.len()).sum()
    }

    pub fn has_quote(&self) -> bool {
        self.units.iter().any(|u| matches!(u, PrefixUnit::Quote { .. }))
    }

    pub fn heading_level(&self) -> Option<u32> {
        self.units.iter().find_map(|u| match u {
            PrefixUnit::Heading { level, .. } => Some(*level),
            _ => None,
        })
    }

    // Display-only bytes just past the blockquote rails (leading indent
    // included). None when the line isn't a quote.
    fn blockquote_skip(&self) -> Option<usize> {
        if !self.has_quote() {
            return None;
        }
        let mut sum = 0;
        for u in &self.units {
            match u {
                PrefixUnit::Indent { len, .. } | PrefixUnit::Quote { len } => sum += len,
                _ => break,
            }
        }
        Some(sum)
    }

    // Display-only bytes up to and including the first list item marker.
    fn list_skip(&self) -> Option<usize> {
        let mut sum = 0;
        for u in &self.units {
            match u {
                PrefixUnit::ListItem { len } => return Some(sum + len),
                _ => sum += u.len(),
            }
        }
        None
    }

    // Display-only bytes up to (not including) the heading marker.
    fn content_before_heading(&self) -> usize {
        let mut sum = 0;
        for u in &self.units {
            match u {
                PrefixUnit::Heading { .. } => return sum,
                _ => sum += u.len(),
            }
        }
        sum
    }
}

// Parse the leading display-only markers of one line. Order: leading
// indentation, blockquote rails, a list item marker, then an ATX heading.
// Precedence matches classification: a thematic break is decided before any
// list/heading consumption, and a list/quote marker wins over a heading in
// the same line (`- ## x` is a list item, not a heading block).
pub(crate) fn parse_prefix(line: &str) -> LinePrefix {
    let bytes = line.as_bytes();

    let mut indent_len = 0;
    let mut indent_cols = 0u32;
    while indent_len < bytes.len() {
        match bytes[indent_len] {
            b' ' => {
                indent_cols += 1;
                indent_len += 1;
            }
            b'\t' => {
                indent_cols += TAB_WIDTH;
                indent_len += 1;
            }
            _ => break,
        }
    }

    // Thematic break: past the indentation, the non-space body is 3+ of the
    // same marker char. Checked before list consumption so `- - -` is a rule
    // while `- item` is a list item.
    let body: Vec<char> = line[indent_len..]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if body.len() >= 3
        && matches!(body[0], '-' | '*' | '_')
        && body.iter().all(|&c| c == body[0])
    {
        return LinePrefix {
            is_hr: true,
            ..Default::default()
        };
    }

    let mut units: Vec<PrefixUnit> = Vec::new();

    // Blockquote rails: a `>` run, each optionally followed by one space.
    let mut q = indent_len;
    let mut quote_len = 0;
    while q < bytes.len() && bytes[q] == b'>' {
        quote_len += 1;
        q += 1;
        if q < bytes.len() && bytes[q] == b' ' {
            quote_len += 1;
            q += 1;
        }
    }
    if quote_len > 0 {
        units.push(PrefixUnit::Quote { len: quote_len });
    }

    // A list item marker; loose whitespace before it is part of the marker
    // region (so `>  - x` parses the same as before a list marker).
    let mut li = q;
    while li < bytes.len() && (bytes[li] == b' ' || bytes[li] == b'\t') {
        li += 1;
    }
    if let Some(len) = list_marker_at(&bytes[li.min(bytes.len())..]) {
        units.push(PrefixUnit::ListItem {
            len: (li - q) + len,
        });
        q = li + len;
    }

    // An ATX heading after the markers, or as the first marker. Leading
    // indentation (spaces or tabs) never demotes a heading to body text: notes
    // are freely tabbed in, so `\t# x` stays a heading rather than an indented
    // code block (``` fences cover real code). A list/quote marker still wins
    // per the precedence above (`- ## x` is a list item, not a heading block).
    if let Some((level, hlen)) = heading_at(bytes, q) {
        if units.is_empty() && indent_len > 0 {
            units.push(PrefixUnit::Indent {
                cols: indent_cols,
                len: indent_len,
            });
        }
        units.push(PrefixUnit::Heading { level, len: hlen });
    }

    // Leading indentation counts as a marker only when a block marker follows.
    if !units.is_empty() && indent_len > 0 && !matches!(units[0], PrefixUnit::Indent { .. }) {
        units.insert(0, PrefixUnit::Indent {
            cols: indent_cols,
            len: indent_len,
        });
    }

    LinePrefix {
        units,
        indent_cols,
        is_hr: false,
    }
}

// A "- ", "* ", "+ " (2 bytes) or "N. "/"N) " list marker at the start of `b`.
fn list_marker_at(b: &[u8]) -> Option<usize> {
    if b.is_empty() {
        return None;
    }

    if matches!(b[0], b'-' | b'*' | b'+') {
        if b.len() >= 2 && matches!(b[1], b' ' | b'\t') {
            return Some(2);
        }
        return None;
    }

    let mut digits = 0;
    while digits < b.len() && digits < 9 && b[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    if b.len() > digits
        && matches!(b[digits], b'.' | b')')
        && b.len() > digits + 1
        && matches!(b[digits + 1], b' ' | b'\t')
    {
        return Some(digits + 2);
    }
    None
}

// 1..=6 "#" then whitespace or end, at byte `p`. Returns (level, byte length
// of the "#..."+space marker).
fn heading_at(bytes: &[u8], p: usize) -> Option<(u32, usize)> {
    if p >= bytes.len() || bytes[p] != b'#' {
        return None;
    }
    let mut level = 0;
    while p + level < bytes.len() && bytes[p + level] == b'#' {
        level += 1;
    }
    if level > 6 {
        return None;
    }
    match bytes.get(p + level) {
        None => Some((level as u32, level)),
        Some(&c) if c == b' ' || c == b'\t' => Some((level as u32, level + 1)),
        _ => None,
    }
}

// An ATX heading at the start of the line (allowing up to 3 columns of leading
// indentation, tabs=4): return (level 1..=6, byte offset past the whitespace
// plus "#..."+space markers). `#foo` (no space) is not a heading.
pub fn heading_info(line: &str) -> Option<(u32, usize)> {
    match parse_prefix(line).units.as_slice() {
        [PrefixUnit::Heading { level, len }] => Some((*level, *len)),
        [PrefixUnit::Indent { len, .. }, PrefixUnit::Heading { level, len: hlen }] => {
            Some((*level, len + hlen))
        }
        _ => None,
    }
}

// Byte offset just past any leading display-only markers on a raw line: the
// blockquote rail(s) (with their indentation) and then a single list item
// marker. Examples: `- ` -> 2, `> ` -> 2, `> - ` -> 4, `1. ` -> 3. The
// content after the markers may still start with a heading.
pub(crate) fn marker_content_skip(line: &str) -> usize {
    parse_prefix(line).content_before_heading()
}

// Like heading_info but for a line whose heading sits after leading
// list/quote markers, e.g. `- ## hello`, `> ## hi`, `1. ## x` or `\t- ## x`.
// Returns the heading level and the byte offset to the heading's content
// (markers plus "#..."+space already accounted for). None when there is no
// such heading.
pub fn heading_after_markers(line: &str) -> Option<(u32, usize)> {
    let p = parse_prefix(line);
    p.heading_level().map(|level| (level, p.content()))
}

// A horizontal rule line: 3+ of the same char among '-', '*', '_'
// (whitespace between characters allowed).
pub fn is_horizontal_rule(line: &str) -> bool {
    parse_prefix(line).is_hr
}

pub fn is_blockquote(line: &str) -> bool {
    parse_prefix(line).has_quote()
}

// Byte length of the leading blockquote markers on a raw line: the leading
// whitespace plus each `>` (optionally followed by a single space), e.g.
// `> foo` -> 2, `>> bar` -> 3, `  > baz` -> 4. Content starts after this.
// Returns None when the line isn't a quote.
pub fn blockquote_marker_len(line: &str) -> Option<usize> {
    parse_prefix(line).blockquote_skip()
}

// A list item marker: "- ", "* ", "+ " or "1..9. "/"9) " (after optional
// indentation). Returns the byte offset where the visible content begins.
pub fn list_info(line: &str) -> Option<usize> {
    parse_prefix(line).list_skip()
}

// Leading source indentation of a line: the byte length (what a caller slices
// off to reach the content) and its column width (spaces=1, tabs=TAB_WIDTH,
// matching list_depth). A prose line uses this as its wrap indent so
// continuations hang at the same left edge as the first line.
pub fn content_indent(line: &str) -> (usize, u32) {
    let mut bytes = 0;
    let mut cols = 0u32;
    for c in line.chars() {
        match c {
            ' ' => {
                bytes += 1;
                cols += 1;
            }
            '\t' => {
                bytes += 1;
                cols += TAB_WIDTH;
            }
            _ => break,
        }
    }
    (bytes, cols)
}

// Indent-guide levels for a line with `cols` indentation columns: one level
// per `step` columns (step = TAB_WIDTH, a tab width, matching list depth). A
// line indented 8 cols yields level 1 (one guide), 16 cols yields 1 and 2, and
// so on; 0-7 cols yield none. Consecutive lines sharing a level draw one
// continuous vertical guide.
pub fn indent_guide_levels(cols: u32, step: u32) -> Vec<u32> {
    if step == 0 {
        return Vec::new();
    }
    (1..=cols / step).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListMarker {
    // Raw byte length of the whole leading region (indentation + marker),
    // i.e. what list_info returns for the line.
    pub raw_len: usize,
    // Leading whitespace with tabs expanded, drawn before the marker.
    pub indent: String,
    // The marker itself with tabs expanded ("- ", "1. "). The renderer
    // advances past its measured width so content starts exactly where the raw
    // marker did — the caret never shifts.
    pub marker: String,
    // What to draw at the marker's left edge: a bullet glyph for unordered
    // items, otherwise the ordered marker text itself.
    pub draw: String,
}

// The on-screen form of a list marker: the leading indentation (tabs expanded)
// followed by a real bullet glyph for unordered items (`-`, `*`, `+`) or the
// ordered marker ("N. ") as text. The drawn advance stays the raw marker's
// expanded width so the content column—and therefore the caret—never moves.
pub fn list_marker_display(line: &str) -> Option<ListMarker> {
    let skip = parse_prefix(line).list_skip()?;
    let raw = &line[..skip];
    // Split the leading whitespace (whose width the marker display owns) from
    // the marker characters themselves.
    let indent_bytes = raw.bytes().take_while(|b| *b == b' ' || *b == b'\t').count();
    let (indent_raw, marker_raw) = raw.split_at(indent_bytes);
    let indent = expand_tabs(indent_raw);
    let marker = expand_tabs(marker_raw);
    let first = marker_raw.as_bytes().first().copied()?;
    let draw = if matches!(first, b'-' | b'+' | b'*') {
        "\u{2022}".to_string() // • real bullet glyph
    } else {
        marker.clone()
    };
    Some(ListMarker {
        raw_len: skip,
        indent,
        marker,
        draw,
    })
}

// The blockquote rail prefix (leading indentation plus each `>` and its
// optional space) with tabs expanded, for stripping from the expanded
// rendering when the rail replaces it.
pub fn blockquote_marker_expanded(line: &str) -> Option<String> {
    let skip = parse_prefix(line).blockquote_skip()?;
    Some(expand_tabs(&line[..skip]))
}

// If `line` consists of exactly one image link (optionally with leading
// list/quotation markers, e.g. `- ![[assets/pic.png|300]]`), return its target
// and optional width spec. Accepted spellings: `![[img.png]]`,
// `[[img.png]]`, and `![alt](img.png)`. Embedded links ("see [[pic.png]]")
// are not images.
pub fn image_link_spec(line: &str) -> Option<(String, Option<String>)> {
    let mut s = line.trim_start();
    // Consume blockquote rail(s): ">" optionally followed by a space.
    while let Some(rest) = s.strip_prefix('>') {
        s = rest.strip_prefix(' ').unwrap_or(rest).trim_start();
    }
    // Consume one list marker.
    if let Some(skip) = list_info(s) {
        s = s[skip..].trim_start();
    }
    let (link, end) = parse_bracket_link(s, 0).or_else(|| parse_markdown_image(s, 0))?;
    if end != s.len() || !crate::editor::images::is_image_target(&link.target) {
        return None;
    }
    Some((link.target, link.width))
}

// Target of a whole-line image link, if any. Width specs are ignored here;
// callers that size the image use image_link_spec.
pub fn image_link_target(line: &str) -> Option<String> {
    image_link_spec(line).map(|(target, _)| target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styles(segs: &[Segment]) -> Vec<SegmentStyle> {
        segs.iter().map(|s| s.style).collect()
    }

    #[test]
    fn plain_line() {
        let segs = line_segments("just text here");
        assert_eq!(styles(&segs), vec![SegmentStyle::Plain]);
        assert_eq!(segs[0].text, "just text here");
    }

    #[test]
    fn wikilink_is_highlighted() {
        let segs = line_segments("see [[alpha.md]] here");
        assert_eq!(
            styles(&segs),
            vec![
                SegmentStyle::Plain,
                SegmentStyle::Link,
                SegmentStyle::Plain,
            ]
        );
        assert_eq!(segs[1].text, "alpha");
    }

    #[test]
    fn wikilink_hides_md_extension() {
        assert_eq!(display_link("[[alpha.md]]"), "alpha");
        assert_eq!(display_link("[[beta]]"), "beta");
        assert_eq!(display_link("[[cat.png]]"), "cat.png");
        assert_eq!(display_link("[[nested/deep.md]]"), "nested/deep");
        assert_eq!(display_link("plain"), "plain");
    }

    #[test]
    fn markdown_link_with_wikilink_target() {
        let segs = line_segments("see [show text]([[alpha.md]]) here");
        assert_eq!(
            styles(&segs),
            vec![
                SegmentStyle::Plain,
                SegmentStyle::Link,
                SegmentStyle::Plain,
            ]
        );
        assert_eq!(segs[1].text, "show text");
        assert_eq!(segs[1].target.as_deref(), Some("alpha.md"));
    }

    #[test]
    fn inline_code_and_link() {
        let segs = line_segments("use `x` then [[y]]");
        assert_eq!(
            styles(&segs),
            vec![
                SegmentStyle::Plain,
                SegmentStyle::Code,
                SegmentStyle::Plain,
                SegmentStyle::Link,
            ]
        );
        assert_eq!(segs[1].text, "`x`");
        assert_eq!(segs[3].text, "y");
    }

    #[test]
    fn unclosed_markers_stay_plain() {
        let segs = line_segments("broken [[link");
        assert_eq!(styles(&segs), vec![SegmentStyle::Plain]);

        let segs = line_segments("broken ` code");
        assert_eq!(styles(&segs), vec![SegmentStyle::Plain]);
    }

    #[test]
    fn link_then_code_adjacent() {
        let segs = line_segments("[[a]]`b`");
        assert_eq!(
            styles(&segs),
            vec![SegmentStyle::Link, SegmentStyle::Code]
        );
    }

    #[test]
    fn heading_levels() {
        assert_eq!(heading_info("# Title"), Some((1, 2)));
        assert_eq!(heading_info("## Sub"), Some((2, 3)));
        assert_eq!(heading_info("###### Deep"), Some((6, 7)));
        assert_eq!(heading_info("####### too many"), None);
        assert_eq!(heading_info("#foo"), None);
        assert_eq!(heading_info("plain"), None);
        assert_eq!(heading_info("#"), Some((1, 1)));
    }

    #[test]
    fn heading_inside_list_and_quote_markers() {
        // A heading nested in a list/quote must be found past the markers and
        // report the byte offset to the actual content (markers consumed).
        assert_eq!(heading_after_markers("## plain"), Some((2, 3)));
        assert_eq!(heading_after_markers("- ## hi"), Some((2, 5)));
        assert_eq!(heading_after_markers("* ### hi"), Some((3, 6)));
        assert_eq!(heading_after_markers("> ## hi"), Some((2, 5)));
        assert_eq!(heading_after_markers("> - ## x"), Some((2, 7)));
        assert_eq!(heading_after_markers("1. ## hi"), Some((2, 6)));
        assert_eq!(heading_after_markers("- #hi"), None);
        assert_eq!(heading_after_markers("- plain"), None);
        assert_eq!(heading_after_markers("> plain"), None);
        assert_eq!(marker_content_skip("- ## hi"), 2);
        assert_eq!(marker_content_skip("> ## hi"), 2);
        assert_eq!(marker_content_skip("> - ## x"), 4);
        assert_eq!(marker_content_skip("## plain"), 0);
    }

    #[test]
    fn indented_headings() {
        // Leading indentation never demotes a heading to body text: up to 3
        // spaces, a deeper space run, and tabs (one byte but TAB_WIDTH columns)
        // all still produce a heading. The offset counts the indentation bytes.
        assert_eq!(heading_info("## x"), Some((2, 3)));
        assert_eq!(heading_info("  ## x"), Some((2, 5)));
        assert_eq!(heading_info("   ## x"), Some((2, 6)));
        assert_eq!(heading_info("    ## x"), Some((2, 7)));
        assert_eq!(heading_info("\t## x"), Some((2, 4)));
        assert_eq!(heading_info("\t\t## x"), Some((2, 5)));
        assert_eq!(heading_info("\t# x"), Some((1, 3)));

        // Composition: indent + markers + heading.
        assert_eq!(heading_after_markers("\t## x"), Some((2, 4)));
        assert_eq!(heading_after_markers("\t- ## x"), Some((2, 6)));
        assert_eq!(heading_after_markers("  > ## x"), Some((2, 7)));
        // Only a single optional space may sit between marker and heading.
        assert_eq!(heading_after_markers("-   ## x"), None);
        assert_eq!(heading_after_markers(">  ## x"), None);
        assert_eq!(marker_content_skip("\t## x"), 1);
        assert_eq!(marker_content_skip("  > ## x"), 4);
    }

    #[test]
    fn horizontal_rules() {
        assert!(is_horizontal_rule("---"));
        assert!(is_horizontal_rule("***"));
        assert!(is_horizontal_rule("___"));
        assert!(is_horizontal_rule("- - -"));
        assert!(is_horizontal_rule("---   "));
        assert!(!is_horizontal_rule("--"));
        assert!(!is_horizontal_rule("--- text"));
        assert!(!is_horizontal_rule(""));
    }

    #[test]
    fn blockquotes() {
        assert!(is_blockquote("> quote"));
        assert!(is_blockquote(">quote"));
        assert!(is_blockquote("  > indented quote"));
        assert!(!is_blockquote("no quote"));
        assert!(!is_blockquote(""));

        assert_eq!(blockquote_marker_len("> foo"), Some(2));
        assert_eq!(blockquote_marker_len(">"), Some(1));
        assert_eq!(blockquote_marker_len(">> bar"), Some(3));
        assert_eq!(blockquote_marker_len("  > baz"), Some(4));
        assert_eq!(blockquote_marker_len(">  spaced"), Some(2));
        assert_eq!(blockquote_marker_len("> > nested"), Some(4));
        assert_eq!(blockquote_marker_len("not a quote"), None);
    }

    #[test]
    fn bold_italic_emphasis() {
        let segs = line_segments("**bold** and _italic_ mix");
        assert_eq!(
            segs.iter().map(|s| s.style).collect::<Vec<_>>(),
            vec![
                SegmentStyle::Bold,
                SegmentStyle::Plain,
                SegmentStyle::Italic,
                SegmentStyle::Plain,
            ]
        );
        assert_eq!(segs[0].text, "bold");
        assert_eq!(segs[2].text, "italic");
        assert_eq!(segs[1].text, " and ");
        assert_eq!(segs[3].text, " mix");
    }

    #[test]
    fn emphasis_markers_stripped() {
        assert_eq!(
            strip_inline("**bold**`code`_it_"),
            "bold`code`it"
        );
        assert_eq!(strip_inline("__bold__ word"), "bold word");
    }

    #[test]
    fn unclosed_emphasis_stays_plain() {
        let segs = line_segments("**unclosed");
        assert_eq!(
            styles(&segs),
            vec![SegmentStyle::Plain]
        );
        assert_eq!(segs[0].text, "**unclosed");
    }

    #[test]
    fn emphasis_keeps_cursor_measure_consistent() {
        assert_eq!(strip_inline("plain **b** plain"), "plain b plain");
        assert_eq!(strip_inline("# ## heading"), "# ## heading");
    }

    #[test]
    fn list_markers() {
        assert_eq!(list_info("- item"), Some(2));
        assert_eq!(list_info("* item"), Some(2));
        assert_eq!(list_info("+ item"), Some(2));
        assert_eq!(list_info("1. item"), Some(3));
        assert_eq!(list_info("12) item"), Some(4));
        assert_eq!(list_info("  - nested"), Some(4));
        assert_eq!(list_info("-"), None);
        assert_eq!(list_info("*item* (emphasis, not a list)"), None);
        assert_eq!(list_info("---is a rule"), None);
        assert_eq!(list_info("plain"), None);
        assert_eq!(list_info("1.item no space"), None);
    }

    #[test]
    fn list_marker_displays() {
        // Unordered markers draw a real bullet glyph; the advance stays the
        // raw marker's expanded width ("- " is 2 columns) so the content
        // column and caret never move.
        let expect = |raw_len, indent: &str, marker: &str, draw: &str| Some(ListMarker {
            raw_len,
            indent: indent.to_string(),
            marker: marker.to_string(),
            draw: draw.to_string(),
        });
        assert_eq!(
            list_marker_display("- item"),
            expect(2, "", "- ", "\u{2022}")
        );
        assert_eq!(
            list_marker_display("+ item"),
            expect(2, "", "+ ", "\u{2022}")
        );
        assert_eq!(
            list_marker_display("* item"),
            expect(2, "", "* ", "\u{2022}")
        );
        assert_eq!(
            list_marker_display("  - indented"),
            expect(4, "  ", "- ", "\u{2022}")
        );
        // A tab in the indentation expands to a full tab width of spaces.
        assert_eq!(
            list_marker_display("\t- indented"),
            expect(3, "        ", "- ", "\u{2022}")
        );
        // Ordered markers keep their text, drawn as-is.
        assert_eq!(
            list_marker_display("1. ordered"),
            expect(3, "", "1. ", "1. ")
        );
        assert_eq!(list_marker_display("plain"), None);
    }

    #[test]
    fn content_indent_covers_bytes_and_columns() {
        assert_eq!(content_indent("plain"), (0, 0));
        assert_eq!(content_indent(""), (0, 0));
        assert_eq!(content_indent("  two spaces"), (2, 2));
        // A tab is one byte but TAB_WIDTH columns, matching list depth.
        assert_eq!(content_indent("\tone tab"), (1, 8));
        assert_eq!(content_indent("    four and trailing"), (4, 4));
        // Indentation stops at the first content character.
        assert_eq!(content_indent("  - list marker"), (2, 2));
    }

    #[test]
    fn indent_guide_levels_follow_tab_width() {
        assert_eq!(indent_guide_levels(0, 8), Vec::<u32>::new());
        assert_eq!(indent_guide_levels(1, 8), Vec::<u32>::new());
        assert_eq!(indent_guide_levels(7, 8), Vec::<u32>::new());
        assert_eq!(indent_guide_levels(8, 8), vec![1]);
        assert_eq!(indent_guide_levels(16, 8), vec![1, 2]);
        // 11 columns: level 1 only (no rounding, just integer division).
        assert_eq!(indent_guide_levels(11, 8), vec![1]);
        assert_eq!(indent_guide_levels(24, 8), vec![1, 2, 3]);
        // Custom step, and a step of zero can never divide.
        assert_eq!(indent_guide_levels(6, 3), vec![1, 2]);
        assert_eq!(indent_guide_levels(8, 0), Vec::<u32>::new());
    }

    #[test]
    fn raw_segments_are_unparsed() {
        let raw = raw_segments("**bold** [[x]] `c` - item");
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0].style, SegmentStyle::Plain);
        assert_eq!(raw[0].text, "**bold** [[x]] `c` - item");
    }

    #[test]
    fn whole_line_image_links() {
        assert_eq!(image_link_target("[[cat.png]]"), Some("cat.png".to_string()));
        assert_eq!(
            image_link_target("[[assets/image.png]]"),
            Some("assets/image.png".to_string())
        );
        assert_eq!(
            image_link_target("- [[cat.png]]"),
            Some("cat.png".to_string())
        );
        assert_eq!(
            image_link_target("> [[cat.png]]"),
            Some("cat.png".to_string())
        );
        assert_eq!(
            image_link_target("  > [[img.jpeg]]"),
            Some("img.jpeg".to_string())
        );
        assert_eq!(
            image_link_target("[[cat.PNG]]"),
            Some("cat.PNG".to_string())
        );
    }

    #[test]
    fn non_image_lines() {
        assert_eq!(image_link_target("see [[cat.png]] here"), None);
        assert_eq!(image_link_target("[[cat.md]]"), None);
        assert_eq!(image_link_target("[[cat]]"), None);
        assert_eq!(image_link_target("[[cat.png]] extra"), None);
        assert_eq!(image_link_target("plain text"), None);
        assert_eq!(image_link_target(""), None);
    }

    #[test]
    fn parses_every_wikilink_variant() {
        let plain = parse_wikilink_inner("alpha", false).unwrap();
        assert_eq!((plain.target.as_str(), plain.anchor, plain.alias), ("alpha", None, None));

        let aliased = parse_wikilink_inner("alpha|See Alpha", false).unwrap();
        assert_eq!(aliased.display(), "See Alpha");
        assert_eq!(aliased.target, "alpha");

        let heading = parse_wikilink_inner("alpha.md#My Heading", false).unwrap();
        assert_eq!(heading.target, "alpha.md");
        assert_eq!(heading.anchor.as_deref(), Some("My Heading"));
        assert_eq!(heading.display(), "alpha#My Heading");

        let both = parse_wikilink_inner("alpha#H|Alias", false).unwrap();
        assert_eq!(both.display(), "Alias");
        assert_eq!(both.anchor.as_deref(), Some("H"));

        let block = parse_wikilink_inner("alpha#^blk", false).unwrap();
        assert_eq!(block.anchor.as_deref(), Some("^blk"));

        let same_note = parse_wikilink_inner("#Only Heading", false).unwrap();
        assert_eq!(same_note.target, "");
        assert_eq!(same_note.display(), "#Only Heading");

        assert!(parse_wikilink_inner("", false).is_none());
        assert!(parse_wikilink_inner("#", false).is_none());
    }

    #[test]
    fn embed_width_is_not_an_alias() {
        let img = parse_wikilink_inner("assets/pic.png|300", true).unwrap();
        assert!(img.embed);
        assert_eq!(img.width.as_deref(), Some("300"));
        assert_eq!(img.alias, None);

        let both = parse_wikilink_inner("assets/pic.png|300x200", true).unwrap();
        assert_eq!(both.width.as_deref(), Some("300x200"));
        assert_eq!(parse_image_width("300x200"), Some(300));

        let captioned = parse_wikilink_inner("assets/pic.png|caption", true).unwrap();
        assert_eq!(captioned.alias.as_deref(), Some("caption"));
        assert_eq!(captioned.width, None);
    }

    #[test]
    fn alias_and_heading_render_as_link_text() {
        let segs = line_segments("see [[alpha|See Alpha]] and [[beta#Part]]");
        assert_eq!(segs[1].text, "See Alpha");
        assert_eq!(segs[1].target.as_deref(), Some("alpha"));
        assert_eq!(segs[3].text, "beta#Part");
        assert_eq!(segs[3].target.as_deref(), Some("beta"));
        assert_eq!(segs[3].anchor.as_deref(), Some("Part"));
    }

    #[test]
    fn embeds_and_markdown_links_render() {
        let embed = line_segments("![[pic.png|200]]");
        assert_eq!(embed[0].text, "pic.png");
        assert_eq!(embed[0].target.as_deref(), Some("pic.png"));

        let md = line_segments("[docs](notes/guide.md#Setup)");
        assert_eq!(md[0].text, "docs");
        assert_eq!(md[0].target.as_deref(), Some("notes/guide.md"));
        assert_eq!(md[0].anchor.as_deref(), Some("Setup"));

        let url = line_segments("[site](https://example.com/a#b)");
        assert_eq!(url[0].text, "site");
        assert_eq!(url[0].target.as_deref(), Some("https://example.com/a#b"));
        assert_eq!(url[0].anchor, None);

        let image = line_segments("![alt](pic.png)");
        assert_eq!(image[0].text, "alt");
        assert_eq!(image[0].target.as_deref(), Some("pic.png"));
    }

    #[test]
    fn markdown_image_lines_are_images() {
        assert_eq!(image_link_target("![alt](pic.png)"), Some("pic.png".into()));
        assert_eq!(
            image_link_spec("![[pic.png|300]]"),
            Some(("pic.png".to_string(), Some("300".to_string())))
        );
        assert_eq!(
            image_link_spec("- ![alt](pic.png)"),
            Some(("pic.png".to_string(), None))
        );
    }
}