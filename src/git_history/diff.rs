//! Pure unified-diff parsing into aligned side-by-side rows. No egui, no I/O:
//! everything the painter needs is computed here, once, on the worker.
use std::ops::Range;

/// `-U` value for diff reads, and so the effective line cap: a change more than
/// this many lines from the file start, or from the next change, cannot come
/// back as one whole-file hunk, which `parse` reports as `Notice::TooLarge`.
/// Must stay far below i32::MAX: git 2.39 emits overlapping hunks at `-U2147483647`.
pub(super) const CONTEXT_LINES: usize = 200_000;

#[derive(Debug, PartialEq)]
pub(super) enum Notice {
    Binary,
    TooLarge,
    Unchanged,
    Submodule,
}
impl Notice {
    pub(super) fn text(&self) -> &'static str {
        match self {
            Notice::Binary => "Binary file — not shown.",
            Notice::TooLarge => {
                "Diff too large to show (over 16 MiB, or changes over 200,000 lines apart)."
            }
            Notice::Unchanged => "No content changes.",
            Notice::Submodule => "Submodule change — not shown.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Same,
    Removed,
    Added,
    Modified,
}
#[derive(Debug, PartialEq)]
pub(super) struct Cell {
    pub(super) line: u32,
    /// Display text: lossy UTF-8, trailing `\r` stripped, tabs expanded.
    pub(super) text: String,
    /// The changed pieces, left to right, `Modified` rows only. In columns
    /// (chars), not bytes, so painting never counts a long line.
    pub(super) hot: Vec<Range<usize>>,
    /// Colour runs, left to right, also in columns. Empty until
    /// `syntax::colour` fills it, and for a language it does not know.
    pub(super) syntax: Vec<super::syntax::Run>,
    /// Char count (= columns) of `text`. Equal to `text.len()` iff ASCII.
    pub(super) chars: usize,
    pub(super) no_eol: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Side {
    Old,
    New,
}
#[derive(Debug, PartialEq)]
pub(super) struct Row {
    pub(super) kind: Kind,
    pub(super) old: Option<Cell>,
    pub(super) new: Option<Cell>,
}
#[cfg(test)]
impl Cell {
    /// The text under each mark.
    pub(super) fn marked(&self) -> Vec<String> {
        let cut = |r: &Range<usize>| self.text.chars().skip(r.start).take(r.len()).collect();
        self.hot.iter().map(cut).collect()
    }
}
impl Row {
    pub(super) fn cell(&self, side: Side) -> Option<&Cell> {
        match side {
            Side::Old => self.old.as_ref(),
            Side::New => self.new.as_ref(),
        }
    }
}
#[derive(Debug, PartialEq)]
pub(super) struct Block {
    pub(super) rows: Range<usize>,
    pub(super) kind: Kind,
    /// The block's own lines on each side, 0-based, filler rows not counted.
    /// Empty on the side a pure add or remove leaves alone.
    pub(super) old: Range<usize>,
    pub(super) new: Range<usize>,
}
impl Block {
    pub(super) fn span(&self, side: Side) -> &Range<usize> {
        match side {
            Side::Old => &self.old,
            Side::New => &self.new,
        }
    }
}
#[derive(Debug, Default, PartialEq)]
pub(super) struct Doc {
    pub(super) rows: Vec<Row>,
    pub(super) blocks: Vec<Block>,
    pub(super) max_cols: usize,
    pub(super) max_line: u32,
    pub(super) old_lines: usize,
    pub(super) new_lines: usize,
}
impl Doc {
    pub(super) fn lines(&self, side: Side) -> usize {
        match side {
            Side::Old => self.old_lines,
            Side::New => self.new_lines,
        }
    }
    /// The line position on `side` that is level with aligned row position
    /// `at`. Outside blocks a side moves one line per row; inside one its
    /// span is spread over the block's rows, so the shorter side moves slower
    /// and a side with no lines in the block stands still.
    pub(super) fn dense(&self, side: Side, at: f64) -> f64 {
        let at = at.clamp(0.0, self.rows.len() as f64);
        let row = at as usize;
        let k = self.blocks.partition_point(|b| b.rows.end <= row);
        let Some(b) = self.blocks.get(k) else {
            let (rows, lines) = self
                .blocks
                .last()
                .map_or((0, 0), |b| (b.rows.end, b.span(side).end));
            return lines as f64 + (at - rows as f64);
        };
        let span = b.span(side);
        if row < b.rows.start {
            return span.start as f64 - (b.rows.start as f64 - at);
        }
        span.start as f64 + (at - b.rows.start as f64) * span.len() as f64 / b.rows.len() as f64
    }
    /// The aligned row that holds line `line` (0-based) of `side`.
    pub(super) fn row_of(&self, side: Side, line: usize) -> usize {
        let k = self.blocks.partition_point(|b| b.span(side).end <= line);
        match self.blocks.get(k) {
            Some(b) if line >= b.span(side).start => b.rows.start + (line - b.span(side).start),
            Some(b) => b.rows.start - (b.span(side).start - line),
            None => self
                .blocks
                .last()
                .map_or(line, |b| b.rows.end + (line - b.span(side).end)),
        }
    }
}
#[derive(Debug, PartialEq)]
pub(super) enum Diff {
    Doc(Doc),
    Notice(Notice),
}

const MALFORMED: &str = "Git returned a malformed diff";

pub(super) fn parse(bytes: &[u8]) -> Result<Diff, String> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut lines = bytes.split(|b| *b == b'\n');
    let mut header = None;
    for line in lines.by_ref() {
        if line.starts_with(b"@@") {
            header = Some(parse_header(line)?);
            break;
        }
        if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
            return Ok(Diff::Notice(Notice::Binary));
        }
        let gitlink = (line.starts_with(b"index ") && line.ends_with(b" 160000"))
            || line.ends_with(b"file mode 160000");
        if gitlink {
            return Ok(Diff::Notice(Notice::Submodule));
        }
    }
    let Some((old_start, old_count, new_start, new_count)) = header else {
        return Ok(Diff::Notice(Notice::Unchanged));
    };
    if old_start > 1 || new_start > 1 {
        return Ok(Diff::Notice(Notice::TooLarge));
    }
    let mut b = Builder::default();
    for line in lines {
        match line.first() {
            Some(b' ') => b.context(&line[1..]),
            None => b.context(b""),
            Some(b'-') => b.removed(&line[1..]),
            Some(b'+') => b.added(&line[1..]),
            Some(b'\\') => b.no_eol(),
            Some(b'@') => return Ok(Diff::Notice(Notice::TooLarge)),
            _ => return Err(MALFORMED.into()),
        }
    }
    b.flush();
    if b.old_no != old_count || b.new_no != new_count {
        return Ok(Diff::Notice(Notice::TooLarge));
    }
    b.doc.max_line = b.old_no.max(b.new_no);
    b.doc.old_lines = b.old_no as usize;
    b.doc.new_lines = b.new_no as usize;
    Ok(Diff::Doc(b.doc))
}

