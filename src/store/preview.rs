//! Readable transcript preview rendering (markdown -> styled `Text`).
//!
//! Renders a human-readable transcript from a `Session` file into a
//! `ratatui::text::Text<'static>` for the preview pane. The transcript STRUCTURE
//! is styled by this module — the `you` / `claude` turn separators, the
//! `# summary` head, and the `[tool_use: NAME]` / `[tool_result]` / `[thinking]`
//! markers — while each message BODY is passed through a small, self-contained
//! markdown pass ([`markdown_body_lines`]) that styles headers, bold/italic,
//! inline code, fenced code blocks, blockquotes, ordered/unordered lists, and
//! GFM pipe tables.
//!
//! The `claude` separator also carries the BOUND agent handle in effect at that
//! turn (`● claude · @lead · Opus 5.5 · xhigh · 12:55`), read from two record types:
//! `agent-setting` (the interactive bind — a clean handle, authoritative) and
//! `agent-name` (the background job's name, a fallback trusted only when it names a
//! KNOWN defined agent, since that field also carries free-form job titles).
//! Attribution is POSITIONAL — the agent is threaded as streaming state (exactly
//! like the per-message day rollover), so a turn shows the agent set *before* it,
//! and a late record never retroactively labels earlier turns.
//!
//! It carries the ANSWERING MODEL the same way, and positional for the same reason
//! — but with no threading at all, because `message.model` sits on the very record
//! being rendered ([`record_model`]). A session that switches model mid-file
//! therefore labels each turn with its own, which real sessions do. `<synthetic>`,
//! the pseudo-model Claude Code stamps on records it injects itself, is suppressed
//! by [`model_label`], as is the total absence of a model (the common case).
//!
//! The EFFORT level the turn ran at follows the model, positional for the same
//! reason: [`record_effort`] reads it from the rendered record's own top-level
//! `perTurnEffort`, then `effort`, and it shows as the bare level (`xhigh`, never
//! `xhigh effort`). A pseudo-model record shows none, since no model ran that turn.
//!
//! A `type:"user"` record that another SESSION sent — a subagent's hand-back, or
//! a forked sibling's note — is neither of those turns, and renders as its own
//! one-line node instead (`◆ message from @a03505fe4b1c2d3e0 · 14:15`). Whether a
//! record is one is decided STRUCTURALLY, from its record-level `origin` object,
//! and NEVER by parsing the `<agent-message …>` text frame its body carries — that
//! frame appears verbatim in quoted prose and tool payloads, so a text-level match
//! would collapse legitimate content. See [`label::peer_origin`].
//!
//! A `type:"user"` record Claude Code INJECTED — a skill or command body, a
//! caveat, anything it marks `isMeta` that is not a peer message
//! ([`label::is_injected`]) — is not the user's turn either, and renders as a
//! one-line node of its own (`◇ added by claude code · 08:05`), folded the same
//! way and keyed by its record `uuid`. It is tried AFTER the peer gate, because
//! every hand-back also carries `isMeta`. See [`injected_node_lines`].
//!
//! An assistant `tool_use` block that LAUNCHED a subagent renders as a one-line
//! DELEGATION line in place of its `[tool_use: …]` marker
//! (`◆ delegated to @parser-auditor · Audit the parser · (click to view)`). A
//! launch is one when its `id` joins a subagent meta file in the session's own
//! `subagents/` dir ([`subagents::index_for`], built once per render): by the id
//! alone, NEVER the tool name, since `Agent` and `Task` both launch, and a miss
//! keeps the plain marker. It is NOT a fold node and opens nothing in place: its
//! click target is a [`SubagentRegion`] naming the subagent, and the app answers
//! a click on it by switching the whole pane to that subagent's transcript
//! ([`render_subagent`]). The meta's description is drawn verbatim as plain text,
//! never through the markdown pass. See [`delegation_node_lines`].
//!
//! [`render_subagent`] draws a subagent's OWN transcript through the same record
//! loop as the session's ([`render_stream`]) in [`RenderMode::Subagent`]: its
//! prompt reads `▶ prompt`, never `▶ you`, and it yields no restorable model. A
//! launch inside it is a delegation line of its own, joined against the same
//! session's index, so a click on it switches to that nested subagent. The same
//! pass judges whether the subagent's run ENDED
//! ([`RenderedPreview::run_ended`]), by the subagent record's own fold.
//!
//! An OPEN node of either fold kind draws its body DIM ([`FOLD_NODE_MODIFIER`]),
//! so text nobody in this session typed recedes from — and reads as set apart
//! from — the session's own `▶ you` / `● claude` turns. The node's header — its
//! title — is NOT dimmed: it keeps its full-intensity Magenta, open or collapsed.
//!
//! Ahead of the markdown pass, each message BODY runs through an allowlist-driven
//! control-wrapper collapse (`store::command::collapse_control_wrappers`, the
//! parse shared with the content index and the label). Claude Code injects a
//! fixed set of PAIRED pseudo-tags (`<command-name>`, `<system-reminder>`,
//! `<local-command-stdout>`, `<local-command-caveat>`, `<task-notification>`,
//! `<persisted-output>`, …) that
//! are noise in a transcript; only those KNOWN wrappers collapse to a single dim
//! marker (a slash-command turn renders as `▷ /name args`). Every other angle-
//! bracket token — open-only placeholders like `<session-id>`, generics like
//! `<String>`, and comparisons like `x < y > z` — is left byte-for-byte literal,
//! and a known opener with no close FAILS SOFT to literal text.
//!
//! All markdown rendering is deliberately isolated here (no external markdown
//! crate) so the color scheme stays RESTRAINED and dark-terminal-safe: it prefers
//! ratatui `Modifier`s (BOLD / ITALIC / DIM / UNDERLINED) plus a small palette of
//! NAMED ANSI colors, which adapt to the user's terminal theme (unlike hardcoded
//! RGB, which can vanish on a light background). Code — inline and fenced — is
//! DIM (and fenced code is indented), never syntax-highlighted with fixed colors.
//! A clickable link's visible label is light blue, italic and underlined
//! ([`link_style`]); one that cannot be clicked keeps its text but not that look
//! ([`LinkRender`]).
//!
//! The WHOLE transcript is rendered — there is no tail cap — and the caller caches
//! the result per session id, so markdown parsing never stalls the UI on a large
//! transcript. The cap that used to keep only the most-recent 600 rendered lines
//! existed to bound the DRAW, which re-wrapped everything it was handed on every
//! frame; the pane now draws a window of the rows its viewport can reach
//! (`tui::view::row_window`), so the cap bought nothing but a truncated transcript.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::command::{self, collapse_control_wrappers, Segment};
use super::label::{self, PeerOrigin};
use super::parse::relocated_cwd_of;
use super::subagents::{self, RunProgress, RunVerdict, SubagentIndex, SubagentMeta};
use super::target::{backtick_target, markdown_target};
use super::Session;

/// Floor on a GFM table column's rendered width in GRID mode — and, because a
/// grid that cannot seat every column at its floor is abandoned for the stacked
/// record layout, the LAYOUT SWITCH between the two (see [`render_table`]).
///
/// Now that an over-wide cell WRAPS instead of being cut ([`wrap_span_cells`]), a
/// column narrower than this turns its text vertical — one or two chars per
/// line — which reads worse than no grid at all. Pinned at 10: a typical
/// transcript cell is a short phrase of ~20 columns, so 10 still seats one or
/// two words per line.
///
/// It is the switch point, not merely a floor, so retuning it moves ordinary
/// tables between the two layouts: at a 62-column preview (a 120-column terminal
/// split down the middle) a 5-column table of wide cells fits EXACTLY
/// (`5 * 10 + 4 * 3 = 62`) and a 6-column one falls back to records. A column
/// whose NATURAL width is already below the floor only ever costs its natural
/// width, so a table of short cells is never dumped into records for want of
/// room it would not have used.
///
/// Because GRID mode is the only table layout that records clickable
/// [`LinkRegion`]s (see [`markdown_body_lines_collect`]), this switch also decides
/// whether a table's links are CLICKABLE AT ALL: the same table answers clicks in a
/// pane wide enough to seat its floors and goes inert the moment a layout step
/// pushes it into records. That is a deliberate answer rather than an oversight —
/// record mode cannot place a region correctly (its lines are re-wrapped by the
/// pane), and a region that cannot be placed correctly is worse than none — but it
/// does mean clickability is width-dependent, so the switch point is pinned by
/// `the_record_fallback_switch_points_are_pinned_at_a_62_column_pane`.
///
/// The link LOOK tracks the same switch, so a table never shows an affordance it
/// cannot honor: a grid draws its links in [`link_style`], and record mode draws
/// them [`LinkRender::Inert`] — same text, in the cell's own style. A click on a
/// record-mode label resolves to no link and says nothing, so a label that looked
/// clickable there would fail silently.
const TABLE_MIN_COL_WIDTH: usize = 10;

/// Width of the DIM `─` rule that separates two stacked records in the
/// narrow-pane table fallback (see [`render_table_records`]).
///
/// The record layout has no grid to take a width from, so its one piece of chrome
/// needs a width of its own, and that width is FIXED — deliberately NOT clamped to
/// the pane. A record line is an ordinary logical line that the preview's own
/// `Wrap { trim: false }` wraps, and re-introducing a pane clamp here is the one
/// place this layout would start cutting again.
///
/// Fixed therefore means the rule OVERFLOWS a narrower pane and soft-wraps into
/// several rows of dashes: one row at 32 columns and up, two from 16 through 31,
/// four at 8. Those are squarely the panes the fallback serves — it fires only
/// once a floor-width grid no longer fits, i.e. below 36 columns for a 3-column
/// table of wide cells (`3 * 10 + 2 * 3`) and below 62 for a 5-column one — so a
/// multi-row separator is the NORMAL case here, not an edge one. That is accepted
/// rather than worked around because the rule is DECORATIVE: a wrapped separator
/// still reads as a separator, costs only rows, and loses no transcript text,
/// whereas the obvious repair — capping it to the pane — is exactly the cut this
/// layout exists to remove.
///
/// Pinned at 32 to bound both ends of that trade: wide enough to read as a rule
/// rather than a stray dash, and short enough that even at the narrowest panes the
/// wrap costs a few rows rather than a screenful (a 64-wide rule would cost eight
/// rows at width 8 where this one costs four).
const RECORD_RULE_WIDTH: usize = 32;

/// The rule drawn between two adjacent GRID columns on a data row (see
/// [`table_data_lines`]); [`table_separator_line`] draws the matching `─┼─` in the
/// same columns so the junction lines up with the `│` above it.
const COLUMN_RULE: &str = " \u{2502} ";

/// Display width of [`COLUMN_RULE`] — what a grid spends on chrome between two
/// adjacent columns. Pinned at 3 because the rule is one glyph with a column of
/// air either side.
///
/// It is the ONE number the column budget, the separator row and the link-region
/// column math all measure that chrome with, and the last of those makes it
/// load-bearing rather than cosmetic: a cell's link regions are offset past every
/// preceding rule, so a wrong value here would land a recorded region ON a rule and
/// make a click on chrome open a url.
const COLUMN_RULE_WIDTH: usize = 3;

/// Display width of the `…` (U+2026) [`truncate_spans`] appends when it cuts a run
/// short: the one column it reserves out of the budget, and the one column a
/// clamped grid line spends on chrome instead of cell text.
const ELLIPSIS_WIDTH: usize = 1;

/// A clickable link inside the rendered preview, in CONTENT coordinates (before
/// the preview's soft-wrap is applied at draw time).
///
/// The preview renders a link's label light blue, italic and UNDERLINED
/// ([`link_style`]) and DISCARDS its url from the visible text (no OSC 8, no raw
/// url — see [`parse_inline_collect`]). This records where that label lives so the
/// app's own mouse handling can recover the url on a click: `content_row` indexes
/// into the returned [`Text`]'s lines, and `col_start..col_end` is the label's
/// DISPLAY-column span on that line. Columns depend on the render `width` (GFM
/// tables shrink, wrap, and may change layout entirely), so regions are cached
/// TOGETHER with the `Text` under the same width discipline (see [`App`]).
///
/// [`App`]: crate::tui::app::App
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRegion {
    /// Line index into the rendered [`Text`] the label sits on.
    pub content_row: usize,
    /// Display column where the label starts (inclusive).
    pub col_start: usize,
    /// Display column just past the label (exclusive).
    pub col_end: usize,
    /// The link target to open.
    pub url: String,
    /// The folders a LOCAL-FILE target (`store::target`) resolves against, in the
    /// order they are tried: the session's first in-file `cwd`, then the `cwd`
    /// recorded on the record the link came from, then the folder of the
    /// session's last `relocated` record, without repeating one.
    ///
    /// Stamped by [`render_stream`] for a region whose `url` is a file target and
    /// EMPTY for every other. The second folder has to travel with the region
    /// because a session that changed folders (a worktree hop, `/cd`) writes
    /// links relative to where it WAS when it wrote them; it is not recoverable
    /// from the click, which sees the region and nothing of the record.
    pub dirs: Vec<String>,
}

/// A clickable fold toggle inside the rendered preview — the header line of a
/// peer-message node ([`peer_node_lines`]) or of an injected-context node
/// ([`injected_node_lines`]) — in the SAME content coordinates and under the SAME
/// width discipline as [`LinkRegion`].
///
/// `content_row` indexes into the returned [`Text`]'s lines and addresses the
/// node's HEADER, never the blank separator above it; `col_start..col_end` spans
/// the header's whole display width, so a click anywhere along the line toggles
/// the node rather than only on the affordance text. Columns depend on the render
/// `width` exactly as a link's do, which is why both ride in the same
/// [`RenderedPreview`] and are cached together.
///
/// `key` is the node's fold key, and each KIND of node draws it from its own
/// source — the two share one open set, so their shapes must never collide:
///
/// - a PEER node's key is `origin.from`, the sending agent's stem — NOT the
///   record `uuid`. The delegation line that launched that agent names the same
///   id, but in a [`SubagentRegion`], never in this set: it is not a fold node;
/// - an INJECTED node's key is its record `uuid` behind
///   [`INJECTED_FOLD_KEY_PREFIX`] ([`injected_fold_key`]). The prefix is what
///   keeps the kinds apart: a sender is a stem, an agent type name or a socket
///   path, and none of those begins with it.
#[derive(Debug, Clone, PartialEq)]
pub struct FoldRegion {
    /// Line index into the rendered [`Text`] the node's header sits on.
    pub content_row: usize,
    /// Display column where the clickable header starts (inclusive).
    pub col_start: usize,
    /// Display column just past the clickable header (exclusive).
    pub col_end: usize,
    /// The fold key this node toggles.
    pub key: String,
}

/// A clickable DELEGATION line inside the rendered preview
/// ([`delegation_node_lines`]): a click on it switches the pane to the transcript
/// of the subagent it names ([`render_subagent`]). In the SAME content
/// coordinates and under the SAME width discipline as [`LinkRegion`] and
/// [`FoldRegion`], and like a fold region it spans its line's whole display
/// width.
///
/// Not a [`FoldRegion`]: nothing opens in place, so no open set ever holds its
/// id, and the hand-back of the same agent folds on its own key alone.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentRegion {
    /// Line index into the rendered [`Text`] the delegation line sits on.
    pub content_row: usize,
    /// Display column where the clickable line starts (inclusive).
    pub col_start: usize,
    /// Display column just past the clickable line (exclusive).
    pub col_end: usize,
    /// The subagent's id, the stem of its transcript `agent-<agent_id>.jsonl` in
    /// the session's own `subagents/` dir.
    pub agent_id: String,
    /// The subagent's `agentType`, the handle the line names.
    pub agent_type: String,
}

/// One wrapped line of one GRID table cell, in the same content coordinates and
/// under the same width discipline as [`LinkRegion`]: where the cell sits, so a
/// mouse selection that began inside it can stay inside it
/// ([`crate::tui::view`]'s `TableCells::confine`).
///
/// A cell that wraps over N lines records N regions, all with the same
/// `col_start..col_end` — the COLUMN's whole span, alignment padding included, never
/// the text's — and one `content_row` each. Recorded for grid tables only: record
/// mode soft-wraps its lines, so columns measured here would not survive to the
/// paint (see [`markdown_body_lines_collect`]), and an empty cell, which wraps to no
/// line, records none.
///
/// A cell is identified by [`cell`](Self::cell), never by `cell_id` alone: `cell_id`
/// is the content row of the cell's FIRST line, so two cells that start on one row
/// share it and only their columns tell them apart. Both fields move with the
/// region when it is rebased ([`BlockRegion::shift`]). Regions come out in ascending
/// `content_row`, which the selection's lookups rely on.
#[derive(Debug, Clone, PartialEq)]
pub struct CellRegion {
    /// Line index into the rendered [`Text`] this wrapped line sits on.
    pub content_row: usize,
    /// Display column where the cell's column starts (inclusive).
    pub col_start: usize,
    /// Display column just past the cell's column (exclusive).
    pub col_end: usize,
    /// Content row of the cell's first line; see the type's doc.
    pub cell_id: usize,
    /// The text the cell wrapper dropped at the break before this line: the
    /// whitespace it broke on, or empty for a cell's first line and for a line
    /// that starts inside a word it had to split ([`WrappedRun::seam`]).
    pub seam: String,
}

impl CellRegion {
    /// What identifies the cell this line belongs to: its `cell_id` and its column.
    pub fn cell(&self) -> (usize, usize) {
        (self.cell_id, self.col_start)
    }
}

/// A block-relative region the running rebase in [`render_stream`] can shift
/// onto the growing transcript.
///
/// Implemented by [`LinkRegion`], [`FoldRegion`], [`SubagentRegion`],
/// [`CellRegion`] and [`UnindexedRows`] so all five are rebased by the ONE
/// [`rebased`] function and the ONE offset. A second rebase — even a faithful copy
/// — is exactly how a node's click target, the links inside its body and the rows
/// search skips would come to disagree about which row they sit on.
trait BlockRegion {
    /// The region's row index, for [`shift`](Self::shift) to advance.
    fn content_row_mut(&mut self) -> &mut usize;

    /// Move the region down `offset` rows. Every row the region carries moves
    /// with it, so a kind holding a second row ([`CellRegion::cell_id`]) overrides
    /// this.
    fn shift(&mut self, offset: usize) {
        *self.content_row_mut() += offset;
    }
}

impl BlockRegion for CellRegion {
    fn content_row_mut(&mut self) -> &mut usize {
        &mut self.content_row
    }

    fn shift(&mut self, offset: usize) {
        self.content_row += offset;
        self.cell_id += offset;
    }
}

impl BlockRegion for LinkRegion {
    fn content_row_mut(&mut self) -> &mut usize {
        &mut self.content_row
    }
}

impl BlockRegion for FoldRegion {
    fn content_row_mut(&mut self) -> &mut usize {
        &mut self.content_row
    }
}

impl BlockRegion for SubagentRegion {
    fn content_row_mut(&mut self) -> &mut usize {
        &mut self.content_row
    }
}

/// A run of rendered lines holding text the CONTENT INDEX never saw: the body of
/// an OPEN injected-context node ([`injected_node_lines`]), in the same content
/// coordinates as the other regions.
///
/// The index leaves injected records out (`store::parse`), so a query can never
/// admit a session because of what one says. The preview still draws the body on
/// a click, and marking a hit inside it would show the reader matches the filter
/// did not count — so the pane's search marks skip these rows
/// ([`RenderedPreview::is_indexed_line`]).
#[derive(Debug, Clone, PartialEq)]
pub struct UnindexedRows {
    /// The run's first line.
    pub content_row: usize,
    /// How many lines the run spans.
    pub len: usize,
}

impl BlockRegion for UnindexedRows {
    fn content_row_mut(&mut self) -> &mut usize {
        &mut self.content_row
    }
}

/// One turn's marker `Line`, addressed by content row in the SAME coordinate
/// space as [`LinkRegion::content_row`] (an index into the rendered [`Text`]'s
/// lines, rebased onto the whole transcript as each block is appended — there is
/// no tail cap left to rebase it a second time, see [`render_file_collect`]).
///
/// Captured so the preview pane's PINNED row can show the marker of whichever turn
/// is scrolled to the top of the viewport — in EVERY scroll state, including the
/// default bottom-anchored one (see [`crate::tui::view::render_preview`]) — reusing
/// a `Line` that is ALREADY rendered elsewhere in the transcript rather than
/// deriving a second, divergent copy of the marker text (no first-line synopsis,
/// no tool-only-turn fallback — the marker line verbatim, or nothing).
#[derive(Debug, Clone)]
pub struct MarkerLine {
    /// Line index into the rendered [`Text`] this marker sits on.
    pub content_row: usize,
    /// The turn's marker line verbatim — richest form first, every annotation
    /// being independently optional (see [`marker_line_with_time`]): e.g.
    /// `● claude · @lead · Opus 5.5 · xhigh · 12:55` or `▶ you · 14:23`. The
    /// effort therefore reaches the pinned row with the rest of the line, never as a
    /// copy of its own.
    pub line: Line<'static>,
}

/// A rendered transcript preview: the styled [`Text`] plus the clickable
/// [`LinkRegion`]s, [`FoldRegion`]s and [`SubagentRegion`]s discovered while
/// building it, the [`UnindexedRows`] search must not mark, and the turn
/// [`MarkerLine`]s. All of them are produced from one pass at a fixed `width`, so a
/// region's rows and columns — and a marker's content row — always match the text
/// as drawn.
#[derive(Debug, Default)]
pub struct RenderedPreview {
    /// The styled, markdown-rendered transcript.
    pub text: Text<'static>,
    /// Clickable link regions, in content coordinates (see [`LinkRegion`]).
    pub links: Vec<LinkRegion>,
    /// Clickable fold regions, in content coordinates (see [`FoldRegion`]).
    pub folds: Vec<FoldRegion>,
    /// Clickable delegation lines, in content coordinates (see
    /// [`SubagentRegion`]).
    pub subagents: Vec<SubagentRegion>,
    /// Runs of lines the content index never held (see [`UnindexedRows`]).
    pub unindexed: Vec<UnindexedRows>,
    /// Every wrapped line of every grid table cell, in content-row order (see
    /// [`CellRegion`]).
    pub cells: Vec<CellRegion>,
    /// Every turn's marker line, in content-row (i.e. file) order (see
    /// [`MarkerLine`]).
    pub markers: Vec<MarkerLine>,
    /// The label ([`model_label`]) of the model this session last ANSWERED with —
    /// the model a `-r` launch without `--model` restores — or `None` when the
    /// transcript records none.
    ///
    /// Collected by the SAME pass that renders the turns (see
    /// [`restorable_model`] for which record counts), so the quick-reply box can
    /// name it without the file being read or parsed a second time: the compose
    /// reads it off this cached render, never on a keystroke or in a draw of its own.
    /// It is a FILE-level fact, unlike the per-turn marker labels, and it is the
    /// only one: the answer to "which model would claude restore?" is by definition
    /// the newest one. Always `None` in a subagent's render ([`render_subagent`]):
    /// claude restores the session's model, never a subagent's.
    pub last_model: Option<String>,
    /// The effort level ([`record_effort`], as WRITTEN, trimmed) of the SAME record
    /// [`last_model`](Self::last_model) was taken from — the level that turn ran at —
    /// or `None` when that record names none.
    ///
    /// Set together with `last_model`, never on its own: a newer answering turn
    /// with no effort CLEARS an older turn's, so what the session last ran at is
    /// never read off an earlier turn. UNCHECKED: it is a string a file claude
    /// wrote, so whoever sends it as `--effort` checks it first
    /// ([`crate::resume::push_effort_flag`]). Always `None` where `last_model` is.
    pub last_effort: Option<String>,
    /// Whether, and how, the subagent's own run ENDED, judged over every record
    /// this render streamed by the subagent record's own fold
    /// ([`subagents::RunProgress`]), so the subagent view's title can tell a
    /// finished or failed run from a quiet one without a read of its own: the
    /// record reads a transcript's tail only while it can be running. `Some` only
    /// in a subagent's render that drew a line; `None` in the session's own and in
    /// the [`SUBAGENT_UNREADABLE`] one.
    pub run_ended: Option<RunVerdict>,
}

impl RenderedPreview {
    /// Whether rendered line `line` holds text the content index holds too — i.e.
    /// whether a search mark may land on it. `false` only inside an
    /// [`UnindexedRows`] run; every other line, chrome included, is fair game as
    /// it always was.
    pub fn is_indexed_line(&self, line: usize) -> bool {
        !self
            .unindexed
            .iter()
            .any(|run| (run.content_row..run.content_row + run.len).contains(&line))
    }
}

/// Render a session's transcript for the preview pane, fitting GFM tables to
/// `width` (the preview pane's inner content width, in columns). Returns the
/// styled text together with the clickable link regions found within it.
///
/// `known_agents` is the set of DEFINED agent names (`~/.claude/agents/*.md`); it
/// gates the noisy `agent-name` fallback so a free-form background-job title never
/// renders as a bogus handle (see [`render_record`]).
///
/// `expanded` is the set of fold keys currently open — both kinds, see
/// [`FoldRegion`]; a node whose key is absent renders COLLAPSED (see
/// [`peer_node_lines`] and [`injected_node_lines`]). This function stays PURE: it
/// TAKES the set, it never owns or mutates it — the fold state belongs to the
/// app, and the renderer only reads it.
pub fn render(
    session: &Session,
    width: usize,
    known_agents: &HashSet<&str>,
    expanded: &HashSet<&str>,
    failed: &HashSet<&str>,
) -> RenderedPreview {
    render_file_collect(&session.file, width, known_agents, expanded, failed)
}

/// Render the transcript of the subagent `agent_id` that the session file
/// `session_file` launched, for the preview pane's subagent view, under the same
/// `width`, `known_agents` and `expanded` rules as [`render`].
///
/// The transcript is `agent-<agent_id>.jsonl` in the session's OWN `subagents/`
/// dir ([`subagents::transcript_path`]), opened only as a regular file
/// ([`subagents::open_transcript`]), and streamed through the session's own record
/// loop in [`RenderMode::Subagent`]: its turns collect their [`MarkerLine`]s, so
/// the pinned row names the subagent's turn at the top of the view, it yields
/// NO [`RenderedPreview::last_model`], and it judges
/// [`RenderedPreview::run_ended`] in the same pass. The session's
/// [`SubagentIndex`] is built here too, so a launch inside the transcript joins
/// its meta file and renders as a delegation line of its own: one session's
/// `subagents/` dir holds every agent it launched at any depth.
///
/// FAIL-SOFT: a transcript that cannot be opened, or that renders no line at all
/// (empty or garbage), is the single DIM [`SUBAGENT_UNREADABLE`] line, so the
/// switch still visibly happened. Called only for the subagent view a click,
/// `Ctrl-X ↓` or a `←`/`→` / `↑`/`↓` step switched to, never by the session's own render.
pub fn render_subagent(
    session_file: &Path,
    agent_id: &str,
    width: usize,
    known_agents: &HashSet<&str>,
    expanded: &HashSet<&str>,
    failed: &HashSet<&str>,
) -> RenderedPreview {
    let unreadable = || RenderedPreview {
        text: Text::from(vec![marker_line(SUBAGENT_UNREADABLE.to_string())]),
        ..RenderedPreview::default()
    };
    let index = subagents::index_for(session_file);
    let Some(file) = index
        .dir()
        .map(|dir| subagents::transcript_path(dir, agent_id))
        .and_then(|path| subagents::open_transcript(&path))
    else {
        return unreadable();
    };
    let stream = StreamContext {
        mode: RenderMode::Subagent,
        width,
        known_agents,
        expanded,
        failed,
        index: &index,
    };
    let rendered = render_stream(BufReader::new(file), &stream);
    if rendered.text.lines.is_empty() {
        return unreadable();
    }
    rendered
}

/// The optimistic trailing turns shown in the preview while a quick-reply send is
/// in flight, so the message you just sent — and the fact that claude is working on
/// it — appear immediately, before claude has written either to disk.
///
/// `echo_message` is `Some(text)` only while the sent user turn is NOT yet on disk
/// (the caller gates this on the session's turn count). The echoed `▶ you` turn is
/// styled and wrapped exactly like a real one — same marker, same markdown body
/// pass — so the instant claude appends the real turn the caller passes `None` and
/// the swap is seamless (never a doubled line). `working_label` (e.g. `⠙ cooking…`)
/// is the live spinner + phase word, always shown as claude's pending turn: a DIM
/// placeholder, like `[thinking]`, until the send completes.
///
/// Appended to the on-disk transcript by the view; the reply itself still renders
/// through the ordinary watcher → reload → [`render`] path once on disk. Pure (no
/// I/O, no `App`), so the shape is unit-testable without a terminal.
#[must_use]
pub fn pending_reply_turns(
    echo_message: Option<&str>,
    working_label: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(message) = echo_message {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            YOU_MARKER.to_string(),
            you_style(),
        )));
        // Same body pass as a real user turn, so the echo wraps and styles
        // identically to the turn that will replace it.
        lines.extend(collapse_body_collect(message, width).0);
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        CLAUDE_MARKER.to_string(),
        claude_style(),
    )));
    lines.push(Line::from(Span::styled(
        working_label.to_string(),
        marker_style(),
    )));
    lines
}

/// Render `path` into a [`RenderedPreview`]: the styled transcript plus the
/// clickable [`LinkRegion`]s and the turn [`MarkerLine`]s, over the WHOLE file.
///
/// Each record's block contributes its lines, its (block-relative) link and fold
/// regions, and — for a "summary" record or an ordinary "user"/"assistant" turn —
/// its (block-relative) [`MarkerLine`]; all are rebased onto the growing transcript
/// by the running line offset so a region's `content_row` (and a marker's)
/// addresses the FINAL text. That running rebase is now the ONLY one: a tail cap
/// used to drop everything above the last 600 rendered lines and shift every
/// surviving region up by the same amount, so a long conversation's early turns
/// simply were not in the preview and a link above the cut was dropped. Nothing
/// needs the cap any more — the pane draws a window of the rows its viewport can
/// reach rather than re-wrapping the whole transcript per frame — so the transcript
/// arrives whole and a region, like a marker, keeps the row it was rendered on.
///
/// That the cap is gone is what makes the marker list TOTAL: every turn in the file
/// has a marker at a live row, so the banner's lookup can never miss because the
/// turn it wanted was cut off the top.
///
/// The session's [`SubagentIndex`] is built here, ONCE per render, and only once
/// the session file has opened: it lists the session's own subagents dir and reads
/// its meta files, never a transcript. That is cache-miss work, like the rest of
/// the render, and a failure only leaves launches out of it. The records stream
/// through [`render_stream`] in [`RenderMode::Session`].
fn render_file_collect(
    path: &Path,
    width: usize,
    known_agents: &HashSet<&str>,
    expanded: &HashSet<&str>,
    failed: &HashSet<&str>,
) -> RenderedPreview {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return RenderedPreview {
                text: Text::from(format!("No such session file:\n{}", path.display())),
                ..RenderedPreview::default()
            }
        }
    };
    let index = subagents::index_for(path);
    let stream = StreamContext {
        mode: RenderMode::Session,
        width,
        known_agents,
        expanded,
        failed,
        index: &index,
    };
    render_stream(BufReader::new(file), &stream)
}

/// Which transcript a [`render_stream`] draws, and so which rules its records
/// follow. The two differ only where a subagent's transcript is not the
/// session's own conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    /// The session's own transcript: its sidechain user turns are dropped, a
    /// plain user turn is `▶ you`, and its turns feed the pinned row's
    /// [`MarkerLine`]s and [`RenderedPreview::last_model`].
    Session,
    /// A subagent's transcript, drawn in the pane's subagent view
    /// ([`render_subagent`]). Every turn in it is `isSidechain` (all 253,342 user
    /// and assistant records across 1825 subagent transcripts in a local store,
    /// 2026-10-11), so the session's sidechain drop would erase its every prompt:
    /// that drop does not apply here. A plain user turn is
    /// [`SUBAGENT_PROMPT_MARKER`]. Its turns still feed the [`MarkerLine`]s, so the
    /// view's pinned row names the subagent's own turn, but never a `last_model`:
    /// claude restores the session's model, never a subagent's.
    Subagent,
}

impl RenderMode {
    /// The marker a plain user turn renders under.
    fn user_marker(self) -> &'static str {
        match self {
            RenderMode::Session => YOU_MARKER,
            RenderMode::Subagent => SUBAGENT_PROMPT_MARKER,
        }
    }
}

/// What every record of ONE stream renders under — the session's transcript, or a
/// subagent's in the subagent view — fixed for the whole stream: a record reads it
/// and never changes it. The state that DOES move record by record (the bound
/// agent, the day rollover) is [`render_stream`]'s own.
#[derive(Clone, Copy)]
struct StreamContext<'a> {
    /// Which transcript this is.
    mode: RenderMode,
    /// The pane's inner width every body wraps to.
    width: usize,
    /// The DEFINED agent names that gate the `agent-name` fallback
    /// ([`render_record`]).
    known_agents: &'a HashSet<&'a str>,
    /// The open fold keys; only the two fold nodes read it.
    expanded: &'a HashSet<&'a str>,
    /// The ids of the subagents that FAILED (`subagents::is_failed`), which a
    /// delegation line states ([`delegation_node_lines`]). Handed in by the app,
    /// which holds both sources of the answer, so this render stays a read of one
    /// transcript and its meta files.
    failed: &'a HashSet<&'a str>,
    /// The session's launches, by `tool_use.id`. Built ONCE per render: one
    /// session's `subagents/` dir holds every agent it launched at any depth, so a
    /// subagent's transcript joins its own launches against the same index.
    index: &'a SubagentIndex,
}

/// Stream `reader`'s JSONL records into a [`RenderedPreview`]: the ONE per-record
/// loop the session's transcript and a subagent's run through, so a subagent's
/// turns render exactly like the session's except where [`RenderMode`] says
/// otherwise.
///
/// The state that moves record by record starts here, for this stream alone: a
/// fresh [`AgentState`] and day rollover. FAIL-SOFT: a line that cannot be read,
/// is not JSON, or is not an object is skipped.
fn render_stream(reader: impl BufRead, stream: &StreamContext) -> RenderedPreview {
    let session_own = stream.mode == RenderMode::Session;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut links: Vec<LinkRegion> = Vec::new();
    let mut folds: Vec<FoldRegion> = Vec::new();
    let mut subagent_regions: Vec<SubagentRegion> = Vec::new();
    let mut unindexed: Vec<UnindexedRows> = Vec::new();
    let mut cells: Vec<CellRegion> = Vec::new();
    let mut markers: Vec<MarkerLine> = Vec::new();
    // The newest model claude would restore on `-r`, overwritten record by record
    // as the file streams past, so the last one standing is the answer.
    let mut last_model: Option<String> = None;
    let mut last_effort: Option<String> = None;
    let mut run = (!session_own).then(RunProgress::default);
    // Day of the previously ANNOTATED turn, threaded through the loop so a
    // per-message timestamp can switch to `MM-DD HH:MM` on a day rollover.
    let mut prev_day: Option<Date> = None;
    // Bound agent in effect at this point in the file: `agent-setting` / `agent-name`
    // records set it as they stream past, and each assistant turn is labeled with it.
    // POSITIONAL — never a file-level hoist — so a late record cannot retroactively
    // label the turns that precede it.
    let mut agent = AgentState::default();
    // The session's first in-file `cwd`: the folder a file link resolves against
    // first ([`LinkRegion::dirs`]). Read here rather than taken from the board's
    // session, which a `relocated` record moves to a later folder.
    let mut first_cwd: Option<String> = None;
    // The folder of the LAST `relocated` record, which may come after links it
    // still applies to, so it is stamped once the stream has ended.
    let mut relocated_cwd: Option<String> = None;
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let record: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !record.is_object() {
            continue;
        }
        if session_own {
            if let Some((label, effort)) = restorable_turn(&record) {
                last_model = Some(label);
                last_effort = effort;
            }
        }
        run = run.map(|run| run.after(&record));
        if let Some(cwd) = relocated_cwd_of(&record) {
            relocated_cwd = Some(cwd);
        }
        if let Some(block) = render_record(&record, &mut agent, &mut prev_day, stream) {
            // ONE offset, ONE rebase, every kind of region: a node's fold target,
            // a delegation line's, the links inside a body and the rows search must
            // skip must never disagree about a row.
            let offset = lines.len();
            first_cwd = first_cwd.or_else(|| record_cwd(&record));
            let mut block_links = block.links;
            stamp_dirs(&mut block_links, first_cwd.as_deref(), record_cwd(&record));
            links.extend(rebased(block_links, offset));
            folds.extend(rebased(block.folds, offset));
            subagent_regions.extend(rebased(block.subagents, offset));
            unindexed.extend(rebased(block.unindexed, offset));
            cells.extend(rebased(block.cells, offset));
            if let Some(mut marker) = block.marker {
                marker.content_row += offset;
                markers.push(marker);
            }
            lines.extend(block.lines);
        }
    }
    stamp_relocated(&mut links, relocated_cwd.as_deref());

    RenderedPreview {
        text: Text::from(lines),
        links,
        folds,
        subagents: subagent_regions,
        unindexed,
        cells,
        markers,
        last_model,
        last_effort,
        run_ended: run.map(RunProgress::ended),
    }
}

/// The non-blank `cwd` a record carries, if any.
fn record_cwd(record: &Value) -> Option<String> {
    record
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
        .map(str::to_string)
}

/// Give each local-file region of a record's block the folders it resolves
/// against ([`LinkRegion::dirs`]): the session's first in-file `cwd`, then the
/// record's own. Every other region keeps none, so a url link costs nothing here.
/// The `relocated` folder is added after the stream ([`stamp_relocated`]).
fn stamp_dirs(links: &mut [LinkRegion], first_cwd: Option<&str>, line_cwd: Option<String>) {
    let mut dirs: Vec<String> = first_cwd.map(str::to_string).into_iter().collect();
    if let Some(line_cwd) = line_cwd.filter(|c| !dirs.contains(c)) {
        dirs.push(line_cwd);
    }
    if dirs.is_empty() {
        return;
    }
    for link in links.iter_mut().filter(|l| is_file_link(l)) {
        link.dirs = dirs.clone();
    }
}

/// Append the session's `relocated` folder, last, to every local-file region that
/// does not already list it: a session that moved folders (`/cd`, `Ctrl-X w`)
/// wrote its earlier links relative to where it WAS, and its later ones to where
/// it went. A pure string step, no disk — the click's worker checks which exists.
fn stamp_relocated(links: &mut [LinkRegion], relocated_cwd: Option<&str>) {
    let Some(relocated) = relocated_cwd else {
        return;
    };
    for link in links.iter_mut().filter(|l| is_file_link(l)) {
        if !link.dirs.iter().any(|d| d == relocated) {
            link.dirs.push(relocated.to_string());
        }
    }
}

/// Whether a region's url is a local-file target (`store::target`).
fn is_file_link(link: &LinkRegion) -> bool {
    markdown_target(&link.url).is_some()
}

/// Shift a batch of block-relative regions down by `offset` rows so they address
/// the growing transcript. Generic over [`BlockRegion`] so every region kind
/// shares the one implementation — see that trait for why a second copy is a
/// defect.
fn rebased<R: BlockRegion>(regions: Vec<R>, offset: usize) -> Vec<R> {
    regions
        .into_iter()
        .map(|mut r| {
            r.shift(offset);
            r
        })
        .collect()
}

/// One record's rendered block: its lines plus its block-relative regions — all
/// rebased together by [`render_stream`] by the one running line offset — and its
/// block-relative [`MarkerLine`] when the record is a turn, rebased there by that
/// same offset.
#[derive(Default)]
struct Block {
    /// The record's rendered lines.
    lines: Vec<Line<'static>>,
    /// Its [`LinkRegion`]s.
    links: Vec<LinkRegion>,
    /// Its [`FoldRegion`]s: a peer or injected node's header.
    folds: Vec<FoldRegion>,
    /// Its [`SubagentRegion`]s: one per delegation line an assistant turn draws.
    subagents: Vec<SubagentRegion>,
    /// Its [`UnindexedRows`]: an open injected node's body.
    unindexed: Vec<UnindexedRows>,
    /// Its [`CellRegion`]s: the grid table cells of a body — a user or assistant
    /// turn's, or an OPEN peer or injected node's.
    cells: Vec<CellRegion>,
    /// Its turn marker, when the record is a turn.
    marker: Option<MarkerLine>,
}

/// Render a single record into a transcript block, or `None` to omit it.
///
/// `prev_day` carries the day of the previously ANNOTATED turn so the compact
/// per-message timestamp can roll over to `MM-DD HH:MM` when the day changes; it
/// is advanced only when this record actually renders a timestamped marker (a
/// skipped or timestamp-less turn never disturbs the rollover tracking).
///
/// `agent` carries the bound agent in effect at this point in the file: an
/// `agent-setting` or (validated) `agent-name` record updates it — contributing no
/// lines — and each assistant turn is labeled with its [`effective`] value.
/// `stream.known_agents` gates the `agent-name` fallback. State is threaded — never
/// hoisted — so attribution is positional; see the module doc.
///
/// `stream` is what the whole stream renders under ([`StreamContext`]): its
/// [`RenderMode`] decides the two user-turn rules that differ inside a subagent's
/// transcript, only the fold nodes read its open keys, and only an assistant
/// turn's launches read its subagent index ([`assistant_lines`]).
///
/// Returns the record's [`Block`]: its lines plus its block-relative
/// [`LinkRegion`]s, [`FoldRegion`]s, [`SubagentRegion`]s and [`UnindexedRows`]. A
/// peer or injected record renders at most one node, while an assistant turn
/// renders one delegation line per launch that joins a meta file, so every region
/// kind is a vec, rebased through the SAME [`rebased`] the links go through.
///
/// [`Block::marker`] is the block's own [`MarkerLine`] (block-relative
/// `content_row`, rebased by the caller like the links) for a "summary" record or
/// an ordinary "user"/"assistant" turn — the ONE line the pinned preview banner can
/// show when the user scrolls this turn to the top of the viewport
/// ([`crate::tui::view::render_preview`]) — `None` for a record that contributes
/// lines but is not itself a turn. A fold node is that record — a peer-message node
/// ([`peer_node_lines`]) or an injected-context node ([`injected_node_lines`]):
/// neither is a turn of this session's conversation, and its header promises a
/// click the pinned row could not honor.
///
/// [`effective`]: AgentState::effective
fn render_record(
    record: &Value,
    agent: &mut AgentState,
    prev_day: &mut Option<Date>,
    stream: &StreamContext,
) -> Option<Block> {
    match record.get("type").and_then(Value::as_str) {
        Some("summary") => {
            let s = record.get("summary").and_then(Value::as_str)?;
            // Keep the literal `# summary` head, now styled as a heading. No links.
            let marker =
                marker_line_with_time(format!("# {s}"), summary_style(), None, record, prev_day);
            let lines = vec![marker.clone()];
            Some(Block {
                lines,
                marker: Some(MarkerLine {
                    content_row: 0,
                    line: marker,
                }),
                ..Block::default()
            })
        }
        Some("user") => {
            // A message from ANOTHER session collapses to a one-line node, and is
            // tried FIRST so it never reaches the `▶ you` rendering below — which
            // would both dump its `<agent-message …>` frame and attribute a
            // subagent's report to the person reading it. Membership is decided
            // from the structural `origin` object alone, NEVER from the frame
            // text; `peer_origin` owns the gate and the reason.
            // FIRST is literal: the gate also runs ahead of the `isSidechain`
            // drop below, so a peer-with-body record that ALSO carried
            // `isSidechain:true` renders as a one-line node here instead of
            // being dropped from the preview entirely. A collapsed node costs
            // one row, while the drop would lose the hand-back silently. No
            // record in the live store pairs the two today; the interaction is
            // written down here rather than relied on.
            if let Some(origin) = label::peer_origin(record) {
                // `expanded` decides which shape this node renders in; it is READ
                // here and owned by the app, never mutated by the renderer.
                let Block {
                    lines,
                    links,
                    folds,
                    cells,
                    ..
                } = peer_node_lines(&origin, stream.expanded, record, prev_day, stream.width);
                // NO marker for the pinned row: the node is not a turn, and its
                // header's click affordance would be a promise the pinned row
                // cannot keep. The row keeps naming the turn above the node.
                return Some(Block {
                    lines,
                    links,
                    folds,
                    cells,
                    ..Block::default()
                });
            }
            // The session's own transcript only: in a subagent's, EVERY turn is a
            // sidechain one, so the drop would erase its every prompt (see
            // `RenderMode::Subagent`).
            if stream.mode == RenderMode::Session
                && record
                    .get("isSidechain")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                return None;
            }
            let content = record.get("message").and_then(|m| m.get("content"))?;
            let text = user_text(content);
            if text.is_empty() {
                return None;
            }
            // Context Claude Code injected — a skill body, a caveat — is not the
            // user's turn, and folds to a one-line node instead of `▶ you`. ORDER
            // IS LOAD-BEARING: this runs AFTER the peer gate above, because every
            // hand-back carries `isMeta` too, and a hand-back reaching this branch
            // would lose its sender label and its `origin.from` fold key. The
            // shared check says the same thing (`label::is_injected` refuses a
            // peer record); running it second keeps the preview from depending on
            // that alone. Like the peer node, it contributes NO marker for the
            // pinned row: it is not a turn, and the row keeps naming the turn
            // above it.
            if label::is_injected(record) {
                let Block {
                    lines,
                    links,
                    folds,
                    unindexed,
                    cells,
                    ..
                } = injected_node_lines(&text, stream.expanded, record, prev_day, stream.width);
                return Some(Block {
                    lines,
                    links,
                    folds,
                    unindexed,
                    cells,
                    ..Block::default()
                });
            }
            let marker = marker_line_with_time(
                stream.mode.user_marker().to_string(),
                you_style(),
                None,
                record,
                prev_day,
            );
            let mut lines = vec![Line::from(""), marker.clone()];
            // Body links are relative to the body; rebase them past the blank +
            // marker lines that lead every turn. The marker itself sits at row 1
            // (the blank line at row 0 leads every turn).
            let offset = lines.len();
            let (body, body_links, body_cells) = collapse_body_collect(&text, stream.width);
            lines.extend(body);
            Some(Block {
                lines,
                links: rebased(body_links, offset),
                cells: rebased(body_cells, offset),
                marker: Some(MarkerLine {
                    content_row: 1,
                    line: marker,
                }),
                ..Block::default()
            })
        }
        Some("assistant") => {
            let content = record.get("message").and_then(|m| m.get("content"))?;
            let (body, body_links, body_subagents, body_cells) = assistant_lines(content, stream);
            if body.is_empty() {
                return None;
            }
            let marker = marker_line_with_time(
                CLAUDE_MARKER.to_string(),
                claude_style(),
                agent.effective(),
                record,
                prev_day,
            );
            let mut lines = vec![Line::from(""), marker.clone()];
            // ONE offset for every region the body carries: a delegation line's
            // click target and the links beside it must agree about their rows.
            let offset = lines.len();
            lines.extend(body);
            Some(Block {
                lines,
                links: rebased(body_links, offset),
                subagents: rebased(body_subagents, offset),
                cells: rebased(body_cells, offset),
                marker: Some(MarkerLine {
                    content_row: 1,
                    line: marker,
                }),
                ..Block::default()
            })
        }
        Some("agent-setting") => {
            // Positional state, not a rendered line: record the interactive BIND in
            // effect from here on so later assistant turns can be labeled. Read
            // FAIL-SOFT — a missing / null / non-string `agentSetting` (or a blank
            // one) clears the bind rather than panicking. `"claude"` is stored
            // as-is (a later default re-emission must reset the bind); the
            // `● claude · @claude` suppression is `agent_handle`'s job at render.
            // Contributes no lines, so the link rebasing is untouched.
            agent.bound = trimmed_field(record, "agentSetting");
            None
        }
        Some("agent-name") => {
            // The background job's display NAME — a fallback source for the bound
            // agent, but the SAME field also carries free-form job titles (e.g.
            // "audit high severity errors"), so it is trusted ONLY when it names a
            // known DEFINED agent; a title clears the fallback rather than rendering
            // as a bogus `@handle`. `agent-setting` still wins over this (see
            // `AgentState::effective`). Read FAIL-SOFT; contributes no lines.
            agent.job = trimmed_field(record, "agentName")
                .filter(|name| stream.known_agents.contains(name.as_str()));
            None
        }
        _ => None,
    }
}

/// A record's string `key`, trimmed, or `None` when it is absent / null /
/// non-string / blank. The one FAIL-SOFT reader both agent records and
/// [`record_effort`] share.
fn trimmed_field(record: &Value, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The bound agent in effect at a point in the transcript, tracked from the two
/// records that can name it. `agent-setting` (the interactive bind) is
/// authoritative; `agent-name` (the background job's name) is a fallback trusted
/// only when it names a known agent, since that same field also carries free-form
/// job titles. Both are streaming positional state (like the day rollover), never
/// a file-level hoist.
#[derive(Default)]
struct AgentState {
    /// Latest `agentSetting` — a clean handle, stored verbatim (incl. `"claude"`).
    bound: Option<String>,
    /// Latest KNOWN `agentName` — validated against the defined-agent set; a
    /// free-form title leaves this `None`.
    job: Option<String>,
}

impl AgentState {
    /// The agent to label a turn with: the interactive bind wins; else the
    /// validated job name. (`agent_handle` still suppresses the default/blank.)
    fn effective(&self) -> Option<&str> {
        self.bound.as_deref().or(self.job.as_deref())
    }
}

/// The catch-all default agent. Claude Code writes `agentSetting: "claude"` when
/// no specialized agent is bound, and the `● claude` marker already names it, so
/// rendering `● claude · @claude` would be pure noise — [`agent_handle`] suppresses
/// it. (NO MAGIC VALUES: the default is named here, not spelled inline.)
const DEFAULT_AGENT: &str = "claude";

/// The DIM `@handle` to render for the bound agent, or `None` when there is nothing
/// worth showing: the name is absent, empty/whitespace-only, or the catch-all
/// [`DEFAULT_AGENT`] (already implied by the `● claude` marker). This is the SINGLE
/// place the render-suppression decision lives. PURE — see the unit test.
fn agent_handle(agent: Option<&str>) -> Option<String> {
    let name = agent?.trim();
    if name.is_empty() || name == DEFAULT_AGENT {
        return None;
    }
    Some(format!("@{name}"))
}

/// The vendor prefix every Claude Code model id carries (`claude-sonnet-5`). The
/// whole board is Claude, so repeating the vendor on every turn is noise —
/// [`model_label`] strips it FIRST, then reads the shape of what is left. (NO MAGIC
/// VALUES: named here, like [`DEFAULT_AGENT`], never spelled inline.) Ids WITHOUT
/// it (the bare `opus` / `sonnet` aliases that also appear on disk) skip the strip
/// and go straight to that shape rule.
const MODEL_VENDOR_PREFIX: &str = "claude-";

/// The character that joins a model id's parts (`haiku-4-5-20251001` is family,
/// major, minor and date). [`model_label`]'s shape rule reads an id part by part,
/// so this is what decides where one part ends and the next begins.
const MODEL_ID_SEPARATOR: char = '-';

/// The most digits a MAJOR or MINOR version part may have, so a `4-10` release
/// still reads `4.10`. It must stay BELOW [`MODEL_DATE_DIGITS`]: that gap is what
/// keeps a date from ever being read as a version (`claude-haiku-20251001` has no
/// version at all, so it keeps today's label rather than rendering
/// `Haiku 20251001`), and what lets a lone third part be told apart as a minor or
/// a date by its length alone.
const MODEL_VERSION_MAX_DIGITS: usize = 2;

/// The exact digit count of a release-DATE part (`YYYYMMDD`, as in
/// `claude-haiku-4-5-20251001`). Exact rather than a range: a part of any other
/// length is not a date, and an id carrying one keeps today's label.
const MODEL_DATE_DIGITS: usize = 8;

/// Whether `id` is a PSEUDO-model — any `<…>`-wrapped id — rather than a model
/// that answered anything. `<synthetic>` is the one seen on disk; matching by
/// SHAPE rather than listing it means a future sibling pseudo-model is suppressed
/// the day it appears instead of leaking to the board. Padding is ignored. The ONE
/// place this check lives: [`model_label`] suppresses the label with it and
/// [`record_effort`] the effort. PURE — see both unit tests.
fn is_pseudo_model(id: &str) -> bool {
    let id = id.trim();
    id.starts_with('<') && id.ends_with('>')
}

/// A model FAMILY part: one or more lowercase ASCII letters (`opus`, `haiku`).
fn is_model_family(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase())
}

/// A MAJOR or MINOR version part: 1 to [`MODEL_VERSION_MAX_DIGITS`] ASCII digits.
fn is_model_version(part: &str) -> bool {
    (1..=MODEL_VERSION_MAX_DIGITS).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
}

/// A release-DATE part: exactly [`MODEL_DATE_DIGITS`] ASCII digits.
fn is_model_date(part: &str) -> bool {
    part.len() == MODEL_DATE_DIGITS && part.bytes().all(|b| b.is_ascii_digit())
}

/// A model id with the vendor prefix already stripped, written the way people
/// say it (`opus-5-5` -> `Opus 5.5`, `haiku-4-5-20251001` -> `Haiku 4.5 20251001`),
/// or `None` when it is not a VERSIONED id: a family, a major, an optional minor
/// and an optional date, in that order and nothing else. [`model_label`] owns the
/// rule and its rationale.
fn versioned_model_label(id: &str) -> Option<String> {
    let parts: Vec<&str> = id.split(MODEL_ID_SEPARATOR).collect();
    let (family, major, minor, date) = match parts.as_slice() {
        [family, major] => (*family, *major, None, None),
        // A lone third part is a minor OR a date, told apart by its length (see
        // `MODEL_VERSION_MAX_DIGITS`).
        [family, major, date] if is_model_date(date) => (*family, *major, None, Some(*date)),
        [family, major, minor] => (*family, *major, Some(*minor), None),
        [family, major, minor, date] => (*family, *major, Some(*minor), Some(*date)),
        _ => return None,
    };
    let versioned = is_model_family(family)
        && is_model_version(major)
        && minor.is_none_or(is_model_version)
        && date.is_none_or(is_model_date);
    if !versioned {
        return None;
    }
    let mut family = family.to_string();
    if let Some(initial) = family.get_mut(..1) {
        initial.make_ascii_uppercase();
    }
    let minor = minor.map(|minor| format!(".{minor}")).unwrap_or_default();
    let date = date.map(|date| format!(" {date}")).unwrap_or_default();
    Some(format!("{family} {major}{minor}{date}"))
}

/// The model label to render for a turn — the model that actually ANSWERED it —
/// or `None` when there is nothing worth showing. This is the SINGLE place that
/// decision lives, mirroring [`agent_handle`]. PURE — see the unit test.
///
/// Suppressed: an absent / null / non-string `message.model` (all of which reach
/// here as `None` — see [`record_model`]) and a blank one; plus any
/// [`is_pseudo_model`]. `<synthetic>` is the one that matters: Claude Code stamps it
/// on records it injects ITSELF (a session-limit or auth notice), so it names no
/// model that answered anything, and it is the LAST assistant model in real
/// sessions — exactly where a naive "latest model" label would render it.
///
/// # The shape rule
///
/// After the optional [`MODEL_VENDOR_PREFIX`] is stripped, a VERSIONED id — a
/// lowercase family, a major version, an optional minor and an optional date,
/// joined by [`MODEL_ID_SEPARATOR`] (see [`MODEL_VERSION_MAX_DIGITS`] and
/// [`MODEL_DATE_DIGITS`] for the digit counts) — is written the way people say it:
/// the family capitalised, the version dotted, and the date after a SPACE
/// (`claude-opus-5-5` -> `Opus 5.5`, `claude-sonnet-5` -> `Sonnet 5`,
/// `claude-haiku-4-5-20251001` -> `Haiku 4.5 20251001`).
///
/// The date is KEPT, never cut: a truncated id reads back as a plausible WRONG
/// model. It follows a space rather than sitting in parentheses because the
/// quick-reply status already wraps its labels in ` (…)`, where a parenthesised
/// date would nest.
///
/// ANY OTHER shape keeps today's label — the id with only the prefix stripped —
/// rather than a guessed reformatting: a bare alias (`opus`), a legacy id that leads
/// with its version (`claude-3-5-sonnet-20241022` -> `3-5-sonnet-20241022`), and an
/// id with any part the rule does not recognise (`claude-opus-5-5[1m]` ->
/// `opus-5-5[1m]`). The rule reads what is left AFTER the optional strip, so an
/// un-prefixed `sonnet-5` spells `Sonnet 5`, exactly as its prefixed twin does.
///
/// # Two surfaces, one rule
///
/// `pub(crate)` rather than private because it now answers for BOTH places a model
/// id reaches the screen: the DIM preview marker here, and the quick-reply
/// completion status built from `modelUsage`
/// ([`crate::send::status_for_send`]). Those two channels exist to be COMPARED —
/// what the transcript recorded against what the send reported — so they must
/// spell and suppress identically or a difference in spelling would read as a
/// difference in model. Hence one owner, exported, rather than a sibling copy.
#[must_use]
pub(crate) fn model_label(model: Option<&str>) -> Option<String> {
    let id = model?.trim();
    if id.is_empty() || is_pseudo_model(id) {
        return None;
    }
    let id = id.strip_prefix(MODEL_VENDOR_PREFIX).unwrap_or(id);
    // A bare prefix and nothing else is malformed; render no annotation rather
    // than an empty ` · `.
    if id.is_empty() {
        return None;
    }
    Some(versioned_model_label(id).unwrap_or_else(|| id.to_string()))
}

/// One DIM ` · <text>` marker annotation. ALL FOUR annotations — the bound-agent
/// handle, the answering-model label, the effort level and the per-message
/// timestamp — render through this ONE builder, so they share a single ` · `
/// separator convention and DIM style and cannot drift apart (DRY).
fn annotation_span(text: &str) -> Span<'static> {
    Span::styled(format!(" \u{b7} {text}"), marker_style())
}

/// Build a turn-marker line, appending — in order — a DIM `@agent` handle (when a
/// non-default `agent` is in effect), a DIM answering-model label (when THIS record
/// carries a showable [`record_model`]), a DIM effort level (when THIS record carries
/// a showable [`record_effort`]), then a DIM per-message timestamp annotation (e.g.
/// ` · 14:23`, when THIS record carries a parseable RFC 3339 `timestamp`), so a bound
/// assistant turn reads `● claude · @lead · Opus 5.5 · xhigh · 12:55`.
///
/// The marker span keeps its own (bold) style unchanged; only the trailing
/// annotations are DIM. FAIL-SOFT: a missing or unparseable timestamp renders the
/// marker with no timestamp annotation and leaves `prev_day` untouched; a suppressed
/// or absent agent renders no handle; a suppressed or absent model renders no label;
/// a missing or suppressed effort renders no effort span (never an empty ` · `).
/// On a timestamp success `prev_day` advances to this record's day so the next
/// annotated turn can detect a rollover.
fn marker_line_with_time(
    marker: String,
    style: Style,
    agent: Option<&str>,
    record: &Value,
    prev_day: &mut Option<Date>,
) -> Line<'static> {
    let mut spans = vec![Span::styled(marker, style)];
    if let Some(handle) = agent_handle(agent) {
        spans.push(annotation_span(&handle));
    }
    if let Some(label) = model_label(record_model(record)) {
        spans.push(annotation_span(&label));
    }
    if let Some(effort) = record_effort(record) {
        spans.push(annotation_span(&effort));
    }
    if let Some(ts) = record_timestamp(record) {
        let annotation = timestamp_annotation(ts, *prev_day);
        *prev_day = Some(ts.date());
        spans.push(annotation_span(&annotation));
    }
    Line::from(spans)
}

/// A record's own `message.model` — the model that ANSWERED this turn, and the ONLY
/// on-disk evidence of it (no `model` RECORD type exists, so a session's model is
/// never persisted as a file-level fact). Read from the record being rendered, which
/// is what makes the label POSITIONAL for free: a session that changes model mid-file
/// labels each turn with ITS OWN model, and no late turn can relabel an earlier one.
/// In practice only `assistant` records carry the field.
///
/// FAIL-SOFT: absent / null / non-string all read as `None`, which is the NORMAL
/// case — a fifth of real sessions carry no model at all — never an error state.
fn record_model(record: &Value) -> Option<&str> {
    record
        .get("message")
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
}

/// The [`model_label`] of the model `record` ANSWERED with, when it is a record
/// `claude` would restore a session's model from on a `-r` launch without
/// `--model` — else `None`.
///
/// Mirrors the rule `docs/agents/CLAUDE_CLI.md` records for claude 2.1.282
/// (`restoreModelFromSession`): an `assistant` record that is not an `isMeta`
/// injection (the SAME [`label::is_meta`] predicate the parser uses) and
/// whose `message.model` names a model — never a pseudo-model like `<synthetic>`,
/// which [`model_label`] suppresses, and never a blank one. [`render_stream`]
/// keeps the LAST such record's answer as [`RenderedPreview::last_model`], in the
/// session's own transcript only ([`RenderMode`]).
///
/// Built from the existing [`record_model`] / [`model_label`] pair rather than a
/// second reading of the id, so the reply box names the model exactly as the turn
/// markers spell it. PURE — see the unit test.
fn restorable_model(record: &Value) -> Option<String> {
    let assistant = record.get("type").and_then(Value::as_str) == Some("assistant");
    if !assistant || label::is_meta(record) {
        return None;
    }
    model_label(record_model(record))
}

/// The model [`restorable_model`] names and the effort ([`record_effort`]) the SAME
/// record ran it at, or `None` when the record restores no model.
///
/// ONE record answers both, so a compose box can name the level the session's last
/// turn ran at beside its model, and no earlier turn's effort can survive a later
/// turn that recorded none. The effort is not checked here; see
/// [`RenderedPreview::last_effort`]. PURE — see the unit test.
fn restorable_turn(record: &Value) -> Option<(String, Option<String>)> {
    restorable_model(record).map(|label| (label, record_effort(record)))
}

/// The EFFORT level a record's turn ran at (`xhigh`, `max`, …), or `None` when it
/// names none worth showing. The marker renders it as the bare level, between the
/// model label and the timestamp (see [`marker_line_with_time`]).
///
/// It comes from two TOP-LEVEL keys, siblings of `message` rather than inside it:
/// `perTurnEffort` FIRST, then `effort`. That order follows how the Claude Code binary
/// resolves a turn's effort, NOT observed data: no record in the measured store
/// carries two different values, so the data could not have decided it. An UNUSABLE
/// `perTurnEffort` falls through to `effort` rather than ending the search, because a
/// `null` one beside a string `effort` is an ordinary on-disk shape.
///
/// A PSEUDO-model record ([`is_pseudo_model`], i.e. `<synthetic>`) shows no effort
/// even when it records one: Claude Code injected that turn itself, so no model ran
/// it at any effort. A record with NO model still shows its effort.
///
/// FAIL-SOFT: absent / null / non-string / blank read as `None`, through the same
/// [`trimmed_field`] the agent records use. Otherwise the value is returned as
/// WRITTEN, trimmed but never re-cased, mapped or suffixed. POSITIONAL like the
/// model: it sits on the record being rendered, so no threading is needed. PURE —
/// see the unit test.
fn record_effort(record: &Value) -> Option<String> {
    if record_model(record).is_some_and(is_pseudo_model) {
        return None;
    }
    trimmed_field(record, "perTurnEffort").or_else(|| trimmed_field(record, "effort"))
}

/// Parse a record's own `timestamp` field as RFC 3339 (the same parser the store
/// uses), or `None` when it is absent or unparseable.
fn record_timestamp(record: &Value) -> Option<OffsetDateTime> {
    let raw = record.get("timestamp").and_then(Value::as_str)?;
    OffsetDateTime::parse(raw, &Rfc3339).ok()
}

/// The compact per-message timestamp: `HH:MM` when the day matches `prev_day`,
/// else `MM-DD HH:MM`. The first annotated turn (`prev_day` is `None`) also
/// shows `MM-DD HH:MM`, since there is no prior day to compare against. Offset
/// fields are rendered as-is — no timezone conversion, matching
/// `view.rs::short_time`. The subagent view's title states a launch time through
/// it too (`view::subagent_title`), so the two never write a time two ways.
#[must_use]
pub fn timestamp_annotation(ts: OffsetDateTime, prev_day: Option<Date>) -> String {
    if prev_day == Some(ts.date()) {
        format!("{:02}:{:02}", ts.hour(), ts.minute())
    } else {
        format!(
            "{:02}-{:02} {:02}:{:02}",
            u8::from(ts.month()),
            ts.day(),
            ts.hour(),
            ts.minute()
        )
    }
}

// --- peer message node --------------------------------------------------------
//
// Another Claude session's message — a subagent's hand-back, or a forked
// sibling's note — arrives as an ordinary `type:"user"` record carrying a
// record-level `origin` object, and its `message.content` is a
// `<agent-message from="…">` text frame (~95 wrapped rows at the median).
// Rendered as-is that is two defects at once: unreadable frame noise, and a
// MISLABEL, since `▶ you` attributes a subagent's report to the person reading
// it. This section collapses such a record to a ONE-LINE node instead.
//
// MEMBERSHIP IS DECIDED STRUCTURALLY, FROM `origin` ALONE. The frame text is
// never parsed, and the reason is the whole safety argument for this feature:
//
//   NEVER parse the `<agent-message …>` text frame. It appears verbatim inside
//   quoted prose and inside tool payloads, so a text-level match would collapse
//   legitimate content. `origin` is structural and cannot be forged by content.
//
// A quoted transcript inside a fenced code block carries every cue a text
// matcher would key on — the opener, the `from="…"` attribute, the harness
// preamble — and collapsing it would DISCARD what the user is quoting. Only the
// record-level `origin` object says who actually sent the record, and content
// cannot write it. The `sess-frame-text-1` fixture is that case, and it must
// keep rendering as an ordinary `▶ you` turn forever.
//
// The gate itself — `label::peer_origin` — lives in `store::label`, beside the
// `isMeta` read it has to agree with: every hand-back carries `isMeta` too, and
// the injected-context check (`label::is_injected`) refuses a peer record by
// asking this very gate.

/// The fixed harness boilerplate that introduces a subagent hand-back ends with
/// this sentence, so everything up to and including it is preamble rather than
/// report. 134 of the 136 body-bearing peer records in the live store carry it
/// verbatim; the 2 that do not are genuine cross-session peer messages with no
/// preamble at all, which is why [`strip_handback_preamble`] fails soft.
const HANDBACK_PREAMBLE_MARKER: &str = "The report follows:";

/// Drop the harness preamble from a hand-back body: everything up to and
/// INCLUDING [`HANDBACK_PREAMBLE_MARKER`], plus the newline(s) that separate it
/// from the report (the live shape is exactly ONE `\n`), so the expanded node
/// opens on the report's first line rather than on a blank one.
///
/// FAIL-SOFT: a body with no marker is returned UNCHANGED — that is the shape of
/// a peer message that is not a hand-back at all. PURE — see the unit test.
fn strip_handback_preamble(body: &str) -> &str {
    match body.find(HANDBACK_PREAMBLE_MARKER) {
        Some(at) => body[at + HANDBACK_PREAMBLE_MARKER.len()..].trim_start_matches('\n'),
        None => body,
    }
}

/// Remove the common leading-SPACE prefix from every line of `body`, but ONLY
/// when one is shared; otherwise return the body untouched.
///
/// The harness indents every line of a hand-back report by two spaces, uniformly,
/// in all 134 marker-bearing bodies. Two spaces sit below markdown's four-space
/// code-block threshold so the report does not become a code block, but they DO
/// perturb list parsing — which is why this dedents rather than leaving it.
///
/// A WHITESPACE-ONLY line does NOT vote on the prefix. That is a deliberate
/// decision about real data: the harness writes a blank report line as two spaces
/// (`"  "`), which happens to agree, but a single stray line indented one space —
/// or trimmed to `""` by some writer — must not veto the dedent for the whole
/// report. Such lines are emitted empty instead. Fail-soft by construction: with
/// no shared prefix (a flush-left body, a tab-indented one) nothing is removed.
/// PURE — see the unit test.
fn dedent_uniformly(body: &str) -> Cow<'_, str> {
    let prefix = body.lines().filter_map(line_indent).min().unwrap_or(0);
    if prefix == 0 {
        return Cow::Borrowed(body);
    }
    // Every counted char is a one-byte ASCII space, so slicing at `prefix` can
    // never land inside a multi-byte char; a shorter whitespace-only line has no
    // prefix to strip and collapses to empty.
    let dedented: Vec<&str> = body
        .lines()
        .map(|line| line.get(prefix..).unwrap_or(""))
        .collect();
    Cow::Owned(dedented.join("\n"))
}

/// A line's leading-SPACE count, or `None` when the line has no non-whitespace
/// content and therefore does not vote on the common prefix (see
/// [`dedent_uniformly`]).
fn line_indent(line: &str) -> Option<usize> {
    if line.trim().is_empty() {
        return None;
    }
    Some(line.len() - line.trim_start_matches(' ').len())
}

/// The generic sender label for a peer message whose `from` is NOT an agent stem.
/// Says what is structurally known — another session sent this — without claiming
/// a handle the value cannot back.
const PEER_SESSION_LABEL: &str = "a peer session";

/// Length of an agent stem (`a03505fe4b1c2d3e0`): 17 lowercase hex chars. The
/// shape [`is_agent_stem`] admits, named because the number is the whole test.
const PEER_STEM_LEN: usize = 17;

/// The collapsed node's SENDER segment: `@{from}` when `from` is stem-shaped,
/// else [`PEER_SESSION_LABEL`].
///
/// This mirrors [`agent_handle`]'s refusal precedent and exists for the same
/// reason: a value that is not a handle must never be RENDERED as one. Measured,
/// 134 of 136 `origin.from` values are agent stems and 2 are not — an agent TYPE
/// name (`general-purpose`) and a unix socket path
/// (`uds:/tmp/cc-socks/10523.sock`) — so `@uds:/tmp/cc-socks/10523.sock` is a
/// real line this would otherwise draw, not a hypothetical one.
///
/// The branch is on the SENDER'S SHAPE, never on `origin.kind`: under the
/// body-requiring gate in [`label::peer_origin`] no `kind:"human"` record can
/// reach here at all (0 of ~221 carry `from` or `body`), so keying the label on
/// the kind would put the decision on a discriminator that never varies.
/// PURE — see the unit test.
fn peer_label(from: &str) -> String {
    if is_agent_stem(from) {
        format!("@{from}")
    } else {
        PEER_SESSION_LABEL.to_string()
    }
}

/// Is `from` shaped like an agent stem — exactly [`PEER_STEM_LEN`] LOWERCASE hex
/// chars? Every stem observed in the store also begins with `a`, but that is not
/// required here: `a` is itself a hex digit, so the length and the alphabet
/// already refuse every non-stem sender the store holds, and pinning a leading
/// letter would refuse a legitimate stem minted with another one.
fn is_agent_stem(from: &str) -> bool {
    from.len() == PEER_STEM_LEN && from.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Trailing affordance on a COLLAPSED node: the body is one click away.
const PEER_EXPAND_AFFORDANCE: &str = "(click to expand)";
/// Trailing affordance on an EXPANDED node — the same click closes it again, so
/// the line says so rather than leaving the second click undiscoverable.
const PEER_COLLAPSE_AFFORDANCE: &str = "(click to collapse)";

/// How a fold node — a peer message or an injected-context node — renders:
/// whether its body shows, and whether a click can change that. Three states
/// rather than a bool, because the third one is real — see
/// [`PeerFold::Unfoldable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerFold {
    /// Foldable and closed: header only, offering to expand.
    Collapsed,
    /// Foldable and open: header plus body, offering to collapse.
    Expanded,
    /// NOT foldable: the node has no fold key — a peer record with no
    /// `origin.from`, an injected record with no `uuid` — so nothing can toggle
    /// it. It therefore renders OPEN, with no affordance text and no
    /// [`FoldRegion`].
    ///
    /// The alternative — treat a keyless node as collapsed — would draw a closed
    /// node with no clickable region, putting its body permanently out of reach.
    /// That is a UI DATA-LOSS bug, and one cheap branch is the right price to
    /// avoid it. The gate in [`label::peer_origin`] is exactly `type:"user"` +
    /// `origin.kind:"peer"` + a non-empty `origin.body` and deliberately does NOT
    /// require `from`; widening it to require `from` would drop such a record's
    /// body instead of showing it, which is the same loss by another route. The
    /// injected node takes the same branch rather than requiring a `uuid`, for the
    /// same reason. No record in the store takes this branch today.
    Unfoldable,
}

impl PeerFold {
    /// Does the node's body render beneath the header?
    fn shows_body(self) -> bool {
        !matches!(self, PeerFold::Collapsed)
    }

    /// The trailing affordance text, or `None` when no click can change the
    /// node's shape — promising a click that does nothing would be a lie.
    fn affordance(self) -> Option<&'static str> {
        match self {
            PeerFold::Collapsed => Some(PEER_EXPAND_AFFORDANCE),
            PeerFold::Expanded => Some(PEER_COLLAPSE_AFFORDANCE),
            PeerFold::Unfoldable => None,
        }
    }
}

/// Which shape a fold node renders in, from its fold key (`None` when it has
/// none) and the set of open fold keys. PURE — see the unit test.
fn peer_fold(from: Option<&str>, expanded: &HashSet<&str>) -> PeerFold {
    match from {
        None => PeerFold::Unfoldable,
        Some(key) if expanded.contains(key) => PeerFold::Expanded,
        Some(_) => PeerFold::Collapsed,
    }
}

/// Where a fold node's header sits INSIDE its own block: `[blank, header,
/// body…]`, the same shape every other turn renders, so index 1 is the header and
/// index 0 is the blank separator above it. Named because the off-by-one is
/// silent — a [`FoldRegion`] pointing at the blank would make every click miss by
/// one row.
///
/// BOTH fold node kinds put their header here, and nothing ever renders ABOVE it:
/// opening a node only appends body lines BELOW the header, and no other node
/// shares its key, which is what lets `tui::app`'s `fold_scroll_delta` hold a
/// clicked node on its screen row.
const PEER_HEADER_BLOCK_ROW: usize = 1;

/// Render a peer message as a fold node: a blank separator, the one-line header,
/// and — unless the node is collapsed — the message body beneath it.
///
/// The body is the structural `origin.body`, preamble-stripped and dedented, run
/// through the SAME [`collapse_body_collect`] pass every other turn body
/// takes, so a peer report wraps exactly like a `▶ you` turn and keeps every style
/// that pass gives it — then [`recede_fold_body`] dims it as a whole, so the open
/// report reads as set apart from the turns around it. Its link regions are
/// block-relative and are rebased past the lines that lead the node.
///
/// Returns the node as a [`Block`] with its [`FoldRegion`] — one per node that HAS a
/// fold key, none for an [`Unfoldable`] one — and the body's [`CellRegion`]s,
/// rebased by the same offset. The body is not indented, only dimmed
/// ([`recede_fold_body`] restyles spans and moves no column), so a region's columns
/// are the drawn cell's. A COLLAPSED node draws no body and so records none. PURE:
/// `expanded` is read, never written.
///
/// [`Unfoldable`]: PeerFold::Unfoldable
fn peer_node_lines(
    origin: &PeerOrigin<'_>,
    expanded: &HashSet<&str>,
    record: &Value,
    prev_day: &mut Option<Date>,
    width: usize,
) -> Block {
    let fold = peer_fold(origin.from(), expanded);
    let header = peer_header_line(origin.from().unwrap_or_default(), fold, record, prev_day);
    // The whole header line is the click target, so a reader need not hit the
    // affordance text exactly. `from` is `None` for precisely the `Unfoldable`
    // case, so a keyless node gets NO region — see `PeerFold::Unfoldable`.
    let folds: Vec<FoldRegion> = origin
        .from()
        .map(|key| FoldRegion {
            content_row: PEER_HEADER_BLOCK_ROW,
            col_start: 0,
            col_end: line_display_width(&header),
            key: key.to_string(),
        })
        .into_iter()
        .collect();

    let mut lines = vec![Line::from(""), header];
    if !fold.shows_body() {
        return Block {
            lines,
            folds,
            ..Block::default()
        };
    }
    // Body links and cells are relative to the body; rebase them past the blank +
    // header lines that lead the node, exactly as a `▶ you` turn rebases its own.
    let offset = lines.len();
    let body = dedent_uniformly(strip_handback_preamble(origin.body()));
    let (mut body_lines, body_links, body_cells) = collapse_body_collect(&body, width);
    recede_fold_body(&mut body_lines);
    lines.extend(body_lines);
    Block {
        lines,
        links: rebased(body_links, offset),
        folds,
        cells: rebased(body_cells, offset),
        ..Block::default()
    }
}

/// The node's one-line header: `◆ message from @a03505fe4b1c2d3e0 · 14:15 ·
/// (click to expand)`.
///
/// Built through [`marker_line_with_time`], so the node inherits the existing
/// per-message timestamp and day-rollover behaviour untouched. The sender segment
/// is fused into the MARKER text rather than passed as that builder's `agent`,
/// because [`agent_handle`] prefixes its own ` · ` separator and suppresses the
/// default handle — neither of which applies to a sender. The affordance then
/// rides [`annotation_span`], the module's ONE ` · <text>` convention, so the
/// three segments cannot drift apart in separator or style (DRY).
///
/// An [`Unfoldable`] node's header ends after the timestamp: it still reads
/// `◆ message from a peer session · 14:15`, but claims no click.
///
/// Carries NO size segment — no byte count, turn count or line count. A collapsed
/// node says WHO and WHEN, and what a click will do.
///
/// [`Unfoldable`]: PeerFold::Unfoldable
fn peer_header_line(
    from: &str,
    fold: PeerFold,
    record: &Value,
    prev_day: &mut Option<Date>,
) -> Line<'static> {
    let marker = format!("{PEER_MARKER} {}", peer_label(from));
    let mut line = marker_line_with_time(marker, peer_style(), None, record, prev_day);
    if let Some(affordance) = fold.affordance() {
        line.spans.push(annotation_span(affordance));
    }
    line
}

// --- injected-context node ------------------------------------------------------
//
// Claude Code writes context into the session on the user's behalf as ordinary
// `type:"user"` records marked `isMeta`: the expanded body of a skill or prompt
// command (thousands of rows each, and every `/cr-review` carries the same one),
// a local command's caveat, a "continue from where you left off" notice. Drawn as
// a `▶ you` turn that is a MISLABEL — nobody typed it — and, for a skill body, a
// wall of instructions between the command the user did type and claude's reply.
// This section folds such a record to a ONE-LINE node, reusing the peer node's
// fold machinery (`PeerFold`, the header row, the affordances, one open set) and
// its receded open body (`recede_fold_body`).
//
// Membership is `label::is_injected` — the SAME check the content index and the
// label pick use, so the three cannot disagree about which records are
// instructions — and it is decided from the record-level `isMeta` alone, never
// from the text (a skill body opens with whatever its author wrote).

/// The injected node's marker (glyph + label). The glyph (`◇`, U+25C7) is the
/// HOLLOW sibling of the peer node's `◆`: both are records nobody in this session
/// typed, and the outline says this one is not even a message — it is context
/// Claude Code added.
const INJECTED_MARKER: &str = "\u{25c7} added by claude code";

/// The prefix an injected node's record `uuid` carries as a fold key, so the one
/// open set can hold both kinds of key without either ever standing for the
/// other (see [`FoldRegion`]).
const INJECTED_FOLD_KEY_PREFIX: &str = "injected:";

/// The fold key of an injected record: its `uuid` behind
/// [`INJECTED_FOLD_KEY_PREFIX`], or `None` when it carries no string `uuid` —
/// which renders the node [`PeerFold::Unfoldable`], i.e. OPEN.
///
/// Keyed on the `uuid` and on nothing else. The undocumented fields beside it
/// (`turnCompanion`, `sourceToolUseID`) are not on every body. A fork copies its
/// records uuid-for-uuid, so opening a node in one fork opens it in the others —
/// harmless, since the copies are the same text. PURE.
fn injected_fold_key(record: &Value) -> Option<String> {
    record
        .get("uuid")
        .and_then(Value::as_str)
        .map(|uuid| format!("{INJECTED_FOLD_KEY_PREFIX}{uuid}"))
}

/// `◇ added by claude code` node head: Magenta like the peer node's — the family
/// of "not this session's own turn" — but NOT bold, so the harness's own context
/// reads quieter than a message another agent sent. A NAMED ANSI color, so it
/// adapts to the terminal theme.
fn injected_style() -> Style {
    Style::default().fg(Color::Magenta)
}

/// Render an injected record as a fold node: a blank separator, the one-line
/// header (`◇ added by claude code · 08:05 · (click to expand)`), and — unless the
/// node is collapsed — its `text` beneath it, through the SAME
/// [`collapse_body_collect`] pass every other body takes.
///
/// The shape is the peer node's exactly: header on [`PEER_HEADER_BLOCK_ROW`], the
/// whole header line one [`FoldRegion`], none for an [`Unfoldable`] node, and the
/// three [`PeerFold`] states with their affordances. So is an open body's look: it
/// recedes through the same [`recede_fold_body`], while the header keeps
/// [`injected_style`].
///
/// An open node's body is ALSO returned as one [`UnindexedRows`] run: the content
/// index leaves injected records out, so the pane's search marks must too. Its
/// grid tables' [`CellRegion`]s are rebased as the peer node's are
/// ([`peer_node_lines`]); a collapsed node records none.
///
/// It returns no [`MarkerLine`], for the peer node's reason: the node is not a
/// turn, and its header's click affordance would be a promise the pinned row could
/// not keep, so [`render_record`] completes its [`Block`] with `None`.
///
/// PURE: `expanded` is read, never written.
///
/// [`Unfoldable`]: PeerFold::Unfoldable
fn injected_node_lines(
    text: &str,
    expanded: &HashSet<&str>,
    record: &Value,
    prev_day: &mut Option<Date>,
    width: usize,
) -> Block {
    let key = injected_fold_key(record);
    let fold = peer_fold(key.as_deref(), expanded);
    let mut header = marker_line_with_time(
        INJECTED_MARKER.to_string(),
        injected_style(),
        None,
        record,
        prev_day,
    );
    if let Some(affordance) = fold.affordance() {
        header.spans.push(annotation_span(affordance));
    }
    let folds: Vec<FoldRegion> = key
        .map(|key| FoldRegion {
            content_row: PEER_HEADER_BLOCK_ROW,
            col_start: 0,
            col_end: line_display_width(&header),
            key,
        })
        .into_iter()
        .collect();

    let mut lines = vec![Line::from(""), header];
    if !fold.shows_body() {
        return Block {
            lines,
            folds,
            ..Block::default()
        };
    }
    let offset = lines.len();
    let (mut body_lines, body_links, body_cells) = collapse_body_collect(text, width);
    recede_fold_body(&mut body_lines);
    let unindexed = vec![UnindexedRows {
        content_row: offset,
        len: body_lines.len(),
    }];
    lines.extend(body_lines);
    Block {
        lines,
        links: rebased(body_links, offset),
        folds,
        unindexed,
        cells: rebased(body_cells, offset),
        ..Block::default()
    }
}

// --- delegation line -------------------------------------------------------------
//
// An assistant `tool_use` block that launched a subagent is drawn as a one-line
// delegation line in place of its `[tool_use: …]` marker: `◆ delegated to
// @parser-auditor · Audit the parser · (click to view)`. A launch is one when its
// `id` joins a subagent meta file (`store::subagents`), which claude writes only
// for an agent that really started. The join is on the id ALONE and never on the
// tool name: both `Agent` and `Task` launch subagents in real data. A miss, or a
// block with no `id`, keeps the plain marker, so every failure of the join is
// fail-soft.
//
// The line is NOT a fold node: it opens nothing in place. Its click target is a
// `SubagentRegion` naming the subagent, and the app answers a click on it by
// switching the whole pane to that subagent's transcript (`render_subagent`).

/// The delegation line's marker (glyph + label). It wears the peer node's `◆`
/// because both name another agent of this session — the launch of a subagent and
/// its hand-back — and the text names the direction: this session delegated to
/// the agent, where the hand-back is a message from it.
const DELEGATION_MARKER: &str = "\u{25c6} delegated to";

/// The indent an assistant turn draws its non-text blocks at — the
/// `[tool_use: …]`, `[tool_result]` and `[thinking]` markers, and the delegation
/// line that replaces a launch's marker — so they read as part of the
/// `● claude` turn above them.
const IN_TURN_INDENT: &str = "  ";

/// Where a delegation line sits inside its own block: FIRST. It is drawn where
/// the one marker line it replaces would be, with no blank separator, so it costs
/// exactly the line the marker did.
const DELEGATION_HEADER_BLOCK_ROW: usize = 0;

/// The trailing affordance on a delegation line: a click switches the pane to the
/// subagent's transcript. Not the fold nodes' `(click to expand)`, because nothing
/// opens where the line sits.
const DELEGATION_VIEW_AFFORDANCE: &str = "(click to view)";

/// What a delegation line says of a subagent that FAILED, ahead of the
/// affordance: `· failed`, in [`FAILED_COLOR`].
const DELEGATION_FAILED: &str = "failed";

/// The color that says "this failed": a failed background task's or failed turn's
/// row marker and banner, the session title's `N failed`, the subagent view title's `failed` and
/// a delegation line's `· failed` alike, so every surface reads as one fact.
///
/// `Red`: the board's one accent for "this wants you". A NAMED ANSI color, never
/// RGB (TERMINAL-SAFE STYLING). `tui::view` names it `FAILED_TASK_COLOR`.
pub const FAILED_COLOR: Color = Color::Red;

/// The subagent the `tool_use` block `block` launched, when its `id` joins a meta
/// file in `index`. The block's `name` is never read.
fn delegated_meta<'i>(block: &Value, index: &'i SubagentIndex) -> Option<&'i SubagentMeta> {
    index.lookup(block.get("id").and_then(Value::as_str)?)
}

/// The one line the subagent view draws when the subagent's transcript cannot be
/// opened, or holds no line a render can draw ([`render_subagent`]). Without it
/// such a click would switch to an empty pane, which reads as a render that never
/// happened.
const SUBAGENT_UNREADABLE: &str = "[subagent transcript unreadable]";

/// Render a launch that joined a meta file as a delegation line: the line itself
/// and its block-relative [`SubagentRegion`], which [`assistant_lines`] rebases
/// with the rest of the turn.
///
/// The line carries the [`IN_TURN_INDENT`], then [`DELEGATION_MARKER`] and the
/// agent's `@<agentType>` in [`peer_style`], then the meta's description, a
/// `failed` segment when `failed` ([`DELEGATION_FAILED`], in [`FAILED_COLOR`]) and
/// [`DELEGATION_VIEW_AFFORDANCE`] as DIM [`annotation_span`]s (the `failed`
/// segment is not dim). The description is
/// the delegating model's words, drawn VERBATIM as plain text: never through the
/// markdown or link pass, so a link it spells claims no [`LinkRegion`] on the row
/// a click switches from. It carries no timestamp: the `● claude` turn above it
/// has one.
///
/// The whole line is the click target, so a reader need not hit the affordance
/// text exactly. PURE.
fn delegation_node_lines(meta: &SubagentMeta, failed: bool) -> (Line<'static>, SubagentRegion) {
    let mut spans = vec![
        Span::raw(IN_TURN_INDENT),
        Span::styled(
            format!("{DELEGATION_MARKER} @{}", meta.agent_type),
            peer_style(),
        ),
    ];
    if let Some(description) = &meta.description {
        spans.push(annotation_span(description));
    }
    if failed {
        spans.push(Span::styled(
            format!(" \u{b7} {DELEGATION_FAILED}"),
            Style::default().fg(FAILED_COLOR),
        ));
    }
    spans.push(annotation_span(DELEGATION_VIEW_AFFORDANCE));
    let line = Line::from(spans);
    let region = SubagentRegion {
        content_row: DELEGATION_HEADER_BLOCK_ROW,
        col_start: 0,
        col_end: line_display_width(&line),
        agent_id: meta.agent_id.clone(),
        agent_type: meta.agent_type.clone(),
    };
    (line, region)
}

/// User `message.content` -> readable text (string, or text blocks joined with
/// newlines). Bash `utxt` (preview variant).
fn user_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Assistant `message.content` -> styled lines plus their link and subagent
/// regions: text blocks pass through the markdown pass; `tool_use` / `tool_result`
/// / `thinking` become DIM markers (kept verbatim, no links). Bash `atxt`, but the
/// markers are styled rather than inlined. A `tool_use` that joins a meta file in
/// the stream's index is a delegation line instead ([`delegation_node_lines`]).
/// Every region is block-relative; the caller rebases them all onto the turn by
/// one offset.
fn assistant_lines(
    content: &Value,
    stream: &StreamContext,
) -> (
    Vec<Line<'static>>,
    Vec<LinkRegion>,
    Vec<SubagentRegion>,
    Vec<CellRegion>,
) {
    let width = stream.width;
    match content {
        Value::String(s) => {
            let (lines, links, cells) = collapse_body_collect(s, width);
            (lines, links, Vec::new(), cells)
        }
        Value::Array(blocks) => {
            let mut lines: Vec<Line<'static>> = Vec::new();
            let mut links: Vec<LinkRegion> = Vec::new();
            let mut cells: Vec<CellRegion> = Vec::new();
            let mut subagent_regions: Vec<SubagentRegion> = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            let (text_lines, text_links, text_cells) =
                                collapse_body_collect(t, width);
                            links.extend(rebased(text_links, lines.len()));
                            cells.extend(rebased(text_cells, lines.len()));
                            lines.extend(text_lines);
                        }
                    }
                    Some("tool_use") => match delegated_meta(b, stream.index) {
                        Some(meta) => {
                            let (line, region) = delegation_node_lines(
                                meta,
                                stream.failed.contains(meta.agent_id.as_str()),
                            );
                            subagent_regions.extend(rebased(vec![region], lines.len()));
                            lines.push(line);
                        }
                        None => {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                            lines.push(marker_line(format!("{IN_TURN_INDENT}[tool_use: {name}]")));
                        }
                    },
                    Some("tool_result") => {
                        lines.push(marker_line(format!("{IN_TURN_INDENT}[tool_result]")));
                    }
                    Some("thinking") => {
                        lines.push(marker_line(format!("{IN_TURN_INDENT}[thinking]")))
                    }
                    _ => {}
                }
            }
            (lines, links, subagent_regions, cells)
        }
        _ => (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
    }
}

// --- color scheme (restrained, dark-terminal-safe named ANSI + modifiers) -----

/// Body text: the terminal's default foreground, so it reads on any theme.
fn base_style() -> Style {
    Style::default()
}

/// The `# summary` head and markdown headers: a bold heading accent.
fn summary_style() -> Style {
    Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD)
}

/// The `▶ you` user-turn marker (glyph + label). One source of truth for both the
/// real render ([`render_record`]) and the optimistic echo ([`pending_reply_turns`]),
/// so the two are byte-identical and the swap on disk-landing is seamless.
const YOU_MARKER: &str = "\u{25b6} you";
/// The marker a plain user turn renders under in a subagent's transcript
/// ([`RenderMode::Subagent`]), where [`YOU_MARKER`] would be a lie: the delegating
/// model wrote that brief, not the person reading the board. It is the mislabel
/// the peer node fixed for a hand-back, here for the message that went the other
/// way. The glyph stays `▶`, since the turn still opens the conversation it leads.
const SUBAGENT_PROMPT_MARKER: &str = "\u{25b6} prompt";
/// The `● claude` assistant-turn marker (glyph + label); see [`YOU_MARKER`].
const CLAUDE_MARKER: &str = "\u{25cf} claude";
/// The `◆ message from` peer-message node marker (glyph + label), leading the
/// collapsed line another session's message renders as (see [`peer_node_lines`]).
///
/// The glyph (`◆`, U+25C6) is deliberately DISTINCT from both turn markers — `▶`
/// (U+25B6) `you` and `●` (U+25CF) `claude` — because the node is neither: nobody
/// in this session typed it and claude did not answer it. It is a filled shape
/// like the other two so the three read as one family of turn heads.
const PEER_MARKER: &str = "\u{25c6} message from";

/// `▶ you` turn separator.
fn you_style() -> Style {
    Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD)
}

/// `● claude` turn separator.
fn claude_style() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// `◆ message from` peer-message node head.
///
/// Magenta + BOLD: a NAMED ANSI color, so it adapts to the terminal theme like
/// its `you` (Green) and `claude` (Cyan) siblings, and distinct from both so the
/// node cannot be misread as either end of this session's own conversation.
fn peer_style() -> Style {
    Style::default()
        .fg(Color::Magenta)
        .add_modifier(Modifier::BOLD)
}

/// The modifier an OPEN fold node's BODY — a peer message ([`peer_node_lines`]) or
/// injected context ([`injected_node_lines`]) — is drawn in, on every span.
///
/// Neither body is this session's own conversation — nobody at this keyboard typed
/// it and claude did not answer with it — so it RECEDES, and the `▶ you` /
/// `● claude` turns around it keep the reader's eye: an open hand-back report or
/// skill body reads as set apart from the text flow rather than as more of it. DIM
/// rather than a color because it has to COMPOSE onto the body: every style the
/// markdown pass gave it (bold, italic, code, a link's underline, a list bullet, a
/// table rule) survives and only the intensity drops — the restraint the preview's
/// code, quotes and markers already use, and nothing a light terminal theme can
/// erase.
///
/// The body ONLY. The node's header — its title — keeps its own full-intensity
/// style ([`peer_style`], [`injected_style`]), so the line a reader scans for and
/// clicks to fold never fades along with the content it opens. ONE constant for
/// both kinds, so their bodies cannot drift apart.
const FOLD_NODE_MODIFIER: Modifier = Modifier::DIM;

/// Recede an OPEN fold node's body: compose [`FOLD_NODE_MODIFIER`] onto every
/// span's existing style — never replacing it — so the markdown pass's styling
/// survives and only the intensity drops.
///
/// Style only: no span's text changes, so no line's display width or wrap can
/// move, and the body's link regions, the node's fold region and an injected
/// body's unindexed run keep the rows and columns they were computed at.
fn recede_fold_body(lines: &mut [Line<'static>]) {
    for span in lines.iter_mut().flat_map(|line| line.spans.iter_mut()) {
        span.style = span.style.add_modifier(FOLD_NODE_MODIFIER);
    }
}

/// Secondary markers (`[tool_use: ...]` / `[tool_result]` / `[thinking]`).
fn marker_style() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// Inline and fenced code: DIM so it reads as code without a fixed color.
fn code_style() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// Blockquotes: dim + italic, with a leading rule.
fn quote_style() -> Style {
    Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC)
}

/// Markdown header line style; the top level is additionally underlined.
fn header_style(level: usize) -> Style {
    let s = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    if level <= 1 {
        s.add_modifier(Modifier::UNDERLINED)
    } else {
        s
    }
}

/// A CLICKABLE link's visible label — a `[label](url)` or a bare `http(s)://`
/// autolink ([`parse_inline_collect`]): `LightBlue` + ITALIC + UNDERLINED.
///
/// The color is blue because blue is the conventional link hue, and it is the
/// NAMED ANSI bright blue so the user's theme picks the exact shade — hardcoded RGB
/// would be wrong on every other theme and is forbidden (TERMINAL-SAFE STYLING).
/// Bright rather than ANSI 4 `Blue`, which many dark palettes draw too dark to read
/// against their background; the bright variant stays readable there and still
/// holds up on a light theme.
///
/// The ITALIC and the UNDERLINE echo how terminals such as JetBrains' mark a url
/// they auto-detect, so a label reads as the kind of thing a user already clicks in
/// their terminal. The UNDERLINE also stays because the preview's hit-test tests
/// locate a drawn link label by it.
///
/// No other style in this pane wears `LightBlue` — Yellow is a heading, Green
/// `you`, Cyan `claude`, Magenta a fold node's header — so a link is still told
/// apart from an H1, which is underlined too. (The session LIST's search-match
/// highlight shares the hue, but it sits in the other pane and is BOLD, never italic
/// or underlined.) A link INSIDE a DIM run (a blockquote) keeps that DIM on top of
/// the blue, so a terminal that honors DIM draws it a fainter blue than a link in
/// prose — still blue, italic and underlined, and quiet in step with the quote
/// around it; that is the price of letting the enclosing run's modifiers survive on
/// the label.
///
/// PATCHED onto the enclosing run's style (`base.patch(link_style())`), so a link
/// inside `**bold**` or a blockquote keeps that run's modifiers and adds only the
/// link's color, italic and underline. Worn only where a click can land:
/// [`LinkRender`] is the one place that decides, and a link whose region is never
/// recorded (a table in its RECORD layout) is drawn [`LinkRender::Inert`] instead.
/// It is a rendering decision, never an identity: a click resolves through the
/// recorded [`LinkRegion`], not through this style (see [`WrapCell`]).
pub(crate) fn link_style() -> Style {
    Style::default()
        .fg(Color::LightBlue)
        .add_modifier(Modifier::ITALIC | Modifier::UNDERLINED)
}

/// Whether [`parse_inline_collect`] draws a link LOOKING like one — the ONE switch
/// between a label in [`link_style`] and the same label in its enclosing run's own
/// style.
///
/// It changes STYLE alone. The visible text (a label with its url hidden, the url
/// for an empty label, a bare autolink's url) and the [`InlineLink`] columns are
/// identical under both variants, so a caller's choice can never move a width, a
/// wrap, or a region. What it keeps is the promise that NOTHING LOOKS CLICKABLE
/// THAT IS NOT: a click on a label with no recorded region resolves to no link and
/// writes nothing to the status line, so a label styled as a link there would
/// promise a click that lands silently. The caller picks by whether its regions
/// reach the pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkRender {
    /// Patch [`link_style`] over the run. The prose branches and GRID table cells,
    /// whose regions are recorded and answer a click.
    Clickable,
    /// Leave the label in the run's own style — its bold/italic/quote kept, no link
    /// color, italic or underline added. The RECORD table layout, which records no
    /// regions (see [`TABLE_MIN_COL_WIDTH`]).
    Inert,
}

impl LinkRender {
    /// The style a link's visible label is drawn in, over the enclosing run `base`.
    fn label_style(self, base: Style) -> Style {
        match self {
            Self::Clickable => base.patch(link_style()),
            Self::Inert => base,
        }
    }
}

/// GFM table borders/separators (the `│` column rules and the `─┼─` separator
/// row): DIM box-drawing, so they frame the table without a fixed RGB color —
/// dark-terminal-safe, matching `code_style`/`marker_style`.
fn table_border_style() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// The `Header: ` label of a stacked record in the narrow-pane table fallback:
/// DIM, so the label recedes and the VALUE beside it reads as the content. The
/// grid says which column a cell is in with position; without a grid the label
/// has to say it in words, and dimming is what stops those words drowning the
/// data. Same restraint (a `Modifier`, no fixed color) as the borders above.
fn record_label_style() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// A single DIM marker line.
fn marker_line(text: String) -> Line<'static> {
    Line::from(Span::styled(text, marker_style()))
}

// --- control-wrapper collapse -------------------------------------------------
//
// Claude Code wraps control content (slash-command turns, injected reminders,
// local command output, task notifications, persisted output) in a fixed set of
// PAIRED pseudo-tags. Rendered raw, they dump ugly `<tag>…</tag>` noise into the
// preview. This pre-pass runs BEFORE the markdown pass and collapses ONLY those
// KNOWN wrappers to the existing dim-marker convention; everything else is left
// literal.
//
// The PARSE lives in `store::command` (allowlist, segments, the `/name args`
// normalisation), shared with the content index and the row label so the three
// read a command identically; this section only DRAWS its segments.

/// Glyph for a collapsed slash-command turn (`▷`, U+25B7) — deliberately DISTINCT
/// from the `▶` (U+25B6) `you` turn marker so a command reads as its own thing.
const COMMAND_GLYPH: &str = "\u{25b7}";

/// Text-only view over [`collapse_body_collect`] (regions discarded), used by the
/// transcript-shape tests. Runtime code calls the `_collect` variant directly so it
/// also gets the regions.
#[cfg(test)]
fn collapse_body_lines(body: &str, width: usize) -> Vec<Line<'static>> {
    collapse_body_collect(body, width).0
}

/// Render a body as styled lines plus the block-relative [`LinkRegion`]s found in
/// its literal (markdown) segments and the [`CellRegion`]s of their grid tables.
/// Marker and command segments carry neither. Each segment's regions are rebased
/// onto the growing block.
///
/// The ONE body pass: a user or assistant turn, an open peer node and an open
/// injected node all draw through it, so a table behaves the same in each.
fn collapse_body_collect(
    body: &str,
    width: usize,
) -> (Vec<Line<'static>>, Vec<LinkRegion>, Vec<CellRegion>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut links: Vec<LinkRegion> = Vec::new();
    let mut cells: Vec<CellRegion> = Vec::new();
    for seg in collapse_control_wrappers(body) {
        match seg {
            Segment::Literal(text) => {
                let (seg_lines, seg_links, seg_cells) = markdown_body_collect(&text, width);
                links.extend(rebased(seg_links, lines.len()));
                cells.extend(rebased(seg_cells, lines.len()));
                lines.extend(seg_lines);
            }
            Segment::Marker { label, .. } => lines.push(marker_line(label.to_string())),
            Segment::Command { name, args } => {
                if let Some(line) = command_line(name.as_deref(), &args) {
                    lines.push(line);
                }
            }
        }
    }
    (lines, links, cells)
}

/// Render a collapsed slash-command turn as a single `▷ /name args` DIM marker —
/// the shared [`command::command_text`] behind [`COMMAND_GLYPH`], so the line
/// reads exactly what the content index and the row label hold for the same
/// command. A group with no usable name (a bare `command-message` echo) renders
/// nothing.
fn command_line(name: Option<&str>, args: &str) -> Option<Line<'static>> {
    let text = command::command_text(name, args)?;
    Some(marker_line(format!("{COMMAND_GLYPH} {text}")))
}

// --- minimal markdown pass ----------------------------------------------------

/// Text-only view over [`markdown_body_lines_collect`] (link regions discarded),
/// used by the markdown/table tests. Runtime code calls
/// [`markdown_body_collect`] directly so it also gets the regions.
#[cfg(test)]
fn markdown_body_lines(body: &str, width: usize) -> Vec<Line<'static>> {
    markdown_body_lines_collect(body, width).0
}

/// [`markdown_body_collect`] without the [`CellRegion`]s: what the link tests read.
#[cfg(test)]
fn markdown_body_lines_collect(body: &str, width: usize) -> (Vec<Line<'static>>, Vec<LinkRegion>) {
    let (lines, links, _) = markdown_body_collect(body, width);
    (lines, links)
}

/// Convert an inline run's [`InlineLink`]s into [`LinkRegion`]s on line
/// `content_row`, shifting their columns past the line's `prefix_width` (a list
/// bullet, blockquote rule, or ordered-item number) so the recorded columns match
/// where the label actually renders.
///
/// A ZERO-WIDTH region is DROPPED — the guard the GRID table path already applies
/// at both of its ends ([`link_tagged_cells`], [`cell_link_fragments`]), owed here
/// for the same reason. Such a region occupies no column, so there is nothing a
/// reader could aim at: it costs budget without being a plausible target. It
/// inflates the candidate COUNT that `view::probe_within_budget` multiplies while
/// contributing no bytes for that count to be multiplied against, and it can push a
/// line carrying a REAL link past the budget and downgrade a resolvable click to
/// `LinkProbe::Unresolvable`.
///
/// Dropping it is safe in the direction this module always fails. `view::link_at`
/// answers through `view::region_paints_cell`, which marks clusters via
/// `view::region_char_positions`, and THAT test (`col < col_end && col +
/// cluster_cols > col_start`) a cluster STRICTLY STRADDLING the two equal columns
/// would still satisfy — per-span and per-cluster widths need not agree, because
/// `unicode-width` is a contextual fold. So the claim here is not that such a
/// region decides nothing; it is that were a straddling cluster ever reachable,
/// dropping the region costs a MISSED CLICK and never a wrong url — the same
/// direction the budget's own abstention takes.
///
/// Filtered HERE, on the finished region, rather than at the parse in
/// [`match_link`], because the disqualifying property is zero DISPLAY WIDTH and not
/// an empty source label: `[\u{200B}](https://x)` has a label that is non-empty in
/// bytes and still renders to nothing, and only a width test catches both.
fn regions_from_inline(
    content_row: usize,
    prefix_width: usize,
    inline: Vec<InlineLink>,
) -> Vec<LinkRegion> {
    inline
        .into_iter()
        .filter(|l| l.col_end > l.col_start)
        .map(|l| LinkRegion {
            content_row,
            col_start: prefix_width + l.col_start,
            col_end: prefix_width + l.col_end,
            url: l.url,
            dirs: Vec::new(),
        })
        .collect()
}

/// Render a message BODY as styled lines PLUS the [`LinkRegion`]s for every
/// rendered link and the [`CellRegion`]s of every GRID table cell, in coordinates
/// relative to the FIRST returned line.
///
/// Block constructs handled line-by-line: fenced code (``` / ~~~), ATX headers
/// (`#`..`######`), blockquotes (`>`), unordered (`-`/`*`/`+`) / ordered
/// (`1.`/`1)`) list items, and GFM pipe tables (a `|` header row followed by a
/// `:?-+:?` delimiter row). Everything else is a paragraph. Inline emphasis
/// (bold/italic), inline code, and links are parsed by [`parse_inline_collect`].
/// Deliberately minimal — it favors predictable, restrained styling over full
/// CommonMark.
///
/// The prose branches (paragraph, blockquote, unordered / ordered list item) and
/// GFM tables in GRID mode carry links; headers push raw text and fenced code is
/// verbatim, so neither can.
///
/// A grid cell's label does not sit at one known column — the cell WRAPS down its
/// column and the alignment padding shifts each visual line — so the table path
/// maps every wrapped label FRAGMENT back to its own row and column span and emits
/// one region per fragment (see [`table_data_lines`]). Record mode still records
/// NOTHING: it drops the grid entirely and re-emits each cell behind a `Header: `
/// prefix on an ordinary logical line that the pane's own `Wrap { trim: false }`
/// then re-wraps, so columns measured here would not survive to the paint.
/// Recording nothing there keeps the promise that a click never opens the wrong
/// url — and a table in record mode is in a narrow pane by definition. Its links
/// are drawn [`LinkRender::Inert`] to match, so nothing there LOOKS clickable
/// either.
fn markdown_body_collect(
    body: &str,
    width: usize,
) -> (Vec<Line<'static>>, Vec<LinkRegion>, Vec<CellRegion>) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut links: Vec<LinkRegion> = Vec::new();
    let mut cells: Vec<CellRegion> = Vec::new();
    let mut in_fence = false;

    // Collect the rows up front and walk them by index so a block can PEEK at the
    // next row (needed for GFM tables: a header row is only a table when the row
    // immediately below it is a delimiter row). The per-branch handling below is
    // otherwise identical to the previous line-by-line loop.
    let rows: Vec<&str> = body.split('\n').collect();
    let mut i = 0;
    while i < rows.len() {
        let raw = rows[i];
        let trimmed = raw.trim_start();

        // Fenced code toggle: the fence line itself is consumed, not shown.
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            i += 1;
            continue;
        }
        if in_fence {
            // Code line: DIM + indented, no inline parsing.
            lines.push(Line::from(Span::styled(format!("    {raw}"), code_style())));
            i += 1;
            continue;
        }

        // GFM pipe table: a header row containing `|` that is IMMEDIATELY followed
        // by a valid delimiter row (`:?-+:?` cells). The delimiter row is REQUIRED,
        // so a stray `|` in ordinary prose is never mistaken for a table. (`in_fence`
        // is already false here — the fenced-code branch above `continue`s.)
        // Grid mode maps each wrapped cell label back to its row and columns;
        // record mode records nothing (see the doc comment for why).
        if trimmed.contains('|') && rows.get(i + 1).copied().is_some_and(is_table_delimiter) {
            let (table_lines, table_links, table_cells, consumed) = render_table(&rows[i..], width);
            links.extend(rebased(table_links, lines.len()));
            cells.extend(rebased(table_cells, lines.len()));
            lines.extend(table_lines);
            i += consumed;
            continue;
        }

        if let Some((level, text)) = header(trimmed) {
            lines.push(Line::from(Span::styled(
                text.to_string(),
                header_style(level),
            )));
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix('>') {
            let content = rest.strip_prefix(' ').unwrap_or(rest);
            let mut spans = vec![Span::styled("\u{258f} ".to_string(), quote_style())];
            let prefix_width = spans_display_width(&spans);
            let (inline_spans, inline_links) =
                parse_inline_collect(content, quote_style(), LinkRender::Clickable);
            links.extend(regions_from_inline(lines.len(), prefix_width, inline_links));
            spans.extend(inline_spans);
            lines.push(Line::from(spans));
            i += 1;
            continue;
        }

        let indent = raw.len() - trimmed.len();
        if let Some(rest) = unordered_item(trimmed) {
            let mut spans = vec![
                Span::raw(" ".repeat(indent)),
                Span::styled("\u{2022} ".to_string(), base_style()),
            ];
            let prefix_width = spans_display_width(&spans);
            let (inline_spans, inline_links) =
                parse_inline_collect(rest, base_style(), LinkRender::Clickable);
            links.extend(regions_from_inline(lines.len(), prefix_width, inline_links));
            spans.extend(inline_spans);
            lines.push(Line::from(spans));
            i += 1;
            continue;
        }
        if let Some((num, rest)) = ordered_item(trimmed) {
            let mut spans = vec![
                Span::raw(" ".repeat(indent)),
                Span::styled(format!("{num}. "), base_style()),
            ];
            let prefix_width = spans_display_width(&spans);
            let (inline_spans, inline_links) =
                parse_inline_collect(rest, base_style(), LinkRender::Clickable);
            links.extend(regions_from_inline(lines.len(), prefix_width, inline_links));
            spans.extend(inline_spans);
            lines.push(Line::from(spans));
            i += 1;
            continue;
        }

        let (inline_spans, inline_links) =
            parse_inline_collect(raw, base_style(), LinkRender::Clickable);
        links.extend(regions_from_inline(lines.len(), 0, inline_links));
        lines.push(Line::from(inline_spans));
        i += 1;
    }

    (lines, links, cells)
}

/// An ATX header: 1..=6 leading `#` followed by a space (or end of line).
/// Returns `(level, text)`. `#word` (no space) is NOT a header.
fn header(line: &str) -> Option<(usize, &str)> {
    if !line.starts_with('#') {
        return None;
    }
    let hashes = line.chars().take_while(|&c| c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if rest.is_empty() {
        return Some((hashes, ""));
    }
    let text = rest.strip_prefix(' ')?;
    Some((hashes, text.trim_end()))
}

/// An unordered list item marker (`- ` / `* ` / `+ `) -> the item text.
fn unordered_item(line: &str) -> Option<&str> {
    ["- ", "* ", "+ "]
        .into_iter()
        .find_map(|m| line.strip_prefix(m))
}

/// An ordered list item (`N. ` or `N) `) -> `(number, text)`.
fn ordered_item(line: &str) -> Option<(u64, &str)> {
    let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &line[digits.len()..];
    let rest = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(") "))?;
    let num = digits.parse().ok()?;
    Some((num, rest))
}

// --- GFM pipe tables ----------------------------------------------------------
//
// A hand-rolled, restrained renderer for GitHub-flavored-markdown pipe tables:
// a header row of `|`-separated cells, a REQUIRED delimiter row (`:?-+:?` cells
// that also carry per-column alignment), then zero or more body rows. The result
// is monospace-aligned, styled `Line`s (bold header, DIM box-drawing separators)
// appended to the preview like any other block — so preview scroll, per-message
// timestamps and search-highlight keep working unchanged.
//
// Column widths are measured on each cell's MARKER-STRIPPED display text via
// `unicode-width` (see `cell_display_width`): `**x**` and `[a](b)` occupy their
// RENDERED column count (1 and 1), not their raw byte/char length, so inline
// styling inside cells cannot skew the grid. CJK/emoji "double-width" cells also
// measure at their true two columns.
//
// The whole table is fit to the preview pane's inner content `width`, and NOTHING
// IS EVER CUT to do it — the pane scrolls, so horizontal loss is paid as vertical
// cost instead. There are two layouts and `render_table` chooses between them:
//
// * GRID (the default) shrinks the columns to fit, then WRAPS an over-wide cell
//   down its own column (`wrap_span_cells`), so a row is as many visual lines as its
//   tallest cell needs. Columns never shrink past `TABLE_MIN_COL_WIDTH`, because
//   a narrower one would wrap its text into a vertical stack of single chars.
//   Because a row is no longer one line, the SAME `─┼─` rule that sits under the
//   header is also drawn between adjacent body rows — without it two multi-line
//   rows run together into one block with no visible boundary.
// * RECORDS take over when even that floor-width grid cannot fit the pane — a
//   narrow pane against many columns. Each row is stacked as `Header: value`
//   lines with no grid at all, and those lines are left LONG for the pane's own
//   `Wrap { trim: false }` to handle.
//
// The two differ on the no-wrap guarantee, and deliberately: every grid line is
// clamped to `width` so the grid can never soft-wrap and scatter, while a record
// line is MEANT to overflow and soft-wrap like any prose paragraph.

/// Per-column text alignment, read from the delimiter row's colons.
#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

/// Is `line` a valid GFM table delimiter row? After stripping optional leading/
/// trailing pipes and surrounding whitespace, EVERY cell (split on `|`) must match
/// `:?-+:?` — one or more hyphens with an optional leading and/or trailing colon.
/// A line with no hyphen, or any non-conforming cell, is not a delimiter.
fn is_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') {
        return false;
    }
    let inner = trimmed.trim_start_matches('|').trim_end_matches('|');
    let mut saw_cell = false;
    for cell in inner.split('|') {
        saw_cell = true;
        let cell = cell.trim();
        // Strip an optional leading and trailing colon, then require `-+`.
        let body = cell.strip_prefix(':').unwrap_or(cell);
        let body = body.strip_suffix(':').unwrap_or(body);
        if body.is_empty() || !body.bytes().all(|b| b == b'-') {
            return false;
        }
    }
    saw_cell
}

/// Read a delimiter cell's alignment from its colons: `:--` left, `:-:` center,
/// `--:` right, `---`/no colon default (rendered as left).
fn cell_align(delim_cell: &str) -> Align {
    let cell = delim_cell.trim();
    match (cell.starts_with(':'), cell.ends_with(':')) {
        (true, true) => Align::Center,
        (false, true) => Align::Right,
        _ => Align::Left,
    }
}

/// Split one table row into TRIMMED cell strings. Optional leading/trailing pipes
/// and surrounding whitespace are stripped, and `\|` is treated as a LITERAL pipe
/// within a cell (not a column separator). Never panics.
fn split_table_row(line: &str) -> Vec<String> {
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = line.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // `\|` -> literal pipe; any other backslash is kept verbatim.
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' => {
                cells.push(std::mem::take(&mut cur).trim().to_string());
            }
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    // Drop the single empty cell produced by an optional leading/trailing pipe
    // (but keep genuinely-empty interior cells).
    if cells.first().is_some_and(String::is_empty) {
        cells.remove(0);
    }
    if cells.last().is_some_and(String::is_empty) {
        cells.pop();
    }
    cells
}

/// Pad/truncate `cells` to exactly `ncols`: extra cells beyond the header count
/// are dropped, short rows are padded with empty cells. Ragged rows never panic.
fn fit_row(mut cells: Vec<String>, ncols: usize) -> Vec<String> {
    cells.truncate(ncols);
    cells.resize(ncols, String::new());
    cells
}

/// Display width (terminal columns) of `s` via `unicode-width`, so `**x**` after
/// marker-stripping and CJK/emoji cells measure at their rendered column count.
fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Total display width of a run of spans (their visible content joined).
fn spans_display_width(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum()
}

/// The marker-STRIPPED display text of a run of spans (their visible content
/// joined), so a stacked record's label reads `Beta` rather than `**Beta**`.
fn spans_display_text(spans: &[Span<'static>]) -> String {
    spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Display width of a table cell's VISIBLE text: parse inline markers, then
/// measure the stripped result. This is the width columns are aligned to, so a
/// styled cell (`**x**`, `` `x` ``, `[x](y)`) lines up with a plain one.
///
/// Only text is measured here, and [`LinkRender`] never changes text, so the width
/// is the same whichever layout the cell ends up in; `Inert` because no style
/// produced here is ever drawn.
fn cell_display_width(raw: &str) -> usize {
    spans_display_width(&parse_inline(raw, Style::default(), LinkRender::Inert))
}

/// Truncate parsed cell `spans` to at most `width` display columns, appending a
/// `…` (U+2026, styled `ellipsis`). One column is reserved for the ellipsis; a
/// multi-column glyph that would straddle the limit is dropped whole (never split
/// mid-scalar), so the result is always `<= width` columns and never panics.
fn truncate_spans(spans: &[Span<'static>], width: usize, ellipsis: Style) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let budget = width - ELLIPSIS_WIDTH; // reserve the ellipsis' own column
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    'outer: for span in spans {
        let mut piece = String::new();
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw > budget {
                if !piece.is_empty() {
                    out.push(Span::styled(std::mem::take(&mut piece), span.style));
                }
                break 'outer;
            }
            piece.push(ch);
            used += cw;
        }
        if !piece.is_empty() {
            out.push(Span::styled(piece, span.style));
        }
    }
    out.push(Span::styled("\u{2026}".to_string(), ellipsis));
    out
}

/// One grapheme cluster on its way through [`wrap_span_cells`]: the text, the style
/// it renders with, its display width, and the index of the [`InlineLink`] whose
/// visible LABEL it belongs to (`None` for ordinary text).
///
/// The link index is THREADED through the wrap rather than recovered afterwards
/// from [`link_style`]. Styling is a rendering decision, not an identity: two
/// adjacent labels wear the same style, so it could not tell one link from the
/// next — and anything else the preview ever styled alike (an H1 is underlined
/// too) would read as a link.
#[derive(Clone, Copy)]
struct WrapCell<'a> {
    text: &'a str,
    style: Style,
    width: usize,
    link: Option<usize>,
}

/// Explode parsed `spans` into one [`WrapCell`] per grapheme cluster, tagging every
/// cluster of a link's visible label with that link's index in `links`.
///
/// A label is always exactly ONE span — [`parse_inline_collect`] pushes the visible
/// text whole and parses no markdown inside it — so a link is matched to its span
/// by the display columns BOTH sides already agree on. The running per-span width
/// here reproduces that function's column cursor exactly, because both advance by
/// the same whole-span [`display_width`] (never a per-cluster sum, which
/// `unicode-width`'s contextual fold does not have to equal). Start AND end must
/// match, so an empty span parked at a label's start column can never be mistaken
/// for it.
fn link_tagged_cells<'a>(spans: &'a [Span<'static>], links: &[InlineLink]) -> Vec<WrapCell<'a>> {
    let mut cells: Vec<WrapCell<'a>> = Vec::new();
    let mut col = 0usize;
    for span in spans {
        let text = span.content.as_ref();
        let end = col + display_width(text);
        let link = links
            .iter()
            .position(|l| l.col_start == col && l.col_end == end && l.col_end > l.col_start);
        for g in text.graphemes(true) {
            cells.push(WrapCell {
                text: g,
                style: span.style,
                width: display_width(g),
                link,
            });
        }
        col = end;
    }
    cells
}

/// Word-wrap parsed cell `cells` to at most `width` display columns, returning ONE
/// cluster run per visual line. The sibling of [`truncate_spans`], and its opposite:
/// where that one CUTS at the column budget, this one spends vertical space, so a
/// cell too wide for its column costs LINES rather than characters (see
/// [`render_table_grid`]).
///
/// Breaks at whitespace where it can, and HARD-BREAKS any token wider than the
/// whole column (a path, a url, an unbroken CJK run) because no word boundary can
/// help there. Only the whitespace a line actually BROKE on is dropped; every
/// other char survives into some line, and what was dropped is handed back as the
/// next line's [`WrappedRun::seam`].
///
/// Every break lands on a GRAPHEME CLUSTER edge, never inside one, and that is
/// not cosmetic. `Line::width` sums `unicode-width` PER SPAN and that width is a
/// CONTEXTUAL fold, so a boundary drawn through a cluster — an emoji cut from its
/// VS16 or its skin-tone modifier, an `e` cut from its combining acute — changes
/// the summed width of text that did not change. That desyncs the preview's
/// cached wrapped-row map from the line actually painted, and the pane BOTH
/// windows its draw by that one map and hit-tests a click against it, so the
/// damage is a pane starting on the wrong line AND a click opening the wrong
/// link, not a mis-measured height. The cluster table is never hand-rolled
/// (`unicode-segmentation`), exactly as in [`crate::tui::view`]'s match runs.
///
/// Never panics: a `width` of 0 yields no lines at all, and a single cluster
/// wider than the whole column takes a line to itself rather than looping
/// forever. Grid mode keeps that last case unreachable — a column holding a
/// 2-column cluster has a natural width of at least 2, hence a floor of at least
/// 2 — but the helper does not rely on its caller for totality.
///
/// Clusters come out in SOURCE ORDER and each line holds a contiguous run of them:
/// only the whitespace a line actually broke on is dropped, and nothing is ever
/// reordered. That is what lets a caller follow a link label across the break —
/// [`cell_link_fragments`].
fn wrap_span_cells<'a>(cells: &[WrapCell<'a>], width: usize) -> Vec<WrappedRun<'a>> {
    if width == 0 {
        return Vec::new();
    }

    let mut lines: Vec<WrappedRun<'a>> = Vec::new();
    let mut cur: Vec<WrapCell<'a>> = Vec::new();
    let mut cur_w = 0usize;
    // What the break ahead of `cur` dropped, recorded where the drop happens so it
    // cannot be re-derived (and mis-derived) from the lines afterwards.
    let mut cur_seam = String::new();

    let mut i = 0usize;
    while i < cells.len() {
        // A run of whitespace is a break OPPORTUNITY: kept when the word after it
        // still fits this line, dropped when that word starts a new one.
        let gap_start = i;
        while i < cells.len() && is_blank_cluster(cells[i].text) {
            i += 1;
        }
        let gap = &cells[gap_start..i];
        let gap_w: usize = gap.iter().map(|c| c.width).sum();

        let word_start = i;
        while i < cells.len() && !is_blank_cluster(cells[i].text) {
            i += 1;
        }
        let word = &cells[word_start..i];
        let word_w: usize = word.iter().map(|c| c.width).sum();

        if word.is_empty() {
            // Trailing whitespace, so this is the last turn: keep only what still
            // fits, never open a line for it. `cur_w` is not advanced because
            // nothing reads it again.
            if !cur.is_empty() && cur_w + gap_w <= width {
                cur.extend_from_slice(gap);
            }
            break;
        }

        if !cur.is_empty() {
            if cur_w + gap_w + word_w > width {
                lines.push(WrappedRun {
                    cells: std::mem::take(&mut cur),
                    seam: std::mem::take(&mut cur_seam),
                });
                cur_seam = gap.iter().map(|c| c.text).collect();
                cur_w = 0;
            } else {
                cur.extend_from_slice(gap);
                cur_w += gap_w;
            }
        }

        // Place the word, hard-breaking it across lines for as long as what is left
        // of it cannot fit one.
        let mut rest = word;
        loop {
            let rest_w: usize = rest.iter().map(|c| c.width).sum();
            if cur_w + rest_w <= width {
                cur.extend_from_slice(rest);
                cur_w += rest_w;
                break;
            }
            let mut take = 0usize;
            let mut take_w = 0usize;
            while take < rest.len() && cur_w + take_w + rest[take].width <= width {
                take_w += rest[take].width;
                take += 1;
            }
            if take == 0 && cur.is_empty() {
                // One cluster wider than the whole column: give it a line of its
                // own. Without this the line would stay empty and never advance.
                take = 1;
            }
            cur.extend_from_slice(&rest[..take]);
            // A break INSIDE a word drops nothing, so the next line's seam is empty.
            lines.push(WrappedRun {
                cells: std::mem::take(&mut cur),
                seam: std::mem::take(&mut cur_seam),
            });
            cur_w = 0;
            rest = &rest[take..];
            if rest.is_empty() {
                break;
            }
        }
    }
    if !cur.is_empty() {
        lines.push(WrappedRun {
            cells: cur,
            seam: cur_seam,
        });
    }
    lines
}

/// One visual line [`wrap_span_cells`] produced: its clusters, and the SEAM that
/// joined it to the line above it — the whitespace the wrap dropped at the break
/// before it, exactly as written (one space, or more where the cell held more), and
/// empty for the first line and for a line that begins inside a word the wrap had
/// to split. Joining a cell's lines by their seams gives the cell's text back
/// ([`CellRegion::seam`]).
struct WrappedRun<'a> {
    cells: Vec<WrapCell<'a>>,
    seam: String,
}

/// Is this grapheme cluster whitespace — i.e. a break opportunity for
/// [`wrap_span_cells`] rather than content?
fn is_blank_cluster(g: &str) -> bool {
    g.chars().all(char::is_whitespace)
}

/// Rebuild one wrapped line's grapheme cells back into spans, merging each run
/// that shares a style AND a link tag. The output is span-for-span what
/// [`link_tagged_cells`] was handed, minus the break points — so a cell's inline
/// styling (DIM code, a bold run, a link label's [`link_style`]) survives the wrap
/// intact.
///
/// The link tag is part of the merge key so two ADJACENT labels stay two spans, as
/// [`parse_inline_collect`] emitted them, instead of collapsing into one on the
/// strength of sharing [`link_style`]. That costs nothing visually (the two spans
/// carry identical styles) and buys the caller a guarantee it relies on: a link
/// fragment's boundaries are always span boundaries, so measuring a prefix of the
/// line measures exactly what is painted before that fragment.
fn coalesce_cells(cells: &[WrapCell<'_>]) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut last_link: Option<usize> = None;
    for cell in cells {
        match out.last_mut() {
            Some(last) if last.style == cell.style && last_link == cell.link => {
                last.content.to_mut().push_str(cell.text);
            }
            _ => out.push(Span::styled(cell.text.to_string(), cell.style)),
        }
        last_link = cell.link;
    }
    out
}

/// The LEFT padding [`pad_cell_spans`] inserts ahead of a fitted cell's text: none
/// for a left-aligned cell, all of it for a right-aligned one, half (rounded down)
/// for a centered one.
///
/// Split out so a cell's text START column has exactly ONE definition. The padder
/// and the link-region math both ask it, so they cannot drift into disagreeing
/// about where a cell's text begins — and a region that started at the wrong column
/// would cover padding.
fn cell_pad_left(fitted_w: usize, width: usize, align: Align) -> usize {
    let pad = width.saturating_sub(fitted_w);
    match align {
        Align::Left => 0,
        Align::Right => pad,
        Align::Center => pad / 2,
    }
}

/// Pad fitted cell `spans` (display width `fitted_w`, already `<= width`) out to
/// exactly `width` columns per `align`, with `base`-styled space runs: left pads
/// on the right, right pads on the left, center splits the padding.
fn pad_cell_spans(
    mut spans: Vec<Span<'static>>,
    fitted_w: usize,
    width: usize,
    align: Align,
    base: Style,
) -> Vec<Span<'static>> {
    let pad = width.saturating_sub(fitted_w);
    if pad == 0 {
        return spans;
    }
    let left = cell_pad_left(fitted_w, width, align);
    let right = pad - left;
    let mut out = Vec::with_capacity(spans.len() + 2);
    if left > 0 {
        out.push(Span::styled(" ".repeat(left), base));
    }
    out.append(&mut spans);
    if right > 0 {
        out.push(Span::styled(" ".repeat(right), base));
    }
    out
}

/// One visual line of a wrapped, padded table cell: the span run the grid draws,
/// plus the link label fragments that landed on it in columns RELATIVE to the
/// cell's own left edge (the alignment padding already accounted for).
struct WrappedCellLine {
    spans: Vec<Span<'static>>,
    links: Vec<InlineLink>,
    /// What the wrap dropped at the break before this line ([`WrappedRun::seam`]).
    seam: String,
}

/// Wrap one table cell to `width` display columns: inline-parse `raw` over `base`
/// (so `**bold**`/`` `code` ``/`[a](b)` style inside the cell), word-wrap the
/// result, then pad EVERY visual line out to exactly `width` per `align`. Returns
/// one entry per visual line — the cell's height in the grid. Width is measured on
/// the stripped display text, so styled and plain cells stay column-aligned on
/// every one of those lines.
///
/// It parses with [`parse_inline_collect`] rather than [`parse_inline`] so the link
/// metadata survives the wrap instead of being thrown away: each returned line
/// carries the label fragments that landed on it, which is what makes a table-cell
/// link clickable at all — and, being clickable, it is drawn
/// [`LinkRender::Clickable`].
fn wrap_cell_spans(raw: &str, width: usize, align: Align, base: Style) -> Vec<WrappedCellLine> {
    let (spans, links) = parse_inline_collect(raw, base, LinkRender::Clickable);
    let cells = link_tagged_cells(&spans, &links);
    wrap_span_cells(&cells, width)
        .into_iter()
        .map(|run| {
            let fitted = coalesce_cells(&run.cells);
            let w = spans_display_width(&fitted);
            let left = cell_pad_left(w, width, align);
            WrappedCellLine {
                links: cell_link_fragments(&run.cells, left, &links),
                spans: pad_cell_spans(fitted, w, width, align, base),
                seam: run.seam,
            }
        })
        .collect()
}

/// The link label fragments on ONE wrapped line of a cell, in columns relative to
/// that cell's left edge: `left` (the alignment padding [`pad_cell_spans`] is about
/// to insert) plus the width of the line's own text ahead of the fragment.
///
/// A fragment is a maximal run of clusters carrying the SAME link index, so a label
/// broken across two visual lines yields one fragment per line — each on its own
/// content row — and two adjacent labels never merge into one region.
///
/// Both ends are measured with [`spans_display_width`] over [`coalesce_cells`], the
/// exact pair the fitted width and the padding are computed with, and a fragment's
/// bounds are merge-key boundaries ([`coalesce_cells`] keeps two links apart), so
/// the measured prefix is the painted prefix rather than an approximation of it.
///
/// The columns therefore cover the label's own clusters ONLY: never the alignment
/// padding on either side of it, and never the [`COLUMN_RULE`] the caller draws
/// outside the cell entirely.
fn cell_link_fragments(
    line: &[WrapCell<'_>],
    left: usize,
    links: &[InlineLink],
) -> Vec<InlineLink> {
    let mut out: Vec<InlineLink> = Vec::new();
    let mut i = 0usize;
    while i < line.len() {
        let Some(idx) = line[i].link else {
            i += 1;
            continue;
        };
        let start = i;
        while i < line.len() && line[i].link == Some(idx) {
            i += 1;
        }
        // Fail soft: a tag with no link behind it records nothing rather than
        // panicking on the index.
        let Some(link) = links.get(idx) else { continue };
        let col_start = left + spans_display_width(&coalesce_cells(&line[..start]));
        let col_end = col_start + spans_display_width(&coalesce_cells(&line[start..i]));
        if col_end > col_start {
            out.push(InlineLink {
                col_start,
                col_end,
                url: link.url.clone(),
            });
        }
    }
    out
}

/// Total display width of a `Line`'s spans (terminal columns).
fn line_display_width(line: &Line<'static>) -> usize {
    spans_display_width(&line.spans)
}

/// Final no-wrap guarantee for a GRID line: if one still exceeds `width` display
/// columns, clamp it to `width` with `…` so the row can never soft-wrap under
/// `Wrap { trim: false }` and scatter the grid.
///
/// This is now a BACKSTOP rather than the mechanism, and it should never fire: a
/// grid is only chosen when every column's floor fits the pane, so the widths
/// plus their separators are within budget by construction. It is kept because
/// the guarantee is load-bearing and cheap to hold, and drift in the arithmetic
/// above it would otherwise scatter the grid silently.
///
/// It must NOT be applied to [`render_table_records`]' lines: those are ordinary
/// logical lines that are SUPPOSED to overflow and soft-wrap, and clamping them
/// would reintroduce the very cut the record layout exists to remove.
fn clamp_line_to_width(line: Line<'static>, width: usize) -> Line<'static> {
    if line_display_width(&line) <= width {
        return line;
    }
    Line::from(truncate_spans(&line.spans, width, base_style()))
}

/// Shrink `widths` (widest column first) until `sum(widths) <= budget`, so the
/// table body fits the pane-derived column budget. No column ever drops below its
/// entry in `floors` — [`column_floors`], i.e. `min(natural, TABLE_MIN_COL_WIDTH)`
/// — because a column below that turns its wrapped text vertical.
///
/// Grid mode is only ENTERED when `sum(floors) <= budget` (see [`render_table`]),
/// so within it this always gets inside the budget and every grid line fits the
/// pane by construction; [`clamp_line_to_width`] is the backstop, not the
/// mechanism. A table too wide for the pane therefore lands on the budget
/// EXACTLY, filling the pane edge to edge.
///
/// It only ever DECREMENTS. A table narrower than the budget keeps its natural
/// width rather than being stretched across the pane: at natural width nothing
/// wraps, so stretching cannot save a line — it would only pad the columns apart.
fn fit_widths(mut widths: Vec<usize>, floors: &[usize], budget: usize) -> Vec<usize> {
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, _)) = widths
            .iter()
            .enumerate()
            .filter(|(i, &w)| w > floors.get(*i).copied().unwrap_or(1))
            .max_by_key(|(_, &w)| w)
        else {
            break; // every column is already at its floor
        };
        widths[idx] -= 1;
    }
    widths
}

/// The per-column width floor a grid layout must honor: a column never needs more
/// than its NATURAL width, and never gets less than [`TABLE_MIN_COL_WIDTH`], so
/// the floor is the smaller of the two.
///
/// Summed (plus the structural separators) this is the narrowest grid the table
/// can be drawn as, and therefore the record-fallback threshold. Taking the `min`
/// per column rather than the flat `ncols * TABLE_MIN_COL_WIDTH` product is what
/// keeps a table of SHORT cells out of the record layout: five 3-to-5-column
/// cells need 19 columns of content, not 50, and demanding the product would dump
/// a table that fits comfortably.
fn column_floors(natural: &[usize]) -> Vec<usize> {
    natural
        .iter()
        .map(|&n| n.min(TABLE_MIN_COL_WIDTH))
        .collect()
}

/// Render a GFM pipe table beginning at `rows[0]` (the header), with `rows[1]`
/// the delimiter, fitting the whole table to `width` display columns (the preview
/// pane's inner content width) WITHOUT ever cutting a cell. Returns the styled
/// lines and the number of INPUT rows consumed (header + delimiter + body rows).
/// Body rows are consumed until a blank line or a non-table row (no `|` after
/// trim). Never panics on malformed input.
///
/// Cells ARE inline-parsed (`**bold**` / `` `code` `` / `[a](b)` style inside the
/// grid). Column widths are measured on each cell's marker-STRIPPED display text
/// (`**x**` is one column, not five), so styling can never skew alignment.
///
/// This is a CHOOSER over two layouts, and NEITHER of them ever cuts a cell:
///
/// * [`render_table_grid`] (the default) shrinks the columns to fit `width` and
///   WRAPS an over-wide cell down its column, so a row becomes as many visual
///   lines as its tallest cell needs — and draws a rule between adjacent rows so
///   those multi-line blocks stay tellable apart.
/// * [`render_table_records`] takes over when even a floor-width grid cannot fit
///   the pane (`sum(column_floors) + separators > width`) — more columns at their
///   floor than the pane has room for, which takes as few as TWO wide-celled ones
///   (`10 + 3 + 10 = 23`) against a narrower pane, not necessarily many. There is
///   no grid left to scatter, so each row is stacked as `Header: value` lines and
///   left for the pane's own soft wrap.
///
/// Only the GRID layout records link regions: it returns one [`LinkRegion`] per
/// wrapped cell-label fragment, in columns relative to its first line, and one
/// [`CellRegion`] per wrapped cell line. Record mode
/// returns none and draws its links [`LinkRender::Inert`] to match — see
/// [`markdown_body_lines_collect`] for why, and [`TABLE_MIN_COL_WIDTH`] for what
/// that means for a table a `Shift-←`/`→` layout step re-flows between the two.
fn render_table(
    rows: &[&str],
    width: usize,
) -> (Vec<Line<'static>>, Vec<LinkRegion>, Vec<CellRegion>, usize) {
    let headers = split_table_row(rows[0]);
    let ncols = headers.len().max(1);

    let delim_cells = split_table_row(rows[1]);
    let aligns: Vec<Align> = (0..ncols)
        .map(|c| delim_cells.get(c).map_or(Align::Left, |d| cell_align(d)))
        .collect();

    let header_cells = fit_row(headers, ncols);

    // Consume body rows until a blank line or a non-table (`|`-less) row; that
    // terminator is NOT consumed, so the outer loop renders it normally.
    let mut body_rows: Vec<Vec<String>> = Vec::new();
    let mut consumed = 2;
    for &row in &rows[2..] {
        if row.trim().is_empty() || !row.contains('|') {
            break;
        }
        body_rows.push(fit_row(split_table_row(row), ncols));
        consumed += 1;
    }

    // Natural column width = widest cell's STRIPPED display width (header + body),
    // min 1 so empty columns still render. It is what the column WANTS; the layout
    // below decides what it gets.
    let natural: Vec<usize> = (0..ncols)
        .map(|c| {
            let header_w = cell_display_width(&header_cells[c]);
            let body_w = body_rows
                .iter()
                .map(|r| cell_display_width(&r[c]))
                .max()
                .unwrap_or(0);
            header_w.max(body_w).max(1)
        })
        .collect();
    // Reserve the 3-column `" │ "` / `"─┼─"` separators between columns. The ONLY
    // budget is the pane's inner content `width` — a table is never capped short
    // of it, so a wide one fills the pane edge to edge and follows a layout
    // step. No scrollbar column is subtracted: it overlays the block's right
    // border, not a content column.
    let sep_total = COLUMN_RULE_WIDTH * ncols.saturating_sub(1);

    // ONE number governs both the choice and the layout, so a grid is only ever
    // chosen when its floors are actually affordable inside it.
    let floors = column_floors(&natural);
    let min_grid_width = floors.iter().sum::<usize>() + sep_total;
    let (lines, links, cells) = if min_grid_width <= width {
        render_table_grid(&header_cells, &body_rows, &aligns, natural, &floors, width)
    } else {
        // Record mode records no regions at all: its lines are handed to the pane's
        // own soft wrap, which would move any column measured here. Its links are
        // drawn inert for the same reason (see `render_table_records`).
        (
            render_table_records(&header_cells, &body_rows),
            Vec::new(),
            Vec::new(),
        )
    };
    (lines, links, cells, consumed)
}

/// The GRID layout: header row, `─┼─` separator, then one block of visual lines
/// per body row (see [`table_data_lines`]), with that SAME `─┼─` rule drawn
/// between each adjacent pair of body rows. Columns are shrunk to fit the pane
/// budget but never below their floor, and an over-wide cell WRAPS down its
/// column rather than being cut.
///
/// The row rules exist BECAUSE of that wrapping: a row spanning several visual
/// lines runs straight into the next one, and a 3-line row above a 2-line one
/// reads as a single five-line block. They are drawn UNCONDITIONALLY rather than
/// only for tables that wrapped, so the grid has one shape at every width — a
/// table must not change its chrome when a layout step happens to make a cell
/// fit. Reusing the header separator keeps the grid one vocabulary instead of
/// inventing a second kind of rule; the header stays distinguishable between two
/// identical rules because it alone is BOLD.
///
/// Every line here is guaranteed to fit `width`, so the grid can never soft-wrap
/// under `Wrap { trim: false }` and scatter. That now holds by construction —
/// grid mode is only entered when the floors fit — and [`clamp_line_to_width`]
/// stays as the backstop that keeps the guarantee true if the arithmetic above it
/// ever drifts.
///
/// That no-wrap guarantee is also what makes this the layout that can record
/// clickable [`LinkRegion`]s: a grid line reaches the pane already fitted, so its
/// recorded columns are the columns painted, with no wrap between the two to shift
/// them. The HEADER row is in scope exactly like a body row — both are built by
/// [`table_data_lines`], so a link in a header cell is clickable too.
fn render_table_grid(
    header_cells: &[String],
    body_rows: &[Vec<String>],
    aligns: &[Align],
    natural: Vec<usize>,
    floors: &[usize],
    width: usize,
) -> (Vec<Line<'static>>, Vec<LinkRegion>, Vec<CellRegion>) {
    let sep_total = COLUMN_RULE_WIDTH * floors.len().saturating_sub(1);
    let budget = width.saturating_sub(sep_total);
    let widths = fit_widths(natural, floors, budget);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut links: Vec<LinkRegion> = Vec::new();
    let mut cells: Vec<CellRegion> = Vec::new();

    let (header_lines, header_links, header_cells_at) = table_data_lines(
        header_cells,
        &widths,
        aligns,
        base_style().add_modifier(Modifier::BOLD),
    );
    links.extend(rebased(header_links, lines.len()));
    cells.extend(rebased(header_cells_at, lines.len()));
    lines.extend(header_lines);
    lines.push(table_separator_line(&widths));
    for (i, row) in body_rows.iter().enumerate() {
        // A rule per row BOUNDARY — between adjacent body rows only. Since a
        // wrapped row spans several visual lines, consecutive rows otherwise run
        // together into one block with no way to tell where a row ended. Not
        // before the first row (the header separator above already marks that
        // edge) and not after the last (nothing follows it to separate from).
        if i > 0 {
            lines.push(table_separator_line(&widths));
        }
        let (row_lines, row_links, row_cells) =
            table_data_lines(row, &widths, aligns, base_style());
        links.extend(rebased(row_links, lines.len()));
        cells.extend(rebased(row_cells, lines.len()));
        lines.extend(row_lines);
    }

    clamped_grid(lines, links, cells, width)
}

/// Apply the [`clamp_line_to_width`] backstop to a finished grid, and keep its link
/// and cell regions honest about what the clamp left behind: a region reaching past
/// the cut is CLIPPED to the columns that survived, and one left with no columns at
/// all is DROPPED.
///
/// The clamp should never fire — grid mode is only entered when every column's
/// floor fits the pane — but if drift ever made it fire, a region must not keep
/// pointing at columns the line no longer draws, nor at the `…` that replaced them.
/// Chrome is never clickable, including chrome that only appears once something
/// else has already gone wrong; and a selection must never be confined to a column
/// the line no longer draws.
fn clamped_grid(
    lines: Vec<Line<'static>>,
    links: Vec<LinkRegion>,
    cells: Vec<CellRegion>,
    width: usize,
) -> (Vec<Line<'static>>, Vec<LinkRegion>, Vec<CellRegion>) {
    // Per row, the columns that still hold CELL TEXT: the whole line when it fit,
    // and everything but the trailing ellipsis when it did not.
    let mut visible: Vec<usize> = Vec::with_capacity(lines.len());
    let mut clamped: Vec<Line<'static>> = Vec::with_capacity(lines.len());
    for line in lines {
        let before = line_display_width(&line);
        let line = clamp_line_to_width(line, width);
        visible.push(if before <= width {
            before
        } else {
            line_display_width(&line).saturating_sub(ELLIPSIS_WIDTH)
        });
        clamped.push(line);
    }

    let links = links
        .into_iter()
        .filter_map(|r| {
            let limit = visible.get(r.content_row).copied().unwrap_or(0);
            (r.col_start < limit).then(|| LinkRegion {
                col_end: r.col_end.min(limit),
                ..r
            })
        })
        .collect();
    let cells = cells
        .into_iter()
        .filter_map(|r| {
            let limit = visible.get(r.content_row).copied().unwrap_or(0);
            (r.col_start < limit).then(|| CellRegion {
                col_end: r.col_end.min(limit),
                ..r
            })
        })
        .collect();
    (clamped, links, cells)
}

/// The narrow-pane FALLBACK layout: with no grid that can seat every column at
/// its floor, drop the grid entirely and stack each body row as `Header: value`
/// lines, separated by a DIM [`RECORD_RULE_WIDTH`] rule.
///
/// Each line is an ORDINARY logical line and is deliberately NOT passed through
/// [`clamp_line_to_width`]: these lines are MEANT to overflow the pane and be
/// soft-wrapped by the preview's own `Wrap { trim: false }`, exactly as a prose
/// paragraph is. Clamping them would reintroduce the very cut this layout exists
/// to remove — and there is no grid left for a wrap to scatter, which is the
/// whole reason the fallback is safe.
///
/// An EMPTY cell contributes no line at all, so a sparse row does not become a
/// column of bare labels. A table with no body rows has nothing to stack, so its
/// headers are emitted on their own rather than the table vanishing.
///
/// Every cell — a body value and a lone header alike — is parsed
/// [`LinkRender::Inert`]: this layout records no link regions (see
/// [`TABLE_MIN_COL_WIDTH`]), so a link here keeps its visible text but is drawn in
/// the cell's own style, never in [`link_style`]. A label styled as a link would
/// invite a click that resolves to nothing and says nothing.
fn render_table_records(header_cells: &[String], body_rows: &[Vec<String>]) -> Vec<Line<'static>> {
    if body_rows.is_empty() {
        return header_cells
            .iter()
            .filter(|h| !h.is_empty())
            .map(|h| {
                Line::from(parse_inline(
                    h,
                    base_style().add_modifier(Modifier::BOLD),
                    LinkRender::Inert,
                ))
            })
            .collect();
    }

    let rule = "\u{2500}".repeat(RECORD_RULE_WIDTH);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for row in body_rows {
        let mut record: Vec<Line<'static>> = Vec::new();
        for (c, cell) in row.iter().enumerate() {
            if cell.is_empty() {
                continue;
            }
            // The label is the header's marker-STRIPPED text, so it reads `Beta`
            // rather than `**Beta**` — the same stripping the grid aligns on.
            let label = header_cells
                .get(c)
                .map(|h| spans_display_text(&parse_inline(h, Style::default(), LinkRender::Inert)))
                .unwrap_or_default();
            let mut spans: Vec<Span<'static>> = Vec::new();
            if !label.is_empty() {
                spans.push(Span::styled(format!("{label}: "), record_label_style()));
            }
            spans.extend(parse_inline(cell, base_style(), LinkRender::Inert));
            record.push(Line::from(spans));
        }
        if record.is_empty() {
            continue; // an all-empty row earns no record and no rule
        }
        if !lines.is_empty() {
            lines.push(Line::from(Span::styled(rule.clone(), table_border_style())));
        }
        lines.append(&mut record);
    }
    lines
}

/// Build ONE header/body table row as the N visual lines its tallest cell needs:
/// each cell is inline-parsed, word-wrapped to its column `width` over
/// `cell_style` ([`wrap_cell_spans`]) and padded, then the row's lines are joined
/// by DIM `" │ "` column rules.
///
/// CONTINUATION lines carry the rules and the per-column padding exactly as the
/// first one does, and a cell that ran out of lines contributes a run of spaces —
/// so every visual line of the row shares one display width and one rule column,
/// and the grid never scatters. A row always occupies at least one line, even
/// when every cell in it is empty.
///
/// Alongside the lines it returns ONE [`CellRegion`] per wrapped cell line (column
/// span of the whole column, `cell_id` 0 as the cell's first line is always row 0 of
/// the row) and ONE [`LinkRegion`] per wrapped label fragment,
/// with `content_row` relative to the FIRST line returned here (the caller rebases
/// it onto the transcript). A cell's fragments arrive in columns relative to that
/// cell, and are shifted onto the row by the cell's own left edge — the running
/// `sum(widths[0..c]) + COLUMN_RULE_WIDTH * c` accumulated below. A fragment covers
/// its label's clusters alone ([`cell_link_fragments`]) and the edge accounts for
/// every rule ahead of it, so a recorded region can reach neither the alignment
/// padding nor a [`COLUMN_RULE`]: clicking chrome never opens a url.
///
/// These lines are also the only table lines a region is recorded for, and they are
/// CLAMPED to the pane rather than soft-wrapped by it (see [`render_table_grid`]),
/// so a grid region always resolves at `sub_row` 0 and its columns are exact.
fn table_data_lines(
    cells: &[String],
    widths: &[usize],
    aligns: &[Align],
    cell_style: Style,
) -> (Vec<Line<'static>>, Vec<LinkRegion>, Vec<CellRegion>) {
    let wrapped: Vec<Vec<WrappedCellLine>> = widths
        .iter()
        .enumerate()
        .map(|(c, width)| wrap_cell_spans(&cells[c], *width, aligns[c], cell_style))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(0).max(1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(height);
    let mut links: Vec<LinkRegion> = Vec::new();
    let mut cell_regions: Vec<CellRegion> = Vec::new();
    for row in 0..height {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut edge = 0usize;
        for (c, width) in widths.iter().enumerate() {
            if c > 0 {
                spans.push(Span::styled(COLUMN_RULE.to_string(), table_border_style()));
                edge += COLUMN_RULE_WIDTH;
            }
            match wrapped[c].get(row) {
                Some(cell) => {
                    spans.extend(cell.spans.iter().cloned());
                    // A cell's lines are consecutive from the row's first, so its
                    // first line is row 0 here — the id the caller's rebase carries.
                    cell_regions.push(CellRegion {
                        content_row: row,
                        col_start: edge,
                        col_end: edge + *width,
                        cell_id: 0,
                        seam: cell.seam.clone(),
                    });
                    links.extend(cell.links.iter().map(|l| LinkRegion {
                        content_row: row,
                        col_start: edge + l.col_start,
                        col_end: edge + l.col_end,
                        url: l.url.clone(),
                        dirs: Vec::new(),
                    }));
                }
                // This cell is shorter than the row: hold its column open.
                None => spans.push(Span::styled(" ".repeat(*width), cell_style)),
            }
            edge += *width;
        }
        lines.push(Line::from(spans));
    }
    (lines, links, cell_regions)
}

/// Build a DIM box-drawing separator row: `─` fill per column, `─┼─` at the
/// column junctions so each `┼` lines up with the `│` above it.
///
/// ONE rule serves both grid boundaries — under the header and between adjacent
/// body rows — so the two never drift apart into different-looking chrome.
fn table_separator_line(widths: &[usize]) -> Line<'static> {
    let mut rule = String::new();
    for (c, width) in widths.iter().enumerate() {
        if c > 0 {
            rule.push_str("\u{2500}\u{253c}\u{2500}");
        }
        for _ in 0..*width {
            rule.push('\u{2500}');
        }
    }
    Line::from(Span::styled(rule, table_border_style()))
}

/// If `rest` opens with `delim` and has a later closing `delim`, return the
/// content between them and the bytes consumed (both delimiters + content).
/// Rejects an empty span (e.g. `****`) so the delimiter falls back to literal.
fn match_delim<'a>(rest: &'a str, delim: &str) -> Option<(&'a str, usize)> {
    let after = rest.strip_prefix(delim)?;
    let close = after.find(delim)?;
    if close == 0 {
        return None;
    }
    Some((&after[..close], delim.len() * 2 + close))
}

/// If `rest` opens a `[label](url)` inline link, return `(label, url, consumed)`
/// where `consumed` is the byte length of the whole `[..](..)` run. Requires a
/// `]` closing the label immediately followed by `(` and a later `)`; neither
/// label nor url may contain its own closing bracket (no nesting). Any
/// unclosed/malformed form (e.g. `[text](`) returns `None` so the `[` falls back
/// to literal text, mirroring the unclosed-delimiter behavior.
///
/// `[]()` — empty on BOTH sides — is rejected too, which is [`match_delim`]'s
/// empty-span rule applied to the other bracket form. There is nothing to show for
/// it: the empty-LABEL fallback renders the url instead, and here the url is empty
/// as well, so accepting it emits an EMPTY span and silently swallows four
/// characters the transcript actually contains. Rejecting it renders them as the
/// literal text they are, and — the part `view::LINK_PROBE_BYTE_BUDGET` rests on —
/// keeps this empty form from being REPEATABLE: accepted, `[]()` emits one empty
/// span per four bytes, so a line of them carries a span count no byte measure can
/// price. Refusing it here is what bounds that count; it does not make every span
/// non-empty, and the budget does not need it to (see that constant's doc for the
/// bound, and [`regions_from_inline`] for the zero-width-region half).
/// An empty label with a REAL url keeps working: that fallback is deliberate.
fn match_link(rest: &str) -> Option<(&str, &str, usize)> {
    let after_open = rest.strip_prefix('[')?;
    let label_end = after_open.find(']')?;
    let label = &after_open[..label_end];
    let after_paren = after_open[label_end + 1..].strip_prefix('(')?;
    let url_end = after_paren.find(')')?;
    let url = &after_paren[..url_end];
    if label.is_empty() && url.is_empty() {
        return None;
    }
    // '[' + label + ']' + '(' + url + ')'
    let consumed = 1 + label_end + 1 + 1 + url_end + 1;
    Some((label, url, consumed))
}

/// The URL schemes snapback recognises and is willing to hand to the OS opener.
///
/// An ALLOWLIST, not a denylist, because the input is a hostile, undocumented
/// transcript: the question asked is "is this one of the two things a preview link
/// is allowed to be", never "is this one of the things we remembered to forbid".
const OPENABLE_SCHEMES: &[&str] = &["http://", "https://"];

/// Does `s` BEGIN with a scheme from [`OPENABLE_SCHEMES`]?
///
/// ONE rule with TWO readers, which is the whole reason it is a function rather
/// than a pair of `starts_with` calls. [`match_autolink`] asks it of the REMAINING
/// LINE, to decide whether a bare url starts here; `resume::opener_argv` — the gate
/// every opened link passes through — asks it of a RESOLVED url, because a
/// `[label](url)` target is authored by the transcript and reaches the opener
/// verbatim, the bracket form being scheme-checked nowhere on the way in the way an
/// autolink is. `tui::update::resolve_link_click` asks it a third time, to split a
/// clicked hit into `LinkClick::Opening` or `LinkClick::RefusedScheme` before
/// anything is said or spawned. Written out separately they would drift, and the
/// drift shows up as the renderer underlining something the opener silently refuses.
///
/// The scheme match is ASCII CASE-INSENSITIVE, because RFC 3986 schemes are:
/// `HTTPS://example.com` genuinely IS an https link, and refusing it under a status
/// line reading "only http/https links open" tells the reader something untrue about
/// the url in front of them. The comparison runs over BYTES rather than a `str`
/// slice: `s[..scheme.len()]` PANICS when that byte index lands inside a multi-byte
/// character, and a url led by one is reachable from a hostile transcript, whereas
/// `as_bytes().get(..)` answers `None` for a too-short input and can never panic.
/// Pure and allocation-free — nothing is lowercased, only compared.
pub(crate) fn has_openable_scheme(s: &str) -> bool {
    OPENABLE_SCHEMES.iter().any(|scheme| {
        s.as_bytes()
            .get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme.as_bytes()))
    })
}

/// If `rest` begins with a bare `http://` / `https://` autolink, return the URL
/// slice and its byte length. The scheme match is ASCII CASE-INSENSITIVE, the rule
/// being [`has_openable_scheme`]'s alone. The URL runs to the first ASCII whitespace
/// or angle bracket; a trailing run of sentence punctuation (`.,;:!?`) is excluded so
/// a URL ending a sentence renders cleanly. A bare scheme with no host is not a link
/// — and THAT test must ignore case for the same reason the first one does, or an
/// uppercase `HTTP://` would clear the predicate, miss a case-sensitive guard, and
/// render underlined over a url with no host to open.
fn match_autolink(rest: &str) -> Option<(&str, usize)> {
    if !has_openable_scheme(rest) {
        return None;
    }
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>'))
        .unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if OPENABLE_SCHEMES
        .iter()
        .any(|scheme| url.eq_ignore_ascii_case(scheme))
    {
        return None;
    }
    Some((url, url.len()))
}

/// One rendered link within a single inline run, in DISPLAY columns RELATIVE to
/// the start of that run (before any block prefix like a list bullet is added).
/// [`markdown_body_lines_collect`] rebases these onto the finished line to build
/// a [`LinkRegion`], so mouse click-to-open can find the url behind an underlined
/// label without ever emitting OSC 8 or showing the url.
#[derive(Debug, Clone, PartialEq)]
struct InlineLink {
    /// Display column where the visible label starts (inclusive).
    col_start: usize,
    /// Display column just past the visible label (exclusive).
    col_end: usize,
    /// The link target, retained here even though it is never rendered.
    url: String,
}

/// Parse inline markdown (`` `code` ``, `**bold**`/`__bold__`,
/// `*italic*`/`_italic_`, `[text](url)` links, and bare `http(s)://` autolinks)
/// into styled spans over `base`, drawing links per `render`.
///
/// Thin wrapper over [`parse_inline_collect`] that discards the link-region
/// metadata — the single scan implementation lives there, so the styled output
/// and the recorded link columns can never diverge. Callers that need the link
/// regions call `parse_inline_collect` directly: the prose branches of
/// [`markdown_body_lines_collect`], and GRID table cells via [`wrap_cell_spans`].
/// What is left on this wrapper measures or re-emits text that carries no
/// clickable region — column widths, a record-mode cell, a stacked header label —
/// so those callers pass [`LinkRender::Inert`]: a label with no region must not
/// look like a link.
fn parse_inline(text: &str, base: Style, render: LinkRender) -> Vec<Span<'static>> {
    parse_inline_collect(text, base, render).0
}

/// Parse inline markdown into styled spans AND the display-column span of every
/// rendered link, in one left-to-right scan.
///
/// Inline code wins first (no emphasis inside it), then links/autolinks, then
/// bold, then italic (recursing so `**a `b`**` styles the code inside the bold).
/// A link renders its VISIBLE label in the style `render` picks
/// ([`LinkRender::label_style`]): under [`LinkRender::Clickable`] that is
/// [`link_style`] — `LightBlue`, ITALIC and UNDERLINED — patched over `base` so an
/// enclosing bold/italic/quote run keeps its modifiers; under [`LinkRender::Inert`]
/// it is `base` itself, so the label reads as the run's own text. Either way the url
/// is not shown, keeping the line at the label's display width (no OSC 8 or embedded
/// escapes), and an empty label falls back to showing the url. An unclosed
/// delimiter or malformed link is emitted as literal text. Always returns at least
/// one span so a blank line still occupies a row.
///
/// Alongside the spans it records an [`InlineLink`] for each link/autolink at the
/// DISPLAY column it occupies (measured with `unicode-width`, so multi-byte / wide
/// labels map to the right cells) — under BOTH renders, since `render` changes a
/// label's style and nothing else. A bold/italic run recurses with the same
/// `render` and its nested links are shifted by the run's own starting column, so
/// `**[a](u)**` still yields a correctly-placed region.
fn parse_inline_collect(
    text: &str,
    base: Style,
    render: LinkRender,
) -> (Vec<Span<'static>>, Vec<InlineLink>) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut links: Vec<InlineLink> = Vec::new();
    let mut plain = String::new();
    // Display column of the NEXT span to emit (== display width of spans so far).
    let mut col = 0usize;
    let mut i = 0;

    while i < text.len() {
        let rest = &text[i..];

        // Inline code: `...`. An EMPTY one is rejected, which is `match_delim`'s
        // empty-span rule owed to the third delimiter form: a bare pair renders
        // nothing, so accepting it would swallow both backticks and push an EMPTY
        // span. That span is not merely invisible — it is the span the probe budget
        // cannot price, since `view::LINK_PROBE_BYTE_BUDGET` charges a candidate in
        // BYTES while `view::highlight_matched_spans` copies per SPAN. Falls back to
        // literal text, as every other unmatched delimiter here does.
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(close) = after.find('`').filter(|&c| c > 0) {
                col += flush_plain(&mut plain, &mut spans, base);
                let content = after[..close].to_string();
                let width = display_width(&content);
                // A backticked file path is clickable though it keeps its dim code
                // look: the region is recorded here, the style is not touched.
                if backtick_target(&content).is_some() {
                    links.push(InlineLink {
                        col_start: col,
                        col_end: col + width,
                        url: content.clone(),
                    });
                }
                col += width;
                spans.push(Span::styled(content, code_style()));
                i += 1 + close + 1;
                continue;
            }
        }
        // Inline link: [label](url) -> link-styled label (url not shown), region
        // recorded.
        if let Some((label, url, consumed)) = match_link(rest) {
            col += flush_plain(&mut plain, &mut spans, base);
            let shown = if label.is_empty() { url } else { label };
            let width = display_width(shown);
            links.push(InlineLink {
                col_start: col,
                col_end: col + width,
                url: url.to_string(),
            });
            spans.push(Span::styled(shown.to_string(), render.label_style(base)));
            col += width;
            i += consumed;
            continue;
        }
        // Bare autolink: http(s)://... -> link-styled url, region recorded.
        if let Some((url, consumed)) = match_autolink(rest) {
            col += flush_plain(&mut plain, &mut spans, base);
            let width = display_width(url);
            links.push(InlineLink {
                col_start: col,
                col_end: col + width,
                url: url.to_string(),
            });
            spans.push(Span::styled(url.to_string(), render.label_style(base)));
            col += width;
            i += consumed;
            continue;
        }
        // Bold: **...** or __...__
        if let Some((content, consumed)) =
            match_delim(rest, "**").or_else(|| match_delim(rest, "__"))
        {
            col += flush_plain(&mut plain, &mut spans, base);
            col += extend_with_nested(
                &mut spans,
                &mut links,
                col,
                content,
                base.add_modifier(Modifier::BOLD),
                render,
            );
            i += consumed;
            continue;
        }
        // Italic: *...* or _..._
        if let Some((content, consumed)) = match_delim(rest, "*").or_else(|| match_delim(rest, "_"))
        {
            col += flush_plain(&mut plain, &mut spans, base);
            col += extend_with_nested(
                &mut spans,
                &mut links,
                col,
                content,
                base.add_modifier(Modifier::ITALIC),
                render,
            );
            i += consumed;
            continue;
        }

        // Ordinary character.
        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        i += ch.len_utf8();
    }

    col += flush_plain(&mut plain, &mut spans, base);
    let _ = col; // final column not needed past the last flush
    if spans.is_empty() {
        // Keep blank lines as a (styled) empty span so height counting sees a row.
        spans.push(Span::styled(String::new(), base));
    }
    (spans, links)
}

/// Recurse into a bold/italic `content` run at display column `base_col`, append
/// its spans, rebase its nested links by `base_col`, and return the run's display
/// width so the caller can advance its column cursor. Keeps the emphasis recursion
/// and the link-column bookkeeping in exactly one place.
fn extend_with_nested(
    spans: &mut Vec<Span<'static>>,
    links: &mut Vec<InlineLink>,
    base_col: usize,
    content: &str,
    style: Style,
    render: LinkRender,
) -> usize {
    let (sub_spans, sub_links) = parse_inline_collect(content, style, render);
    for mut link in sub_links {
        link.col_start += base_col;
        link.col_end += base_col;
        links.push(link);
    }
    let width = spans_display_width(&sub_spans);
    spans.extend(sub_spans);
    width
}

/// Flush any accumulated plain text as a `base`-styled span, returning the display
/// width flushed (`0` when empty) so the inline scan can advance its column cursor.
fn flush_plain(plain: &mut String, spans: &mut Vec<Span<'static>>, base: Style) -> usize {
    if plain.is_empty() {
        return 0;
    }
    let width = display_width(plain);
    spans.push(Span::styled(std::mem::take(plain), base));
    width
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::command::{
        MARKER_COMMAND_CAVEAT, MARKER_COMMAND_OUTPUT, MARKER_SYSTEM_REMINDER,
        MARKER_TASK_NOTIFICATION,
    };
    use crate::store::label::peer_origin;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A comfortably wide preview pane for the fixtures whose subject is NOT
    /// shrink-to-fit, so an ordinary transcript table renders at its natural
    /// width. A plain test literal, deliberately tied to no production constant:
    /// nothing caps a table short of its pane, so this number binds these
    /// fixtures alone and a test that needs another pane just passes one.
    ///
    /// It is a comfortable width, NOT a no-wrap guarantee — a cell wider than
    /// this still wraps and a grid still shrinks to it, which is exactly what
    /// `overwide_multibyte_cell_wraps_on_grapheme_cluster_boundaries` pins.
    const WIDE: usize = 96;

    fn fixture(folder: &str, file: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("store")
            .join(folder)
            .join(file)
    }

    /// A fixture under `tests/fixtures/preview/` — deliberately OUTSIDE the `store/`
    /// discovery root, so a preview-only format edge case is handed straight to the
    /// renderer and can never disturb the exact discovered/session counts `store`'s
    /// own tests pin.
    fn preview_fixture(file: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("preview")
            .join(file)
    }

    /// Text-only convenience over [`render_file_collect`] for the transcript-shape
    /// tests that assert markers/structure rather than link regions. No known
    /// agents, so the `agent-name` fallback stays inert (see [`render_file_known`]
    /// for tests that exercise it), and no open folds, so a peer node renders
    /// COLLAPSED (see [`render_file_expanded`]).
    fn render_file(path: &Path, width: usize) -> Text<'static> {
        render_file_expanded(path, width, &[]).text
    }

    /// Like [`render_file`] but with an explicit set of known DEFINED agents, so a
    /// test can exercise the validated `agent-name` fallback.
    fn render_file_known(path: &Path, width: usize, known: &[&str]) -> Text<'static> {
        let known: HashSet<&str> = known.iter().copied().collect();
        render_file_collect(path, width, &known, &HashSet::new(), &HashSet::new()).text
    }

    /// Like [`render_file`] but with an explicit set of OPEN fold keys, so a test
    /// can exercise the expanded shape end to end through the JSONL path rather
    /// than by calling [`peer_node_lines`] directly.
    fn render_file_expanded(path: &Path, width: usize, expanded: &[&str]) -> RenderedPreview {
        let expanded: HashSet<&str> = expanded.iter().copied().collect();
        render_file_collect(path, width, &HashSet::new(), &expanded, &HashSet::new())
    }

    /// The empty set, for [`test_stream`]'s two borrows: no known agents, and no
    /// open fold keys.
    static EMPTY_SET: std::sync::LazyLock<HashSet<&'static str>> =
        std::sync::LazyLock::new(HashSet::new);

    /// The [`StreamContext`] a test hands a single record or block: `mode` over
    /// `index`, with no known agents and no open folds, at [`WIDE`].
    fn test_stream(mode: RenderMode, index: &SubagentIndex) -> StreamContext<'_> {
        StreamContext {
            mode,
            width: WIDE,
            known_agents: &EMPTY_SET,
            expanded: &EMPTY_SET,
            failed: &EMPTY_SET,
            index,
        }
    }

    /// Flatten a `Text` back to a plain string (span contents joined, lines by
    /// `\n`) so structural markers can be asserted independent of styling.
    fn flatten(text: &Text) -> String {
        text.lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Find the first line whose LEADING span content equals `needle` (the turn
    /// marker), ignoring any trailing DIM timestamp annotation span.
    fn line_led_by<'a>(text: &'a Text, needle: &str) -> Option<&'a Line<'a>> {
        text.lines
            .iter()
            .find(|l| l.spans.first().map(|s| s.content.as_ref()) == Some(needle))
    }

    /// EVERY line led by `needle`, in transcript order — for the tests that assert a
    /// PER-TURN annotation across a multi-turn session, where checking only the first
    /// turn would pass against a hoisted (file-level) value.
    fn lines_led_by<'a>(text: &'a Text, needle: &str) -> Vec<&'a Line<'a>> {
        text.lines
            .iter()
            .filter(|l| l.spans.first().map(|s| s.content.as_ref()) == Some(needle))
            .collect()
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "snapback-preview-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// The optimistic reply tail echoes the sent message under a `▶ you` turn plus
    /// a pending `● claude` placeholder while a quick-reply is in flight, then drops
    /// the echo — leaving only the placeholder — once the caller signals the real
    /// turn has landed (`echo_message = None`). Styled exactly like real turns, no
    /// embedded ANSI.
    #[test]
    fn pending_reply_turns_echoes_then_yields_to_the_real_turn() {
        // Before the real turn lands: echo the message + a "sending…" placeholder.
        let with_echo = pending_reply_turns(Some("hello there"), "\u{280b} sending\u{2026}", WIDE);
        let text = flatten(&Text::from(with_echo));
        assert!(text.contains(YOU_MARKER), "echoes a `you` turn:\n{text}");
        assert!(text.contains("hello there"), "echoes the message:\n{text}");
        assert!(
            text.contains(CLAUDE_MARKER) && text.contains("sending"),
            "has a pending claude placeholder:\n{text}"
        );

        // After it lands: no echoed `you` turn, only the pending claude placeholder,
        // so the real turn (rendered by the reload) is never doubled.
        let no_echo = pending_reply_turns(None, "\u{280b} cooking\u{2026}", WIDE);
        let text = flatten(&Text::from(no_echo));
        assert!(
            !text.contains(YOU_MARKER),
            "no echoed `you` turn once landed:\n{text}"
        );
        assert!(
            text.contains(CLAUDE_MARKER) && text.contains("cooking"),
            "keeps the placeholder until the send finishes:\n{text}"
        );
        // Styling is via ratatui Style, never embedded ANSI (TERMINAL-SAFE STYLING).
        assert!(!text.contains('\u{1b}'), "reply tail must not embed ANSI");
    }

    // --- peer message node ----------------------------------------------------

    /// The encoded-cwd fixture folder holding the four peer-message sessions.
    const PEER_FOLDER: &str = "-Users-me-project-epsilon";
    /// `origin.from` of the hand-back fixture's peer record — a real agent stem.
    const PEER_STEM: &str = "a03505fe4b1c2d3e0";

    /// Build a minimal peer record so the pure helpers can be exercised without a
    /// file. `origin` is spelled out per case rather than templated, because the
    /// gate's whole job is to tell these shapes apart.
    fn peer_record(origin: Value) -> Value {
        serde_json::json!({
            "type": "user",
            "timestamp": "2026-08-20T14:15:00.000Z",
            "origin": origin,
            "message": {"content": "Another Claude session sent a message:\n<agent-message from=\"x\">\nbody\n</agent-message>"}
        })
    }

    /// The harness preamble is dropped up to and including its closing sentence
    /// — and so is the newline that separates it from the report, so the node
    /// opens on the report rather than on a blank line. FAIL-SOFT: a body with
    /// no marker (a genuine cross-session note) comes back untouched.
    #[test]
    fn strip_handback_preamble_drops_the_marker_and_keeps_an_unmarked_body() {
        let body = format!("[Subagent hand-back] Boilerplate. {HANDBACK_PREAMBLE_MARKER}\n  ## Result\n  \n  Done.");
        assert_eq!(strip_handback_preamble(&body), "  ## Result\n  \n  Done.");

        let unmarked = "We are forked sibling sessions on the same worktree.";
        assert_eq!(
            strip_handback_preamble(unmarked),
            unmarked,
            "a body with no marker must be rendered whole"
        );
    }

    /// The uniform two-space indent the harness writes is removed; a body with no
    /// shared indent is returned untouched. A whitespace-only line (`"  "`, which
    /// is how the harness writes a blank report line) does not vote on the
    /// prefix and is emitted empty.
    #[test]
    fn dedent_uniformly_strips_a_shared_indent_and_refuses_a_ragged_one() {
        assert_eq!(
            dedent_uniformly("  ## Result\n  \n  - one\n    - nested"),
            "## Result\n\n- one\n  - nested"
        );

        let flush = "We are forked sibling sessions.\n\nTake preview.rs.";
        assert_eq!(
            dedent_uniformly(flush),
            flush,
            "nothing shared, nothing cut"
        );
        let ragged = "  indented\nflush left";
        assert_eq!(dedent_uniformly(ragged), ragged, "one flush line vetoes it");
        // A whitespace-only line is not a veto, even indented less than the rest.
        assert_eq!(dedent_uniformly("  a\n \n  b"), "a\n\nb");
    }

    /// Decision 3's binding intent: a sender that is not an agent stem must never
    /// render as a bogus `@handle`. Both sides are reachable against real records
    /// — 134 of 136 `origin.from` values are stems, and the other 2 are an agent
    /// TYPE name and a unix socket path.
    #[test]
    fn peer_label_refuses_a_handle_for_a_non_stem_sender() {
        assert_eq!(peer_label(PEER_STEM), format!("@{PEER_STEM}"));

        for sender in [
            "general-purpose",
            "uds:/tmp/cc-socks/10523.sock",
            "",
            "a03505fe4b1c2d3e",   // one char short of a stem
            "a03505fe4b1c2d3e00", // one char long
            "A03505FE4B1C2D3E0",  // uppercase is not the observed shape
            "z03505fe4b1c2d3e0",  // right length, not hex
        ] {
            assert_eq!(
                peer_label(sender),
                PEER_SESSION_LABEL,
                "`{sender}` is not a stem and must not render as a handle"
            );
            assert!(
                !peer_label(sender).contains('@'),
                "`{sender}` must render no `@` at all"
            );
        }
    }

    /// The whole point: a peer record renders as ONE node line instead of the
    /// `<agent-message …>` frame, and is no longer attributed to `▶ you`. The
    /// session's own typed prompt above it still renders as an ordinary turn.
    #[test]
    fn peer_message_collapses_to_one_node_line_instead_of_the_agent_message_frame() {
        let text = render_file(&fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl"), WIDE);
        let plain = flatten(&text);

        assert!(
            plain.contains(&format!("{PEER_MARKER} @{PEER_STEM}")),
            "missing the peer node head:\n{plain}"
        );
        assert!(
            plain.contains(PEER_EXPAND_AFFORDANCE),
            "a collapsed node must say a click expands it:\n{plain}"
        );
        assert!(
            !plain.contains("<agent-message"),
            "the raw frame must not reach the pane:\n{plain}"
        );
        assert!(
            !plain.contains("webhook retry backoff is fixed"),
            "a collapsed node must not render its body:\n{plain}"
        );
        // The user's own typed turn is untouched.
        assert!(
            plain.contains("Delegate the retry backoff fix"),
            "the human turn must still render:\n{plain}"
        );
        assert!(
            plain.contains(YOU_MARKER),
            "the human turn keeps its `you` marker:\n{plain}"
        );
    }

    /// Expanded, the node renders the STRUCTURAL `origin.body` — preamble
    /// stripped, indent removed — through the same body pass every other turn
    /// takes, beneath a header that now offers to collapse it.
    #[test]
    fn expanding_a_peer_node_renders_the_body_without_the_harness_preamble() {
        let record = peer_record(serde_json::json!({
            "kind": "peer",
            "from": PEER_STEM,
            "body": format!(
                "[Subagent hand-back] Boilerplate that is not the report. \
                 {HANDBACK_PREAMBLE_MARKER}\n  ## Result\n  \n  - one backoff, applied per attempt"
            ),
        }));
        let origin = peer_origin(&record).expect("gate admits the record");
        let open: HashSet<&str> = [PEER_STEM].into_iter().collect();
        let lines = peer_node_lines(&origin, &open, &record, &mut None, WIDE).lines;
        let plain = flatten(&Text::from(lines));

        assert!(
            plain.contains("Result"),
            "an expanded node renders the report:\n{plain}"
        );
        assert!(
            plain.contains("one backoff, applied per attempt"),
            "an expanded node renders the whole report:\n{plain}"
        );
        assert!(
            !plain.contains("Boilerplate") && !plain.contains(HANDBACK_PREAMBLE_MARKER),
            "the harness preamble is dropped:\n{plain}"
        );
        assert!(
            plain.contains(PEER_COLLAPSE_AFFORDANCE) && !plain.contains(PEER_EXPAND_AFFORDANCE),
            "an expanded node offers to collapse:\n{plain}"
        );
        // The markdown pass PRESERVES a list item's own indent (it renders
        // `  • item` for an indented one), so the rendered bullet's column is
        // what says whether the harness indent was removed before the pass ran.
        assert!(
            plain.contains("\u{2022} one backoff"),
            "the report renders as a list:\n{plain}"
        );
        assert!(
            !plain.contains("  \u{2022} one backoff"),
            "the uniform indent is removed before the markdown pass:\n{plain}"
        );
    }

    /// A sender that is not an agent stem renders the generic label and NO `@`
    /// anywhere on the line. The same fixture's body is flush-left and carries no
    /// preamble, so it also pins that both body transforms fail soft.
    #[test]
    fn a_non_stem_peer_sender_renders_a_peer_session_and_never_an_at_handle() {
        let path = fixture(PEER_FOLDER, "sess-peer-nonstem-1.jsonl");
        let text = render_file(&path, WIDE);
        let node = text
            .lines
            .iter()
            .find(|l| {
                l.spans
                    .first()
                    .is_some_and(|s| s.content.starts_with(PEER_MARKER))
            })
            .expect("the non-stem peer record still collapses to a node");
        let head: String = node.spans.iter().map(|s| s.content.as_ref()).collect();

        assert!(
            head.contains(PEER_SESSION_LABEL),
            "a socket path is not a handle: {head}"
        );
        assert!(
            !head.contains('@'),
            "no bogus `@handle` on the line: {head}"
        );
        assert!(
            !head.contains("uds:"),
            "the raw sender identity is not shown: {head}"
        );

        // Fail-soft, both transforms, on the body this record actually carries.
        let body = "We are forked sibling sessions on the same worktree.\n\nI am holding \
                    tests/fixtures/store while I add the peer records. Take \
                    src/store/preview.rs and we will not collide.";
        assert_eq!(strip_handback_preamble(body), body, "no preamble to strip");
        assert_eq!(
            dedent_uniformly(body),
            body,
            "flush left: nothing to dedent"
        );
    }

    /// The bare origins that dominate the store — 221 `human` and 278
    /// `task-notification` records carrying `{"kind":…}` and nothing else — still
    /// render as ordinary `▶ you` turns. Collapsing them would hide the user's own
    /// prompts. The `task-notification` turn keeps the existing control-wrapper
    /// marker it has always rendered.
    #[test]
    fn bare_origin_kinds_still_render_ordinary_you_turns() {
        let text = render_file(&fixture(PEER_FOLDER, "sess-origin-bare-1.jsonl"), WIDE);
        let plain = flatten(&text);

        assert!(
            !plain.contains(PEER_MARKER),
            "a bare origin must never collapse to a peer node:\n{plain}"
        );
        assert!(
            plain.contains("Run the fixture sweep"),
            "a `human` string turn still renders:\n{plain}"
        );
        assert!(
            plain.contains("now add the missing regression guard"),
            "a `human` typed-block turn still renders:\n{plain}"
        );
        assert!(
            plain.contains(MARKER_TASK_NOTIFICATION),
            "a `task-notification` turn keeps its existing marker:\n{plain}"
        );
        assert_eq!(
            plain.matches(YOU_MARKER).count(),
            3,
            "all three bare-origin turns stay `you` turns:\n{plain}"
        );
    }

    /// THE constraint: the `<agent-message …>` frame is never parsed. This record
    /// quotes a whole hand-back — opener, `from="…"` attribute, harness preamble
    /// and indented report — inside a fenced code block, and carries NO
    /// record-level `origin`. Every cue a text matcher would key on is present,
    /// and it must still render as an ordinary `▶ you` turn with its quote intact.
    #[test]
    fn an_agent_message_frame_in_text_alone_never_collapses_a_turn() {
        let text = render_file(&fixture(PEER_FOLDER, "sess-frame-text-1.jsonl"), WIDE);
        let plain = flatten(&text);

        assert!(
            !plain.contains(PEER_MARKER),
            "text alone must never collapse a turn:\n{plain}"
        );
        assert!(
            plain.contains(YOU_MARKER),
            "the quoting turn stays a `you` turn:\n{plain}"
        );
        assert!(
            plain.contains("<agent-message from=\"abc\">"),
            "the quoted frame is content and must survive verbatim:\n{plain}"
        );
        assert!(
            plain.contains("Line one of the quoted report."),
            "the quoted report must survive:\n{plain}"
        );
        assert!(
            plain.contains("Can the preview collapse that to a single line?"),
            "the user's own question must survive:\n{plain}"
        );
    }

    /// The collapsed line carries the sender, the timestamp and the affordance —
    /// and NOTHING else. No byte count, turn count or line count (resolved
    /// decision 5), which an exact match on the whole line is what pins.
    #[test]
    fn the_collapsed_peer_line_carries_no_size_segment() {
        let text = render_file(&fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl"), WIDE);
        let head = text
            .lines
            .iter()
            .find(|l| {
                l.spans
                    .first()
                    .is_some_and(|s| s.content.starts_with(PEER_MARKER))
            })
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .expect("the peer record collapses to a node");

        // The turn above it shares the day, so the timestamp is the compact form.
        assert_eq!(
            head,
            format!("{PEER_MARKER} @{PEER_STEM} \u{b7} 14:15 \u{b7} {PEER_EXPAND_AFFORDANCE}"),
        );
        // TERMINAL-SAFE STYLING: named-ANSI `Style`, never an embedded escape.
        assert!(!head.contains('\u{1b}'), "the node must not embed ANSI");
    }

    /// The fold state decides the node's shape, and it is read END TO END through
    /// the JSONL path — not just by the helper. With the node's key in the open
    /// set the report renders and the header offers to collapse; with the set
    /// empty it does not. A renderer that ignored its new argument would keep the
    /// collapsed half of this passing and fail the expanded half.
    #[test]
    fn the_expanded_set_decides_whether_a_peer_node_renders_its_body() {
        let path = fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl");

        let closed = flatten(&render_file_expanded(&path, WIDE, &[]).text);
        assert!(
            !closed.contains("webhook retry backoff is fixed"),
            "a key outside the set stays collapsed:\n{closed}"
        );

        let open = flatten(&render_file_expanded(&path, WIDE, &[PEER_STEM]).text);
        assert!(
            open.contains("webhook retry backoff is fixed"),
            "a key IN the set renders the report:\n{open}"
        );
        assert!(
            open.contains(PEER_COLLAPSE_AFFORDANCE) && !open.contains(PEER_EXPAND_AFFORDANCE),
            "an open node offers to collapse:\n{open}"
        );
        assert!(
            !open.contains(HANDBACK_PREAMBLE_MARKER),
            "the harness preamble is still dropped end to end:\n{open}"
        );
    }

    /// The node's [`FoldRegion`] addresses its HEADER row, not the blank
    /// separator above it and not some row the running rebase drifted to.
    ///
    /// The fixture puts a summary, a typed prompt and an assistant turn ABOVE the
    /// node deliberately: a node at row 0 would let an off-by-N in the running
    /// offset pass unnoticed, so the assertion is made against a node several
    /// turns down and cross-checked against the text actually rendered.
    #[test]
    fn a_peer_nodes_fold_region_lands_on_its_header_row_below_several_turns() {
        let rendered = render_file_expanded(
            &fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl"),
            WIDE,
            &[],
        );
        assert_eq!(
            rendered.folds.len(),
            1,
            "the one peer record yields the one fold region"
        );
        let region = &rendered.folds[0];
        assert_eq!(region.key, PEER_STEM, "keyed by `origin.from`, not `uuid`");

        // Several turns render above the node, so this is a real offset test.
        let header_row = region.content_row;
        assert!(
            header_row >= 4,
            "the fixture must place turns above the node, or this proves nothing \
             (header_row={header_row})"
        );

        // The recorded row IS the header: the blank separator is the row ABOVE.
        let row_text = |row: usize| -> String {
            rendered.text.lines[row]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        let header = row_text(header_row);
        assert!(
            header.starts_with(PEER_MARKER),
            "the fold region must address the header, not row {header_row}: {header:?}"
        );
        assert!(
            row_text(header_row - 1).is_empty(),
            "the row above the header is the node's blank separator, not the header"
        );

        // The whole header line is the click target.
        assert_eq!(
            (region.col_start, region.col_end),
            (0, display_width(&header)),
            "the region spans the header's full display width"
        );
    }

    /// A peer node contributes NO [`MarkerLine`], collapsed or expanded, while the
    /// ordinary turns around it keep theirs.
    ///
    /// The pinned preview row shows a marker verbatim, and a node's header ends in
    /// a click affordance the pinned row cannot honor, so the node stays out of
    /// the list and the row goes on naming the turn above it. Asserted at the
    /// producer, where a stray marker would otherwise render a perfectly ordinary
    /// transcript.
    #[test]
    fn a_peer_node_contributes_no_marker_to_the_pinned_row() {
        let path = fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl");
        for open in [&[][..], &[PEER_STEM][..]] {
            let rendered = render_file_expanded(&path, WIDE, open);
            let header_row = rendered
                .folds
                .first()
                .expect("the hand-back renders its fold region")
                .content_row;
            assert!(
                rendered.markers.iter().all(|m| m.content_row != header_row
                    && m.line
                        .spans
                        .first()
                        .is_none_or(|s| !s.content.starts_with(PEER_MARKER))),
                "no marker may address the node's header (open={open:?})"
            );
            assert!(
                rendered.markers.iter().any(|m| m.content_row > header_row),
                "the turn BELOW the node still pins, or the list is vacuous (open={open:?})"
            );
        }
    }

    /// A peer record with a BODY but NO `origin.from` renders EXPANDED, carries NO
    /// fold region and shows NO affordance text.
    ///
    /// The gate is exactly `type:"user"` + `origin.kind:"peer"` + a non-empty
    /// `origin.body`, and does not require `from`. Rendering such a record
    /// collapsed would draw a closed node with nothing to click, putting its body
    /// permanently out of reach — a UI data-loss bug. No record in the live store
    /// is shaped this way today; the branch exists so one never can hide content.
    #[test]
    fn a_peer_record_with_no_sender_renders_expanded_and_claims_no_click() {
        let record = peer_record(serde_json::json!({
            "kind": "peer",
            "body": format!("Preamble. {HANDBACK_PREAMBLE_MARKER}\n  a body no click could reach"),
        }));
        let origin = peer_origin(&record).expect("the gate does not require `from`");
        let Block { lines, folds, .. } =
            peer_node_lines(&origin, &HashSet::new(), &record, &mut None, WIDE);
        let plain = flatten(&Text::from(lines));

        assert!(
            folds.is_empty(),
            "no fold key means no clickable region:\n{plain}"
        );
        assert!(
            plain.contains("a body no click could reach"),
            "a node nothing can open must render OPEN:\n{plain}"
        );
        assert!(
            !plain.contains(PEER_EXPAND_AFFORDANCE) && !plain.contains(PEER_COLLAPSE_AFFORDANCE),
            "an unclickable node must not promise a click:\n{plain}"
        );
        assert!(
            plain.contains(&format!("{PEER_MARKER} {PEER_SESSION_LABEL}")),
            "the header still says a peer session sent it:\n{plain}"
        );
    }

    /// The three fold shapes, straight off the sender and the open-key set.
    #[test]
    fn peer_fold_reads_the_open_set_and_refuses_a_keyless_node() {
        let open: HashSet<&str> = [PEER_STEM].into_iter().collect();
        assert_eq!(peer_fold(Some(PEER_STEM), &open), PeerFold::Expanded);
        assert_eq!(
            peer_fold(Some(PEER_STEM), &HashSet::new()),
            PeerFold::Collapsed
        );
        assert_eq!(
            peer_fold(Some("another-sender"), &open),
            PeerFold::Collapsed
        );
        assert_eq!(peer_fold(None, &open), PeerFold::Unfoldable);

        // Only a COLLAPSED node hides its body, and only a foldable one claims a
        // click.
        assert!(!PeerFold::Collapsed.shows_body());
        assert!(PeerFold::Expanded.shows_body());
        assert!(PeerFold::Unfoldable.shows_body());
        assert_eq!(PeerFold::Unfoldable.affordance(), None);
        assert_eq!(
            PeerFold::Collapsed.affordance(),
            Some(PEER_EXPAND_AFFORDANCE)
        );
        assert_eq!(
            PeerFold::Expanded.affordance(),
            Some(PEER_COLLAPSE_AFFORDANCE)
        );
    }

    // --- injected-context node ------------------------------------------------

    /// The command-started fixture: an `isMeta` caveat, a local `/model` with its
    /// output, then `/review-branch` and its `isMeta` skill body.
    const COMMAND_FIXTURE: (&str, &str) = ("-Users-me-project-zeta", "sess-command-prompt-1.jsonl");
    /// The skill body's fold key: its record `uuid` behind the injected prefix.
    const SKILL_BODY_KEY: &str = "injected:zeta-5";
    /// A word ONLY the skill body says, so its presence on a line proves the
    /// body rendered there.
    const SKILL_BODY_WORD: &str = "zetaskillonly";

    fn command_fixture() -> PathBuf {
        let (folder, file) = COMMAND_FIXTURE;
        fixture(folder, file)
    }

    /// Every line led by the injected marker, flattened.
    fn injected_headers(text: &Text) -> Vec<String> {
        text.lines
            .iter()
            .filter(|l| {
                l.spans
                    .first()
                    .is_some_and(|s| s.content.starts_with(INJECTED_MARKER))
            })
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// The whole point: a skill body — and a caveat — renders as ONE node line
    /// that says Claude Code added it, instead of a `▶ you` turn dumping the
    /// instructions. The command the user DID type still reads `▷ /name args`.
    #[test]
    fn injected_context_folds_to_one_node_line_instead_of_a_you_turn() {
        let text = render_file(&command_fixture(), WIDE);
        let plain = flatten(&text);

        assert_eq!(
            injected_headers(&text),
            vec![
                // The caveat opens the file, so its time carries the date.
                format!("{INJECTED_MARKER} \u{b7} 09-25 08:00 \u{b7} {PEER_EXPAND_AFFORDANCE}"),
                format!("{INJECTED_MARKER} \u{b7} 08:05 \u{b7} {PEER_EXPAND_AFFORDANCE}"),
            ],
            "one collapsed node per injected record, carrying WHEN and the click:\n{plain}"
        );
        assert!(
            !plain.contains(SKILL_BODY_WORD) && !plain.contains("Your task is"),
            "a collapsed node must not render its body:\n{plain}"
        );
        assert!(
            plain.contains("\u{25b7} /review-branch PR #42 in a separate worktree"),
            "the command the user typed still renders as a command line:\n{plain}"
        );
        assert_eq!(
            plain.matches(YOU_MARKER).count(),
            3,
            "only the three records the user's commands wrote stay `you` turns — the \
             caveat and the skill body are not the user's:\n{plain}"
        );
        assert!(!plain.contains('\u{1b}'), "the node must not embed ANSI");
    }

    /// The fold key is the record `uuid` behind the prefix, and it decides the
    /// shape END TO END: with the key open the body renders — and is reported as
    /// the one run search must not mark — beneath a header offering to collapse.
    #[test]
    fn opening_an_injected_node_renders_its_body_as_an_unindexed_run() {
        let closed = render_file_expanded(&command_fixture(), WIDE, &[]);
        assert!(
            closed.unindexed.is_empty(),
            "a collapsed node draws no body, so there is nothing to skip"
        );

        let open = render_file_expanded(&command_fixture(), WIDE, &[SKILL_BODY_KEY]);
        let plain = flatten(&open.text);
        assert!(
            plain.contains(SKILL_BODY_WORD),
            "an open node renders its body:\n{plain}"
        );
        assert!(
            injected_headers(&open.text)
                .iter()
                .any(|h| h.ends_with(PEER_COLLAPSE_AFFORDANCE)),
            "an open node offers to collapse:\n{plain}"
        );
        assert_eq!(open.unindexed.len(), 1, "one open node, one unindexed run");

        // The run covers EXACTLY the body: every line saying the skill's words is
        // inside it, and the header above it is not.
        let region = open
            .folds
            .iter()
            .find(|f| f.key == SKILL_BODY_KEY)
            .expect("the open node is still clickable");
        let run = &open.unindexed[0];
        assert_eq!(
            run.content_row,
            region.content_row + 1,
            "the run starts right under the header"
        );
        assert!(
            open.is_indexed_line(region.content_row),
            "the header is not skipped"
        );
        for (i, line) in open.text.lines.iter().enumerate() {
            let said = line
                .spans
                .iter()
                .any(|s| s.content.contains(SKILL_BODY_WORD));
            if said {
                assert!(!open.is_indexed_line(i), "body line {i} must be unindexed");
            }
        }
        assert!(
            open.is_indexed_line(run.content_row + run.len),
            "the claude turn after the body is searchable again"
        );
    }

    /// The node's [`FoldRegion`] addresses its HEADER on row 1 of its block —
    /// the row `fold_scroll_delta` anchors on — not the blank above it.
    #[test]
    fn an_injected_nodes_fold_region_lands_on_its_header_row() {
        let rendered = render_file_expanded(&command_fixture(), WIDE, &[]);
        let region = rendered
            .folds
            .iter()
            .find(|f| f.key == SKILL_BODY_KEY)
            .expect("the skill body yields a fold region keyed by its uuid");
        let row_text = |row: usize| -> String {
            rendered.text.lines[row]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        let header = row_text(region.content_row);
        assert!(
            header.starts_with(INJECTED_MARKER),
            "the region must address the header: {header:?}"
        );
        assert!(
            row_text(region.content_row - 1).is_empty(),
            "the row above the header is the node's blank separator"
        );
        assert_eq!(
            (region.col_start, region.col_end),
            (0, display_width(&header)),
            "the region spans the header's full display width"
        );
    }

    /// An injected node contributes NO [`MarkerLine`], collapsed or expanded, for
    /// the peer node's reason (see `a_peer_node_contributes_no_marker_to_the_pinned_row`),
    /// while the turns around it keep theirs — so the pinned row never shows a
    /// skill body's header, nor a `you` marker for text nobody typed.
    #[test]
    fn an_injected_node_contributes_no_marker_to_the_pinned_row() {
        for open in [&[][..], &[SKILL_BODY_KEY][..]] {
            let rendered = render_file_expanded(&command_fixture(), WIDE, open);
            let header_rows: Vec<usize> = rendered
                .text
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    l.spans
                        .first()
                        .is_some_and(|s| s.content.starts_with(INJECTED_MARKER))
                })
                .map(|(row, _)| row)
                .collect();
            assert_eq!(
                header_rows.len(),
                2,
                "the fixture renders its two injected nodes (open={open:?})"
            );
            assert!(
                rendered
                    .markers
                    .iter()
                    .all(|m| !header_rows.contains(&m.content_row)
                        && m.line
                            .spans
                            .first()
                            .is_none_or(|s| !s.content.starts_with(INJECTED_MARKER))),
                "no marker may address an injected node's header (open={open:?})"
            );
            assert!(
                header_rows
                    .iter()
                    .all(|&header| rendered.markers.iter().any(|m| m.content_row > header)),
                "a turn BELOW each node still pins, or the check is vacuous (open={open:?})"
            );
        }
    }

    /// An injected record with NO `uuid` has no fold key: it renders OPEN, claims
    /// no click and promises none — a collapsed node nobody can open would put its
    /// body out of reach. Its body is still unindexed text.
    #[test]
    fn an_injected_record_with_no_uuid_renders_open_and_claims_no_click() {
        let record = serde_json::json!({
            "type": "user", "isMeta": true, "timestamp": "2026-09-25T08:05:00.000Z",
            "message": {"content": "Continue from where you left off."}
        });
        let Block {
            lines,
            folds,
            unindexed,
            ..
        } = injected_node_lines(
            "Continue from where you left off.",
            &HashSet::new(),
            &record,
            &mut None,
            WIDE,
        );
        let plain = flatten(&Text::from(lines));

        assert!(
            folds.is_empty(),
            "no uuid means no clickable region:\n{plain}"
        );
        assert!(
            plain.contains("Continue from where you left off."),
            "a node nothing can open must render OPEN:\n{plain}"
        );
        assert!(
            !plain.contains(PEER_EXPAND_AFFORDANCE) && !plain.contains(PEER_COLLAPSE_AFFORDANCE),
            "an unclickable node must not promise a click:\n{plain}"
        );
        assert_eq!(
            unindexed,
            vec![UnindexedRows {
                content_row: PEER_HEADER_BLOCK_ROW + 1,
                len: 1
            }],
            "the open body is still text the index never held"
        );
    }

    /// ORDER: a hand-back carries `isMeta` too, and it must stay a PEER node —
    /// its sender on the header, `origin.from` as its fold key — never fold under
    /// "added by claude code".
    #[test]
    fn a_peer_handback_with_is_meta_stays_a_peer_node() {
        let record = serde_json::json!({
            "type": "user", "isMeta": true, "uuid": "peer-record-uuid",
            "timestamp": "2026-08-20T14:15:00.000Z",
            "origin": {"kind": "peer", "from": PEER_STEM, "body": "the report"},
            "message": {"content": "Another Claude session sent a message: the report"}
        });
        let index = SubagentIndex::default();
        let Block {
            lines,
            folds,
            unindexed,
            ..
        } = render_record(
            &record,
            &mut AgentState::default(),
            &mut None,
            &test_stream(RenderMode::Session, &index),
        )
        .expect("a hand-back renders");
        let plain = flatten(&Text::from(lines));

        assert!(
            plain.contains(&format!("{PEER_MARKER} @{PEER_STEM}")),
            "the hand-back keeps its sender label:\n{plain}"
        );
        assert!(
            !plain.contains(INJECTED_MARKER),
            "a hand-back is not injected context:\n{plain}"
        );
        assert_eq!(
            folds.iter().map(|f| f.key.as_str()).collect::<Vec<_>>(),
            vec![PEER_STEM],
            "and keeps `origin.from` as its fold key, not its uuid"
        );
        assert!(unindexed.is_empty(), "a hand-back's text is indexed");
    }

    #[test]
    fn is_indexed_line_is_false_only_inside_a_run() {
        let rendered = RenderedPreview {
            unindexed: vec![UnindexedRows {
                content_row: 3,
                len: 2,
            }],
            ..RenderedPreview::default()
        };
        let indexed: Vec<bool> = (0..7).map(|i| rendered.is_indexed_line(i)).collect();
        assert_eq!(indexed, [true, true, true, false, false, true, true]);
        assert!(RenderedPreview::default().is_indexed_line(0));
    }

    // --- fold node styling ------------------------------------------------------

    /// The first line of `text` whose leading span STARTS with `marker` — a fold
    /// node's header, whose marker the peer node fuses with its sender.
    fn node_header<'a>(text: &'a Text, marker: &str) -> &'a Line<'a> {
        text.lines
            .iter()
            .find(|l| {
                l.spans
                    .first()
                    .is_some_and(|s| s.content.starts_with(marker))
            })
            .unwrap_or_else(|| panic!("no `{marker}` node header"))
    }

    /// A fold node's TITLE is never dimmed — only an open body recedes. For both
    /// kinds, the header's marker span keeps its full intensity and its Magenta
    /// family cue; the peer title is BOLD and the injected one is not, so the
    /// harness's own context still reads quieter than another agent's message.
    #[test]
    fn fold_node_titles_are_undimmed_magenta_and_only_the_peer_title_is_bold() {
        let peer = render_file(&fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl"), WIDE);
        let injected = render_file(&command_fixture(), WIDE);

        for (text, marker, bold) in [
            (&peer, PEER_MARKER, true),
            (&injected, INJECTED_MARKER, false),
        ] {
            let header = node_header(text, marker);
            let plain: String = header.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                plain.ends_with(PEER_EXPAND_AFFORDANCE),
                "the node must be collapsed, or this pins the wrong shape: {plain}"
            );
            let title = header.spans[0].style;
            assert!(
                !title.add_modifier.contains(Modifier::DIM),
                "the `{marker}` title is not dimmed: {title:?}"
            );
            assert_eq!(
                title.fg,
                Some(Color::Magenta),
                "`{marker}` keeps its family color"
            );
            assert_eq!(
                title.add_modifier.contains(Modifier::BOLD),
                bold,
                "`{marker}` title bold should be {bold}: {title:?}"
            );
        }
    }

    /// An OPEN node's body recedes — every span DIM — while its title above it
    /// does not, and the markdown pass's own styling survives beneath the dim: a
    /// `**bold**` word stays BOLD and a link keeps its UNDERLINE. Style only: the
    /// body's text is byte-identical to the plain body pass, so no wrap, column or
    /// region can move. Pinned for BOTH kinds, since each renders its own body.
    #[test]
    fn an_open_fold_nodes_body_is_dim_and_keeps_its_markdown_styling() {
        const BODY: &str = "The **retry** backoff now applies per attempt; see [the PR](https://example.com/pr/1).";
        const INJECTED_UUID_KEY: &str = "injected:dim-body-1";

        let peer = peer_record(serde_json::json!({
            "kind": "peer",
            "from": PEER_STEM,
            "body": BODY,
        }));
        let injected = serde_json::json!({
            "type": "user", "isMeta": true, "uuid": "dim-body-1",
            "timestamp": "2026-08-20T14:15:00.000Z",
            "message": {"content": BODY}
        });
        let open: HashSet<&str> = [PEER_STEM, INJECTED_UUID_KEY].into_iter().collect();
        let origin = peer_origin(&peer).expect("gate admits the record");
        let peer_lines = peer_node_lines(&origin, &open, &peer, &mut None, WIDE).lines;
        let injected_lines = injected_node_lines(BODY, &open, &injected, &mut None, WIDE).lines;

        let plain_body = flatten(&Text::from(collapse_body_lines(BODY, WIDE)));
        for (kind, lines) in [("peer", peer_lines), ("injected", injected_lines)] {
            let header = &lines[PEER_HEADER_BLOCK_ROW];
            assert!(
                header
                    .spans
                    .last()
                    .is_some_and(|s| s.content.ends_with(PEER_COLLAPSE_AFFORDANCE)),
                "{kind}: the node must be open, or this pins nothing: {header:?}"
            );
            assert!(
                !header.spans[0].style.add_modifier.contains(Modifier::DIM),
                "{kind}: an open node's title is not dimmed with its body: {:?}",
                header.spans[0].style
            );

            let body = &lines[PEER_HEADER_BLOCK_ROW + 1..];
            assert_eq!(
                flatten(&Text::from(body.to_vec())),
                plain_body,
                "{kind}: dimming is style only — the body's text must not change"
            );
            let spans: Vec<&Span> = body.iter().flat_map(|l| l.spans.iter()).collect();
            assert!(!spans.is_empty(), "{kind}: an open node renders its body");
            assert!(
                spans
                    .iter()
                    .all(|s| s.style.add_modifier.contains(Modifier::DIM)),
                "{kind}: every body span is dim: {spans:?}"
            );
            let style_of = |needle: &str| {
                spans
                    .iter()
                    .find(|s| s.content.as_ref() == needle)
                    .unwrap_or_else(|| panic!("{kind}: no `{needle}` span in {spans:?}"))
                    .style
            };
            assert!(
                style_of("retry").add_modifier.contains(Modifier::BOLD),
                "{kind}: a bold word keeps BOLD beneath the dim"
            );
            assert!(
                style_of("the PR")
                    .add_modifier
                    .contains(Modifier::UNDERLINED),
                "{kind}: a link keeps its underline beneath the dim"
            );
        }
    }

    /// The recede belongs to the NODE alone: beside an OPEN peer node, the
    /// session's own `▶ you` prompt above it and claude's reply below it render
    /// at full intensity, and the `▶ you` head keeps its BOLD.
    #[test]
    fn turns_around_an_open_fold_node_are_not_dimmed() {
        let rendered = render_file_expanded(
            &fixture(PEER_FOLDER, "sess-peer-handback-1.jsonl"),
            WIDE,
            &[PEER_STEM],
        );
        assert!(
            flatten(&rendered.text).contains("webhook retry backoff is fixed"),
            "the node must be open, or this proves nothing"
        );

        for said in [
            "Delegate the retry backoff fix",
            "The backoff fix landed; both callers share it.",
        ] {
            let line = rendered
                .text
                .lines
                .iter()
                .find(|l| l.spans.iter().any(|s| s.content.contains(said)))
                .unwrap_or_else(|| panic!("no line saying `{said}`"));
            assert!(
                line.spans
                    .iter()
                    .all(|s| !s.style.add_modifier.contains(Modifier::DIM)),
                "an ordinary turn body is never dimmed: {:?}",
                line.spans
            );
        }
        let you = line_led_by(&rendered.text, YOU_MARKER).expect("the typed prompt renders");
        assert!(
            you.spans[0].style.add_modifier.contains(Modifier::BOLD)
                && !you.spans[0].style.add_modifier.contains(Modifier::DIM),
            "the `▶ you` head stays bold and undimmed: {:?}",
            you.spans[0].style
        );
    }

    // --- delegation line ------------------------------------------------------

    /// The delegation fixture: an `Agent` launch that joins a meta file, an
    /// `Agent` launch that joins none, a `Task`-named launch that joins one, and
    /// the first launch's hand-back.
    const DELEGATION_FIXTURE: (&str, &str) =
        ("-Users-me-project-epsilon", "sess-delegation-1.jsonl");
    /// The first launch's agent id: the stem of its transcript, and the id its
    /// hand-back names as `origin.from`.
    const DELEGATION_KEY: &str = "a1b2c3d4e5f6a7b8c";
    /// The first launch's line, flattened. Its description spells a markdown link,
    /// drawn verbatim.
    const AUDITOR_HEADER: &str =
        "  \u{25c6} delegated to @parser-auditor \u{b7} Audit the parser per \
                                  [docs](https://example.com) \u{b7} (click to view)";
    /// The `Task`-named launch's line, flattened.
    const DOCS_WRITER_HEADER: &str =
        "  \u{25c6} delegated to @docs-writer \u{b7} Refresh the parser docs \u{b7} (click to view)";

    fn delegation_fixture() -> PathBuf {
        let (folder, file) = DELEGATION_FIXTURE;
        fixture(folder, file)
    }

    /// Every flattened line that is a delegation line.
    fn delegation_headers(text: &Text) -> Vec<String> {
        text.lines
            .iter()
            .map(line_text)
            .filter(|line| line.trim_start().starts_with(DELEGATION_MARKER))
            .collect()
    }

    /// The whole point: a launch whose `tool_use.id` joins a meta file renders as
    /// ONE node line naming the agent and its description, where it used to render
    /// `[tool_use: Agent]`. An exact match on the whole line pins that it carries
    /// nothing else — no timestamp, no size segment.
    #[test]
    fn a_launch_that_joins_a_meta_file_renders_a_delegation_node() {
        let text = render_file(&delegation_fixture(), WIDE);
        let plain = flatten(&text);

        assert_eq!(
            delegation_headers(&text),
            vec![AUDITOR_HEADER, DOCS_WRITER_HEADER],
            "one collapsed node per joined launch, in transcript order:\n{plain}"
        );
        assert!(
            plain.contains("Delegating the parser audit now."),
            "the text block beside the launch still renders:\n{plain}"
        );
        assert!(!plain.contains('\u{1b}'), "the node must not embed ANSI");
    }

    /// A launch with NO meta file keeps today's marker, unchanged: the orphan
    /// `Agent` launch is the one `[tool_use: Agent]` line left, still DIM.
    #[test]
    fn a_launch_that_joins_no_meta_file_keeps_its_tool_use_marker() {
        let text = render_file(&delegation_fixture(), WIDE);
        let markers: Vec<&Line> = text
            .lines
            .iter()
            .filter(|line| line_text(line) == "  [tool_use: Agent]")
            .collect();

        assert_eq!(
            markers.len(),
            1,
            "only the orphan launch keeps the marker:\n{}",
            flatten(&text)
        );
        assert_eq!(markers[0].spans.len(), 1);
        assert_eq!(markers[0].spans[0].style, marker_style());
    }

    /// The join reads the block's `id` and NEVER its `name`: a launch named `Task`
    /// that joins renders as a node, exactly like an `Agent` one.
    #[test]
    fn the_join_ignores_the_tool_name() {
        let text = render_file(&delegation_fixture(), WIDE);
        let plain = flatten(&text);

        assert!(
            plain.lines().any(|line| line == DOCS_WRITER_HEADER),
            "the `Task`-named launch renders its node:\n{plain}"
        );
        assert!(
            !plain.contains("[tool_use: Task]"),
            "and not the marker:\n{plain}"
        );
    }

    /// The join, block by block: no `id`, or an `id` that is not a string, keeps
    /// the marker; an `id` that joins is a delegation line even with no `name` at
    /// all, and claims one subagent region.
    #[test]
    fn only_a_string_id_that_joins_makes_a_launch_a_node() {
        let index = subagents::index_for(&delegation_fixture());
        let stream = test_stream(RenderMode::Session, &index);
        let render = |block: Value| {
            let content = Value::Array(vec![block]);
            let (lines, _, regions, _) = assistant_lines(&content, &stream);
            (flatten(&Text::from(lines)), regions.len())
        };

        assert_eq!(
            render(serde_json::json!({"type": "tool_use", "name": "Agent"})),
            ("  [tool_use: Agent]".to_string(), 0)
        );
        assert_eq!(
            render(serde_json::json!({"type": "tool_use", "id": 7, "name": "Agent"})),
            ("  [tool_use: Agent]".to_string(), 0)
        );
        let (node, regions) =
            render(serde_json::json!({"type": "tool_use", "id": "toolu_delegation_1"}));
        assert_eq!(node, AUDITOR_HEADER);
        assert_eq!(regions, 1);
    }

    /// The header's look: the marker and handle in the peer node's own style, the
    /// description and the affordance as DIM annotations, behind an unstyled
    /// in-turn indent.
    #[test]
    fn a_delegation_header_draws_its_marker_in_peer_style_and_its_annotations_dim() {
        let text = render_file(&delegation_fixture(), WIDE);
        let header = text
            .lines
            .iter()
            .find(|line| line_text(line) == AUDITOR_HEADER)
            .expect("the joined launch renders its node");
        let spans: Vec<(&str, Style)> = header
            .spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style))
            .collect();

        assert_eq!(
            spans,
            vec![
                (IN_TURN_INDENT, Style::default()),
                ("\u{25c6} delegated to @parser-auditor", peer_style()),
                (
                    " \u{b7} Audit the parser per [docs](https://example.com)",
                    marker_style()
                ),
                (" \u{b7} (click to view)", marker_style()),
            ]
        );
        assert!(marker_style().add_modifier.contains(Modifier::DIM));
    }

    /// A delegation line is NOT a fold node: each joined launch claims one
    /// [`SubagentRegion`] naming its subagent, over the line's whole width, and no
    /// [`FoldRegion`]. The hand-back of the same agent keeps its own fold region,
    /// the only one carrying that agent's id, so nothing ties the two lines into
    /// one node any more.
    #[test]
    fn a_delegation_line_claims_a_subagent_region_and_no_fold_region() {
        let rendered = render_file_expanded(&delegation_fixture(), WIDE, &[]);
        let row_text = |row: usize| line_text(&rendered.text.lines[row]);
        let regions: Vec<(String, &str, &str)> = rendered
            .subagents
            .iter()
            .map(|region| {
                (
                    row_text(region.content_row),
                    region.agent_id.as_str(),
                    region.agent_type.as_str(),
                )
            })
            .collect();

        assert_eq!(
            regions,
            vec![
                (AUDITOR_HEADER.to_string(), DELEGATION_KEY, "parser-auditor"),
                (
                    DOCS_WRITER_HEADER.to_string(),
                    "c2d3e4f5a6b7c8d9e",
                    "docs-writer"
                ),
            ],
            "one region per joined launch, on its own line, and none for the orphan"
        );
        for region in &rendered.subagents {
            assert_eq!(
                (region.col_start, region.col_end),
                (0, display_width(&row_text(region.content_row))),
                "each region spans its line's whole display width"
            );
        }
        assert_eq!(
            rendered
                .folds
                .iter()
                .map(|fold| (fold.key.as_str(), row_text(fold.content_row)))
                .map(|(key, row)| (key, row.starts_with(PEER_MARKER)))
                .collect::<Vec<_>>(),
            vec![(DELEGATION_KEY, true)],
            "the hand-back is the one fold node; no delegation line claims a fold"
        );
    }

    /// A delegation line costs exactly the one line the marker it replaces did:
    /// the same transcript with its meta files removed renders the same number of
    /// lines, and differs only on the two launch rows.
    #[test]
    fn a_delegation_line_costs_the_one_line_its_marker_did() {
        let fixture = delegation_fixture();
        let dir = unique_temp_dir("delegation-no-meta");
        let session = dir.join("sess-delegation-1.jsonl");
        std::fs::copy(&fixture, &session).expect("copy the session");
        let from = subagents::subagents_dir(&fixture).expect("the fixture's subagents dir");
        let to = subagents::subagents_dir(&session).expect("the copy's subagents dir");
        std::fs::create_dir_all(&to).expect("create the copy's subagents dir");
        for entry in std::fs::read_dir(&from).expect("list the fixture's subagents") {
            let name = entry.expect("a dir entry").file_name();
            if !name.to_string_lossy().ends_with(".meta.json") {
                std::fs::copy(from.join(&name), to.join(&name)).expect("copy a subagent file");
            }
        }

        let with_meta = render_file(&fixture, WIDE);
        let without_meta = render_file(&session, WIDE);

        assert!(
            delegation_headers(&without_meta).is_empty(),
            "the copy must lose every node, or this proves nothing:\n{}",
            flatten(&without_meta)
        );
        assert_eq!(with_meta.lines.len(), without_meta.lines.len());
        let differing: Vec<(String, String)> = with_meta
            .lines
            .iter()
            .zip(&without_meta.lines)
            .map(|(with, without)| (line_text(with), line_text(without)))
            .filter(|(with, without)| with != without)
            .collect();
        assert_eq!(
            differing,
            vec![
                (
                    AUDITOR_HEADER.to_string(),
                    "  [tool_use: Agent]".to_string()
                ),
                (
                    DOCS_WRITER_HEADER.to_string(),
                    "  [tool_use: Task]".to_string()
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The session's own render never draws a line of a subagent's transcript,
    /// whatever fold keys are open: the key that opens the hand-back is that
    /// agent's id, and it opens the hand-back alone.
    #[test]
    fn the_sessions_own_render_never_draws_a_subagents_transcript() {
        let rendered = render_file_expanded(&delegation_fixture(), WIDE, &[DELEGATION_KEY]);
        let plain = flatten(&rendered.text);

        assert!(
            plain.contains("the malformed-line fixtures already cover each shape"),
            "the hand-back must be open, or this proves nothing:\n{plain}"
        );
        assert!(
            delegation_headers(&rendered.text).contains(&AUDITOR_HEADER.to_string()),
            "the launch is still its one line:\n{plain}"
        );
        assert!(
            !plain.contains(SUBAGENT_PROMPT_MARKER) && !plain.contains("Splitting off"),
            "no line of the subagent's transcript is drawn:\n{plain}"
        );
    }

    // --- the subagent view ----------------------------------------------------

    /// The nested launch's agent id: the agent the first launch's own transcript
    /// delegates to.
    const NESTED_KEY: &str = "b0c1d2e3f4a5b6c7d";
    /// What the nested launch's line opens with, past its in-turn indent.
    const REVIEWER_HEAD: &str = "\u{25c6} delegated to @fixture-reviewer";
    /// The brief the nested agent was given: text only its own transcript holds.
    const REVIEWER_PROMPT: &str = "Review the malformed-line fixtures.";
    /// The link the first launch's subagent spells in its own transcript.
    const AUDITOR_BODY_LINK: &str = "https://example.com/parser";

    /// [`render_subagent`] over `session` for `agent_id`, at [`WIDE`], with no
    /// known agents and no open folds.
    fn render_view(session: &Path, agent_id: &str) -> RenderedPreview {
        render_subagent(
            session,
            agent_id,
            WIDE,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
        )
    }

    /// The row of the first line whose text, past its indent, opens with `head`.
    fn row_led_by(rendered: &RenderedPreview, head: &str) -> usize {
        rendered
            .text
            .lines
            .iter()
            .position(|line| line_text(line).trim_start().starts_with(head))
            .unwrap_or_else(|| panic!("no line opens with {head:?}:\n{}", flatten(&rendered.text)))
    }

    /// The flattened text of every line of `rendered`.
    fn texts(rendered: &RenderedPreview) -> Vec<String> {
        rendered.text.lines.iter().map(line_text).collect()
    }

    /// A transcript record of `kind` at `ts`: a session's own when `sidechain` is
    /// false, a subagent's when true.
    fn transcript_record(kind: &str, sidechain: bool, ts: &str, content: Value) -> Value {
        serde_json::json!({
            "type": kind, "isSidechain": sidechain, "timestamp": ts,
            "message": {"role": kind, "content": content}
        })
    }

    /// An assistant record that launches `tool_use_id`, named `Agent`.
    fn launch_record(sidechain: bool, ts: &str, tool_use_id: &str) -> Value {
        transcript_record(
            "assistant",
            sidechain,
            ts,
            serde_json::json!([
                {"type": "tool_use", "id": tool_use_id, "name": "Agent", "input": {}}
            ]),
        )
    }

    /// One subagent of a [`write_delegation_session`]: its agent id, its
    /// `agentType`, the `toolUseId` that launched it, and its transcript.
    type TestAgent<'a> = (&'a str, &'a str, &'a str, Vec<Value>);

    /// Write `records` as the session `<dir>/sess.jsonl`, and each of `agents` as a
    /// meta file and a transcript in that session's own subagents dir. Returns the
    /// session file; the caller removes `dir`.
    fn write_delegation_session(dir: &Path, records: &[Value], agents: &[TestAgent]) -> PathBuf {
        let jsonl = |records: &[Value]| -> String {
            records.iter().map(|record| format!("{record}\n")).collect()
        };
        let session = dir.join("sess.jsonl");
        std::fs::write(&session, jsonl(records)).expect("write the session");
        let subagents_dir = subagents::subagents_dir(&session).expect("a subagents dir");
        std::fs::create_dir_all(&subagents_dir).expect("create the subagents dir");
        for (agent_id, agent_type, tool_use_id, transcript) in agents {
            let meta = serde_json::json!({"agentType": agent_type, "toolUseId": tool_use_id});
            std::fs::write(
                subagents_dir.join(format!("agent-{agent_id}.meta.json")),
                meta.to_string(),
            )
            .expect("write a meta file");
            std::fs::write(
                subagents::transcript_path(&subagents_dir, agent_id),
                jsonl(transcript),
            )
            .expect("write a transcript");
        }
        session
    }

    /// Copy the delegation fixture — the session and every file in its subagents
    /// dir — into a fresh temp dir, so a test can damage one file of it. Returns
    /// the temp dir and the copied session.
    fn copy_delegation_fixture(tag: &str) -> (PathBuf, PathBuf) {
        let fixture = delegation_fixture();
        let dir = unique_temp_dir(tag);
        let session = dir.join("sess-delegation-1.jsonl");
        std::fs::copy(&fixture, &session).expect("copy the session");
        let from = subagents::subagents_dir(&fixture).expect("the fixture's subagents dir");
        let to = subagents::subagents_dir(&session).expect("the copy's subagents dir");
        std::fs::create_dir_all(&to).expect("create the copy's subagents dir");
        for entry in std::fs::read_dir(&from).expect("list the fixture's subagents") {
            let name = entry.expect("a dir entry").file_name();
            std::fs::copy(from.join(&name), to.join(&name)).expect("copy a subagent file");
        }
        (dir, session)
    }

    /// Inside a subagent's transcript every turn is a sidechain one. In
    /// `RenderMode::Subagent` a plain user turn therefore renders — as the
    /// delegator's `▶ prompt`, never `▶ you` — where the session's own render drops
    /// it, and a peer or injected record there keeps its own node.
    #[test]
    fn a_subagents_user_turns_render_as_its_prompt_and_keep_their_nodes() {
        let index = SubagentIndex::default();
        let render = |mode: RenderMode, record: &Value| {
            render_record(
                record,
                &mut AgentState::default(),
                &mut None,
                &test_stream(mode, &index),
            )
            .map(|block| flatten(&Text::from(block.lines)))
        };
        let prompt = transcript_record(
            "user",
            true,
            "2026-10-01T23:50:21.000Z",
            serde_json::json!("Audit the parser."),
        );

        assert_eq!(
            render(RenderMode::Session, &prompt),
            None,
            "the session's own render still drops a sidechain user turn"
        );
        assert_eq!(
            render(RenderMode::Subagent, &prompt).as_deref(),
            Some("\n\u{25b6} prompt \u{b7} 10-01 23:50\nAudit the parser.")
        );

        let mut injected = prompt.clone();
        injected["isMeta"] = Value::Bool(true);
        injected["uuid"] = Value::from("injected-in-a-body");
        let shown = render(RenderMode::Subagent, &injected).expect("an injected node");
        assert!(
            shown.contains(INJECTED_MARKER) && !shown.contains(SUBAGENT_PROMPT_MARKER),
            "{shown}"
        );

        let mut peer = injected.clone();
        peer["origin"] = serde_json::json!({
            "kind": "peer", "from": NESTED_KEY, "body": "the nested report"
        });
        let shown = render(RenderMode::Subagent, &peer).expect("a peer node");
        assert!(
            shown.contains(&format!("{PEER_MARKER} @{NESTED_KEY}"))
                && !shown.contains(SUBAGENT_PROMPT_MARKER),
            "{shown}"
        );
    }

    /// The subagent view draws the subagent's OWN transcript through the session's
    /// record loop: prompt first, each turn drawn as the session's are, at full
    /// intensity — it is the pane's whole content, not a body receding inside the
    /// session's — and its own link clickable where it is drawn. The
    /// `tool_result` record draws nothing.
    #[test]
    fn the_subagent_view_draws_the_subagents_own_transcript() {
        let rendered = render_view(&delegation_fixture(), DELEGATION_KEY);

        assert_eq!(
            texts(&rendered),
            vec![
                "",
                "\u{25b6} prompt \u{b7} 10-01 23:50",
                "Audit the JSONL parser for panics on malformed input and report findings.",
                "",
                "\u{25cf} claude \u{b7} Sonnet 5 \u{b7} 10-02 00:05",
                "Splitting off the fixture review.",
                "  \u{25c6} delegated to @fixture-reviewer \u{b7} Review malformed fixtures \u{b7} \
                 (click to view)",
                "",
                "\u{25cf} claude \u{b7} Sonnet 5 \u{b7} 00:19",
                "No panics found; see the parser notes for details.",
            ]
        );
        let prompt = row_led_by(&rendered, SUBAGENT_PROMPT_MARKER);
        assert_eq!(rendered.text.lines[prompt].spans[0].style, you_style());
        let link = rendered
            .links
            .iter()
            .find(|link| link.url == AUDITOR_BODY_LINK)
            .expect("the transcript's link is clickable");
        assert_eq!(
            line_text(&rendered.text.lines[link.content_row]),
            "No panics found; see the parser notes for details."
        );
        assert!(rendered.folds.is_empty() && rendered.unindexed.is_empty());
    }

    /// A launch inside a subagent's transcript is a delegation line of its own,
    /// joined against the same session's index: its region names the NESTED
    /// subagent, on the row it is drawn on, and that subagent's own view draws its
    /// own transcript — drill-down is a switch per level, never a body nested in a
    /// body.
    #[test]
    fn a_launch_inside_a_subagents_transcript_names_the_nested_subagent() {
        let outer = render_view(&delegation_fixture(), DELEGATION_KEY);
        let nested_row = row_led_by(&outer, REVIEWER_HEAD);

        assert_eq!(
            outer
                .subagents
                .iter()
                .map(|region| (
                    region.content_row,
                    region.agent_id.as_str(),
                    region.agent_type.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![(nested_row, NESTED_KEY, "fixture-reviewer")]
        );
        assert!(!flatten(&outer.text).contains(REVIEWER_PROMPT));

        let nested = render_view(&delegation_fixture(), NESTED_KEY);
        assert_eq!(
            texts(&nested),
            vec![
                "",
                "\u{25b6} prompt \u{b7} 10-02 00:05",
                REVIEWER_PROMPT,
                "",
                "\u{25cf} claude \u{b7} Sonnet 5 \u{b7} 00:14",
                "The fixtures already cover every malformed shape.",
            ]
        );
    }

    /// The view's turns feed the pinned row: every `▶ prompt` and `● claude` turn
    /// leaves its marker on its own row. They never feed a restorable model — the
    /// subagent answered on Sonnet, the session last on Opus, and the reply box
    /// must keep naming the session's.
    #[test]
    fn a_subagent_view_collects_its_turn_markers_but_never_a_model() {
        let rendered = render_view(&delegation_fixture(), DELEGATION_KEY);
        let marker_rows: Vec<usize> = rendered.markers.iter().map(|m| m.content_row).collect();
        let turn_rows: Vec<usize> = rendered
            .text
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                let text = line_text(line);
                text.starts_with(SUBAGENT_PROMPT_MARKER) || text.starts_with(CLAUDE_MARKER)
            })
            .map(|(row, _)| row)
            .collect();

        assert_eq!(turn_rows.len(), 3, "premise: the transcript's three turns");
        assert_eq!(marker_rows, turn_rows);
        for marker in &rendered.markers {
            assert_eq!(
                marker.line, rendered.text.lines[marker.content_row],
                "a marker is its turn's own line, verbatim"
            );
        }
        assert_eq!(rendered.last_model, None);
        assert_eq!(
            render_file_expanded(&delegation_fixture(), WIDE, &[])
                .last_model
                .as_deref(),
            Some("Opus 5.5"),
            "premise: the session itself restores a model"
        );
    }

    /// A view that cannot be drawn is ONE dim line saying so, never a panic and
    /// never an empty pane that leaves the click looking like it did nothing: a
    /// transcript that is missing, one that is a dir, ones with no line a render
    /// can draw, and an agent id the session never launched.
    #[test]
    fn a_subagent_view_whose_transcript_cannot_be_drawn_says_so() {
        type Damage = fn(&Path);
        let cases: [(&str, Damage); 4] = [
            ("missing", |path| {
                std::fs::remove_file(path).expect("remove the transcript")
            }),
            ("dir", |path| {
                std::fs::remove_file(path).expect("remove the transcript");
                std::fs::create_dir_all(path).expect("a dir in its place");
            }),
            ("empty", |path| {
                std::fs::write(path, "").expect("empty the transcript")
            }),
            ("garbage", |path| {
                std::fs::write(path, "not json\n{\n[1,2]\n\u{0}\n").expect("garble it")
            }),
        ];
        let says_so = |tag: &str, rendered: &RenderedPreview| {
            assert_eq!(texts(rendered), vec![SUBAGENT_UNREADABLE], "{tag}");
            let spans = &rendered.text.lines[0].spans;
            assert!(
                spans
                    .iter()
                    .all(|span| span.style.add_modifier.contains(Modifier::DIM)),
                "{tag}: {spans:?}"
            );
        };
        for (tag, damage) in cases {
            let (dir, session) = copy_delegation_fixture(&format!("subagent-view-{tag}"));
            let subagents_dir = subagents::subagents_dir(&session).expect("a subagents dir");
            damage(&subagents::transcript_path(&subagents_dir, DELEGATION_KEY));
            says_so(tag, &render_view(&session, DELEGATION_KEY));
            let _ = std::fs::remove_dir_all(&dir);
        }
        says_so(
            "unknown",
            &render_view(&delegation_fixture(), "f0f0f0f0f0f0f0f0f"),
        );
    }

    /// A subagent's render judges whether its run ENDED over every record it
    /// streamed — open while its last turn is a reply still being written, ended
    /// by a hand-back answered as its last turn — and no other render judges
    /// anything: not the session's own, and not one that drew no line, even
    /// where the records it did parse would have read as open.
    #[test]
    fn a_subagent_render_judges_whether_its_run_ended_and_no_other_render_does() {
        assert_eq!(
            render_view(&delegation_fixture(), DELEGATION_KEY).run_ended,
            Some(RunVerdict::Open),
            "its last reply carries no stop reason"
        );

        let dir = unique_temp_dir("subagent-view-run-ended");
        let text = |text: &str| serde_json::json!([{"type": "text", "text": text}]);
        let handback = serde_json::json!([{
            "type": "tool_use", "id": "toolu_h", "name": "SubagentHandback",
            "input": {"message": "done"}
        }]);
        let answer = serde_json::json!([{
            "type": "tool_result", "tool_use_id": "toolu_h", "content": "ok"
        }]);
        let session = write_delegation_session(
            &dir,
            &[launch_record(false, "2026-10-05T10:01:00Z", "toolu_done")],
            &[(
                "a0000000000000d01",
                "finisher",
                "toolu_done",
                vec![
                    transcript_record("user", true, "2026-10-05T10:01:01Z", text("Go.")),
                    transcript_record("assistant", true, "2026-10-05T10:02:00Z", handback),
                    transcript_record("user", true, "2026-10-05T10:02:01Z", answer),
                ],
            )],
        );
        assert_eq!(
            render_view(&session, "a0000000000000d01").run_ended,
            Some(RunVerdict::Finished)
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            render_file_expanded(&delegation_fixture(), WIDE, &[]).run_ended,
            None,
            "the session's own render"
        );
        assert_eq!(
            render_view(&delegation_fixture(), "f0f0f0f0f0f0f0f0f").run_ended,
            None,
            "an unknown agent"
        );
        let (dir, session) = copy_delegation_fixture("subagent-view-run-ended-garbage");
        let subagents_dir = subagents::subagents_dir(&session).expect("a subagents dir");
        std::fs::write(
            subagents::transcript_path(&subagents_dir, DELEGATION_KEY),
            "not json\n{\"type\":\"attachment\"}\n",
        )
        .expect("garble it");
        assert_eq!(
            render_view(&session, DELEGATION_KEY).run_ended,
            None,
            "a transcript that drew no line"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bound agent is per stream: the view starts from no binding whatever the
    /// session had bound at the launch, and a binding inside the transcript labels
    /// the subagent's own later turns.
    #[test]
    fn a_subagent_view_starts_from_no_bound_agent() {
        const AGENT: &str = "a0000000000000b01";
        let dir = unique_temp_dir("subagent-view-bound-agent");
        let bind = |name: &str| serde_json::json!({"type": "agent-setting", "agentSetting": name});
        let text = |text: &str| serde_json::json!([{"type": "text", "text": text}]);
        let session = write_delegation_session(
            &dir,
            &[
                bind("lead"),
                transcript_record("user", false, "2026-10-05T10:00:00Z", text("Go.")),
                launch_record(false, "2026-10-05T10:01:00Z", "toolu_bound"),
            ],
            &[(
                AGENT,
                "worker",
                "toolu_bound",
                vec![
                    transcript_record("user", true, "2026-10-05T10:02:00Z", text("Work.")),
                    transcript_record("assistant", true, "2026-10-05T10:03:00Z", text("First.")),
                    bind("swe"),
                    transcript_record("assistant", true, "2026-10-05T10:04:00Z", text("Second.")),
                ],
            )],
        );

        let rendered = render_view(&session, AGENT);
        let claude_turns: Vec<String> = lines_led_by(&rendered.text, CLAUDE_MARKER)
            .into_iter()
            .map(line_text)
            .collect();

        assert_eq!(
            claude_turns,
            vec![
                "\u{25cf} claude \u{b7} 10:03",
                "\u{25cf} claude \u{b7} @swe \u{b7} 10:04",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A transcript whose own launch joins its OWN meta file draws that launch as
    /// one more line naming the same subagent, and the render ends: the view draws
    /// one transcript, so nothing recurses and no cycle guard is needed.
    #[test]
    fn an_agent_that_launches_itself_draws_one_line_naming_itself() {
        const SELF_KEY: &str = "a0000000000000c01";
        let dir = unique_temp_dir("subagent-view-self");
        let session = write_delegation_session(
            &dir,
            &[launch_record(false, "2026-10-05T10:00:00Z", "toolu_self")],
            &[(
                SELF_KEY,
                "looper",
                "toolu_self",
                vec![launch_record(true, "2026-10-05T10:01:00Z", "toolu_self")],
            )],
        );

        let rendered = render_view(&session, SELF_KEY);

        assert_eq!(
            delegation_headers(&rendered.text),
            vec!["  \u{25c6} delegated to @looper \u{b7} (click to view)"]
        );
        assert_eq!(
            rendered
                .subagents
                .iter()
                .map(|region| region.agent_id.as_str())
                .collect::<Vec<_>>(),
            vec![SELF_KEY]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_keeps_turn_separators_and_tool_markers() {
        let text = render_file(
            &fixture("-Users-me-project-alpha", "sess-normal-1.jsonl"),
            WIDE,
        );
        let plain = flatten(&text);
        assert!(
            plain.contains("\u{25b6} you"),
            "missing user separator:\n{plain}"
        );
        assert!(
            plain.contains("\u{25cf} claude"),
            "missing claude separator:\n{plain}"
        );
        assert!(
            plain.contains("[tool_use: Read]"),
            "missing tool marker:\n{plain}"
        );
        // Styling is via ratatui Style, never embedded ANSI escapes.
        assert!(!plain.contains('\u{1b}'), "preview must not embed ANSI");
    }

    #[test]
    fn turn_separators_are_styled_bold() {
        let text = render_file(
            &fixture("-Users-me-project-alpha", "sess-normal-1.jsonl"),
            WIDE,
        );
        for sep in ["\u{25b6} you", "\u{25cf} claude"] {
            let line = line_led_by(&text, sep).unwrap_or_else(|| panic!("no {sep} line"));
            assert!(
                line.spans[0].style.add_modifier.contains(Modifier::BOLD),
                "{sep} separator must be bold"
            );
        }
    }

    /// Every marker [`render_file_collect`] collects addresses the row its OWN line
    /// was rendered on — the `summary` head included, whose block is a SINGLE line
    /// and so carries its marker at block row 0, where a `user` or `assistant`
    /// turn's leading blank line puts theirs at row 1.
    ///
    /// [`RenderedPreview::markers`] has exactly one reader — the pinned preview
    /// banner, through `App::preview_marker_at` — and a marker rebased onto the
    /// wrong row still renders a perfectly ordinary transcript, so nothing in the
    /// drawn text can catch it. That is why the row is pinned HERE, at the producer,
    /// rather than left to a pane test: the banner's own suite resolves WHICH turn
    /// owns a scroll offset, and takes these rows as given.
    ///
    /// INDEPENDENT on both sides. The summary's expected text is read back out of
    /// the FIXTURE's own first record, so re-wording the fixture moves the
    /// expectation with it instead of stranding a hardcoded string; and the rows are
    /// re-derived by walking the rendered `Text` FORWARD for every marker-led line,
    /// never by asking the list under test where its markers are.
    #[test]
    fn collected_markers_address_their_rendered_rows_summary_head_included() {
        let path = fixture("-Users-me-project-alpha", "sess-normal-1.jsonl");
        let raw = std::fs::read_to_string(&path).expect("read the fixture");
        let record: Value = serde_json::from_str(raw.lines().next().expect("a first record"))
            .expect("the first record is JSON");
        assert_eq!(
            record.get("type").and_then(Value::as_str),
            Some("summary"),
            "this fixture must LEAD with a summary record, or the arm under test is \
             never reached"
        );
        // The head renders the fixture's own summary verbatim behind a `# `, so the
        // expectation comes from the INPUT rather than from anything the renderer
        // produced.
        let expected_head = format!(
            "# {}",
            record
                .get("summary")
                .and_then(Value::as_str)
                .expect("a summary record names its summary")
        );

        let rendered = render_file_expanded(&path, WIDE, &[]);
        let text_of =
            |line: &Line<'_>| -> String { line.spans.iter().map(|s| s.content.as_ref()).collect() };

        // Walk the rendered transcript forward for every marker-led line — the `# `
        // head as well as the two turn glyphs. A markdown body header has its hashes
        // STRIPPED by `markdown_body_lines`, so nothing inside a turn can pose as the
        // summary head here.
        let expected: Vec<(usize, String)> = rendered
            .text
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                line.spans.first().is_some_and(|span| {
                    let head = span.content.as_ref();
                    head == YOU_MARKER || head == CLAUDE_MARKER || head == expected_head
                })
            })
            .map(|(row, line)| (row, text_of(line)))
            .collect();
        let actual: Vec<(usize, String)> = rendered
            .markers
            .iter()
            .map(|marker| (marker.content_row, text_of(&marker.line)))
            .collect();

        // The fixture must carry ordinary turns beside the summary, or the rebase
        // past the head's one-line block is never exercised.
        assert!(
            expected.len() > 1,
            "the oracle must find the summary AND real turns: {expected:?}"
        );
        assert_eq!(
            actual, expected,
            "every collected marker must address the row its line was rendered on, \
             in transcript order"
        );
        // The arm this exists for: the head is the FIRST marker and sits at row 0 —
        // its block contributes exactly one line, so there is no leading blank row to
        // rebase past, and the banner has a turn to name at the very top of a
        // summary-led transcript.
        assert_eq!(
            actual.first(),
            Some(&(0, expected_head)),
            "the summary head must be a pinnable marker at the transcript's first row"
        );
    }

    #[test]
    fn markdown_body_styles_headers_emphasis_and_code() {
        let body =
            "# Title\n\nA **bold** and *italic* and `code` word.\n\n```\nfn main() {}\n```\n\n- item";
        let lines = markdown_body_lines(body, WIDE);

        // Header: hashes stripped, styled bold.
        let header = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.as_ref() == "Title"))
            .expect("header line");
        assert!(
            header.spans[0].style.add_modifier.contains(Modifier::BOLD),
            "header must be bold"
        );

        // Emphasis + inline code on the paragraph line.
        let para = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.as_ref() == "bold"))
            .expect("paragraph line");
        let find = |needle: &str| {
            para.spans
                .iter()
                .find(|s| s.content.as_ref() == needle)
                .unwrap_or_else(|| panic!("no span {needle}"))
                .style
        };
        assert!(find("bold").add_modifier.contains(Modifier::BOLD));
        assert!(find("italic").add_modifier.contains(Modifier::ITALIC));
        assert!(
            find("code").add_modifier.contains(Modifier::DIM),
            "inline code is dim"
        );

        // Fenced code: indented + dim, not run through inline parsing.
        let code = lines
            .iter()
            .find(|l| {
                l.spans
                    .iter()
                    .any(|s| s.content.as_ref().contains("fn main"))
            })
            .expect("code line");
        assert!(
            code.spans[0].content.as_ref().starts_with("    "),
            "fenced code is indented"
        );
        assert!(code.spans[0].style.add_modifier.contains(Modifier::DIM));

        // Unordered list bullet.
        assert!(
            lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.as_ref() == "\u{2022} ")),
            "unordered item must render a bullet"
        );
    }

    #[test]
    fn inline_parser_leaves_unclosed_delimiters_literal() {
        // No closing `**` / `` ` `` => emitted verbatim, never panics.
        let spans = parse_inline("a **b and `c", base_style(), LinkRender::Clickable);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "a **b and `c");
    }

    #[test]
    fn blank_body_line_keeps_a_row() {
        // An empty paragraph line yields one (empty) span so height counting and
        // the wrapped-row math still see a visual row.
        let lines = markdown_body_lines("", WIDE);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans.len(), 1);
        assert_eq!(lines[0].spans[0].content.as_ref(), "");
    }

    // --- GFM pipe tables ---------------------------------------------------

    /// Join a single `Line`'s span contents back into its plain text.
    fn line_text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
    }

    #[test]
    fn table_renders_header_separator_and_aligned_body_rows() {
        // A well-formed 2-column table: header + separator + two body rows with
        // a rule between them, all padded to the same total display width (the
        // alignment invariant).
        let body = "| A | B |\n| --- | --- |\n| 1 | 22 |\n| 333 | 4 |";
        let lines = markdown_body_lines(body, WIDE);
        assert_eq!(
            lines.len(),
            5,
            "header + separator + 2 body rows + 1 row rule"
        );

        // Column A width = max(len "A","1","333") = 3; column B = max("B","22","4") = 2.
        // Every rendered line is the same width: 3 + 3 (" │ ") + 2 = 8.
        let widths: Vec<usize> = lines.iter().map(|l| line_text(l).chars().count()).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "all table lines share one width (aligned columns): {widths:?}"
        );
        assert_eq!(widths[0], 8, "3 (col A) + 3 (' │ ') + 2 (col B)");

        // Header is bold; the separator is a DIM box-drawing rule with a junction.
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        let sep = line_text(&lines[1]);
        assert!(
            sep.contains('\u{253c}'),
            "separator has a ┼ junction: {sep}"
        );
        assert!(lines[1].spans[0].style.add_modifier.contains(Modifier::DIM));
        // First body cell "1" left-padded to width 3 (cells now render as
        // inline-parsed spans, so the content + its pad may be separate spans).
        assert!(
            line_text(&lines[2]).starts_with("1  "),
            "first cell left-padded to width 3: {}",
            line_text(&lines[2])
        );
    }

    #[test]
    fn table_alignment_markers_place_padding_left_center_and_right() {
        // Header cells are width 4; single-char body cells expose padding side.
        let body = "| Left | Cent | Rght |\n| :--- | :--: | ---: |\n| x | y | z |";
        let lines = markdown_body_lines(body, WIDE);
        // Each cell is width 4: left pads on the right, center splits the pad,
        // right pads on the left, joined by the DIM " │ " column rules. Assert
        // the whole flattened row so the padding sides are pinned exactly.
        let expected = ["x   ", " \u{2502} ", " y  ", " \u{2502} ", "   z"].concat();
        assert_eq!(line_text(&lines[2]), expected, "left/center/right padding");
    }

    #[test]
    fn pipe_in_prose_without_a_delimiter_row_is_not_a_table() {
        // A `|` in ordinary text with no delimiter row underneath stays a paragraph.
        let body = "This | that and the other.\nJust a normal paragraph.";
        let lines = markdown_body_lines(body, WIDE);
        assert_eq!(lines.len(), 2, "two ordinary paragraph lines, no table");
        let first = line_text(&lines[0]);
        assert_eq!(first, "This | that and the other.");
        // No box-drawing was emitted -> nothing was treated as a table.
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(!joined.contains('\u{2502}') && !joined.contains('\u{253c}'));
    }

    #[test]
    fn ragged_table_degrades_without_panicking() {
        // A short row (padded) and an over-long row (extra cells dropped) must not
        // panic; the table still renders header + separator + two body rows with
        // a rule between them.
        let body = "| A | B | C |\n| --- | --- | --- |\n| 1 |\n| 2 | 3 | 4 | 5 | 6 |";
        let lines = markdown_body_lines(body, WIDE);
        assert_eq!(
            lines.len(),
            5,
            "header + separator + 2 body rows + 1 row rule"
        );
        // Every line stays the same width despite the ragged input.
        let widths: Vec<usize> = lines.iter().map(|l| line_text(l).chars().count()).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "columns stay aligned"
        );
        // The over-long row kept exactly the header's column count: 3 columns
        // means 2 interior " │ " rules (cells now emit a variable span count).
        // It is the LAST line: header, separator, row 1, the row rule, row 2.
        let rules = lines[4]
            .spans
            .iter()
            .filter(|s| s.content.as_ref() == " \u{2502} ")
            .count();
        assert_eq!(
            rules, 2,
            "extra cells beyond the header's 3 columns dropped"
        );
    }

    #[test]
    fn overwide_multibyte_cell_wraps_on_grapheme_cluster_boundaries() {
        // A single-column cell far wider than the width budget, built from 2-byte
        // chars, must WRAP onto continuation lines (never be cut) on cluster
        // boundaries, and never panic.
        let wide = "é".repeat(200);
        let body = format!("| head |\n| --- |\n| {wide} |");
        let lines = markdown_body_lines(&body, WIDE);
        // 200 columns of content in a 96-column column: header + separator + the
        // body row's three visual lines (96 + 96 + 8).
        assert_eq!(lines.len(), 5, "header + separator + 3 wrapped body lines");
        let body_text: String = lines[2..].iter().map(line_text).collect();
        assert!(
            !body_text.contains('\u{2026}'),
            "the cell wraps instead of being cut: {body_text}"
        );
        assert_eq!(
            body_text.matches('é').count(),
            200,
            "every char of the over-wide cell survived the wrap"
        );
        for line in &lines {
            assert!(
                display_width(&line_text(line)) <= WIDE,
                "every grid line still fits the width budget"
            );
        }
    }

    // --- table wrapping: grid mode ----------------------------------------

    /// The display column a line's first `ch` sits at, measured in DISPLAY columns
    /// rather than chars so a double-width cell cannot fake a match. Asked with
    /// `│` of a data line and with `┼` of a separator, which carries the junction
    /// in that same column instead.
    fn col_of(s: &str, ch: char) -> Option<usize> {
        let idx = s.find(ch)?;
        Some(display_width(&s[..idx]))
    }

    #[test]
    fn narrow_grid_wraps_cells_instead_of_cutting_them() {
        // Two prose columns at a width that forces both well below their natural
        // width: every word must still be present, and nothing may be replaced by
        // an ellipsis.
        let body = "| Alpha | Beta |\n| --- | --- |\n\
                    | the quick brown fox | jumps over the lazy dog |";
        let lines = markdown_body_lines(body, 30);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            !joined.contains('\u{2026}'),
            "no cell is cut at a narrow width: {joined}"
        );
        for word in ["quick", "brown", "jumps", "lazy", "dog"] {
            assert!(
                joined.contains(word),
                "{word:?} survived the wrap: {joined}"
            );
        }
    }

    #[test]
    fn a_wrapped_grid_row_keeps_its_rules_and_one_display_width() {
        // A tall row (its cells wrap) plus a short one. The tall row becomes N
        // visual lines; every one of them keeps the `│` at the same column and
        // measures the same total width, so the grid never scatters.
        let body = "| Alpha | Beta |\n| --- | --- |\n\
                    | the quick brown fox | jumps over the lazy dog |\n| x | y |";
        let lines = markdown_body_lines(body, 30);
        assert!(
            lines.len() > 4,
            "the tall row spans several visual lines, got {} lines",
            lines.len()
        );

        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let widths: Vec<usize> = texts.iter().map(|t| display_width(t)).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "all grid lines share one display width: {widths:?}"
        );

        // Every DATA line (a `─┼─` separator carries `┼` at that column instead)
        // puts its `│` at one and the same display column.
        let cols: Vec<Option<usize>> = texts
            .iter()
            .filter(|t| !t.contains('\u{253c}'))
            .map(|t| col_of(t, '\u{2502}'))
            .collect();
        assert!(
            cols[0].is_some() && cols.iter().all(|c| *c == cols[0]),
            "continuation lines keep the column rule in place: {cols:?}"
        );
    }

    #[test]
    fn a_rule_separates_each_pair_of_grid_body_rows_and_lines_up_with_them() {
        // Wrapping lets one row span several visual lines, so with nothing drawn
        // between rows a 3-line row above a 2-line one reads as a single
        // five-line block — rows and columns stop looking like separate units.
        // A rule per row BOUNDARY is what says where a row ends, and it reuses
        // the header separator's `─┼─` vocabulary so the whole grid reads as one
        // piece of chrome rather than two. That leaves the header framed by two
        // identical rules; the header stays legible because it alone is BOLD.
        //
        // Stated over a fixture whose first two rows WRAP, since a multi-line row
        // is the case the rules exist for. Each row owns a unique word, so the
        // blocks between rules can be checked to hold exactly one row each —
        // proving a rule lands at a row boundary and never mid-row.
        let body = "| Alpha | Beta |\n| --- | --- |\n\
                    | the quick brown fox | jumps over lazy dogs |\n\
                    | second wrapping row | with further wrapped words |\n\
                    | tail | end |";
        let lines = markdown_body_lines(body, 30);
        let texts: Vec<String> = lines.iter().map(line_text).collect();

        // Split on the rules; a `┼` junction is carried by separator lines alone.
        let mut blocks: Vec<Vec<&String>> = vec![Vec::new()];
        for t in &texts {
            if t.contains('\u{253c}') {
                blocks.push(Vec::new());
            } else {
                blocks.last_mut().expect("seeded with one block").push(t);
            }
        }
        // Header block + 3 body rows = 4 blocks, so 3 rules: the header separator
        // plus ONE boundary per adjacent PAIR of body rows. No extra rule before
        // the first body row (the header separator already marks that edge) and
        // none after the last — either would leave an EMPTY block behind.
        assert_eq!(
            blocks.len(),
            4,
            "header + 3 rows, one rule between each: {texts:#?}"
        );
        assert!(
            blocks.iter().all(|b| !b.is_empty()),
            "every rule sits BETWEEN blocks, never doubled, leading or trailing: {texts:#?}"
        );
        for (block, word) in blocks.iter().zip(["Alpha", "quick", "second", "tail"]) {
            let joined = block.iter().map(|t| t.as_str()).collect::<String>();
            assert!(
                joined.contains(word),
                "{word:?} is alone in its block: {joined:?}"
            );
        }
        // The rows really did wrap, or this pins nothing about the case that
        // motivated the rules in the first place.
        assert!(blocks[1].len() > 1, "row 1 wrapped: {:?}", blocks[1]);
        assert!(blocks[2].len() > 1, "row 2 wrapped: {:?}", blocks[2]);

        // A boundary is only legible as part of the grid if its `┼` sits in the
        // very column the `│` above and below it do.
        let (rules, data): (Vec<&String>, Vec<&String>) =
            texts.iter().partition(|t| t.contains('\u{253c}'));
        let data_cols: Vec<Option<usize>> = data.iter().map(|t| col_of(t, '\u{2502}')).collect();
        assert!(
            data_cols[0].is_some() && data_cols.iter().all(|c| *c == data_cols[0]),
            "every data line puts `│` at one column: {data_cols:?}"
        );
        let junctions: Vec<Option<usize>> = rules.iter().map(|t| col_of(t, '\u{253c}')).collect();
        assert!(
            junctions.iter().all(|c| *c == data_cols[0]),
            "every rule puts `┼` at that same column {data_cols:?}: {junctions:?}"
        );
    }

    #[test]
    fn a_token_longer_than_its_column_hard_breaks_without_loss() {
        // A 60-char unbroken token (a path or url) in a column far narrower than
        // it: word wrap cannot help, so it must HARD-BREAK rather than be cut.
        // The header cell shares no letter with the token, so counting `a` over
        // the WHOLE joined output counts the token's chars ALONE: 60 then means
        // the 60-char token survived whole, and pins no DUPLICATION as well as
        // no loss.
        let token = "a".repeat(60);
        let body = format!("| Url | N |\n| --- | --- |\n| {token} | 1 |");
        let lines = markdown_body_lines(&body, 20);
        let joined: String = lines.iter().map(line_text).collect();
        assert!(
            !joined.contains('\u{2026}'),
            "hard-broken, not cut: {joined}"
        );
        assert_eq!(
            joined.matches('a').count(),
            60,
            "every char of the over-long token survived: {joined}"
        );
    }

    #[test]
    fn a_wrapped_cell_never_splits_a_grapheme_cluster() {
        // "é" spelled as `e` + U+0301 (a TWO-scalar cluster) beside a 2-wide emoji.
        // A wrapper walking chars would strand the combining mark at the head of a
        // continuation line, changing the summed width of text that did not change
        // and desyncing the cached wrapped-row count from the painted line.
        let cell = "e\u{0301}\u{1f600}".repeat(12);
        let body = format!("| C |\n| --- |\n| {cell} |");
        let lines = markdown_body_lines(&body, 14);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let joined: String = texts.concat();

        assert_eq!(
            joined.matches('\u{1f600}').count(),
            12,
            "every emoji survived: {joined:?}"
        );
        assert_eq!(
            joined.matches('\u{0301}').count(),
            12,
            "every combining mark survived: {joined:?}"
        );
        for t in texts.iter().skip(2) {
            assert!(
                !t.starts_with('\u{0301}'),
                "a continuation line must not open on a stranded combining mark: {t:?}"
            );
        }
        let widths: Vec<usize> = texts.iter().map(|t| display_width(t)).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "cluster-safe wrapping keeps every line one width: {widths:?}"
        );
    }

    #[test]
    fn a_wide_pane_is_filled_exactly_and_a_narrow_table_is_not_stretched() {
        // The pane is the ONLY budget a grid answers to, and it answers in one
        // direction. Both halves of that are pinned here at a pane far wider than
        // any test above reaches, because the two are one decision: `fit_widths`
        // only ever DECREMENTS, so a table wider than the pane comes down to it
        // exactly, and a table narrower than it is left alone.
        const PANE: usize = 200;

        // Natural width 150 + 3 + 150 = 303, far past the pane: both columns
        // shrink until the row measures the pane EDGE TO EDGE. A 197-column
        // content budget split over two columns plus the 3-column rule is 200 —
        // no empty gutter beside the table, and no more wrapped rows than the
        // pane actually forces.
        let cell = "w".repeat(150);
        let overwide = format!("| Alpha | Beta |\n| --- | --- |\n| {cell} | {cell} |");
        let lines = markdown_body_lines(&overwide, PANE);
        // 150 columns of unbroken content in a ~98-column column hard-breaks onto
        // two visual lines: header + separator + those 2. Pinned so the width
        // check below is answering for real lines, not passing over an empty vec.
        assert_eq!(lines.len(), 4, "header + separator + 2 wrapped body lines");
        let widths: Vec<usize> = lines.iter().map(|l| display_width(&line_text(l))).collect();
        assert!(
            widths.iter().all(|&w| w == PANE),
            "an over-wide grid fills the pane exactly: {widths:?}"
        );

        // The other direction: natural width 5 + 3 + 4 = 12 stays 12. Stretching
        // it could not save a line — nothing wraps at natural width — and would
        // only open a canyon between two columns.
        let narrow = "| Alpha | Beta |\n| --- | --- |\n| x | y |";
        let narrow_lines = markdown_body_lines(narrow, PANE);
        // Nothing wraps at natural width, so the row stays one visual line:
        // header + separator + that 1.
        assert_eq!(narrow_lines.len(), 3, "header + separator + 1 body row");
        let narrow_widths: Vec<usize> = narrow_lines
            .iter()
            .map(|l| display_width(&line_text(l)))
            .collect();
        assert!(
            narrow_widths.iter().all(|&w| w == 12),
            "a narrow grid keeps its content width, never padded out to the pane: \
             {narrow_widths:?}"
        );
    }

    // --- table wrapping: the record-mode threshold -------------------------

    #[test]
    fn a_grid_that_cannot_reach_its_floor_falls_back_to_stacked_records() {
        // 5 columns of WIDE content at 60: every column wants more than the floor,
        // so `min_grid_width` is 5*10 + 4*3 = 62 > 60 and the grid is abandoned.
        let body = "| Alpha | Beta | Gamma | Delta | Epsilon |\n\
                    | --- | --- | --- | --- | --- |\n\
                    | first value | second value | third value | \
                    fourth value | fifth value |";
        let lines = markdown_body_lines(body, 60);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            !joined.contains('\u{2502}') && !joined.contains('\u{253c}'),
            "no grid chrome in record mode: {joined}"
        );
        assert!(
            !joined.contains('\u{2026}'),
            "nothing is cut in record mode: {joined}"
        );
        assert!(
            joined.contains("Gamma: third value"),
            "a record reads `Header: value`: {joined}"
        );
    }

    #[test]
    fn a_narrow_content_grid_is_not_dumped_into_records() {
        // The other side of the threshold, and the reason it is a per-column
        // `min(natural, floor)` SUM rather than the naive `cols * floor` product:
        // 5 short columns want 3+4+5+3+4 = 19 content columns plus 12 of separators
        // = 31, which fits a 60-column pane with room to spare. The product
        // (5*10 + 12 = 62) would dump this common table into a record dump.
        let body = "| abc | abcd | abcde | xyz | wxyz |\n\
                    | --- | --- | --- | --- | --- |\n\
                    | 1 | 2 | 3 | 4 | 5 |";
        let lines = markdown_body_lines(body, 60);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            joined.contains('\u{2502}') && joined.contains('\u{253c}'),
            "a short-celled 5-column table stays a grid at 60: {joined}"
        );
    }

    #[test]
    fn the_record_fallback_switch_points_are_pinned_at_a_62_column_pane() {
        // Columns whose natural width all EXCEED the floor, so each contributes a
        // full `TABLE_MIN_COL_WIDTH`. At a 62-column preview (a 120-column terminal
        // split in half) the switch lands between 5 and 6 columns:
        //   4 cols -> 4*10 + 3*3 = 49 <= 62  grid
        //   5 cols -> 5*10 + 4*3 = 62 <= 62  grid (it fits EXACTLY)
        //   6 cols -> 6*10 + 5*3 = 75 >  62  record
        // and one column narrower is all it takes to tip 5 columns over.
        fn table_of(ncols: usize) -> String {
            let head = (0..ncols).map(|_| "wide header").collect::<Vec<_>>();
            let delim = (0..ncols).map(|_| "---").collect::<Vec<_>>();
            let body = (0..ncols).map(|_| "wide value!!").collect::<Vec<_>>();
            format!(
                "| {} |\n| {} |\n| {} |",
                head.join(" | "),
                delim.join(" | "),
                body.join(" | ")
            )
        }
        fn is_grid(body: &str, width: usize) -> bool {
            markdown_body_lines(body, width)
                .iter()
                .any(|l| line_text(l).contains('\u{2502}'))
        }

        assert!(is_grid(&table_of(4), 62), "4 columns fit 62 as a grid");
        assert!(
            is_grid(&table_of(5), 62),
            "5 columns fit 62 EXACTLY, so the grid is kept"
        );
        assert!(
            !is_grid(&table_of(5), 61),
            "one column narrower and 5 columns tip into records"
        );
        assert!(
            !is_grid(&table_of(6), 62),
            "6 columns cannot reach the floor at 62"
        );
    }

    #[test]
    fn a_record_omits_its_empty_cells_and_labels_the_rest() {
        // A sparse row must not become a column of bare labels, so an EMPTY cell
        // contributes no line at all. Records are separated by a DIM `─` rule.
        let body = "| Alpha | Beta | Gamma | Delta | Epsilon |\n\
                    | --- | --- | --- | --- | --- |\n\
                    | first value | | third value | | fifth value |\n\
                    | another one | second here | | fourth here | last value |";
        let lines = markdown_body_lines(body, 40);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let joined = texts.join("\n");
        assert!(
            !joined.contains("Beta: \n") && !joined.contains("Delta: \n"),
            "an empty cell emits no line at all: {joined}"
        );
        assert_eq!(
            texts.iter().filter(|t| t.starts_with("Beta:")).count(),
            1,
            "only the row that HAS a Beta value labels one: {joined}"
        );
        assert!(
            texts.iter().any(|t| t.starts_with('\u{2500}')),
            "a dim rule separates two records: {joined}"
        );
    }

    #[test]
    fn a_header_only_table_in_record_mode_still_shows_its_headers() {
        // A header + delimiter with no body rows has nothing to STACK, so the
        // record layout would emit nothing at all and the table would vanish from
        // the transcript — a content loss in the one layout that exists because
        // nothing may be lost. With no records to label, the headers ARE what is
        // left to show.
        // 6 columns of 4-to-7 natural width: 30 + 5 * 3 = 45 > 40, so this routes
        // to record mode rather than proving the grid's behaviour by accident.
        let body = "| Alpha | Beta | Gamma | Delta | Epsilon | Zeta |\n\
                    | --- | --- | --- | --- | --- | --- |";
        let lines = markdown_body_lines(body, 40);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            !joined.contains('\u{2502}') && !joined.contains('\u{253c}'),
            "6 columns at 40 route to record mode, so no grid chrome: {joined}"
        );
        for head in ["Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta"] {
            assert!(
                joined.contains(head),
                "{head:?} survived a body-less table: {joined}"
            );
        }
    }

    // --- inline links + autolinks -----------------------------------------

    /// Assert `style` wears the clickable link LOOK — `LightBlue` + ITALIC +
    /// UNDERLINED — and still carries the enclosing `run`'s modifiers.
    ///
    /// The look is spelled out LITERALLY rather than read back from [`link_style`],
    /// so a change to that palette entry fails every caller here instead of being
    /// echoed by it. One assertion per part, so a failure names the part that went.
    #[track_caller]
    fn assert_link_look(style: Style, run: Modifier, what: &str) {
        assert_eq!(
            style.fg,
            Some(Color::LightBlue),
            "{what} must wear the link color, LightBlue: {style:?}"
        );
        assert!(
            style.add_modifier.contains(Modifier::ITALIC),
            "{what} must be italic: {style:?}"
        );
        assert!(
            style.add_modifier.contains(Modifier::UNDERLINED),
            "{what} must be underlined: {style:?}"
        );
        assert!(
            style.add_modifier.contains(run),
            "{what} must keep its enclosing run's {run:?}: {style:?}"
        );
    }

    #[test]
    fn inline_link_renders_a_light_blue_italic_underlined_label_and_hides_the_url() {
        // [text](url): the visible label is LightBlue + ITALIC + UNDERLINED and the
        // url is not shown, so the span's display text is exactly the label (no
        // OSC 8, no raw url).
        let spans = parse_inline(
            "see [docs](https://example.com) now",
            base_style(),
            LinkRender::Clickable,
        );
        let label = spans
            .iter()
            .find(|s| s.content.as_ref() == "docs")
            .expect("a link label span");
        assert_link_look(label.style, Modifier::empty(), "the link label");
        // No raw markdown link syntax or url leaks into the visible text.
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "see docs now");
        assert!(!joined.contains('\u{1b}'), "no embedded ANSI escapes");
    }

    #[test]
    fn bare_autolink_is_light_blue_italic_and_underlined() {
        // A bare https:// url in prose is styled as a link; trailing sentence
        // punctuation is left outside the link.
        let spans = parse_inline(
            "visit https://example.com/path.",
            base_style(),
            LinkRender::Clickable,
        );
        let url = spans
            .iter()
            .find(|s| s.content.as_ref() == "https://example.com/path")
            .expect("the bare url span");
        assert_link_look(url.style, Modifier::empty(), "a bare autolink");
    }

    /// A link PATCHES the link style over the run it sits in: it takes the link
    /// color, italic and underline, and keeps every modifier the enclosing run
    /// carries.
    ///
    /// Both halves are pinned because each has a plausible wrong implementation of
    /// its own: adding the link modifiers to `base` alone leaves the label the
    /// prose's color, and REPLACING `base` with the link style drops the run's
    /// bold/dim — a link inside `**bold**` would suddenly render thin.
    #[test]
    fn a_link_keeps_its_enclosing_runs_modifiers_and_takes_the_link_color() {
        let spans = parse_inline(
            "**see [docs](https://x.io) and** *https://y.io/z*",
            base_style(),
            LinkRender::Clickable,
        );
        let style_of = |needle: &str| {
            spans
                .iter()
                .find(|s| s.content.as_ref() == needle)
                .unwrap_or_else(|| panic!("no span {needle:?} in {spans:?}"))
                .style
        };
        for (needle, run) in [
            ("docs", Modifier::BOLD),
            ("https://y.io/z", Modifier::ITALIC),
        ] {
            assert_link_look(style_of(needle), run, &format!("{needle:?}"));
        }
        // The run's own text is untouched by the link inside it.
        let prose = style_of("see ");
        assert_eq!(prose.fg, None, "the bold prose keeps the terminal's color");
        assert!(!prose.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!prose.add_modifier.contains(Modifier::ITALIC));

        // A blockquote's DIM | ITALIC carries onto a link inside it the same way —
        // DIM over the blue draws a fainter blue, which `link_style` accepts as the
        // price.
        let lines = markdown_body_lines("> read [docs](https://x.io)", WIDE);
        let quoted = lines[0]
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "docs")
            .expect("the quoted link label")
            .style;
        assert_link_look(quoted, Modifier::DIM | Modifier::ITALIC, "a quoted link");
    }

    /// A link is told apart from an H1 heading, which is UNDERLINED too.
    ///
    /// An underline alone therefore cannot say "this is a link" — the heading wears
    /// one as well — so the link's own color and italic are what separate the two. A
    /// heading renders its text raw (no inline parsing, so no link can sit INSIDE
    /// one); the pair here is a heading and a link on the line below it.
    #[test]
    fn a_link_is_told_apart_from_an_underlined_h1_heading() {
        let lines = markdown_body_lines("# Title\n\nsee [docs](https://x.io)", WIDE);
        let style_of = |needle: &str| {
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .find(|s| s.content.as_ref() == needle)
                .unwrap_or_else(|| panic!("no span {needle:?}"))
                .style
        };
        let (heading, link) = (style_of("Title"), style_of("docs"));
        assert!(
            heading.add_modifier.contains(Modifier::UNDERLINED)
                && link.add_modifier.contains(Modifier::UNDERLINED),
            "the premise: both the H1 and the link are underlined"
        );
        assert_eq!(
            heading.fg,
            Some(Color::Yellow),
            "the H1 keeps its heading color"
        );
        assert!(
            !heading.add_modifier.contains(Modifier::ITALIC),
            "the H1 is not italic: {heading:?}"
        );
        assert_link_look(link, Modifier::empty(), "the link below the H1");
    }

    /// [`LinkRender`] changes a link label's STYLE and nothing else.
    ///
    /// The same line is parsed under both renders. The visible text and the recorded
    /// link columns must match exactly — the switch may never move a width, a wrap or
    /// a region — and, span for span, the ONLY difference is that a `Clickable` label
    /// wears `link_style` patched over the very style its `Inert` twin carries: the
    /// enclosing run's own. The empty-label link pins the url fallback under both,
    /// and the bold run pins that the switch reaches the bold/italic recursion rather
    /// than stopping at the top-level scan.
    #[test]
    fn link_render_changes_a_labels_style_and_nothing_else() {
        let text = "a [docs](https://x.io/d), [](https://e.io/x) and **b https://y.io/z**";
        let (clickable, clickable_links) =
            parse_inline_collect(text, base_style(), LinkRender::Clickable);
        let (inert, inert_links) = parse_inline_collect(text, base_style(), LinkRender::Inert);

        let joined = |spans: &[Span<'static>]| -> String {
            spans.iter().map(|s| s.content.as_ref()).collect()
        };
        assert_eq!(
            joined(&inert),
            "a docs, https://e.io/x and b https://y.io/z",
            "an inert link still shows its label, the url of an empty label, and a bare url"
        );
        assert_eq!(joined(&clickable), joined(&inert), "the text never changes");
        assert_eq!(
            clickable_links, inert_links,
            "nor do the recorded link columns"
        );

        // Each label and the enclosing run it sits in, which an INERT label wears as is.
        let labels = [
            ("docs", base_style()),
            ("https://e.io/x", base_style()),
            ("https://y.io/z", base_style().add_modifier(Modifier::BOLD)),
        ];
        assert_eq!(clickable.len(), inert.len(), "the same spans, one for one");
        for (c, i) in clickable.iter().zip(&inert) {
            assert_eq!(c.content, i.content);
            match labels
                .iter()
                .find(|(label, _)| *label == i.content.as_ref())
            {
                Some(&(label, run)) => {
                    assert_eq!(i.style, run, "inert {label:?} wears its run's style alone");
                    assert_eq!(
                        c.style,
                        run.patch(link_style()),
                        "clickable {label:?} wears the link style over that same run"
                    );
                }
                None => assert_eq!(c.style, i.style, "non-link {:?} is styled alike", i.content),
            }
        }
    }

    /// The ONE scheme rule both the parser and the opener read.
    ///
    /// It is pinned here rather than only through `match_autolink` because the
    /// other reader — `resume::opener_argv` — asks it of a `[label](url)` target,
    /// a url the parser never inspects. Both directions of the allowlist matter:
    /// what it ADMITS is what a browser gets, and what it REFUSES is the whole
    /// point of it being an allowlist.
    #[test]
    fn only_http_and_https_count_as_an_openable_scheme() {
        assert!(has_openable_scheme("http://example.com"));
        assert!(has_openable_scheme("https://example.com/a?b=c#d"));
        // RFC 3986 makes a scheme case-insensitive, so these ARE http(s) links.
        // Refusing one while the status line says "only http/https links open"
        // would state something untrue about the url the reader just clicked.
        assert!(has_openable_scheme("HTTPS://example.com"));
        assert!(has_openable_scheme("HTTP://example.com"));
        assert!(has_openable_scheme("HtTpS://example.com/a?b=c#d"));
        // Every other scheme a transcript could author, whether or not it looks
        // harmless. `file://` is the one that motivates the rule: the desktop
        // handler would act on it, and nothing in the preview says so. Ignoring
        // case folds `FILE://` onto `file://` — it does NOT widen the allowlist,
        // so every uppercase spelling below is refused exactly as its twin is.
        for refused in [
            "file:///etc/passwd",
            "FILE:///etc/passwd",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>",
            "vscode://file/etc/passwd",
            "mailto:someone@example.com",
            "MAILTO:someone@example.com",
            "ftp://example.com",
            "httpx://example.com",
            "HTTPX://example.com",
            "/relative/path",
            "#anchor",
            "",
            " https://example.com",
            " HTTPS://example.com",
        ] {
            assert!(
                !has_openable_scheme(refused),
                "{refused:?} must not be openable"
            );
        }
    }

    /// A url that is not ASCII where the scheme ends is REFUSED, never a panic.
    ///
    /// This pins the boundary panic so it can never be reintroduced. The predicate
    /// compares BYTES (`s.as_bytes().get(..len)`) precisely so it cannot slice a
    /// `str` at an index that is not a char boundary: `&s[..7]` on a string led by
    /// three-byte characters panics outright, and a transcript is hostile input
    /// that can author exactly that. Swap the byte compare back for a `str` slice
    /// and these inputs abort the test binary rather than merely failing it.
    #[test]
    fn a_multi_byte_url_is_refused_without_panicking() {
        for refused in [
            // Byte 7 (`"http://".len()`) and byte 8 (`"https://".len()`) both land
            // INSIDE the third character, whose bytes span 6..9.
            "日本語http://example.com",
            "日本語https://example.com",
            // Shorter than either scheme AND multi-byte: `get(..)` answers `None`
            // where a slice would panic on an out-of-bounds index instead.
            "日",
            "é",
        ] {
            assert!(
                !has_openable_scheme(refused),
                "{refused:?} must be refused, and must not panic"
            );
        }
    }

    #[test]
    fn an_uppercase_bare_autolink_is_styled_as_a_link() {
        // The scheme predicate is SHARED with `match_autolink`, so ignoring case
        // changes RENDERING as well as opening: `HTTP://` is a real http link by
        // RFC 3986 and now renders exactly as its lowercase twin does. Pinned
        // through the parser, not only through the predicate, because that render
        // change is the half a predicate test cannot see.
        let spans = parse_inline(
            "visit HTTP://example.com/path.",
            base_style(),
            LinkRender::Clickable,
        );
        let url = spans
            .iter()
            .find(|s| s.content.as_ref() == "HTTP://example.com/path")
            .expect("the uppercase bare url span");
        assert_link_look(url.style, Modifier::empty(), "an uppercase bare autolink");
    }

    #[test]
    fn an_uppercase_bare_scheme_with_no_host_stays_literal() {
        // `match_autolink`'s own rule: a bare scheme with no host is not a link.
        // A case-SENSITIVE no-host guard would break that rule the moment the
        // predicate started ignoring case — `HTTP://` would clear the predicate,
        // miss the guard, and render underlined over a url with nothing to open.
        let spans = parse_inline(
            "bare HTTP:// and HTTPS:// only",
            base_style(),
            LinkRender::Clickable,
        );
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "bare HTTP:// and HTTPS:// only");
        assert!(
            spans
                .iter()
                .all(|s| !s.style.add_modifier.contains(Modifier::UNDERLINED)),
            "a bare scheme with no host is not a link, in any case"
        );
    }

    #[test]
    fn malformed_link_stays_literal() {
        // An unclosed `[text](` (no closing paren) falls back to literal text,
        // mirroring the unclosed-delimiter behavior; never panics.
        let spans = parse_inline("a [text]( trailing", base_style(), LinkRender::Clickable);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "a [text]( trailing");
        assert!(
            spans
                .iter()
                .all(|s| !s.style.add_modifier.contains(Modifier::UNDERLINED)),
            "nothing is underlined when the link is malformed"
        );
    }

    // --- link-region extraction (mouse click-to-open) --------------------

    #[test]
    fn parse_inline_collect_records_link_label_columns_and_url() {
        // "see [docs](https://example.com) now": the label "docs" renders at
        // display columns 4..8 (after "see "), and the url is retained for click-
        // to-open even though it is never shown.
        let (spans, links) = parse_inline_collect(
            "see [docs](https://example.com) now",
            base_style(),
            LinkRender::Clickable,
        );
        let visible: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(visible, "see docs now", "url is not shown, only the label");
        assert_eq!(links.len(), 1, "exactly one link region");
        assert_eq!(
            links[0],
            InlineLink {
                col_start: 4,
                col_end: 8,
                url: "https://example.com".to_string(),
            }
        );
    }

    #[test]
    fn parse_inline_collect_records_a_bare_autolink_over_its_display_columns() {
        // A bare url is its own label; the region spans the whole visible url
        // (trailing sentence punctuation excluded, matching the render).
        let (_, links) = parse_inline_collect(
            "visit https://example.com/path.",
            base_style(),
            LinkRender::Clickable,
        );
        assert_eq!(links.len(), 1);
        let url = "https://example.com/path";
        assert_eq!(
            links[0],
            InlineLink {
                col_start: 6,
                col_end: 6 + url.chars().count(),
                url: url.to_string(),
            },
            "autolink region spans the url's display columns after 'visit '"
        );
    }

    #[test]
    fn markdown_body_lines_collect_offsets_a_list_item_link_past_the_bullet() {
        // A link inside an unordered list item renders after the "• " bullet, so
        // its recorded columns must be shifted by the 2-column prefix.
        let (lines, links) = markdown_body_lines_collect("- see [d](https://x.io)", WIDE);
        assert_eq!(lines.len(), 1, "one list item line");
        assert_eq!(links.len(), 1);
        // Prefix "• " is 2 columns; "see " is 4 -> label "d" at columns 6..7.
        assert_eq!(links[0].content_row, 0);
        assert_eq!((links[0].col_start, links[0].col_end), (6, 7));
        assert_eq!(links[0].url, "https://x.io");
    }

    /// An EMPTY span sits on a line that also carries a clickable region, on every
    /// block shape that pushes an indent prefix.
    ///
    /// Pinned because the probe budget was once justified by the opposite claim —
    /// that every span a probe can be CHARGED for is worth at least a byte, the
    /// blank placeholder being the sole empty one and alone on a region-less line.
    /// Both halves are false: `" ".repeat(indent)` is empty on any UNINDENTED item,
    /// and `regions_from_inline` runs on that same line. `view::LINK_PROBE_BYTE_BUDGET`
    /// is sound via a BOUND on the empty-span count instead (pinned just below), so
    /// this test exists to keep the retracted enumeration from being written back:
    /// anyone re-asserting "no empty span here" goes red on these three bodies.
    #[test]
    fn markdown_body_lines_collect_keeps_empty_spans_on_lines_that_carry_links() {
        for body in [
            "- see [d](https://x.io)",
            "1. see [d](https://x.io)",
            "  - see [d](https://x.io)",
        ] {
            let (lines, links) = markdown_body_lines_collect(body, WIDE);
            assert_eq!(lines.len(), 1, "{body:?} is one line");
            assert_eq!(links.len(), 1, "{body:?} carries exactly one region");
            assert_eq!(links[0].content_row, 0, "the region is on that same line");
            let empties = lines[0]
                .spans
                .iter()
                .filter(|s| s.content.is_empty())
                .count();
            // The indent span is empty exactly when the item is unindented, and the
            // region shares the line either way — so a charged span CAN be empty.
            let indented = body.starts_with(' ');
            assert_eq!(
                empties,
                usize::from(!indented),
                "an unindented item emits one empty prefix span beside its region; \
                 an indented one emits none. {body:?} rendered {:?}",
                lines[0]
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<Vec<&str>>()
            );
        }
    }

    /// The BOUND the byte-priced probe budget actually rests on: a line's SPAN count
    /// is `O(bytes) + O(1)`, so pricing a candidate in bytes never under-charges the
    /// `O(spans)` work `view::highlight_matched_spans` does per candidate.
    ///
    /// Derivation, which is what the constants below are: every NON-EMPTY span costs
    /// at least one byte, so those number at most `bytes`. The EMPTY ones are bounded
    /// because each block construct emits O(1) of them per line — a `" ".repeat(0)`
    /// prefix, a blank placeholder, an empty ATX header, a `Line::from("")` spacer;
    /// the `3` is headroom over that fixed set, not a census of it. A GRID row adds no
    /// empty of its own: its `COLUMN_RULE`s and its hold-open pads all carry bytes —
    /// a pad is `" ".repeat(width)`, and `fit_widths` never takes a column below its
    /// `column_floors` entry, which is at least 1 — so the `bytes` term already pays
    /// for them, and the `bytes / 5` is slack on top of it. Hence
    /// `spans <= bytes + bytes / 5 + 3`.
    ///
    /// A bound rather than a list of which spans stay non-empty: it still holds when
    /// a parser arm is added, where such a list would quietly stop being true.
    #[test]
    fn markdown_body_lines_collect_bounds_a_lines_spans_against_its_bytes() {
        let grid = {
            let head = ["wide header"; 4].join(" | ");
            let delim = ["---"; 4].join(" | ");
            // The newline in the first cell is NOT a cell newline: the body is split
            // on '\n' before any table is parsed, so the table ends after the one body
            // row `| a` and the rows below it render as ordinary paragraphs. That row
            // is RAGGED — `fit_row` pads it out to four cells — and each padded-out
            // EMPTY cell wraps to no lines at all, which is what makes
            // `table_data_lines` push a hold-open pad.
            let cells = ["a\nb\nc", "[wide link!](https://x.io/w)", "d", "e"].join(" | ");
            format!("| {head} |\n| {delim} |\n| {cells} |")
        };
        let bodies = [
            "",                        // blank placeholder, alone
            "- ",                      // empty prefix AND placeholder on one line
            "1. ",                     // same, ordered
            "> ",                      // non-empty rule prefix + placeholder
            "- see [d](https://x.io)", // empty prefix beside a region
            "> see [d](https://x.io)", // blockquote carrying a region
            "plain paragraph text",    // the shape the old pin covered
            "#",                       // ATX header whose text is empty
            "# ",                      // same, with the space consumed
            "a\n\nb",                  // blank row between paragraphs
            &"[]()".repeat(16),        // the refused repeatable empty form
            &grid,                     // grid rules + hold-open pads
        ];

        let mut saw_empty = 0usize;
        let mut saw_rule = false;
        let mut saw_pad = false;
        for body in bodies {
            let (lines, _) = markdown_body_lines_collect(body, 62);
            for (row, line) in lines.iter().enumerate() {
                let bytes: usize = line.spans.iter().map(|s| s.content.len()).sum();
                let spans = line.spans.len();
                saw_empty += line.spans.iter().filter(|s| s.content.is_empty()).count();
                saw_rule |= line.spans.iter().any(|s| s.content == COLUMN_RULE);
                // A hold-open pad: all spaces, on a row that also carries a rule.
                saw_pad |= line.spans.iter().any(|s| s.content == COLUMN_RULE)
                    && line
                        .spans
                        .iter()
                        .any(|s| !s.content.is_empty() && s.content.chars().all(|c| c == ' '));
                assert!(
                    spans <= bytes + bytes / 5 + 3,
                    "span count must stay O(bytes) + O(1): row {row} of {body:?} has \
                     {spans} spans for {bytes} bytes, over the bound of {}. Rendered \
                     {:?}",
                    bytes + bytes / 5 + 3,
                    line.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<Vec<&str>>()
                );
            }
        }

        // The bound is only worth asserting if the corpus above actually reaches the
        // shapes it bounds, so the test states what it covered rather than passing
        // vacuously on lines that could never have violated it.
        assert!(
            saw_empty >= 6,
            "corpus must exercise EMPTY spans, saw {saw_empty}"
        );
        assert!(saw_rule, "corpus must exercise a grid COLUMN_RULE span");
        assert!(saw_pad, "corpus must exercise a grid hold-open pad span");
    }

    /// The blank placeholder never coincides with a link region — the one half of the
    /// retracted claim that IS true, pinned here for its own sake. The bound above does
    /// not rest on it: that is a span-count-against-bytes derivation, indifferent to
    /// which spans happen to carry a region.
    ///
    /// It holds for a reason rather than by luck: `parse_inline_collect` pushes the
    /// placeholder only when an inline run produced NO spans at all, and a run that
    /// produced no spans parsed no link either, so it records nothing for
    /// `regions_from_inline` to place. Note this says nothing about the span being
    /// ALONE on its line — `"> "` renders `["\u{258f} ", ""]` and `"- "` renders
    /// `["", "\u{2022} ", ""]`.
    #[test]
    fn markdown_body_lines_collect_never_pairs_a_blank_placeholder_with_a_region() {
        for body in ["", "- ", "1. ", "> ", "  - "] {
            let (lines, links) = markdown_body_lines_collect(body, WIDE);
            assert!(
                lines[0].spans.last().is_some_and(|s| s.content.is_empty()),
                "premise: {body:?} ends in a blank placeholder, got {:?}",
                lines[0]
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<Vec<&str>>()
            );
            assert!(
                links.is_empty(),
                "a line whose inline run produced no spans records no region, \
                 got {links:?} for {body:?}"
            );
        }
    }

    #[test]
    fn markdown_body_lines_collect_records_no_region_for_a_run_of_empty_links() {
        // `[]()` has neither a label nor a url to show, so it is not a link and
        // stays literal text. Accepting it recorded a ZERO-WIDTH region over an
        // EMPTY span, and that pair is what defeated the probe budget: N of them
        // measure ZERO bytes, so `view::probe_within_budget` priced the click at
        // `0 * N`, admitted it, and then let the search re-render the line once per
        // candidate at O(spans) each — O(N^2) on the render thread, from 64 bytes.
        let body = "[]()".repeat(16);
        let (lines, links) = markdown_body_lines_collect(&body, WIDE);
        assert!(
            links.is_empty(),
            "an empty link is not a clickable region, got {links:?}"
        );
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert_eq!(
            text, body,
            "the characters render as the literal text they are"
        );
        assert!(
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .all(|s| !s.content.is_empty()),
            "this body renders no EMPTY span — the span the byte-priced probe budget \
             cannot charge for (the other forms are pinned by their own tests)"
        );
    }

    #[test]
    fn markdown_body_lines_collect_renders_no_empty_span_for_a_bare_backtick_pair() {
        // The THIRD empty-span form, and the one a `[]()` guard alone would miss.
        // An empty inline-code pair rendered NOTHING and pushed an EMPTY span, and
        // an empty span is precisely what the probe budget cannot charge for:
        // `view::LINK_PROBE_BYTE_BUDGET` prices a candidate in BYTES while
        // `view::highlight_matched_spans` copies per SPAN. So a line could carry a
        // real link WITHIN the byte budget and still cost O(candidates * spans) to
        // hit-test — the same stall the budget exists to refuse, reached without
        // ever tripping it. Rejected now, so the backticks stay literal text.
        let body = format!("[a](https://x.io) {}", "``".repeat(32));
        let (lines, links) = markdown_body_lines_collect(&body, WIDE);
        assert!(
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .all(|s| !s.content.is_empty()),
            "an empty backtick pair must not render an empty span"
        );
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert_eq!(
            text,
            format!("a {}", "``".repeat(32)),
            "backticks stay literal"
        );
        // The real link beside them is untouched: the guard rejects the EMPTY pair,
        // not inline code, and not the link whose cost the budget is bounding.
        assert_eq!(links.len(), 1, "the real link is still a clickable region");
        assert_eq!(links[0].url, "https://x.io");
    }

    #[test]
    fn markdown_body_lines_collect_records_no_region_for_a_zero_display_width_label() {
        // The half a `match_link` guard could never catch: the label is non-empty in
        // BYTES, so the link parses, but it renders to no columns at all. The region
        // would span `col..col`, occupying nothing a reader could aim at while still
        // costing budget. Dropping it fails in the safe direction — at worst a missed
        // click, never a wrong url. Only a WIDTH test on the finished region catches it.
        assert_eq!(
            display_width("\u{200b}"),
            0,
            "premise: ZWSP occupies no column"
        );
        let (_, links) = markdown_body_lines_collect("a [\u{200b}](https://x.io) b", WIDE);
        assert!(
            links.is_empty(),
            "a label of zero display width is not a clickable region, got {links:?}"
        );
    }

    #[test]
    fn render_file_collect_places_link_regions_on_the_right_transcript_rows() {
        // End-to-end through the JSONL path: a user turn whose body holds a link
        // must yield a region pointing at the label's row + columns and its url.
        let dir = unique_temp_dir("link-region");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"user","sessionId":"s","cwd":"/x","timestamp":"2026-07-01T10:00:00.000Z","#,
            r#""message":{"role":"user","content":"open [docs](https://example.com/page) here"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let rendered = render_file_expanded(&file, WIDE, &[]);
        assert_eq!(rendered.links.len(), 1, "one link region end to end");
        let region = &rendered.links[0];
        assert_eq!(region.url, "https://example.com/page");
        assert_eq!(
            (region.col_start, region.col_end),
            (5, 9),
            "'open ' then 'docs'"
        );
        // The recorded row's visible text actually contains the label at those cols.
        let row = &rendered.text.lines[region.content_row];
        let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(&text[region.col_start..region.col_end], "docs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How many rendered lines the tail cap used to keep. Named here ONLY so the
    /// test below can prove a transcript reaches past it; nothing in the renderer
    /// knows this number any more.
    const FORMER_TAIL_CAP: usize = 600;

    /// A transcript longer than the cap that used to truncate it renders WHOLE — its
    /// oldest turns included, with their links still pointing at the rows they were
    /// rendered on.
    ///
    /// This is the deletion's user-visible payoff, and both halves were real losses.
    /// The cap kept only the most-recent 600 rendered lines, so a long conversation
    /// simply had no beginning in the preview: scrolling to the top showed the middle
    /// of a turn with nothing above it, and the board's content search could admit a
    /// row on words the pane could never show. A link above the cut was DROPPED
    /// outright by the same pass, since its row no longer existed.
    #[test]
    fn a_transcript_past_the_former_tail_cap_keeps_its_oldest_turns_and_their_links() {
        let dir = unique_temp_dir("no-tail-cap");
        let file = dir.join("sess.jsonl");
        // Each turn renders as a blank line, a marker line and one body line, so
        // this clears the old cap several times over.
        let turns = FORMER_TAIL_CAP;
        let mut jsonl = String::new();
        for turn in 0..turns {
            let body = if turn == 0 {
                "the oldest turn says [origin](https://example.com/origin) here".to_string()
            } else {
                format!("turn {turn} body")
            };
            jsonl.push_str(&format!(
                r#"{{"type":"user","sessionId":"s","cwd":"/x","timestamp":"2026-07-01T10:00:00.000Z","message":{{"role":"user","content":"{body}"}}}}"#
            ));
            jsonl.push('\n');
        }
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let rendered = render_file_expanded(&file, WIDE, &[]);
        assert!(
            rendered.text.lines.len() > FORMER_TAIL_CAP,
            "the fixture must render past the old cap, or this proves nothing \
             (lines={})",
            rendered.text.lines.len()
        );
        let flat = flatten(&rendered.text);
        assert!(
            flat.contains("the oldest turn says"),
            "the first turn must survive into the preview"
        );
        assert!(
            flat.contains(&format!("turn {} body", turns - 1)),
            "and so must the last"
        );

        // The oldest turn's link keeps the row it was rendered on, rather than being
        // dropped for sitting above a cut.
        let region = rendered
            .links
            .first()
            .expect("the oldest turn's link must survive");
        assert_eq!(region.url, "https://example.com/origin");
        assert!(
            region.content_row < FORMER_TAIL_CAP,
            "the surviving link must really sit above the old cut (row={})",
            region.content_row
        );
        let row = &rendered.text.lines[region.content_row];
        let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(&text[region.col_start..region.col_end], "origin");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- local-file link regions -------------------------------------------

    /// The regions of the synthetic file-link fixture, with the text each paints.
    fn file_link_regions() -> Vec<(String, LinkRegion)> {
        let rendered = render_file_expanded(&preview_fixture("sess-file-links-1.jsonl"), WIDE, &[]);
        rendered
            .links
            .iter()
            .map(|r| {
                let line = &rendered.text.lines[r.content_row];
                (cols_of(line, r.col_start, r.col_end), r.clone())
            })
            .collect()
    }

    /// A `relocated` record's folder is the THIRD folder a link is tried against,
    /// for the links written before it as well as after (the LAST one wins, a blank
    /// one is ignored), and a link that already lists it does not repeat it.
    #[test]
    fn the_relocated_folder_is_a_third_candidate_for_every_file_link() {
        let rendered = render_file_expanded(
            &preview_fixture("sess-file-links-relocated-1.jsonl"),
            WIDE,
            &[],
        );
        let dirs_of = |url: &str| {
            rendered
                .links
                .iter()
                .find(|r| r.url == url)
                .unwrap_or_else(|| panic!("no region for {url}"))
                .dirs
                .clone()
        };
        assert_eq!(
            dirs_of("docs/early.md"),
            ["/ws/first", "/ws/third"],
            "a link written BEFORE the relocated record still gets its folder"
        );
        assert_eq!(
            dirs_of("docs/mid.md"),
            ["/ws/first", "/ws/second", "/ws/third"],
            "first folder, the line's folder, then the relocated one, in that order"
        );
        assert_eq!(dirs_of("docs/late.md"), ["/ws/first", "/ws/third"]);
        assert!(dirs_of("https://example.com/a.md").is_empty());

        let same = render_file_expanded(
            &preview_fixture("sess-file-links-relocated-2.jsonl"),
            WIDE,
            &[],
        );
        assert_eq!(
            same.links[0].dirs,
            ["/ws/first"],
            "a relocated folder equal to an earlier one is not listed twice"
        );
    }

    /// The five shapes a real session wrote — two markdown links, a backticked path
    /// with colons in its folder name, a backticked path with a line range, and a
    /// bare name that must NOT be clickable — each becomes (or does not become) a
    /// region, painted over exactly its own text, carrying the folders to resolve
    /// against: the session's first `cwd`, then the record's own.
    #[test]
    fn file_links_become_regions_and_a_bare_name_does_not() {
        let regions = file_link_regions();
        let by_url = |url: &str| {
            regions
                .iter()
                .find(|(_, r)| r.url == url)
                .unwrap_or_else(|| panic!("no region for {url}: {regions:#?}"))
        };

        let (label, adr) = by_url("docs/adr/0003-separate-analytics.md");
        assert_eq!(label, "ADR 0003");
        assert_eq!(
            adr.dirs,
            ["/ws/first"],
            "a link in the first folder lists it once"
        );
        let (label, _) = by_url("docs/runbooks/analytics.md");
        assert_eq!(label, "runbook");

        let handover = "docs/plans/2026-11-06T05:42:19Z-analytics-handover/HANDOVER.md";
        let (label, plan) = by_url(handover);
        assert_eq!(label, handover, "a backticked path is painted whole");
        assert_eq!(
            plan.dirs,
            ["/ws/first", "/ws/second"],
            "the first in-file folder first, then the folder recorded on the line"
        );
        let code = "frontend/apps/mono/src/dataLayer.ts:21-40";
        let (label, _) = by_url(code);
        assert_eq!(label, code, "the line range is part of what is clickable");

        assert!(
            regions
                .iter()
                .all(|(label, _)| !label.contains("_document.page.tsx")),
            "a bare file name is ambiguous and never a region: {regions:#?}"
        );
        assert!(
            regions.iter().all(|(_, r)| !r.url.contains('*')),
            "a glob is not a file: {regions:#?}"
        );
        // The url link stays a plain url link with no folders; the anchor is a
        // region (it always was) that the click will not read as a file.
        let (_, site) = by_url("https://example.com/a.md");
        assert!(site.dirs.is_empty());
        let (_, anchor) = by_url("#top");
        assert!(anchor.dirs.is_empty());
        assert_eq!(regions.len(), 6, "{regions:#?}");
    }

    /// A backticked path keeps its dim code style: clickable without looking it.
    #[test]
    fn a_backticked_file_path_keeps_its_code_style() {
        let rendered = render_file_expanded(&preview_fixture("sess-file-links-1.jsonl"), WIDE, &[]);
        let region = rendered
            .links
            .iter()
            .find(|r| r.url.ends_with("HANDOVER.md"))
            .expect("the backticked path has a region");
        let line = &rendered.text.lines[region.content_row];
        let span = line
            .spans
            .iter()
            .find(|s| s.content.contains("HANDOVER.md"))
            .expect("the path is painted");
        assert_eq!(span.style, code_style());
        assert!(!span.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    // --- link regions inside a GFM table (grid mode) ----------------------

    /// The text a line PAINTS at display columns `start..end` — the exact question
    /// a recorded [`LinkRegion`] answers, asked of the rendered line rather than of
    /// the arithmetic that produced it. Clusters are measured by display width, so
    /// a padding run or a double-width glyph cannot fake a match.
    fn cols_of(line: &Line, start: usize, end: usize) -> String {
        let mut out = String::new();
        let mut col = 0usize;
        for span in &line.spans {
            for g in span.content.as_ref().graphemes(true) {
                let w = display_width(g);
                if col >= start && col + w <= end {
                    out.push_str(g);
                }
                col += w;
            }
        }
        out
    }

    #[test]
    fn a_grid_table_cell_link_is_clickable_over_its_label_columns() {
        // A link in a body cell must record a region on the row the label renders
        // on, covering the label and nothing else. The column is wider than the
        // label, so a region that swallowed the padding would show up here.
        let body = "| Document | Note |\n| --- | --- |\n| [spec](https://x.io/s) | ok |";
        let (lines, links) = markdown_body_lines_collect(body, WIDE);
        assert_eq!(links.len(), 1, "one region for the one cell link");
        let r = &links[0];
        assert_eq!(r.url, "https://x.io/s");
        assert_eq!(r.content_row, 2, "header, separator, then the body row");
        assert_eq!(
            cols_of(&lines[r.content_row], r.col_start, r.col_end),
            "spec",
            "the region covers the label and only the label"
        );
    }

    #[test]
    fn a_grid_table_header_link_is_clickable_too() {
        // GFM table HEADERS are in scope: they are built by the same
        // `table_data_lines` path as a body row, so a header link is clickable on
        // the row the header renders on. (ATX `#` headers are the unrelated
        // construct that carries no links.)
        let body = "| [Docs](https://x.io/d) | Note |\n| --- | --- |\n| a | b |";
        let (lines, links) = markdown_body_lines_collect(body, WIDE);
        assert_eq!(links.len(), 1);
        let r = &links[0];
        assert_eq!(r.content_row, 0, "the header is the table's first line");
        assert_eq!(r.url, "https://x.io/d");
        assert_eq!(
            cols_of(&lines[r.content_row], r.col_start, r.col_end),
            "Docs"
        );
    }

    #[test]
    fn a_grid_link_region_never_covers_padding_or_a_column_rule() {
        // The load-bearing "never a wrong hit" promise. A RIGHT-aligned SECOND
        // column makes the region clear three different things to land on its
        // label: the first column, the 3-column " │ " rule, and 11 columns of
        // alignment padding.
        let body = "| Alpha | Longer header |\n| :--- | ---: |\n\
                    | x | [go](https://x.io/g) |";
        let (lines, links) = markdown_body_lines_collect(body, WIDE);
        assert_eq!(links.len(), 1);
        let r = &links[0];
        let line = &lines[r.content_row];
        // Column A is 5 wide ("Alpha"), the rule 3, column B 13 ("Longer header")
        // with the 2-column label right-aligned inside it.
        assert_eq!(
            (r.col_start, r.col_end),
            (5 + 3 + 11, 5 + 3 + 13),
            "the region starts past the rule AND past the padding"
        );
        assert_eq!(cols_of(line, r.col_start, r.col_end), "go");
        assert_eq!(
            cols_of(line, 5, 8),
            " \u{2502} ",
            "the column rule sits outside every region"
        );
        assert_eq!(
            cols_of(line, r.col_start - 1, r.col_start),
            " ",
            "the column just before the region is padding, and is not covered"
        );
    }

    #[test]
    fn a_wrapped_grid_cell_link_gets_one_region_per_visual_line() {
        // A label too wide for its column wraps DOWN the column, so it yields one
        // region per visual fragment, each on its own content row. A single region
        // spanning the whole label would point at columns the label never painted.
        let body = "| Ref |\n| --- |\n| [alpha beta gamma](https://x.io/abg) |";
        let (lines, links) = markdown_body_lines_collect(body, 12);
        assert_eq!(links.len(), 2, "one region per wrapped label fragment");
        assert!(
            links.iter().all(|r| r.url == "https://x.io/abg"),
            "every fragment opens the same url"
        );
        assert_eq!(
            (links[0].content_row, links[1].content_row),
            (2, 3),
            "consecutive content rows, one fragment each"
        );
        let painted: Vec<String> = links
            .iter()
            .map(|r| cols_of(&lines[r.content_row], r.col_start, r.col_end))
            .collect();
        assert_eq!(
            painted,
            vec!["alpha beta".to_string(), "gamma".to_string()],
            "the fragments reassemble the label and cover no padding"
        );
    }

    #[test]
    fn two_adjacent_cell_links_keep_one_region_each() {
        // Adjacent labels share one `link_style`, so anything recovering links from
        // STYLING would merge them into one region pointing at one url. The link
        // index threaded through the wrap keeps them apart.
        let body = "| Links |\n| --- |\n| [ab](https://x.io/1)[cd](https://x.io/2) |";
        let (lines, links) = markdown_body_lines_collect(body, WIDE);
        assert_eq!(links.len(), 2, "two labels, two regions");
        let row = &lines[links[0].content_row];
        assert_eq!(cols_of(row, links[0].col_start, links[0].col_end), "ab");
        assert_eq!(links[0].url, "https://x.io/1");
        assert_eq!(cols_of(row, links[1].col_start, links[1].col_end), "cd");
        assert_eq!(links[1].url, "https://x.io/2");
    }

    #[test]
    fn a_wide_glyph_cell_link_records_display_columns_not_chars() {
        // A 2-column-per-char label must be recorded in DISPLAY columns, so a click
        // lands on the glyph it looks like it lands on.
        let body = "| Head |\n| --- |\n| x [\u{65e5}\u{672c}](https://x.io/j) |";
        let (lines, links) = markdown_body_lines_collect(body, WIDE);
        assert_eq!(links.len(), 1);
        let r = &links[0];
        assert_eq!(
            (r.col_start, r.col_end),
            (2, 6),
            "'x ' is 2 columns and the label is 4, not 2 chars"
        );
        assert_eq!(
            cols_of(&lines[r.content_row], r.col_start, r.col_end),
            "\u{65e5}\u{672c}"
        );
    }

    #[test]
    fn a_table_link_is_clickable_as_a_grid_and_inert_once_it_tips_into_records() {
        // `TABLE_MIN_COL_WIDTH` is a LAYOUT switch, so it is a CLICKABILITY switch
        // too: only grid mode can place a region correctly, so the SAME table
        // answers clicks at one pane width and not at another. That is deliberate
        // (a region record mode cannot place is worse than none), and it is pinned
        // here at the same 62-column switch point as
        // `the_record_fallback_switch_points_are_pinned_at_a_62_column_pane`:
        //   5 cols -> 5*10 + 4*3 = 62 <= 62  grid, links recorded
        //   5 cols at a 61-column pane       record, nothing recorded
        let head = ["wide header"; 5].join(" | ");
        let delim = ["---"; 5].join(" | ");
        let cells = [
            "wide value!!",
            "[wide link!](https://x.io/w)",
            "wide value!!",
            "wide value!!",
            "wide value!!",
        ]
        .join(" | ");
        let body = format!("| {head} |\n| {delim} |\n| {cells} |");

        let (grid_lines, grid_links) = markdown_body_lines_collect(&body, 62);
        assert!(
            grid_lines.iter().any(|l| line_text(l).contains('\u{2502}')),
            "5 columns fit 62 EXACTLY, so this is the grid"
        );
        assert!(
            !grid_links.is_empty() && grid_links.iter().all(|r| r.url == "https://x.io/w"),
            "the cell link is clickable while the table is a grid"
        );

        let (record_lines, record_links) = markdown_body_lines_collect(&body, 61);
        assert!(
            record_lines
                .iter()
                .all(|l| !line_text(l).contains('\u{2502}')),
            "one column narrower tips the same table into records"
        );
        assert!(
            record_links.is_empty(),
            "record mode records nothing: the pane re-wraps its lines, so any \
             column measured here would move before it is painted"
        );
    }

    /// The table both sides of the link-LOOK switch below render: a labelled link, a
    /// bare autolink, and a link inside `**bold**`. Its floors — 8 + 10 + 8 columns
    /// plus two 3-column rules, 32 in all — seat it as a grid at [`WIDE`] and tip it
    /// into records at [`LINK_LOOK_RECORD_PANE`].
    const LINK_LOOK_TABLE: &str = "| Document | Homepage | Remark |\n\
                                   | --- | --- | --- |\n\
                                   | [spec](https://x.io/s) | https://y.io/z | \
                                   **see [docs](https://x.io/d)** |";

    /// A pane narrower than [`LINK_LOOK_TABLE`]'s 32-column floor grid.
    const LINK_LOOK_RECORD_PANE: usize = 30;

    /// The style of the span spelling `needle` exactly, anywhere in `lines`.
    fn span_style_in(lines: &[Line<'static>], needle: &str) -> Style {
        lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content.as_ref() == needle)
            .unwrap_or_else(|| panic!("no span {needle:?} in {lines:?}"))
            .style
    }

    /// Assert an INERT link label (a record-mode table's) wears none of the link
    /// LOOK — not `LightBlue`, not ITALIC, not UNDERLINED — and is EXACTLY its
    /// enclosing `run`'s style.
    ///
    /// The mirror of [`assert_link_look`], spelled out literally for the same
    /// reason; the last check alone would imply the first three, but a failure that
    /// names the part of the look that leaked says more than a whole-style diff.
    /// `run` must carry none of the look itself, or "not italic" would be a claim
    /// about the run rather than about the render.
    #[track_caller]
    fn assert_inert_look(style: Style, run: Style, what: &str) {
        assert!(
            run.fg != Some(Color::LightBlue)
                && !run
                    .add_modifier
                    .intersects(Modifier::ITALIC | Modifier::UNDERLINED),
            "the premise: {what}'s run {run:?} carries none of the link look"
        );
        assert_ne!(
            style.fg,
            Some(Color::LightBlue),
            "{what} must not wear the link color, LightBlue: {style:?}"
        );
        assert!(
            !style.add_modifier.contains(Modifier::ITALIC),
            "{what} must not be italic: {style:?}"
        );
        assert!(
            !style.add_modifier.contains(Modifier::UNDERLINED),
            "{what} must not be underlined: {style:?}"
        );
        assert_eq!(
            style, run,
            "{what} must wear exactly its enclosing run's style"
        );
    }

    /// The link LOOK tracks the table layout exactly as clickability does
    /// (`a_table_link_is_clickable_as_a_grid_and_inert_once_it_tips_into_records`):
    /// the SAME table draws its links in the link look (light blue, italic,
    /// underlined) as a grid, and as plain text once it tips into records — where a
    /// click resolves to no link and writes nothing, so a label that looked clickable
    /// would fail silently.
    ///
    /// Record mode changes the STYLE alone. Its text is pinned line for line (a label
    /// shows with its url hidden, a bare url shows as itself), and each label wears
    /// EXACTLY its enclosing run's style — the bold run's BOLD survives on the link
    /// inside it, so "plain" means the cell's own style, not no style at all.
    #[test]
    fn a_table_link_looks_clickable_as_a_grid_and_plain_once_it_tips_into_records() {
        let grid = markdown_body_lines(LINK_LOOK_TABLE, WIDE);
        assert!(
            grid.iter().any(|l| line_text(l).contains('\u{2502}')),
            "the premise: a wide pane seats this table as a grid"
        );
        for (needle, run) in [
            ("spec", Modifier::empty()),
            ("https://y.io/z", Modifier::empty()),
            // The grid's bold link keeps its run's BOLD beside the link look.
            ("docs", Modifier::BOLD),
        ] {
            assert_link_look(
                span_style_in(&grid, needle),
                run,
                &format!("grid {needle:?}"),
            );
        }

        let records = markdown_body_lines(LINK_LOOK_TABLE, LINK_LOOK_RECORD_PANE);
        let texts: Vec<String> = records.iter().map(line_text).collect();
        assert_eq!(
            texts,
            [
                "Document: spec",
                "Homepage: https://y.io/z",
                "Remark: see docs"
            ],
            "record text is unchanged: a label with its url hidden, a bare url as itself"
        );
        for (needle, run) in [
            ("spec", base_style()),
            ("https://y.io/z", base_style()),
            ("docs", base_style().add_modifier(Modifier::BOLD)),
        ] {
            assert_inert_look(
                span_style_in(&records, needle),
                run,
                &format!("record {needle:?}"),
            );
        }
    }

    /// The record layout's HEADER-ONLY branch draws its links inert too. With no
    /// body rows to stack, the headers render on lines of their own in BOLD, and a
    /// link among them keeps its label and that BOLD — never the link look.
    #[test]
    fn a_header_only_record_table_draws_its_header_link_as_plain_bold_text() {
        // 6 columns of 4-to-7 natural width: 29 + 5 * 3 = 44 > 40, so this routes to
        // record mode rather than proving the grid's behaviour by accident.
        let body = "| [Docs](https://x.io/d) | Beta | Gamma | Delta | Epsilon | Zeta |\n\
                    | --- | --- | --- | --- | --- | --- |";
        let lines = markdown_body_lines(body, 40);
        assert!(
            lines.iter().all(|l| !line_text(l).contains('\u{2502}')),
            "the premise: 6 columns at 40 route to record mode"
        );
        assert_eq!(
            line_text(&lines[0]),
            "Docs",
            "the header link shows its label, url hidden"
        );
        // The header's BOLD alone: no link color, italic or underline.
        assert_inert_look(
            span_style_in(&lines, "Docs"),
            base_style().add_modifier(Modifier::BOLD),
            "the header link",
        );
    }

    #[test]
    fn the_clamp_backstop_clips_a_grid_region_off_the_cut_columns() {
        // `clamp_line_to_width` should never fire inside a grid, so this asks the
        // backstop DIRECTLY rather than trying to construct the drift that would
        // reach it. If it ever did fire, a region must not keep pointing at columns
        // the line no longer draws, nor at the `…` that replaced them.
        let line = Line::from(Span::styled("abcdefghij".to_string(), base_style()));
        let links = vec![
            LinkRegion {
                content_row: 0,
                col_start: 1,
                col_end: 9,
                url: "clipped".to_string(),
                dirs: Vec::new(),
            },
            LinkRegion {
                content_row: 0,
                col_start: 7,
                col_end: 9,
                url: "dropped".to_string(),
                dirs: Vec::new(),
            },
        ];
        let (clamped, out, _) = clamped_grid(vec![line], links, Vec::new(), 6);
        assert_eq!(
            line_text(&clamped[0]),
            "abcde\u{2026}",
            "5 columns of text plus the ellipsis"
        );
        assert_eq!(out.len(), 1, "a region starting past the cut is DROPPED");
        assert_eq!(out[0].url, "clipped");
        assert_eq!(
            (out[0].col_start, out[0].col_end),
            (1, 5),
            "clipped to the surviving columns, never onto the `…`"
        );

        // The ordinary case: a line that fit is not clipped at all.
        let short = Line::from(Span::styled("abc".to_string(), base_style()));
        let kept = clamped_grid(
            vec![short],
            vec![LinkRegion {
                content_row: 0,
                col_start: 0,
                col_end: 3,
                url: "kept".to_string(),
                dirs: Vec::new(),
            }],
            Vec::new(),
            6,
        )
        .1;
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].col_start, kept[0].col_end), (0, 3));
    }

    /// The text one wrapped cell line shows: its spans minus the alignment padding.
    fn cell_line_text(line: &WrappedCellLine) -> String {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        text.trim().to_string()
    }

    /// A cell's lines joined by their seams are the cell's text again, at EVERY width
    /// — the invariant the copy of a cell confined selection ([`CellRegion::seam`])
    /// stands on. A seam is only right if the wrapper records exactly what it
    /// dropped at each break, so this wraps one cell several ways: plain prose, a
    /// gap of two spaces (dropped whole at a break, so the seam is both), a token
    /// wider than the column (split mid-word, so the seam there is empty) and a
    /// wide-glyph run.
    #[test]
    fn a_cells_lines_joined_by_their_seams_are_the_cells_text_at_every_width() {
        for raw in [
            "first line of a long cell that wraps down its column",
            "two  spaces  between  some  words here",
            "short https://example.com/a/very/long/unbroken/path then words",
            "\u{6f22}\u{5b57} \u{4eee}\u{540d} \u{4ea4}\u{3058}\u{308a}\u{6587}",
            "one",
        ] {
            for width in 2..=64 {
                let lines = wrap_cell_spans(raw, width, Align::Left, base_style());
                let mut joined = String::new();
                for (i, line) in lines.iter().enumerate() {
                    if i == 0 {
                        assert_eq!(line.seam, "", "the first line has nothing above it");
                    }
                    joined.push_str(&line.seam);
                    joined.push_str(&cell_line_text(line));
                }
                assert_eq!(joined, raw, "width {width}");
            }
        }
    }

    #[test]
    fn a_line_that_starts_inside_a_split_word_has_an_empty_seam_and_a_line_after_a_break_the_gap() {
        let lines = wrap_cell_spans("abcdefghij kl", 4, Align::Left, base_style());
        let seams: Vec<(&str, String)> = lines
            .iter()
            .map(|l| (l.seam.as_str(), cell_line_text(l)))
            .collect();
        assert_eq!(
            seams,
            [
                ("", "abcd".to_string()),
                ("", "efgh".to_string()),
                ("", "ij".to_string()),
                (" ", "kl".to_string()),
            ],
            "a split inside a word drops nothing; the break before `kl` dropped a space"
        );
    }

    /// The same table the selection tests are stated over: one long cell that wraps
    /// onto two lines at 50 columns and three at 36, beside cells that do not.
    const CELL_TABLE: &str = "| Key | Description | Owner |\n\
                              |---|---|---|\n\
                              | a1 | first line of a long cell that wraps down its column | alice |\n\
                              | b2 | short | bob |";

    #[test]
    fn every_wrapped_cell_line_of_a_grid_records_its_columns_row_and_seam() {
        let (lines, _, cells) = markdown_body_collect(CELL_TABLE, 36);
        // The long cell: three lines, one region each, the same whole-column span.
        // Its column starts after `Key`'s three columns and the rule's three.
        let long: Vec<&CellRegion> = cells
            .iter()
            .filter(|c| c.cell_id == 2 && c.col_start == 6)
            .collect();
        assert_eq!(long.len(), 3, "one region per wrapped line: {cells:?}");
        assert_eq!(
            long.iter().map(|c| c.content_row).collect::<Vec<_>>(),
            [2, 3, 4]
        );
        assert!(
            long.iter()
                .all(|c| (c.col_start, c.col_end) == (long[0].col_start, long[0].col_end)),
            "every line spans the same column"
        );
        assert_eq!(
            long.iter().map(|c| c.seam.as_str()).collect::<Vec<_>>(),
            ["", " ", " "]
        );
        // The span is the column, rule to rule: the text inside it is the cell's.
        let row = line_text(&lines[2]);
        let text: String = row
            .chars()
            .skip(long[0].col_start)
            .take(long[0].col_end - long[0].col_start)
            .collect();
        assert!(text.trim_end().starts_with("first line"), "{text:?}");
        // The cells of one table row that start on the same row are told apart by
        // column, and a cell is the (id, column) pair.
        let keys: std::collections::HashSet<(usize, usize)> = cells
            .iter()
            .filter(|c| c.content_row == 2)
            .map(CellRegion::cell)
            .collect();
        assert_eq!(keys.len(), 3, "Key, Description and Owner on the first row");
    }

    #[test]
    fn cell_regions_shift_with_the_block_they_sit_in() {
        let body = format!("intro\n\n{CELL_TABLE}");
        let (_, _, cells) = markdown_body_collect(&body, 50);
        let first = cells.iter().map(|c| c.cell_id).min().expect("cells");
        assert_eq!(
            first, 2,
            "the header row sits two lines below `intro` + blank"
        );
        // Through a whole turn the block is rebased once more; the id moves with the
        // row, or a cell's lines would stop agreeing on which cell they are.
        let dir = unique_temp_dir("cell-regions");
        let file = dir.join("sess.jsonl");
        let jsonl = format!(
            "{}\n",
            serde_json::json!({
                "type": "assistant", "sessionId": "s", "cwd": "/x",
                "timestamp": "2026-07-01T10:00:00.000Z",
                "message": {"role": "assistant", "content": [
                    {"type": "text", "text": body}
                ]}
            })
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");
        let rendered = render_file_expanded(&file, 50, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        let top = rendered
            .cells
            .iter()
            .map(|c| c.cell_id)
            .min()
            .expect("cells");
        assert_eq!(top, 2 + 2, "a blank line and the marker lead every turn");
        for c in &rendered.cells {
            assert!(
                c.content_row >= c.cell_id,
                "a line never sits above its cell's first: {c:?}"
            );
            let line = &rendered.text.lines[c.content_row];
            assert!(
                line_display_width(line) >= c.col_end,
                "the span lies inside the drawn line: {c:?}"
            );
        }
        let rows: Vec<usize> = rendered.cells.iter().map(|c| c.content_row).collect();
        assert!(rows.windows(2).all(|w| w[0] <= w[1]), "content-row order");
    }

    /// Render `records` (JSONL, in order) at `width` with `open` fold keys open.
    fn render_records(
        tag: &str,
        records: &[Value],
        width: usize,
        open: &[&str],
    ) -> RenderedPreview {
        let dir = unique_temp_dir(tag);
        let file = dir.join("sess.jsonl");
        let jsonl: String = records.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(&file, jsonl).expect("write temp jsonl");
        let rendered = render_file_expanded(&file, width, open);
        let _ = std::fs::remove_dir_all(&dir);
        rendered
    }

    /// A user turn ahead of a fold node, so the node's block is rebased past
    /// earlier output and a region's row is not its row inside the block.
    fn lead_in_turn() -> Value {
        serde_json::json!({
            "type": "assistant", "sessionId": "s", "cwd": "/x",
            "timestamp": "2026-07-01T10:00:00.000Z",
            "message": {"role": "assistant", "content": "an earlier turn\n\nwith two paragraphs"}
        })
    }

    /// The fold node fixtures that carry [`CELL_TABLE`] as their body: the record,
    /// and the fold key that opens it.
    fn table_node_records() -> [(&'static str, Value, &'static str); 2] {
        [
            (
                "peer",
                peer_record(serde_json::json!({
                    "kind": "peer", "from": PEER_STEM, "body": CELL_TABLE,
                })),
                PEER_STEM,
            ),
            (
                "injected",
                serde_json::json!({
                    "type": "user", "isMeta": true, "uuid": "cell-inj-1",
                    "timestamp": "2026-07-01T10:00:00.000Z",
                    "message": {"content": CELL_TABLE}
                }),
                "injected:cell-inj-1",
            ),
        ]
    }

    /// A grid table in an OPEN peer or injected node records the same cells the
    /// main body does, rebased onto the transcript: every region's columns hold the
    /// drawn cell, its `cell_id` is the row the cell's first line is drawn on, and
    /// the regions come out in content-row order. At a width that wraps the long
    /// cell onto more lines than a wide pane does.
    #[test]
    fn an_open_peer_or_injected_node_records_its_grid_cells_where_they_are_drawn() {
        for (kind, record, key) in table_node_records() {
            for width in [50, 36] {
                let rendered = render_records(
                    "node-cells",
                    &[lead_in_turn(), record.clone()],
                    width,
                    &[key],
                );
                let text = |row: usize| line_text(&rendered.text.lines[row]);
                let header_row = (0..rendered.text.lines.len())
                    .find(|&row| text(row).contains("Description"))
                    .unwrap_or_else(|| panic!("{kind}: the table is not drawn"));
                assert!(
                    header_row > PEER_HEADER_BLOCK_ROW + 1,
                    "{kind}: premise: the node sits below an earlier turn"
                );
                let ids: Vec<usize> = rendered.cells.iter().map(|c| c.cell_id).collect();
                assert_eq!(
                    ids.iter().min().copied(),
                    Some(header_row),
                    "{kind} @{width}: the first cell starts on the header row: {:?}",
                    rendered.cells
                );
                let long: Vec<&CellRegion> = rendered
                    .cells
                    .iter()
                    .filter(|c| c.cell_id == header_row + 2 && c.col_start == 6)
                    .collect();
                assert_eq!(
                    long.len(),
                    if width == 50 { 2 } else { 3 },
                    "{kind} @{width}: one region per wrapped line of the long cell"
                );
                for c in &rendered.cells {
                    assert!(c.content_row >= c.cell_id, "{kind}: {c:?}");
                    let row = text(c.content_row);
                    assert!(
                        line_display_width(&rendered.text.lines[c.content_row]) >= c.col_end,
                        "{kind} @{width}: the span lies inside the drawn line: {c:?}"
                    );
                    assert!(c.col_end <= width, "{kind}: cut to the pane: {c:?}");
                    if c.col_start == 6 && c.cell_id == header_row + 2 {
                        let in_column: String = row
                            .chars()
                            .skip(c.col_start)
                            .take(c.col_end - c.col_start)
                            .collect();
                        let words = in_column.trim();
                        assert!(
                            !words.is_empty() && text(c.content_row).contains(words),
                            "{kind} @{width}: the columns land on the cell's text: {in_column:?}"
                        );
                    }
                }
                let rows: Vec<usize> = rendered.cells.iter().map(|c| c.content_row).collect();
                assert!(
                    rows.windows(2).all(|w| w[0] <= w[1]),
                    "{kind}: content-row order"
                );
                let first_long = long[0];
                assert!(
                    text(first_long.content_row)
                        .chars()
                        .skip(first_long.col_start)
                        .collect::<String>()
                        .trim_start()
                        .starts_with("first line"),
                    "{kind} @{width}: the long cell's first line sits at its region"
                );
            }
        }
    }

    /// A COLLAPSED node draws no body, so there is no table to confine a drag to.
    #[test]
    fn a_collapsed_peer_or_injected_node_records_no_cell() {
        for (kind, record, key) in table_node_records() {
            let closed = render_records("node-closed", std::slice::from_ref(&record), 50, &[]);
            assert!(
                closed.cells.is_empty(),
                "{kind}: a closed node records none: {:?}",
                closed.cells
            );
            assert!(
                !flatten(&closed.text).contains("Description"),
                "{kind}: premise: the table is not drawn"
            );
            let open = render_records("node-open", &[record], 50, &[key]);
            assert!(!open.cells.is_empty(), "{kind}: premise: open records");
        }
    }

    /// A table in RECORD layout, or in a code fence, inside a node records none,
    /// as in the main body.
    #[test]
    fn a_record_layout_or_fenced_table_in_a_node_records_no_cell() {
        let fenced = format!("```\n{CELL_TABLE}\n```");
        let peer = |body: &str| {
            peer_record(serde_json::json!({"kind": "peer", "from": PEER_STEM, "body": body}))
        };
        let injected = |body: &str| {
            serde_json::json!({
                "type": "user", "isMeta": true, "uuid": "cell-inj-2",
                "message": {"content": body}
            })
        };
        for (kind, record, width, key) in [
            ("peer record", peer(CELL_TABLE), 14, PEER_STEM),
            ("peer fenced", peer(&fenced), 50, PEER_STEM),
            (
                "injected record",
                injected(CELL_TABLE),
                14,
                "injected:cell-inj-2",
            ),
            (
                "injected fenced",
                injected(&fenced),
                50,
                "injected:cell-inj-2",
            ),
        ] {
            let rendered = render_records("node-none", &[record], width, &[key]);
            assert!(
                flatten(&rendered.text).contains("first line")
                    || flatten(&rendered.text).contains("Description"),
                "{kind}: premise: the body is drawn"
            );
            assert!(rendered.cells.is_empty(), "{kind}: {:?}", rendered.cells);
        }
    }

    #[test]
    fn a_table_drawn_as_records_or_inside_a_fence_records_no_cell() {
        let (_, _, records) = markdown_body_collect(CELL_TABLE, 14);
        assert!(records.is_empty(), "record mode soft-wraps: {records:?}");
        let fenced = format!("```\n{CELL_TABLE}\n```");
        let (_, _, fenced) = markdown_body_collect(&fenced, 50);
        assert!(
            fenced.is_empty(),
            "a table in a code block is text: {fenced:?}"
        );
    }

    #[test]
    fn the_clamp_backstop_clips_a_cell_region_like_a_link_region() {
        let line = Line::from(Span::styled("abcdefghij".to_string(), base_style()));
        let cell = |col_start, col_end| CellRegion {
            content_row: 0,
            col_start,
            col_end,
            cell_id: 0,
            seam: String::new(),
        };
        let (_, _, out) = clamped_grid(vec![line], Vec::new(), vec![cell(1, 9), cell(7, 9)], 6);
        assert_eq!(out, [cell(1, 5)], "clipped off the cut, the other dropped");
    }

    #[test]
    fn table_cells_are_inline_parsed_and_stay_aligned() {
        // Cells contain inline code and bold; the markers must be STRIPPED from
        // the display text, and columns must stay aligned because width is
        // measured on the stripped text (`**bold**` is 4 columns, not 8).
        let body = "| A | B |\n| --- | --- |\n| `code` | **bold** |\n| x | y |";
        let lines = markdown_body_lines(body, WIDE);
        assert_eq!(
            lines.len(),
            5,
            "header + separator + 2 body rows + 1 row rule"
        );

        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            !joined.contains('`'),
            "inline code markers stripped: {joined}"
        );
        assert!(!joined.contains('*'), "bold markers stripped: {joined}");
        assert!(joined.contains("code") && joined.contains("bold"));

        // Every rendered line shares one display width (aligned on stripped text).
        let widths: Vec<usize> = lines.iter().map(|l| display_width(&line_text(l))).collect();
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "columns stay aligned on stripped width: {widths:?}"
        );

        // Styling is applied INSIDE the cell (code is dim), not left literal.
        let code_span = lines[2].spans.iter().find(|s| s.content.as_ref() == "code");
        assert!(
            code_span.is_some_and(|s| s.style.add_modifier.contains(Modifier::DIM)),
            "inline code inside a cell is dim"
        );
    }

    /// The 3-column fixture both narrow-width tests below are stated over. Each
    /// column's natural width is 7 (`1111111`), so `min_grid_width` is
    /// `7 + 7 + 7 + 2 * 3 = 27`: at 27 columns or more it is a GRID, below that the
    /// stacked record layout.
    const NARROW_TABLE: &str = "| alpha | beta | gamma |\n| --- | --- | --- |\n\
                                | 1111111 | 2222222 | 3333333 |\n\
                                | 4444444 | 5555555 | 6666666 |";

    #[test]
    fn narrow_width_grid_table_never_exceeds_the_pane_width() {
        // In GRID mode every produced line must fit within `width` — guaranteeing
        // it can never soft-wrap under `Wrap { trim: false }` and scatter the grid.
        // Re-scoped to grid mode: below `min_grid_width` (27) the same table routes
        // to record mode, where a line is ALLOWED to exceed the width (see
        // `record_mode_lines_may_exceed_the_pane_width`).
        for width in [27usize, 30, 48, 96] {
            let lines = markdown_body_lines(NARROW_TABLE, width);
            let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
            assert!(
                joined.contains('\u{2502}'),
                "width {width} must still be a grid, or this proves nothing: {joined}"
            );
            for line in &lines {
                let w = display_width(&line_text(line));
                assert!(
                    w <= width,
                    "line '{}' (w={w}) must fit width {width}",
                    line_text(line)
                );
            }
        }
    }

    #[test]
    fn record_mode_lines_may_exceed_the_pane_width() {
        // The companion to the grid guarantee above, and the INVERSE of it. Record
        // lines are ordinary logical lines that ratatui's `Wrap { trim: false }`
        // wraps, so they are deliberately NOT clamped — clamping them would
        // reintroduce exactly the cut the record layout exists to remove.
        for width in [8usize, 16, 24] {
            let lines = markdown_body_lines(NARROW_TABLE, width);
            let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
            assert!(
                !joined.contains('\u{2502}') && !joined.contains('\u{253c}'),
                "width {width} routes to record mode, so no grid chrome: {joined}"
            );
            assert!(
                !joined.contains('\u{2026}'),
                "nothing is cut at width {width}: {joined}"
            );
            assert!(
                lines.iter().any(|l| display_width(&line_text(l)) > width),
                "a record line is allowed to exceed width {width}: {joined}"
            );
        }
    }

    // --- per-message timestamp annotation ---------------------------------

    #[test]
    fn timestamp_annotation_uses_hh_mm_within_the_same_day() {
        let ts = OffsetDateTime::parse("2026-07-01T14:23:00Z", &Rfc3339).unwrap();
        // Same day as the previous annotated turn: compact `HH:MM`.
        assert_eq!(timestamp_annotation(ts, Some(ts.date())), "14:23");
    }

    #[test]
    fn timestamp_annotation_shows_month_day_on_a_day_rollover() {
        let prev = OffsetDateTime::parse("2026-07-01T23:59:00Z", &Rfc3339)
            .unwrap()
            .date();
        let ts = OffsetDateTime::parse("2026-07-02T09:05:00Z", &Rfc3339).unwrap();
        // Day changed: prefix the date as `MM-DD HH:MM`.
        assert_eq!(timestamp_annotation(ts, Some(prev)), "07-02 09:05");
    }

    #[test]
    fn timestamp_annotation_first_turn_shows_month_day() {
        let ts = OffsetDateTime::parse("2026-07-01T10:00:00Z", &Rfc3339).unwrap();
        // No prior day to compare against -> render the fuller `MM-DD HH:MM`.
        assert_eq!(timestamp_annotation(ts, None), "07-01 10:00");
    }

    #[test]
    fn missing_or_unparseable_timestamp_has_no_annotation() {
        // Absent and present-but-garbage timestamps both fail-soft to `None`.
        let no_ts: Value = serde_json::from_str(r#"{"type":"user"}"#).unwrap();
        assert!(record_timestamp(&no_ts).is_none());
        let bad_ts: Value = serde_json::from_str(r#"{"timestamp":"not-a-date"}"#).unwrap();
        assert!(record_timestamp(&bad_ts).is_none());
    }

    #[test]
    fn render_file_annotates_the_you_marker_with_a_timestamp() {
        let text = render_file(
            &fixture("-Users-me-project-alpha", "sess-normal-1.jsonl"),
            WIDE,
        );
        let you = line_led_by(&text, "\u{25b6} you").expect("a you marker line");
        // Marker span + one DIM annotation span.
        assert_eq!(
            you.spans.len(),
            2,
            "the marker carries a per-message timestamp span"
        );
        // First annotated turn -> `MM-DD HH:MM`; fixture user ts is 2026-07-01T10:00.
        assert_eq!(you.spans[1].content.as_ref(), " \u{b7} 07-01 10:00");
        assert!(
            you.spans[1].style.add_modifier.contains(Modifier::DIM),
            "the annotation is dim"
        );
        // The marker keeps its own bold style, unchanged.
        assert!(
            you.spans[0].style.add_modifier.contains(Modifier::BOLD),
            "the marker stays bold"
        );
    }

    #[test]
    fn render_file_omits_the_annotation_when_the_timestamp_is_missing_or_bad() {
        let dir = unique_temp_dir("no-ts");
        let file = dir.join("sess.jsonl");
        // One user turn with NO timestamp, one with an UNPARSEABLE timestamp.
        let jsonl = concat!(
            r#"{"type":"user","sessionId":"s","cwd":"/x","message":{"role":"user","content":"first prompt"}}"#,
            "\n",
            r#"{"type":"user","sessionId":"s","cwd":"/x","timestamp":"not-a-date","message":{"role":"user","content":"second prompt"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        // Must not panic and must never drop the message.
        let text = render_file(&file, WIDE);
        let markers: Vec<&Line> = text
            .lines
            .iter()
            .filter(|l| l.spans.first().map(|s| s.content.as_ref()) == Some("\u{25b6} you"))
            .collect();
        assert_eq!(markers.len(), 2, "both user turns still render");
        for m in markers {
            assert_eq!(
                m.spans.len(),
                1,
                "a missing/unparseable timestamp renders the marker with no annotation span"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- bound agent handle -----------------------------------------------

    #[test]
    fn agent_handle_suppresses_default_and_blank_names() {
        // A real agent yields an `@handle`.
        assert_eq!(agent_handle(Some("lead")).as_deref(), Some("@lead"));
        // The catch-all default is already named by the `● claude` marker.
        assert_eq!(agent_handle(Some("claude")), None);
        // Blank / whitespace-only / absent all suppress.
        assert_eq!(agent_handle(Some("")), None);
        assert_eq!(agent_handle(Some("   ")), None);
        assert_eq!(agent_handle(None), None);
        // A padded name is trimmed before the handle is built.
        assert_eq!(agent_handle(Some("  lead  ")).as_deref(), Some("@lead"));
    }

    #[test]
    fn claude_marker_carries_the_bound_agent_handle() {
        // The worktree fixture binds `lead` (line 2) ahead of its assistant turn.
        let text = render_file(
            &fixture(
                "-Users-me-acme-web-worktrees-feature-x",
                "sess-worktree-1.jsonl",
            ),
            WIDE,
        );
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        // Exact span ORDER: `● claude` (bold) · @lead (dim) · timestamp (dim).
        assert_eq!(claude.spans.len(), 3, "marker + handle + timestamp");
        assert_eq!(claude.spans[0].content.as_ref(), "\u{25cf} claude");
        assert!(
            claude.spans[0].style.add_modifier.contains(Modifier::BOLD),
            "the marker stays bold"
        );
        assert_eq!(claude.spans[1].content.as_ref(), " \u{b7} @lead");
        assert!(
            claude.spans[1].style.add_modifier.contains(Modifier::DIM),
            "the handle is dim"
        );
        // The timestamp annotation still follows the handle (same day as the user
        // turn, so `HH:MM`).
        assert_eq!(claude.spans[2].content.as_ref(), " \u{b7} 07:00");
        assert!(
            claude.spans[2].style.add_modifier.contains(Modifier::DIM),
            "the timestamp is dim"
        );
    }

    #[test]
    fn a_late_agent_setting_does_not_label_earlier_turns() {
        // The `eec8fc7c` store shape: the ONLY `agent-setting` sits AFTER the
        // assistant turn it would (wrongly) attribute. Positional threading must
        // leave that earlier turn BARE — this fails loudly if someone "fixes" the
        // design by hoisting the file's agent.
        let dir = unique_temp_dir("late-agent");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","timestamp":"2026-07-04T07:00:00.000Z","message":{"role":"assistant","content":"early turn"}}"#,
            "\n",
            r#"{"type":"agent-setting","agentSetting":"lead","sessionId":"s"}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file(&file, WIDE);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        // Marker + timestamp only — NO handle span between them.
        assert_eq!(
            claude.spans.len(),
            2,
            "an agent set after the turn must not label it: {:?}",
            claude.spans
        );
        assert!(
            !claude.spans.iter().any(|s| s.content.contains('@')),
            "no handle on a turn that precedes its agent-setting"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_agent_setting_never_panics_and_renders_no_handle() {
        // Missing field, null, a number, and an empty string must all FAIL SOFT to
        // no binding — never a panic, never a stray handle.
        let dir = unique_temp_dir("bad-agent");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"agent-setting","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"a"}}"#,
            "\n",
            r#"{"type":"agent-setting","agentSetting":null,"sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"b"}}"#,
            "\n",
            r#"{"type":"agent-setting","agentSetting":42,"sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"c"}}"#,
            "\n",
            r#"{"type":"agent-setting","agentSetting":"","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"d"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file(&file, WIDE);
        let markers: Vec<&Line> = text
            .lines
            .iter()
            .filter(|l| l.spans.first().map(|s| s.content.as_ref()) == Some("\u{25cf} claude"))
            .collect();
        assert_eq!(markers.len(), 4, "all four assistant turns render");
        for m in markers {
            assert!(
                !m.spans.iter().any(|s| s.content.contains('@')),
                "a malformed agent-setting must render no handle: {:?}",
                m.spans
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_agent_renders_a_bare_claude_marker() {
        // `agentSetting: "claude"` is the catch-all default; the `● claude` marker
        // already names it, so it must never render `● claude · @claude`.
        let dir = unique_temp_dir("default-agent");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"agent-setting","agentSetting":"claude","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"hi"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file(&file, WIDE);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(
            claude.spans.len(),
            1,
            "the default agent adds no handle span: {:?}",
            claude.spans
        );
        assert!(
            !flatten(&text).contains("@claude"),
            "the default agent must never render `@claude`"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- agent-name fallback (validated) ----------------------------------

    #[test]
    fn agent_state_precedence_prefers_the_interactive_bind() {
        let mut s = AgentState::default();
        assert_eq!(s.effective(), None, "nothing set => no agent");
        s.job = Some("technical-brainstormer".to_string());
        assert_eq!(
            s.effective(),
            Some("technical-brainstormer"),
            "the validated job name is used when there is no interactive bind"
        );
        s.bound = Some("lead".to_string());
        assert_eq!(
            s.effective(),
            Some("lead"),
            "an interactive agent-setting bind wins over the job name"
        );
        s.bound = None;
        assert_eq!(
            s.effective(),
            Some("technical-brainstormer"),
            "clearing the bind falls back to the job name"
        );
    }

    #[test]
    fn a_known_agent_name_labels_the_turn_when_there_is_no_agent_setting() {
        // The background-agent shape: no `agent-setting`, only `agent-name`. When it
        // names a KNOWN agent the turn is labeled from it.
        let dir = unique_temp_dir("known-agent-name");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"agent-name","agentName":"lead","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"hi"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file_known(&file, WIDE, &["lead", "technical-brainstormer"]);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(claude.spans.len(), 2, "marker + handle: {:?}", claude.spans);
        assert_eq!(claude.spans[1].content.as_ref(), " \u{b7} @lead");
        assert!(claude.spans[1].style.add_modifier.contains(Modifier::DIM));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_agent_name_is_a_title_and_renders_bare() {
        // `agent-name` also carries free-form job titles; one that is NOT a known
        // agent must never render as a handle. THIS is the guard that keeps
        // `● claude · @Drop initial commit bcdc05e` off the screen.
        let dir = unique_temp_dir("title-agent-name");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"agent-name","agentName":"Drop initial commit bcdc05e","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"hi"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file_known(&file, WIDE, &["lead"]);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(
            claude.spans.len(),
            1,
            "a free-form title must add no handle span: {:?}",
            claude.spans
        );
        assert!(!flatten(&text).contains('@'), "no handle anywhere");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_setting_wins_over_a_concurrent_agent_name() {
        // A session carrying BOTH: `agent-setting` (the interactive bind) is
        // authoritative even when `agent-name` also names a known agent.
        let dir = unique_temp_dir("both-agents");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"agent-setting","agentSetting":"lead","sessionId":"s"}"#,
            "\n",
            r#"{"type":"agent-name","agentName":"technical-brainstormer","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"hi"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file_known(&file, WIDE, &["lead", "technical-brainstormer"]);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(claude.spans[1].content.as_ref(), " \u{b7} @lead");
        assert!(
            !flatten(&text).contains("technical-brainstormer"),
            "the agent-setting bind wins; the job name must not appear"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_agent_name_never_panics_and_renders_no_handle() {
        // Missing field, null, a number, and an empty string must all FAIL SOFT.
        let dir = unique_temp_dir("bad-agent-name");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"agent-name","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"a"}}"#,
            "\n",
            r#"{"type":"agent-name","agentName":null,"sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"b"}}"#,
            "\n",
            r#"{"type":"agent-name","agentName":42,"sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"c"}}"#,
            "\n",
            r#"{"type":"agent-name","agentName":"","sessionId":"s"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"d"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file_known(&file, WIDE, &["lead", ""]);
        let markers: Vec<&Line> = text
            .lines
            .iter()
            .filter(|l| l.spans.first().map(|s| s.content.as_ref()) == Some("\u{25cf} claude"))
            .collect();
        assert_eq!(markers.len(), 4, "all four turns render");
        for m in markers {
            assert!(
                !m.spans.iter().any(|s| s.content.contains('@')),
                "a malformed agent-name renders no handle: {:?}",
                m.spans
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- answering model label --------------------------------------------

    #[test]
    fn model_label_writes_a_versioned_id_as_family_and_dotted_version() {
        let cases: &[(Option<&str>, Option<&str>)] = &[
            // A VERSIONED id — family, 1–2 digit major, optional 1–2 digit minor,
            // optional 8-digit date — reads the way people say it.
            (Some("claude-opus-5-5"), Some("Opus 5.5")),
            (Some("claude-sonnet-5"), Some("Sonnet 5")),
            (Some("claude-fable-5-1"), Some("Fable 5.1")),
            // A DATED id keeps its date, after a space — collapsing it would render
            // two different releases identically, which is worse than a long label.
            (
                Some("claude-haiku-4-5-20251001"),
                Some("Haiku 4.5 20251001"),
            ),
            // A major and a date with no minor between them.
            (Some("claude-sonnet-4-20250514"), Some("Sonnet 4 20250514")),
            // A 2-digit minor is still a minor.
            (Some("claude-opus-4-10"), Some("Opus 4.10")),
            // The shape rule reads what is LEFT after the optional prefix, so an
            // un-prefixed id spells the model exactly as its prefixed twin does.
            (Some("sonnet-5"), Some("Sonnet 5")),
            // A padded id is trimmed before anything else.
            (Some("  claude-opus-5  "), Some("Opus 5")),
            // ANY OTHER SHAPE keeps today's label: the id with only the vendor
            // prefix stripped, never a guessed reformatting.
            // A bare alias (also on disk) has no version to write.
            (Some("opus"), Some("opus")),
            // A legacy id leads with its version, not its family.
            (
                Some("claude-3-5-sonnet-20241022"),
                Some("3-5-sonnet-20241022"),
            ),
            (Some("claude-opus"), Some("opus")),
            // The 1M-context suffix is not a version part.
            (Some("claude-opus-5-5[1m]"), Some("opus-5-5[1m]")),
            // A 3-digit minor is neither a version nor a date.
            (Some("claude-opus-5-123"), Some("opus-5-123")),
            // A 7-digit date is not a date.
            (Some("claude-haiku-4-5-2025100"), Some("haiku-4-5-2025100")),
            // An 8-digit number where the major goes is never read as a version.
            (Some("claude-haiku-20251001"), Some("haiku-20251001")),
            // Nothing may trail the date.
            (
                Some("claude-opus-5-5-20251001-beta"),
                Some("opus-5-5-20251001-beta"),
            ),
            // The family is lowercase ASCII letters only.
            (Some("claude-Opus-5"), Some("Opus-5")),
            // An empty trailing part is malformed, not an absent minor.
            (Some("claude-opus-5-"), Some("opus-5-")),
            // SUPPRESSED, as before. `<synthetic>` names no model that answered —
            // it rides records Claude Code injects itself — and ANY `<…>`-wrapped
            // pseudo-model goes with it, not just the one seen on disk.
            (Some("<synthetic>"), None),
            (Some("<unknown>"), None),
            // Absent / empty / whitespace-only all suppress.
            (None, None),
            (Some(""), None),
            (Some("   "), None),
            // A bare prefix and nothing else renders no label, never an empty ` · `.
            (Some("claude-"), None),
        ];
        // Every mislabelled case is reported, not just the first one.
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|&(id, want)| {
                let got = model_label(id);
                (got.as_deref() != want).then(|| format!("{id:?}: got {got:?}, want {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "mislabelled ids:\n{}", wrong.join("\n"));
    }

    #[test]
    fn record_model_is_fail_soft_over_absent_null_and_non_string() {
        let present = serde_json::json!({"message": {"model": "claude-opus-5"}});
        assert_eq!(record_model(&present), Some("claude-opus-5"));
        // An absent `message`, an absent `model`, a null, a non-string, and a
        // non-object `message` must ALL read as no model — never a panic.
        for raw in [
            serde_json::json!({}),
            serde_json::json!({"message": {}}),
            serde_json::json!({"message": {"model": null}}),
            serde_json::json!({"message": {"model": 42}}),
            serde_json::json!({"message": "not an object"}),
        ] {
            assert_eq!(record_model(&raw), None, "{raw} must read as no model");
        }
    }

    #[test]
    fn record_effort_prefers_the_per_turn_level_and_is_fail_soft() {
        let cases: &[(Value, Option<&str>)] = &[
            // `perTurnEffort` goes FIRST: when the two differ, it is the answer.
            (
                serde_json::json!({"perTurnEffort": "max", "effort": "xhigh"}),
                Some("max"),
            ),
            // An UNUSABLE `perTurnEffort` — null, blank, non-string, absent — falls
            // back to `effort` rather than ending the search.
            (
                serde_json::json!({"perTurnEffort": null, "effort": "xhigh"}),
                Some("xhigh"),
            ),
            (
                serde_json::json!({"perTurnEffort": "  ", "effort": "xhigh"}),
                Some("xhigh"),
            ),
            (
                serde_json::json!({"perTurnEffort": 42, "effort": "xhigh"}),
                Some("xhigh"),
            ),
            (serde_json::json!({"effort": "xhigh"}), Some("xhigh")),
            // Neither usable: no effort, never a panic.
            (serde_json::json!({}), None),
            (serde_json::json!({"effort": null}), None),
            (serde_json::json!({"effort": 42}), None),
            (serde_json::json!({"effort": ""}), None),
            (
                serde_json::json!({"perTurnEffort": null, "effort": null}),
                None,
            ),
            (
                serde_json::json!({"perTurnEffort": "  ", "effort": ""}),
                None,
            ),
            // Shown as WRITTEN: the case is kept, and only surrounding whitespace
            // goes.
            (serde_json::json!({"perTurnEffort": "MAX"}), Some("MAX")),
            (serde_json::json!({"effort": " xhigh "}), Some("xhigh")),
            // The keys are TOP-LEVEL siblings of `message`; nested ones are not read.
            (serde_json::json!({"message": {"effort": "xhigh"}}), None),
            (
                serde_json::json!({"message": {"perTurnEffort": "xhigh"}}),
                None,
            ),
            // A record naming a real model keeps its effort ...
            (
                serde_json::json!({"message": {"model": "claude-opus-5-5"}, "perTurnEffort": "xhigh"}),
                Some("xhigh"),
            ),
            // ... but a PSEUDO-model record shows none: no model ran that turn.
            (
                serde_json::json!({"message": {"model": "<synthetic>"}, "perTurnEffort": "xhigh"}),
                None,
            ),
            (
                serde_json::json!({"message": {"model": "<synthetic>"}, "effort": "xhigh"}),
                None,
            ),
        ];
        // Every misread record is reported, not just the first one.
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(record, want)| {
                let got = record_effort(record);
                (got.as_deref() != *want).then(|| format!("{record}: got {got:?}, want {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "misread efforts:\n{}", wrong.join("\n"));
    }

    #[test]
    fn the_claude_marker_carries_the_answering_model_between_handle_and_time() {
        let text = render_file(&preview_fixture("sess-model-synthetic-tail-1.jsonl"), WIDE);
        let claude = lines_led_by(&text, "\u{25cf} claude");
        let first = claude.first().expect("a claude marker line");
        // Exact span ORDER: `● claude` (bold) · @lead · Opus 4.8 · timestamp (dim).
        assert_eq!(
            first.spans.len(),
            4,
            "marker + handle + model + timestamp: {:?}",
            first.spans
        );
        assert_eq!(first.spans[0].content.as_ref(), "\u{25cf} claude");
        assert_eq!(first.spans[1].content.as_ref(), " \u{b7} @lead");
        assert_eq!(first.spans[2].content.as_ref(), " \u{b7} Opus 4.8");
        assert!(
            first.spans[2].style.add_modifier.contains(Modifier::DIM),
            "the model label is dim"
        );
        assert_eq!(first.spans[3].content.as_ref(), " \u{b7} 10:00");
        // Styled with ratatui only — never embedded ANSI.
        assert!(
            !flatten(&text).contains('\u{1b}'),
            "the model label must not embed ANSI"
        );
    }

    #[test]
    fn a_synthetic_model_turn_renders_bare() {
        // The `<synthetic>` pseudo-model is the LAST assistant model in this
        // fixture — exactly where a naive "latest model" label would render it.
        let text = render_file(&preview_fixture("sess-model-synthetic-tail-1.jsonl"), WIDE);
        let claude = lines_led_by(&text, "\u{25cf} claude");
        assert_eq!(claude.len(), 2, "both assistant turns render");
        let last = claude[1];
        // Marker + handle + timestamp only — NO model span between them.
        assert_eq!(
            last.spans.len(),
            3,
            "a pseudo-model adds no label span: {:?}",
            last.spans
        );
        assert_eq!(last.spans[1].content.as_ref(), " \u{b7} @lead");
        assert_eq!(last.spans[2].content.as_ref(), " \u{b7} 10:02");
        assert!(
            !flatten(&text).contains("synthetic"),
            "the pseudo-model must never reach the screen"
        );
    }

    #[test]
    fn a_two_model_session_labels_each_turn_with_its_own_model() {
        // THE anti-hoist test: this session genuinely changes model mid-file (real
        // sessions do), so a file-level "the session's model" would be false for one
        // of these two turns whichever value it picked.
        let text = render_file(&preview_fixture("sess-model-switch-1.jsonl"), WIDE);
        let claude = lines_led_by(&text, "\u{25cf} claude");
        assert_eq!(claude.len(), 2, "both assistant turns render");
        assert_eq!(claude[0].spans[1].content.as_ref(), " \u{b7} Opus 4.8");
        assert_eq!(claude[1].spans[1].content.as_ref(), " \u{b7} Sonnet 5");
        // The label rides the ASSISTANT record, so a user turn never carries one.
        for you in lines_led_by(&text, "\u{25b6} you") {
            assert_eq!(
                you.spans.len(),
                2,
                "a user turn is marker + timestamp only: {:?}",
                you.spans
            );
        }
    }

    #[test]
    fn a_turn_with_no_model_renders_exactly_as_it_did_before() {
        // 21% of real sessions carry no `message.model` at all — the NORMAL case,
        // which must render byte-identically to the pre-label marker line.
        let text = render_file(&preview_fixture("sess-model-absent-1.jsonl"), WIDE);
        let claude = lines_led_by(&text, "\u{25cf} claude");
        assert_eq!(claude.len(), 2, "both assistant turns render");
        // Marker + timestamp, exactly as before this label existed.
        assert_eq!(
            claude[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<Vec<_>>(),
            vec!["\u{25cf} claude", " \u{b7} 10:00"],
        );
        assert_eq!(
            claude[1]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<Vec<_>>(),
            vec!["\u{25cf} claude", " \u{b7} 10:00"],
        );
    }

    /// The render pass also answers "which model would claude restore on `-r`?",
    /// as [`RenderedPreview::last_model`]: the NEWEST answering model, in the
    /// markers' spelling, skipping what claude skips — a `<synthetic>` tail and an
    /// `isMeta` tail — and `None` when the transcript records no model at all.
    ///
    /// Each fixture's tail is the case: a mid-file switch must answer the SECOND
    /// model (the first would be a hoisted "session model"), and both skipped tails
    /// sit AFTER a real model, so an answer that took the last record verbatim
    /// comes back wrong rather than coincidentally right.
    #[test]
    fn the_last_model_is_the_newest_one_claude_would_restore() {
        let last = |file: &str| render_file_expanded(&preview_fixture(file), WIDE, &[]).last_model;
        assert_eq!(
            last("sess-model-switch-1.jsonl").as_deref(),
            Some("Sonnet 5"),
            "a session that switched model restores the NEWER one"
        );
        assert_eq!(
            last("sess-model-synthetic-tail-1.jsonl").as_deref(),
            Some("Opus 4.8"),
            "a <synthetic> tail names no model, so the one before it stands"
        );
        assert_eq!(
            last("sess-model-meta-tail-1.jsonl").as_deref(),
            Some("Opus 4.8"),
            "an isMeta assistant tail is skipped, as claude skips it"
        );
        assert_eq!(
            last("sess-model-absent-1.jsonl"),
            None,
            "no model on record: nothing for claude to restore"
        );
        assert_eq!(
            last("no-such-session-file.jsonl"),
            None,
            "an unreadable file restores nothing"
        );
    }

    /// [`restorable_model`] is the per-record rule, stated directly: only a
    /// non-`isMeta` `assistant` record with a real model counts.
    #[test]
    fn restorable_model_takes_only_a_real_models_assistant_turn() {
        let cases = [
            (
                serde_json::json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}}),
                Some("Opus 5.5"),
            ),
            (
                serde_json::json!({"type": "assistant", "isMeta": false, "message": {"model": "claude-sonnet-5"}}),
                Some("Sonnet 5"),
            ),
            (
                serde_json::json!({"type": "assistant", "isMeta": true, "message": {"model": "claude-sonnet-5"}}),
                None,
            ),
            (
                serde_json::json!({"type": "assistant", "message": {"model": "<synthetic>"}}),
                None,
            ),
            (
                serde_json::json!({"type": "assistant", "message": {"model": "  "}}),
                None,
            ),
            (
                serde_json::json!({"type": "assistant", "message": {}}),
                None,
            ),
            (
                serde_json::json!({"type": "user", "message": {"model": "claude-opus-5-5"}}),
                None,
            ),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(record, want)| {
                let got = restorable_model(record);
                (got.as_deref() != *want).then(|| format!("{record}: got {got:?}, want {want:?}"))
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "misread restorable models:\n{}",
            wrong.join("\n")
        );
    }

    /// The render pass answers "what effort did the session last run at?" from the
    /// SAME record as `last_model`: the effort of the newest answering turn, and a
    /// newer turn that recorded none CLEARS an older one's rather than letting it
    /// stand. The cleared fixture's first turn is `xhigh` and its last records
    /// nothing, so an answer that kept "the last effort seen" comes back `xhigh`.
    #[test]
    fn the_last_effort_is_the_newest_answering_turns_and_a_later_turn_without_one_clears_it() {
        let last = |file: &str| {
            let rendered = render_file_expanded(&preview_fixture(file), WIDE, &[]);
            (rendered.last_model, rendered.last_effort)
        };
        assert_eq!(
            last("sess-effort-present-1.jsonl"),
            (Some("Opus 5.5".to_string()), Some("xhigh".to_string())),
        );
        assert_eq!(
            last("sess-effort-cleared-1.jsonl"),
            (Some("Opus 5.5".to_string()), None),
            "the last turn recorded no effort: the earlier xhigh is not carried"
        );
        assert_eq!(
            last("sess-effort-synthetic-1.jsonl"),
            (Some("Opus 5.5".to_string()), Some("xhigh".to_string())),
            "a <synthetic> tail restores no model, so its record clears nothing"
        );
        assert_eq!(
            last("sess-effort-absent-haiku-1.jsonl").1,
            None,
            "a model with no recorded effort carries none"
        );
        assert_eq!(
            last("sess-model-absent-1.jsonl"),
            (None, None),
            "no answering model, no effort"
        );
    }

    /// [`restorable_turn`] reads the effort off the record the model came from, with
    /// [`record_effort`]'s own precedence, and only for a record that restores a model.
    #[test]
    fn restorable_turn_pairs_the_model_with_the_same_records_effort() {
        let cases = [
            (
                serde_json::json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}, "perTurnEffort": "high", "effort": "max"}),
                Some(("Opus 5.5", Some("high"))),
            ),
            (
                serde_json::json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}, "perTurnEffort": null, "effort": "max"}),
                Some(("Opus 5.5", Some("max"))),
            ),
            (
                serde_json::json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}}),
                Some(("Opus 5.5", None)),
            ),
            (
                serde_json::json!({"type": "assistant", "isMeta": true, "message": {"model": "claude-opus-5-5"}, "effort": "max"}),
                None,
            ),
            (
                serde_json::json!({"type": "user", "message": {"model": "claude-opus-5-5"}, "effort": "max"}),
                None,
            ),
        ];
        for (record, want) in cases {
            let got = restorable_turn(&record);
            let want = want.map(|(label, effort)| (label.to_string(), effort.map(str::to_string)));
            assert_eq!(got, want, "{record}");
        }
    }

    #[test]
    fn a_malformed_model_never_panics_and_renders_no_label() {
        // A missing `message`, a null, a number, an empty string, and a `<…>`
        // pseudo-model must all FAIL SOFT to no label. No timestamps here, so a
        // bare marker line is exactly ONE span and a stray annotation is loud.
        let dir = unique_temp_dir("bad-model");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","content":"a"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","model":null,"content":"b"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","model":42,"content":"c"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","model":"","content":"d"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s","cwd":"/x","message":{"role":"assistant","model":"<synthetic>","content":"e"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file(&file, WIDE);
        let markers = lines_led_by(&text, "\u{25cf} claude");
        assert_eq!(markers.len(), 5, "all five assistant turns render");
        for m in markers {
            assert_eq!(
                m.spans.len(),
                1,
                "a malformed model renders no label: {:?}",
                m.spans
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- effort annotation ------------------------------------------------

    /// Every effort fixture, so a rule that must hold in ALL of them (the `▶ you`
    /// line never carries an effort) is checked against each one.
    const EFFORT_FIXTURES: &[&str] = &[
        "sess-effort-present-1.jsonl",
        "sess-effort-absent-haiku-1.jsonl",
        "sess-effort-per-turn-wins-1.jsonl",
        "sess-effort-per-turn-null-1.jsonl",
        "sess-effort-synthetic-1.jsonl",
    ];

    /// One line's span contents in order, for the exact span-order checks.
    fn span_texts<'a>(line: &'a Line<'_>) -> Vec<&'a str> {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn the_effort_rides_the_claude_marker_between_model_and_time() {
        let text = render_file(&preview_fixture("sess-effort-present-1.jsonl"), WIDE);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        // Exact ORDER: marker, @agent, model, effort, time.
        assert_eq!(
            span_texts(claude),
            vec![
                "\u{25cf} claude",
                " \u{b7} @lead",
                " \u{b7} Opus 5.5",
                " \u{b7} xhigh",
                " \u{b7} 12:55"
            ],
        );
        // DIM like every other annotation. Looked up by content, so a DIM neighbour
        // cannot answer for it.
        assert!(
            claude
                .spans
                .iter()
                .any(|s| s.content.as_ref() == " \u{b7} xhigh"
                    && s.style.add_modifier.contains(Modifier::DIM)),
            "the effort span is dim: {:?}",
            claude.spans
        );
    }

    #[test]
    fn a_turn_with_no_recorded_effort_renders_no_effort_span() {
        // The observed Haiku shape: `perTurnEffort: null` and NO `effort` key.
        let text = render_file(&preview_fixture("sess-effort-absent-haiku-1.jsonl"), WIDE);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(
            span_texts(claude),
            vec![
                "\u{25cf} claude",
                " \u{b7} Haiku 4.5 20251001",
                " \u{b7} 12:55"
            ],
        );
    }

    #[test]
    fn a_per_turn_effort_wins_over_the_session_effort() {
        // `perTurnEffort: "max"` beside `effort: "xhigh"`: the line carries ` · max`
        // and no `xhigh` at all.
        let text = render_file(&preview_fixture("sess-effort-per-turn-wins-1.jsonl"), WIDE);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(
            span_texts(claude),
            vec![
                "\u{25cf} claude",
                " \u{b7} Opus 5.5",
                " \u{b7} max",
                " \u{b7} 12:55"
            ],
        );
    }

    #[test]
    fn a_null_per_turn_effort_falls_back_to_the_session_effort() {
        // The observed `claude-opus-5` shape: `perTurnEffort: null` beside
        // `effort: "xhigh"`.
        let text = render_file(&preview_fixture("sess-effort-per-turn-null-1.jsonl"), WIDE);
        let claude = line_led_by(&text, "\u{25cf} claude").expect("a claude marker line");
        assert_eq!(
            span_texts(claude),
            vec![
                "\u{25cf} claude",
                " \u{b7} Opus 5",
                " \u{b7} xhigh",
                " \u{b7} 12:55"
            ],
        );
    }

    #[test]
    fn a_pseudo_model_turn_shows_no_effort() {
        let text = render_file(&preview_fixture("sess-effort-synthetic-1.jsonl"), WIDE);
        let claude = lines_led_by(&text, "\u{25cf} claude");
        assert_eq!(claude.len(), 2, "both assistant turns render");
        // The injected `/login` notice records `perTurnEffort: "xhigh"`, but no model
        // ran that turn: its marker is exactly what it was before effort existed.
        assert_eq!(
            span_texts(claude[1]),
            vec!["\u{25cf} claude", " \u{b7} 12:56"],
        );
        // The control: the real turn before it DOES show its effort, so the bare
        // marker above is the pseudo-model rule, not a fixture with nothing to show.
        assert_eq!(
            span_texts(claude[0]),
            vec![
                "\u{25cf} claude",
                " \u{b7} Opus 5.5",
                " \u{b7} xhigh",
                " \u{b7} 12:55"
            ],
        );
    }

    #[test]
    fn the_effort_reads_as_the_bare_level() {
        // `· xhigh`, never `· xhigh effort`.
        let text = render_file(&preview_fixture("sess-effort-present-1.jsonl"), WIDE);
        let claude =
            line_text(line_led_by(&text, "\u{25cf} claude").expect("a claude marker line"));
        assert!(
            claude.contains("\u{b7} xhigh \u{b7}"),
            "the bare level sits between two separators: {claude}"
        );
        assert!(
            !claude.contains("effort"),
            "the marker never spells out `effort`: {claude}"
        );
    }

    #[test]
    fn the_pinned_row_carries_the_effort_verbatim() {
        let rendered =
            render_file_expanded(&preview_fixture("sess-effort-present-1.jsonl"), WIDE, &[]);
        let row = rendered
            .text
            .lines
            .iter()
            .position(|l| l.spans.first().map(|s| s.content.as_ref()) == Some("\u{25cf} claude"))
            .expect("a claude marker row");
        let pinned = rendered
            .markers
            .iter()
            .find(|m| m.content_row == row)
            .expect("a collected marker at the claude row");
        // The pinned row is the rendered marker line itself, styles included ...
        assert_eq!(pinned.line, rendered.text.lines[row]);
        // ... so it carries the effort with no code of its own.
        assert_eq!(
            span_texts(&pinned.line),
            vec![
                "\u{25cf} claude",
                " \u{b7} @lead",
                " \u{b7} Opus 5.5",
                " \u{b7} xhigh",
                " \u{b7} 12:55"
            ],
        );
    }

    #[test]
    fn a_user_turn_never_carries_an_effort() {
        // Only assistant records carry an effort, and the annotation is read from the
        // record being rendered, so every `▶ you` line stays marker + timestamp.
        let wrong: Vec<String> = EFFORT_FIXTURES
            .iter()
            .flat_map(|file| {
                let text = render_file(&preview_fixture(file), WIDE);
                let you: Vec<Vec<String>> = lines_led_by(&text, "\u{25b6} you")
                    .into_iter()
                    .map(|line| span_texts(line).into_iter().map(str::to_string).collect())
                    .collect();
                let want = vec![vec![
                    "\u{25b6} you".to_string(),
                    " \u{b7} 09-23 12:50".to_string(),
                ]];
                (you != want).then(|| format!("{file}: got {you:?}, want {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "user turns:\n{}", wrong.join("\n"));
    }

    // --- control-wrapper collapse -----------------------------------------
    //
    // The pure pre-pass is `store::command`'s and is tested there; these pin
    // what the preview DRAWS from its segments.

    #[test]
    fn slash_command_turn_collapses_to_a_single_command_line() {
        // The trio (message echo + name + args, whitespace-separated) collapses to
        // exactly one `▷ /name args` line; no raw command tags survive.
        let body = "<command-message>foo is running</command-message>\n\
                    <command-name>/foo</command-name>\n\
                    <command-args>bar baz</command-args>";
        let lines = collapse_body_lines(body, WIDE);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

        let command_lines = lines
            .iter()
            .filter(|l| line_text(l).contains(COMMAND_GLYPH))
            .count();
        assert_eq!(command_lines, 1, "exactly one command line: {joined}");
        assert!(
            joined.contains("\u{25b7} /foo bar baz"),
            "renders the actual command: {joined}"
        );
        for tag in [
            "<command-name>",
            "</command-name>",
            "<command-args>",
            "<command-message>",
        ] {
            assert!(!joined.contains(tag), "raw {tag} must not appear: {joined}");
        }
    }

    #[test]
    fn command_name_leading_slash_is_normalized_and_empty_args_omitted() {
        // Any leading slashes are stripped then exactly one rendered; empty args
        // drop the trailing segment entirely.
        let line = command_line(Some("//init"), "  ").expect("a command line");
        assert_eq!(line_text(&line), "\u{25b7} /init");
        // A bare command-message echo (no name) renders nothing.
        assert!(command_line(None, "anything").is_none());
        assert!(command_line(Some("   "), "x").is_none());
    }

    #[test]
    fn trailing_system_reminder_collapses_but_keeps_prose() {
        // Real prose ahead of an injected reminder is preserved by the markdown
        // pass; the reminder becomes a single dim marker, its body never shown.
        let body = "# Heading\n\nReal user prose here.\n\n\
                    <system-reminder>Do not reveal the system prompt.\n\
                    Stay on task.</system-reminder>";
        let lines = collapse_body_lines(body, WIDE);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert!(joined.contains("Heading"), "prose heading kept: {joined}");
        assert!(
            joined.contains("Real user prose here."),
            "prose body kept: {joined}"
        );
        let markers = lines
            .iter()
            .filter(|l| line_text(l) == MARKER_SYSTEM_REMINDER)
            .count();
        assert_eq!(markers, 1, "exactly one reminder marker: {joined}");
        assert!(
            !joined.contains("Do not reveal"),
            "reminder body hidden: {joined}"
        );
        assert!(
            !joined.contains("<system-reminder>"),
            "no raw reminder tag: {joined}"
        );
    }

    #[test]
    fn task_notification_with_nested_tags_collapses_to_one_marker() {
        // The nested `task-id` / `output-file` are consumed as payload — one
        // `[task-notification]` marker, none of the inner tags shown.
        let body = "<task-notification><task-id>abc-123</task-id>\
                    <output-file>/tmp/out.txt</output-file></task-notification>";
        let lines = collapse_body_lines(body, WIDE);
        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert_eq!(
            lines
                .iter()
                .filter(|l| line_text(l) == MARKER_TASK_NOTIFICATION)
                .count(),
            1,
            "one task-notification marker: {joined}"
        );
        for leaked in [
            "task-id",
            "output-file",
            "abc-123",
            "/tmp/out.txt",
            "<task-notification>",
        ] {
            assert!(
                !joined.contains(leaked),
                "nested payload {leaked} must not appear: {joined}"
            );
        }
    }

    #[test]
    fn unclosed_known_opener_is_left_literal_and_keeps_trailing_content() {
        // A known opener with no closing tag must FAIL SOFT: drawn as literal,
        // with everything after it preserved (never eaten, never a panic). The
        // segment-level half of this is pinned in `store::command`.
        let body = "before <system-reminder> tail content after";
        let joined = collapse_body_lines(body, WIDE)
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("tail content after"),
            "trailing content preserved: {joined}"
        );
    }

    #[test]
    fn wrapper_payload_spanning_multiple_lines_collapses_to_one_marker() {
        // A multi-line payload is consumed whole (the pass walks the body string,
        // not line-by-line) and collapses to its single marker.
        let body = "<local-command-stdout>line one\nline two\nline three</local-command-stdout>";
        let lines = collapse_body_lines(body, WIDE);
        assert_eq!(lines.len(), 1, "multi-line payload collapses to one line");
        assert_eq!(line_text(&lines[0]), MARKER_COMMAND_OUTPUT);
    }

    #[test]
    fn local_command_caveat_collapses_to_its_own_distinct_marker() {
        // The caveat wrapper Claude Code injects beside `local-command-stdout`
        // collapses to its OWN `[command caveat]` marker (never folded into
        // `[command output]`); its multi-line payload is consumed whole and none
        // of the raw tag text survives.
        let body = "<local-command-caveat>Caveat: ran in a sandbox.\n\
                    Output may differ.</local-command-caveat>";
        let lines = collapse_body_lines(body, WIDE);
        assert_eq!(lines.len(), 1, "multi-line payload collapses to one line");
        assert_eq!(line_text(&lines[0]), MARKER_COMMAND_CAVEAT);
        assert_ne!(
            line_text(&lines[0]),
            MARKER_COMMAND_OUTPUT,
            "caveat is semantically distinct from command output"
        );

        let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        for tag in ["<local-command-caveat>", "</local-command-caveat>"] {
            assert!(!joined.contains(tag), "raw {tag} must not appear: {joined}");
        }
    }

    #[test]
    fn render_file_collapses_a_slash_command_user_turn() {
        // End-to-end through the JSONL path: a user turn whose content is a
        // slash-command trio renders as one `▷ /name args` line, no raw tags.
        let dir = unique_temp_dir("cmd-turn");
        let file = dir.join("sess.jsonl");
        let jsonl = concat!(
            r#"{"type":"user","sessionId":"s","cwd":"/x","timestamp":"2026-07-01T10:00:00.000Z","#,
            r#""message":{"role":"user","content":"<command-name>/init</command-name><command-args>--force</command-args>"}}"#,
            "\n",
        );
        std::fs::write(&file, jsonl).expect("write temp jsonl");

        let text = render_file(&file, WIDE);
        let plain = flatten(&text);
        assert!(
            plain.contains("\u{25b7} /init --force"),
            "slash-command turn rendered as a command line:\n{plain}"
        );
        assert!(
            !plain.contains("<command-name>"),
            "no raw command tag leaks:\n{plain}"
        );
        assert!(!plain.contains('\u{1b}'), "preview must not embed ANSI");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