/// `@@ -a[,b] +c[,d] @@[ context]` → (a, b, c, d); a missing count means 1.
fn parse_header(line: &[u8]) -> Result<(u32, u32, u32, u32), String> {
    let text = String::from_utf8_lossy(line);
    let mut parts = text.split(' ');
    let (Some("@@"), Some(old), Some(new), Some("@@")) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(MALFORMED.into());
    };
    let range = |s: &str, sign: char| -> Option<(u32, u32)> {
        let s = s.strip_prefix(sign)?;
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let ((a, b), (c, d)) = range(old, '-').zip(range(new, '+')).ok_or(MALFORMED)?;
    Ok((a, b, c, d))
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Last {
    #[default]
    None,
    Context,
    Removed,
    Added,
}
#[derive(Default)]
struct Builder {
    doc: Doc,
    /// Lines consumed so far on each side = the last line number used.
    old_no: u32,
    new_no: u32,
    removed: Vec<Cell>,
    added: Vec<Cell>,
    last: Last,
}
impl Builder {
    fn cell(&mut self, line: u32, raw: &[u8]) -> Cell {
        let (text, cols) = display(raw);
        self.doc.max_cols = self.doc.max_cols.max(cols);
        Cell {
            line,
            text,
            hot: Vec::new(),
            syntax: Vec::new(),
            chars: cols,
            no_eol: false,
        }
    }
    fn context(&mut self, raw: &[u8]) {
        self.flush();
        self.old_no = self.old_no.saturating_add(1);
        self.new_no = self.new_no.saturating_add(1);
        let old = self.cell(self.old_no, raw);
        let new = self.cell(self.new_no, raw);
        self.doc.rows.push(Row {
            kind: Kind::Same,
            old: Some(old),
            new: Some(new),
        });
        self.last = Last::Context;
    }
    fn removed(&mut self, raw: &[u8]) {
        // A '-' after '+' lines starts a new block.
        if !self.added.is_empty() {
            self.flush();
        }
        self.old_no = self.old_no.saturating_add(1);
        let cell = self.cell(self.old_no, raw);
        self.removed.push(cell);
        self.last = Last::Removed;
    }
    fn added(&mut self, raw: &[u8]) {
        self.new_no = self.new_no.saturating_add(1);
        let cell = self.cell(self.new_no, raw);
        self.added.push(cell);
        self.last = Last::Added;
    }
    fn no_eol(&mut self) {
        match self.last {
            Last::Removed => self.removed.last_mut().map(|c| c.no_eol = true),
            Last::Added => self.added.last_mut().map(|c| c.no_eol = true),
            Last::Context => self.doc.rows.last_mut().map(|r| {
                for c in [&mut r.old, &mut r.new].into_iter().flatten() {
                    c.no_eol = true;
                }
            }),
            Last::None => None,
        };
    }
    /// Turn the pending run of removed and added lines into one block: one
    /// kind for every row in it, so it reads as "this changed" at a glance.
    /// `align` only decides which two lines the changed pieces are marked
    /// between; a line with no match gets the band and no marks.
    fn flush(&mut self) {
        if self.removed.is_empty() && self.added.is_empty() {
            return;
        }
        let mut removed = std::mem::take(&mut self.removed);
        let mut added = std::mem::take(&mut self.added);
        for (i, j) in align(&removed, &added) {
            mark(&mut removed[i], &mut added[j]);
        }
        let kind = match (removed.is_empty(), added.is_empty()) {
            (false, false) => Kind::Modified,
            (false, true) => Kind::Removed,
            _ => Kind::Added,
        };
        // Line numbers start at 1 (parse rejects any other hunk), so the
        // lines consumed so far are also the 0-based end of each span.
        let (old_end, new_end) = (self.old_no as usize, self.new_no as usize);
        let old_span = old_end.saturating_sub(removed.len())..old_end;
        let new_span = new_end.saturating_sub(added.len())..new_end;
        let start = self.doc.rows.len();
        let n = removed.len().max(added.len());
        let (mut old, mut new) = (removed.into_iter(), added.into_iter());
        for _ in 0..n {
            self.doc.rows.push(Row {
                kind,
                old: old.next(),
                new: new.next(),
            });
        }
        self.doc.blocks.push(Block {
            rows: start..self.doc.rows.len(),
            kind,
            old: old_span,
            new: new_span,
        });
    }
}

/// Two lines pair when at least this alike (0 = nothing shared, 1 = equal).
const ALIKE: f32 = 0.5;
/// Past these a run is paired first-to-first instead: the table below is
/// old × new lines, and every entry reads both lines.
const ALIGN_MAX_PAIRS: usize = 10_000;
const ALIGN_MAX_BYTES: usize = 256 * 1024;

/// A line as `alike` compares it: indentation dropped, plus its words hashed
/// and sorted so two lines' shared words are one merge.
struct Key<'a> {
    text: &'a str,
    words: Vec<u64>,
}
impl<'a> Key<'a> {
    fn new(cell: &'a Cell) -> Self {
        use std::hash::{Hash, Hasher};
        let text = cell.text.trim();
        let mut words: Vec<u64> = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                w.hash(&mut h);
                h.finish()
            })
            .collect();
        words.sort_unstable();
        Key { text, words }
    }
}

/// How alike two lines are: the better of "same start and end" (one edit in
/// the middle) and "same words" (several small edits).
fn alike(a: &Key, b: &Key) -> f32 {
    if a.text == b.text {
        return 1.0;
    }
    let (x, y) = (a.text.as_bytes(), b.text.as_bytes());
    let prefix = x.iter().zip(y).take_while(|(p, q)| p == q).count();
    let suffix = x[prefix..]
        .iter()
        .rev()
        .zip(y[prefix..].iter().rev())
        .take_while(|(p, q)| p == q)
        .count();
    let edges = (prefix + suffix) as f32 / x.len().max(y.len()) as f32;
    let (mut i, mut j, mut shared) = (0, 0, 0);
    while i < a.words.len() && j < b.words.len() {
        match a.words[i].cmp(&b.words[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => (i, j, shared) = (i + 1, j + 1, shared + 1),
        }
    }
    let total = a.words.len() + b.words.len();
    let words = if total == 0 {
        0.0
    } else {
        2.0 * shared as f32 / total as f32
    };
    edges.max(words)
}

/// Which removed line pairs with which added line: index pairs, both rising.
/// Picks the in-order matching with the most total likeness, so a line finds
/// its own edited copy even when lines were inserted or dropped around it.
fn align(old: &[Cell], new: &[Cell]) -> Vec<(usize, usize)> {
    let (n, m) = (old.len(), new.len());
    if n == 0 || m == 0 {
        return Vec::new();
    }
    let old_keys: Vec<Key> = old.iter().map(Key::new).collect();
    let new_keys: Vec<Key> = new.iter().map(Key::new).collect();
    let bytes: usize = old.iter().chain(new).map(|c| c.text.len()).sum();
    if n * m > ALIGN_MAX_PAIRS || bytes > ALIGN_MAX_BYTES {
        return (0..n.min(m))
            .filter(|&k| alike(&old_keys[k], &new_keys[k]) >= ALIKE)
            .map(|k| (k, k))
            .collect();
    }
    // score[i][j]: likeness of old i and new j, 0 when they may not pair.
    // best[i][j]: most total likeness pairing the first i old and j new lines.
    let w = m + 1;
    let mut score = vec![0.0f32; n * m];
    let mut best = vec![0.0f32; (n + 1) * w];
    for i in 0..n {
        for j in 0..m {
            let s = alike(&old_keys[i], &new_keys[j]);
            let s = if s >= ALIKE { s } else { 0.0 };
            score[i * m + j] = s;
            let skip = best[i * w + j + 1].max(best[(i + 1) * w + j]);
            let pair = if s > 0.0 { best[i * w + j] + s } else { 0.0 };
            best[(i + 1) * w + j + 1] = skip.max(pair);
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        let s = score[(i - 1) * m + j - 1];
        if s > 0.0 && best[i * w + j] == best[(i - 1) * w + j - 1] + s {
            pairs.push((i - 1, j - 1));
            (i, j) = (i - 1, j - 1);
        } else if best[i * w + j] == best[(i - 1) * w + j] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    pairs.reverse();
    pairs
}

/// Lossy-decode, strip one trailing `\r`, expand tabs to 4-column stops.
/// Returns the text and its width in columns (chars).
fn display(raw: &[u8]) -> (String, usize) {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let mut col = 0;
    for c in text.chars() {
        if c == '\t' {
            let n = 4 - col % 4;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    (out, col)
}

/// Past either, a pair gets `trim`'s single mark instead. The byte cap keeps
/// a minified line from being split into pieces at all; the cell cap bounds
/// the table in `mark`, which is old × new pieces of the differing middle.
const MARK_MAX_BYTES: usize = 4096;
const MARK_MAX_CELLS: usize = 4096;
/// Two marks this few columns apart, with no unchanged word between them,
/// are drawn as one: `a.b` -> `c.d` is one change to the eye, not two.
const MARK_JOIN_COLS: usize = 3;

/// One unit of the word diff: a word (letters, digits, `_`) or one other
/// char. Whitespace is no piece, so a change in spacing alone marks nothing.
struct Piece<'a> {
    text: &'a str,
    cols: Range<usize>,
    word: bool,
}

fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut out: Vec<Piece> = Vec::new();
    // (byte, col) where the word being read began.
    let mut open: Option<(usize, usize)> = None;
    let mut col = 0;
    for (byte, ch) in text.char_indices() {
        let in_word = ch.is_alphanumeric() || ch == '_';
        if in_word {
            open.get_or_insert((byte, col));
        } else if let Some((b, c)) = open.take() {
            out.push(Piece {
                text: &text[b..byte],
                cols: c..col,
                word: true,
            });
        }
        if !in_word && !ch.is_whitespace() {
            out.push(Piece {
                text: &text[byte..byte + ch.len_utf8()],
                cols: col..col + 1,
                word: false,
            });
        }
        col += 1;
    }
    if let Some((b, c)) = open {
        out.push(Piece {
            text: &text[b..],
            cols: c..col,
            word: true,
        });
    }
    out
}

/// Mark each changed piece of a paired line: the pieces of one side that are
/// not in the longest run of pieces both sides share, in order.
fn mark(old: &mut Cell, new: &mut Cell) {
    if old.text.len().max(new.text.len()) > MARK_MAX_BYTES {
        return trim(old, new);
    }
    let (a, b) = (pieces(&old.text), pieces(&new.text));
    // Shared ends cost one pass; only the middle between them is tabled.
    let same = |(x, y): &(&Piece, &Piece)| x.text == y.text;
    let prefix = a.iter().zip(&b).take_while(same).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(same)
        .count();
    let (a, b) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let (n, m) = (a.len(), b.len());
    if n * m > MARK_MAX_CELLS {
        return trim(old, new);
    }
    // shared[i][j]: most pieces a[i..] and b[j..] have in common, in order.
    let w = m + 1;
    let mut shared = vec![0u16; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            shared[i * w + j] = if a[i].text == b[j].text {
                shared[(i + 1) * w + j + 1] + 1
            } else {
                shared[(i + 1) * w + j].max(shared[i * w + j + 1])
            };
        }
    }
    let (mut kept_a, mut kept_b) = (vec![false; n], vec![false; m]);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i].text == b[j].text {
            (kept_a[i], kept_b[j]) = (true, true);
            (i, j) = (i + 1, j + 1);
        } else if shared[(i + 1) * w + j] >= shared[i * w + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    let (old_hot, new_hot) = (marks(a, &kept_a), marks(b, &kept_b));
    old.hot = old_hot;
    new.hot = new_hot;
}

/// The column ranges of the pieces not `kept`, near neighbours joined.
fn marks(pieces: &[Piece], kept: &[bool]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    // No unchanged word since the last mark.
    let mut joinable = true;
    for (p, &kept) in pieces.iter().zip(kept) {
        if kept {
            joinable &= !p.word;
            continue;
        }
        match out.last_mut() {
            Some(last) if joinable && p.cols.start - last.end <= MARK_JOIN_COLS => {
                last.end = p.cols.end
            }
            _ => out.push(p.cols.clone()),
        }
        joinable = true;
    }
    out
}

/// The fallback for a pair too long for `mark`: one mark over everything
/// between the two lines' common start and end. An empty middle marks nothing.
fn trim(old: &mut Cell, new: &mut Cell) {
    let (a, b) = (old.text.as_str(), new.text.as_str());
    let same = |(x, y): &(char, char)| x == y;
    let prefix = a.chars().zip(b.chars()).take_while(same).count();
    let suffix = a
        .chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(same)
        .count()
        .min(old.chars.min(new.chars) - prefix);
    for cell in [old, new] {
        let end = cell.chars - suffix;
        cell.hot.clear();
        if prefix < end {
            cell.hot.push(prefix..end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(bytes: &str) -> Doc {
        match parse(bytes.as_bytes()).unwrap() {
            Diff::Doc(d) => d,
            other => panic!("{other:?}"),
        }
    }
    fn kinds(d: &Doc) -> Vec<Kind> {
        d.rows.iter().map(|r| r.kind).collect()
    }
    const HEAD: &str = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n";

    #[test]
    fn pairs_removed_runs_with_following_added_runs_and_pads() {
        use Kind::*;
        let d = doc(&format!(
            "{HEAD}@@ -1,6 +1,9 @@\n a\n-b\n-c\n-d\n+B\n+C\n+D\n+E\n+F\n+G\n e\n f\n"
        ));
        // 3 removed then 6 added: 6 rows, every one Modified like its block.
        assert_eq!(
            kinds(&d),
            [
                Same, Modified, Modified, Modified, Modified, Modified, Modified, Same, Same
            ]
        );
        assert_eq!(
            d.blocks,
            [Block {
                rows: 1..7,
                kind: Modified,
                old: 1..4,
                new: 1..7,
            }]
        );
        assert_eq!((d.old_lines, d.new_lines), (6, 9));
        assert!(d.rows[4].old.is_none());
        assert_eq!(d.rows[4].new.as_ref().unwrap().line, 5);
        assert_eq!(d.rows[7].old.as_ref().unwrap().line, 5);
        assert_eq!(d.rows[7].new.as_ref().unwrap().line, 8);
        assert_eq!(d.max_line, 9);

        let d = doc(&format!("{HEAD}@@ -1,4 +1,2 @@\n-a\n-b\n-c\n+A\n x\n"));
        assert_eq!(kinds(&d), [Modified, Modified, Modified, Same]);
        assert!(d.rows[1].new.is_none());
    }

    #[test]
    fn lone_runs_and_adjacent_blocks_are_separate_blocks() {
        use Kind::*;
        let d = doc(&format!(
            "{HEAD}@@ -1,4 +1,4 @@\n+new\n a\n-gone\n b\n-x\n+y\n"
        ));
        assert_eq!(kinds(&d), [Added, Same, Removed, Same, Modified]);
        assert_eq!(
            d.blocks,
            [
                Block {
                    rows: 0..1,
                    kind: Added,
                    old: 0..0,
                    new: 0..1,
                },
                Block {
                    rows: 2..3,
                    kind: Removed,
                    old: 1..2,
                    new: 2..2,
                },
                Block {
                    rows: 4..5,
                    kind: Modified,
                    old: 3..4,
                    new: 3..4,
                },
            ]
        );
    }

    fn hot(c: &Option<Cell>) -> Vec<String> {
        c.as_ref().unwrap().marked()
    }

    #[test]
    fn a_changed_middle_is_marked_against_the_edited_copy_not_the_neighbour() {
        use Kind::*;
        // One removed line, three added: the first two added are new comments.
        let d = doc(&format!(
            "{HEAD}@@ -1,3 +1,5 @@\n keep\n-fn old_num(&self) -> f32 {{\n+// Both number columns flank the gutter\n+// numbers straight into the ribbon\n+fn old_text(&self) -> f32 {{\n end\n"
        ));
        // Still one block, one kind: the match only moves the marks.
        assert_eq!(kinds(&d), [Same, Modified, Modified, Modified, Same]);
        assert_eq!(
            d.blocks,
            [Block {
                rows: 1..4,
                kind: Modified,
                old: 1..2,
                new: 1..4,
            }]
        );
        assert_eq!(hot(&d.rows[1].old), ["old_num"]);
        assert!(hot(&d.rows[1].new).is_empty());
        assert!(hot(&d.rows[2].new).is_empty());
        assert_eq!(hot(&d.rows[3].new), ["old_text"]);

        // A line inserted in the middle does not shift the matches after it.
        let d = doc(&format!(
            "{HEAD}@@ -1,3 +1,4 @@\n-alpha(1);\n-beta(2);\n-gamma(3);\n+alpha(10);\n+something else entirely\n+beta(20);\n+gamma(30);\n"
        ));
        assert_eq!(d.blocks.len(), 1);
        assert!(hot(&d.rows[1].new).is_empty());
        assert_eq!(hot(&d.rows[2].new), ["20"]);
        assert_eq!(hot(&d.rows[3].new), ["30"]);

        // Unrelated lines share a row but claim no marks.
        let d = doc(&format!("{HEAD}@@ -1 +1 @@\n-apple\n+zebra\n"));
        assert_eq!(kinds(&d), [Modified]);
        assert!(hot(&d.rows[0].old).is_empty() && hot(&d.rows[0].new).is_empty());
    }

    #[test]
    fn a_run_too_large_to_align_pairs_first_to_first() {
        let mut s = format!("{HEAD}@@ -1,101 +1,101 @@\n");
        for i in 0..101 {
            s += &format!("-item {i} was here\n");
        }
        for i in 0..101 {
            s += &format!("+item {i} is here\n");
        }
        let d = doc(&s);
        assert_eq!(d.blocks.len(), 1);
        assert_eq!(d.blocks[0].rows, 0..101);
        assert!(d.rows.iter().all(|r| r.kind == Kind::Modified));
        assert_eq!(hot(&d.rows[7].old), ["was"]);
    }

    #[test]
    fn dense_position_slows_the_shorter_side_and_stops_the_absent_one() {
        use Side::*;
        // Rows: a | 3 removed beside 6 added | e | f.
        let d = doc(&format!(
            "{HEAD}@@ -1,6 +1,9 @@\n a\n-b\n-c\n-d\n+B\n+C\n+D\n+E\n+F\n+G\n e\n f\n"
        ));
        assert_eq!(d.dense(Old, 0.5), 0.5);
        assert_eq!(d.dense(Old, 1.0), 1.0);
        assert_eq!(d.dense(Old, 4.0), 2.5); // half-way through the block
        assert_eq!(d.dense(New, 4.0), 4.0);
        assert_eq!(d.dense(Old, 7.0), 4.0);
        assert_eq!(d.dense(Old, 8.0), 5.0);
        assert_eq!(d.dense(Old, 9.0), 6.0);
        assert_eq!(d.dense(New, 99.0), 9.0);
        // Rows: +new | a | -gone | b | -x +y.
        let d = doc(&format!(
            "{HEAD}@@ -1,4 +1,4 @@\n+new\n a\n-gone\n b\n-x\n+y\n"
        ));
        assert_eq!(d.dense(Old, 0.5), 0.0);
        assert_eq!(d.dense(Old, 1.0), 0.0);
        assert_eq!(d.dense(Old, 2.0), 1.0);
        assert_eq!(d.dense(New, 2.5), 2.0);
        assert_eq!(d.dense(New, 3.0), 2.0);
        assert_eq!(d.dense(New, 4.0), 3.0);
        assert_eq!(Doc::default().dense(Old, 3.0), 0.0);
    }

    #[test]
    fn every_line_maps_back_to_its_row_and_dense_never_runs_backwards() {
        for body in [
            "@@ -1,6 +1,9 @@\n a\n-b\n-c\n-d\n+B\n+C\n+D\n+E\n+F\n+G\n e\n f\n",
            "@@ -1,4 +1,4 @@\n+new\n a\n-gone\n b\n-x\n+y\n",
            "@@ -1,4 +1,2 @@\n-a\n-b\n-c\n+A\n x\n",
            "@@ -1,3 +1,3 @@\n a\n b\n c\n",
            "@@ -0,0 +1,2 @@\n+one\n+two\n",
            "@@ -1,2 +0,0 @@\n-one\n-two\n",
        ] {
            let d = doc(&format!("{HEAD}{body}"));
            for side in [Side::Old, Side::New] {
                let mut seen = 0;
                for (i, row) in d.rows.iter().enumerate() {
                    if let Some(cell) = row.cell(side) {
                        assert_eq!(d.row_of(side, cell.line as usize - 1), i, "{body}");
                        seen += 1;
                    }
                }
                assert_eq!(seen, d.lines(side), "{body}");
                let mut last = 0.0;
                for step in 0..=d.rows.len() * 4 {
                    let at = d.dense(side, step as f64 / 4.0);
                    assert!(at >= last, "{body} {side:?} {step}");
                    last = at;
                }
                assert_eq!(last, d.lines(side) as f64, "{body}");
            }
        }
    }

    #[test]
    fn strict_single_hunk_rejects_partial_or_corrupt_output() {
        // Shape of git 2.39's -U<INT_MAX> overflow: repeated hunks from line 1.
        let twice = format!("{HEAD}@@ -1,1 +1,1 @@\n-a\n+b\n@@ -1,1 +1,2 @@\n-a\n+b\n+c\n");
        assert_eq!(
            parse(twice.as_bytes()).unwrap(),
            Diff::Notice(Notice::TooLarge)
        );
        let short = format!("{HEAD}@@ -1,3 +1,3 @@\n a\n");
        assert_eq!(
            parse(short.as_bytes()).unwrap(),
            Diff::Notice(Notice::TooLarge)
        );
        let late = format!("{HEAD}@@ -40,2 +40,2 @@\n-a\n+b\n c\n");
        assert_eq!(
            parse(late.as_bytes()).unwrap(),
            Diff::Notice(Notice::TooLarge)
        );
        assert!(parse(format!("{HEAD}@@ nonsense @@\n").as_bytes()).is_err());
        assert!(parse(format!("{HEAD}@@ -1 +1 @@\n?what\n").as_bytes()).is_err());
    }

    #[test]
    fn notices_for_binary_submodule_and_no_content_change() {
        let bin = "diff --git a/i.png b/i.png\nindex 1..2 100644\nBinary files a/i.png and b/i.png differ\n";
        assert_eq!(parse(bin.as_bytes()).unwrap(), Diff::Notice(Notice::Binary));
        let sub = "diff --git a/s b/s\nindex 1111111..2222222 160000\n--- a/s\n+++ b/s\n@@ -1 +1 @@\n-Subproject commit 1111111\n+Subproject commit 2222222\n";
        assert_eq!(
            parse(sub.as_bytes()).unwrap(),
            Diff::Notice(Notice::Submodule)
        );
        let new_sub = "diff --git a/s b/s\nnew file mode 160000\nindex 0000000..2222222\n--- /dev/null\n+++ b/s\n@@ -0,0 +1 @@\n+Subproject commit 2222222\n";
        assert_eq!(
            parse(new_sub.as_bytes()).unwrap(),
            Diff::Notice(Notice::Submodule)
        );
        let empty_add = "diff --git a/e b/e\nnew file mode 100644\nindex 0000000..e69de29\n";
        assert_eq!(
            parse(empty_add.as_bytes()).unwrap(),
            Diff::Notice(Notice::Unchanged)
        );
        assert_eq!(parse(b"").unwrap(), Diff::Notice(Notice::Unchanged));
    }

    #[test]
    fn added_and_deleted_files_start_at_zero() {
        use Kind::*;
        let d = doc(
            "diff --git a/n b/n\nnew file mode 100644\n--- /dev/null\n+++ b/n\n@@ -0,0 +1,2 @@\n+one\n+two\n",
        );
        assert_eq!(kinds(&d), [Added, Added]);
        assert_eq!(d.rows[1].new.as_ref().unwrap().line, 2);
        let d = doc(
            "diff --git a/n b/n\ndeleted file mode 100644\n--- a/n\n+++ /dev/null\n@@ -1 +0,0 @@\n-one\n",
        );
        assert_eq!(kinds(&d), [Removed]);
    }

    #[test]
    fn no_newline_marker_and_crlf() {
        use Kind::*;
        // Only the final newline changed: a Modified row with nothing hot.
        let d = doc(&format!(
            "{HEAD}@@ -1,2 +1,2 @@\n a\n-end\n\\ No newline at end of file\n+end\n"
        ));
        assert_eq!(kinds(&d), [Same, Modified]);
        let row = &d.rows[1];
        assert!(row.old.as_ref().unwrap().no_eol);
        assert!(!row.new.as_ref().unwrap().no_eol);
        assert!(row.old.as_ref().unwrap().hot.is_empty());
        assert!(row.new.as_ref().unwrap().hot.is_empty());
        // CRLF is displayed as LF; a pure line-ending change still shows as Modified.
        let d = doc(&format!("{HEAD}@@ -1 +1 @@\n-same\r\n+same\n"));
        assert_eq!(kinds(&d), [Modified]);
        assert_eq!(d.rows[0].old.as_ref().unwrap().text, "same");
        // An empty context line (diff.suppressBlankEmpty) is still a context line.
        let d = doc(&format!("{HEAD}@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n"));
        assert_eq!(kinds(&d), [Same, Same, Modified]);
    }

    #[test]
    fn tabs_expand_to_four_column_stops() {
        let d = doc(&format!("{HEAD}@@ -1 +1 @@\n-a\tb\n+\tab\tc\n"));
        assert_eq!(d.rows[0].old.as_ref().unwrap().text, "a   b");
        assert_eq!(d.rows[0].new.as_ref().unwrap().text, "    ab  c");
        assert_eq!(d.max_cols, 9);
    }

    #[test]
    fn each_edited_piece_gets_its_own_mark() {
        let pair = |old: &str, new: &str| {
            let d = doc(&format!("{HEAD}@@ -1 +1 @@\n-{old}\n+{new}\n"));
            assert_eq!(kinds(&d), [Kind::Modified]);
            (hot(&d.rows[0].old), hot(&d.rows[0].new))
        };
        // Two small edits far apart are two marks; the respaced `=` is none.
        assert_eq!(
            pair(
                "let total = count_items(list, 10);",
                "let sum   = count_items(rows, 10);"
            ),
            (
                vec!["total".to_string(), "list".into()],
                vec!["sum".to_string(), "rows".into()]
            )
        );
        // A name is one piece: the whole of it is marked, not its changed tail.
        assert_eq!(
            pair("count_items(a)", "count_rows(a)"),
            (vec!["count_items".to_string()], vec!["count_rows".into()])
        );
        // Spacing alone marks nothing.
        assert_eq!(pair("a  =  b;", "a = b;"), (vec![], vec![]));
        // An insertion marks only the side that has it.
        assert_eq!(pair("f(a)", "f(a, b)"), (vec![], vec![", b".to_string()]));
        // Marks a few columns apart with no word between them are one mark...
        assert_eq!(
            pair("x = a.b + 1", "x = c.d + 1"),
            (vec!["a.b".to_string()], vec!["c.d".into()])
        );
        // ...but an unchanged word between them, however short, keeps them two.
        assert_eq!(
            pair("x = a b c + 1", "x = d b e + 1"),
            (
                vec!["a".to_string(), "c".into()],
                vec!["d".to_string(), "e".into()]
            )
        );
    }

    #[test]
    fn marks_are_columns_not_bytes() {
        let d = doc(&format!(
            "{HEAD}@@ -1 +1 @@\n-let café = wide(1);\n+let caféé = wide(12);\n"
        ));
        let (old, new) = (
            d.rows[0].old.as_ref().unwrap(),
            d.rows[0].new.as_ref().unwrap(),
        );
        assert_eq!(old.marked(), ["café", "1"]);
        assert_eq!(new.marked(), ["caféé", "12"]);
        // "let " is 4 columns; "é" is two bytes and one column.
        assert_eq!(old.hot, [4..8, 16..17]);
        assert_eq!(new.hot, [4..9, 17..19]);
        for c in [old, new] {
            assert_eq!(c.chars, c.text.chars().count());
        }
    }

    #[test]
    fn a_pair_too_long_to_split_gets_one_mark() {
        let line = |a: &str, b: &str| format!("{a} {} {b}", "pad ".repeat(MARK_MAX_BYTES / 4));
        let d = doc(&format!(
            "{HEAD}@@ -1 +1 @@\n-{}\n+{}\n",
            line("one", "two"),
            line("uno", "dos")
        ));
        let old = d.rows[0].old.as_ref().unwrap();
        // One mark from the first differing column to the last.
        assert_eq!(old.hot, [0..old.chars]);
        assert_eq!(d.rows[0].new.as_ref().unwrap().hot.len(), 1);

        // Short enough to split, but every piece differs: too big a table.
        let words = |tag: &str| {
            (0..80)
                .map(|i| format!("{tag}{i}{tag}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut build = Builder::default();
        let mut a = build.cell(1, words("a").as_bytes());
        let mut b = build.cell(1, words("b").as_bytes());
        mark(&mut a, &mut b);
        assert_eq!((a.hot, b.hot), (vec![0..a.chars], vec![0..b.chars]));
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        // Deterministic sweep over diff-shaped garbage: headers, markers,
        // CR, tabs, a multibyte char, and invalid UTF-8.
        let alphabet: &[&[u8]] = &[
            b"@@ -1,2 +1,3 @@\n",
            b"@@ -0,0 +1 @@\n",
            b"\n",
            b" ",
            b"-",
            b"+",
            b"\\ No newline at end of file\n",
            b"\r",
            b"\t",
            "é".as_bytes(),
            b"\xff\xfe",
            b"a",
            b"Binary files ",
            b"index 1..2 160000\n",
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..5000 {
            let mut input = Vec::new();
            for _ in 0..(seed % 24) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                input.extend_from_slice(alphabet[(seed % alphabet.len() as u64) as usize]);
            }
            let _ = parse(&input);
            // Every prefix too, so truncation at any byte is covered.
            for cut in 0..input.len() {
                let _ = parse(&input[..cut]);
            }
        }
    }
}
