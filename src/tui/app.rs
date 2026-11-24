//! The `App` model.
//!
//! Holds all TUI state: `sessions`, `filtered` indices, `selected` session id,
//! `scroll` offset, `query_input` (the one-line search editor), `search_mode`
//! (name | name+content), `scope` (current-folder | project | all) with the
//! project's cached worktree set, and the preview cache. Selection is tracked by
//! stable `session_id` (not list index) so it survives autorefresh.
//!
//! Everything in this module is pure state manipulation with no terminal I/O,
//! so it is unit-testable without a real terminal. The terminal-driving loop
//! lives in [`crate::tui`] (run) and the key/event dispatch in
//! [`crate::tui::update`].

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
// `Text` reaches only the test-only whole-transcript accessor now that the draw
// takes a window of `Line`s instead (see `App::preview_text`).
#[cfg(test)]
use ratatui::text::Text;
use ratatui_textarea::{CursorMove, TextArea};
use time::OffsetDateTime;

use crate::agents::ReportedAgent;
use crate::claude_move;
use crate::defined_agents::{self, DefinedAgent};
use crate::ide::{Ide, IdeState};
use crate::resume::{ModelPick, EFFORT_LEVELS};
use crate::{config, delete, hidden};

use crate::search::{self, MarkScratch, SearchIndex, SearchMode};
use crate::send::UndeliveredEvents;
use crate::store::discover::SubagentTranscript;
use crate::store::lineage::{self, LineageKey};
use crate::store::skills::Listing;
use crate::store::subagents::{
    FailureMemory, RunVerdict, Subagent, SubagentRecord, SubagentStatus,
};
use crate::store::tasks::TaskLedger;
use crate::store::{preview, Reload, Session};
use crate::watch::AppEvent;
// The scope predicate and the worktree resolver MUST canonicalize paths the same
// way or membership compares apples to oranges, so both call the one
// `resolve_dir` that lives beside the worktree set it has to match.
use crate::worktrees::{move_targets, project_root, project_root_name, resolve_dir, WorktreeSet};

// The transcript's wrap model is the VIEW's (it is a fact about the widget that
// paints the pane, not about this state), so the cache here stores what that module
// measures rather than re-deriving a second answer.
use super::view;

/// Lines the preview scrolls per mouse-wheel notch. Small (the terminal reports
/// discrete notches, not pixel deltas) so a trackpad flick stays controllable.
const PREVIEW_WHEEL_STEP: i32 = 2;

/// How long a drag held ONE row past the transcript's edge takes to scroll the
/// pane a whole page; each further row past it scrolls another page in the same
/// time, up to [`AUTOSCROLL_MAX_DISTANCE`] ([`autoscroll_rows`]). A page a second
/// is the quarter page `Ctrl-U` / `Ctrl-D` scroll by, four times a second — slow
/// enough to stop where the reader means to, fast enough that ten screens take
/// seconds.
const AUTOSCROLL_PAGE_PERIOD: Duration = Duration::from_secs(1);

/// How many rows past the edge the autoscroll stops speeding up at: four pages an
/// [`AUTOSCROLL_PAGE_PERIOD`] at most, which at [`AUTOSCROLL_FRAME`] is about an
/// eighth of a page a frame, so every row still passes through the viewport on
/// its way, never jumped over unseen. The board's own chrome keeps the pointer
/// within about three rows of the transcript's edge (a border, the search line
/// and the help line below it; a border and the header above), so the whole range
/// of speeds is reachable without leaving the terminal.
const AUTOSCROLL_MAX_DISTANCE: u16 = 4;

/// How often a drag held past the transcript's edge scrolls. While one is held
/// there ([`App::autoscroll_due_in`]) the run loop waits for its next event with
/// this as the deadline instead of blocking, and every wake-up pays out the time
/// that REALLY passed ([`App::autoscroll_preview_selection`]), so this sets how
/// smooth the motion is, never how fast: the speed is [`AUTOSCROLL_PAGE_PERIOD`]'s.
/// About 30 frames a second — small steps that read as a glide rather than the
/// quarter-page jump a 250 ms `watch::TICK` step makes — and no more often than
/// the loop already draws while the mouse moves, since crossterm reports a drag
/// for every cell crossed and every event draws a frame.
pub(crate) const AUTOSCROLL_FRAME: Duration = Duration::from_millis(33);

/// Rows the list selection moves per mouse-wheel notch.
const LIST_WHEEL_STEP: isize = 1;

/// How many `AppEvent::Tick`s a transient confirmation/nudge lives on the help line.
///
/// `16 * watch::TICK` (250ms) = 4s — long enough to read a short confirmation,
/// short enough not to squat on the keymap row. `STATUS_DWELL_TICKS` is multiplied
/// by `watch::TICK`, so the two must be tuned together (PATTERNS §8).
pub(crate) const STATUS_DWELL_TICKS: u16 = 16;

/// Minimum columns either pane keeps in a SPLIT [`PaneLayout`], so a narrow
/// terminal can never crush one pane to zero width or push it past the other
/// (which would invert the layout). The two single-pane layouts are not splits
/// and do not consult it: there the hidden pane is meant to be gone.
pub const MIN_PANE_WIDTH: u16 = 15;

/// The list pane's share of the body width in [`PaneLayout::Even`] — the 1:1
/// layout the board starts in. 48 rather than 50 because it is the historical
/// `Constraint::Percentage(48)` split, so the default board looks exactly as it
/// always has.
const DEFAULT_LIST_PERCENT: u32 = 48;

/// The list pane's share of the body width in [`PaneLayout::PreviewWide`] — the
/// 1:3 stop, where the preview takes three quarters of the body for reading a
/// long transcript while the list keeps enough of a column to show which row is
/// selected.
const PREVIEW_WIDE_LIST_PERCENT: u32 = 25;

/// The list pane's share of the body width in [`PaneLayout::ListWide`] — the 3:1
/// stop, the mirror of [`PREVIEW_WIDE_LIST_PERCENT`], for reading long row labels
/// with the transcript still in view.
const LIST_WIDE_LIST_PERCENT: u32 = 75;

/// The nudge shown when a content-search hit has NO occurrence inside the
/// rendered preview, so the pane marks nothing the user can see.
///
/// The two pipelines are independent and lossy in different places (see
/// [DOMAIN.md](../../docs/agents/DOMAIN.md#a-content-index-position-never-projects-into-preview-coordinates)): the
/// `content_index` reaches turns and wrapper bodies the preview collapses or
/// drops. Roughly one hit in eight lands there (a one-off
/// measurement, upper bound — DOMAIN.md states its provenance), and an
/// unexplained unmarked pane reads as a broken highlight, so the board says so
/// instead. A
/// nudge, not a refusal, so it is TRANSIENT (STATUS-LINE OWNERSHIP); named
/// rather than inlined so the one wording lives in one place (NO MAGIC VALUES).
const MATCH_OUTSIDE_PREVIEW: &str = "match is outside the previewed transcript";

/// Prefix of the board status shown when persisting a hide or un-hide fails.
/// Hidden state is a CONVENIENCE, so a write error degrades to a message rather
/// than aborting the board; the change still applies on this board until the
/// next store reload re-reads disk (see [`App::persist_hidden`]). Named rather
/// than inlined so the one user-facing wording lives in exactly one place (NO
/// MAGIC VALUES).
const HIDDEN_SAVE_ERROR_PREFIX: &str = "could not save hidden sessions";

/// The HARD-delete confirm's standing prompt: the irreversibility warning plus
/// the BLAST RADIUS, which the writer guard's admission of parked background
/// agents makes load-bearing — the agent survives in Claude Code, and attaching
/// then replying later writes a fresh transcript under the same session.
///
/// Named rather than inlined so [`delete_confirm_message`] composes it instead of
/// re-spelling it, and so the copy under test is the copy that ships.
const DELETE_CONFIRM_PROMPT: &str = "Permanently delete this transcript from disk? This \
     can't be undone. It removes the file only: a background agent keeps running in Claude \
     Code until you stop it there, and attaching then replying later can write a new \
     transcript.";

/// The HARD-delete confirm's message: [`DELETE_CONFIRM_PROMPT`], led by a
/// DISCLOSURE sentence when the lineage button would take members the board is
/// not showing.
///
/// `members` is the size of the set `Delete lineage (N)` acts on; `hidden` is how
/// many of those are in [`App::hidden_ids`]. The disclosure exists because the two
/// can differ: [`App::lineage_member_ids`] sweeps the FULL store, so a
/// soft-hidden member is counted in `(N)` and deleted with the rest (deliberate —
/// hiding is a visibility preference, not a tombstone, so a lineage delete takes
/// the whole lineage). The button can therefore read `Delete lineage (5)` with
/// only three of those rows on screen, and an IRREVERSIBLE action the user cannot
/// predict is not acceptable. This changes what is TOLD, never what is taken.
///
/// It says nothing extra when `hidden` is 0, and nothing when `members <= 1`
/// (there is no lineage button to disclose for).
///
/// **The counts lead the sentence, and the sentence leads the message**, because
/// that is the most clip-RESISTANT place to put them. The message is wrapped by
/// `view::wrap_message` to the modal-width CONSTANT rather than to the clamped
/// area, so on a terminal narrower than the box every message row loses its TAIL;
/// leading with the counts puts them in the first columns of the FIRST row, where
/// they survive far more clipping than a mid-strip button label would — both counts
/// still read whole at 30 columns, under half the box's width.
///
/// A better position, NOT a safe one. A MULTI-DIGIT count can still be cut into a
/// shorter, plausible one: at 23 columns a 12-member/10-hidden lineage reads
/// `12 in this lineage, 1`, precisely the wrong-number risk `view::fit_child_msgs`
/// refuses to take. That needs a terminal about a third of the box's width — where
/// the same counts in the button label would be gone entirely rather than merely
/// wrong — so this is the better end of a trade, not the absence of one.
///
/// The alternative — those counts in the `Delete lineage` LABEL — was measured and
/// rejected on WIDTH, drawn through a `TestBackend`. It grows the button strip from
/// 49 to 59 columns, and `view::render_modal` never wraps that strip (a `Row` modal
/// only centers it), so it TRUNCATES: `Cancel` — the SAFE DEFAULT — would need a
/// 60-column terminal to draw whole, where the plain strip needs 50. Ten columns of
/// legibility off the one button that undoes a mistake.
///
/// **The shipped option is not free either, and its cost is on the HEIGHT axis.**
/// The sentence adds ONE wrapped row (4 → 5 at the 60-column inner width).
/// `view::centered_rect` clamps the box and `render_modal` draws a `Row` layout
/// top-down with no vertical scroll — the scrolling viewport it grew is the `List`
/// layout's, where the rows are a picker's DATA rather than a fixed button strip —
/// so the button strip now needs a terminal 9 rows tall instead of
/// 8 and the `Esc cancel` footer 11 instead of 10 — a terminal exactly 8 rows tall
/// loses a strip it used to draw. One row is what THIS sentence costs, NOT a floor
/// under any disclosure (a short enough prefix reflows nothing); the first draft
/// cost TWO, which is why the shipped one is terse.
///
/// What a too-short terminal loses is legibility, never the safe default:
/// [`App::open_delete_confirm`] leaves `Cancel` PRESELECTED, and Esc/Enter still
/// cancel with the strip off screen.
///
/// `view::tests` pins exactly this much:
/// `the_disclosing_delete_confirm_costs_one_row_and_keeps_cancel_default` sweeps
/// rendered terminal heights for 4 → 5 wrapped rows and the 9/11 thresholds against
/// their 8/10 non-disclosing baselines;
/// `counts_in_the_lineage_label_would_cost_cancel_ten_columns` the 50-vs-60-column
/// `Cancel` comparison; `the_disclosed_counts_survive_clipping_to_a_third_of_the_box`
/// the 30- and 23-column readings. The box heights those thresholds come from are
/// derivation, NOT measurement — nothing branches on them and no test pins them; the
/// thresholds survive a changed `view::MODAL_ROW_CHROME_ROWS` because the sweep
/// searches rendered TEXT and the clamp makes a taller box clip differently without
/// moving the strip's first visible row.
///
/// Pure so the copy is testable without a store, a modal, or a terminal
/// (PATTERNS §3).
#[must_use]
fn delete_confirm_message(members: usize, hidden: usize) -> String {
    lineage_confirm_message(members, hidden, DELETE_CONFIRM_PROMPT)
}

/// The message of a confirm that offers a whole fork lineage — the delete
/// confirm ([`delete_confirm_message`]) and the move's scope confirm
/// ([`App::open_move_scope_confirm`]): `prompt`, led by a DISCLOSURE sentence when
/// `hidden` of the lineage's `members` are soft-hidden. It says nothing extra when
/// `hidden` is 0, and nothing when `members <= 1` (no lineage button to disclose
/// for). Why the counts lead and what the sentence costs:
/// [`delete_confirm_message`].
#[must_use]
pub(super) fn lineage_confirm_message(members: usize, hidden: usize, prompt: &str) -> String {
    if members <= 1 || hidden == 0 {
        return prompt.to_string();
    }
    // Deliberately terse: every word costs wrapped rows, and a wrapped row costs
    // the button strip a whole terminal size (see above). The button beside it
    // already reads `… lineage (N)`, so the sentence states the SPLIT rather than
    // re-explaining what the button does.
    format!("{members} in this lineage, {hidden} of them hidden. {prompt}")
}

/// The move scope confirm's prompt for the picked folder `label`
/// ([`App::open_move_scope_confirm`]). Terse for the same reason as
/// [`lineage_confirm_message`]'s disclosure: every wrapped row costs the button
/// strip a terminal row.
#[must_use]
pub(super) fn move_scope_prompt(label: &str) -> String {
    format!("Move to {label}: this session, or its whole lineage?")
}

/// Which set of sessions the list shows.
///
/// Three concentric answers to "which sessions are mine right now", declared
/// WIDEST-LAST so the variant order is the cycle order: the exact launch folder
/// ([`Scope::CurrentFolder`], the default), every live worktree of that folder's
/// project ([`Scope::Project`]), then the whole store ([`Scope::All`]). Selected
/// at launch by a CLI flag, and cycled by a keybinding — though only the first
/// two are on that key by default; see [`Scope::toggled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Only sessions launched from the current working directory (exact
    /// canonical `cwd` match).
    CurrentFolder,
    /// Every session launched from ANY worktree of the current project — the
    /// live ones AND the ones that have since been removed.
    ///
    /// Membership is [`in_scope`]'s two-armed test: the project's worktree roots
    /// as `git worktree list --porcelain` reports them ([`crate::worktrees`]),
    /// which is why it can span folders a pure path heuristic could never
    /// relate, OR a shared repo ROOT, which is why a deleted worktree's sessions
    /// stay in the project instead of dropping to the all scope. The git set is
    /// resolved once at launch and AUTORELOADED on every session reload, so a
    /// worktree created mid-run joins the view without restarting the board.
    ///
    /// FAIL-SOFT: an unresolved set (no `git`, not a repository, a non-zero exit)
    /// is EMPTY, and the root arm carries the scope on its own from there —
    /// narrower than git could make it, never "nothing matches".
    Project,
    /// Every session, grouped by folder.
    ///
    /// Reachable ONLY by launching with `--all`/`-a`
    /// ([`crate::cli::Args::all_scope_enabled`]) — there is no in-board chord
    /// for it, and [`Scope::toggled`] skips it otherwise.
    All,
}

impl Scope {
    /// Advance to the next scope.
    ///
    /// Without `all_enabled` this is a two-state FLIP — current folder <->
    /// project — and with it the historical three-stop cycle, current folder ->
    /// project -> all -> current folder. Either way it WIDENS at every step
    /// before wrapping, so one key walks steadily outward and never means
    /// "narrow" partway through.
    ///
    /// [`Scope::All`] is off the key by default because it is the whole store —
    /// every session of every repo on the machine, the widest and least often
    /// wanted answer — and it used to sit MID-cycle, one stray press away.
    /// `Scope::Project` now spans a project's whole history, deleted worktrees
    /// included (see [`in_scope`]), so the middle stop is what the wide press
    /// was usually reaching for anyway.
    ///
    /// `all_enabled` is a PARAMETER rather than something this reads off the
    /// board, exactly as [`in_scope`] takes its worktree set: the cycle is then
    /// assertable on its own, with no [`App`] to build.
    #[must_use]
    pub fn toggled(self, all_enabled: bool) -> Self {
        match self {
            Scope::CurrentFolder => Scope::Project,
            Scope::Project if all_enabled => Scope::All,
            // The flip's return leg: no `-a`, so there is nothing wider to
            // reach and the key wraps here instead.
            Scope::Project => Scope::CurrentFolder,
            // `All` wraps to the narrowest scope whether or not the flag is on.
            // With it, that closes the three-stop cycle. WITHOUT it the state is
            // only reachable by a bug — but the function is total, and the safe
            // answer to "where next" is OUT of the widest scope: returning
            // `Scope::All` here would strand the user in the one scope they
            // never asked for, with no key that leaves it.
            Scope::All => Scope::CurrentFolder,
        }
    }
}

/// A rendered row in the grouped list: either a group head (shown ONCE per
/// repo->branch group) or a session row addressing `sessions[index]`.
///
/// [`build_rows`] guarantees rows of the same group are contiguous and each
/// group emits exactly one head, so the git-log-style folder head appears once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// A group head for a repo->branch group.
    Group {
        /// The repo grouping label.
        repo: String,
        /// The branch label (`(detached)` when absent).
        branch: String,
    },
    /// A session row addressing [`App::sessions`].
    Session {
        /// Index into [`App::sessions`].
        index: usize,
        /// How many fork-lineage members this row is standing in for, driving
        /// its `(+N)` marker. `0` on a plain row — a lone session, and an
        /// EXPANDED head (whose members are drawn on their own rows and are
        /// therefore not hidden by anything). Only a genuinely folded head
        /// carries a count, so a `(+N)` can never claim a fold that did not
        /// happen.
        hidden: usize,
        /// This row is an expanded lineage member that is NOT its head, so it is
        /// drawn indented beneath the head it belongs to. Never true for a row
        /// with no lineage, which must look exactly as it always has.
        child: bool,
    },
}

/// The layout a [`Modal`] renders in — the ONLY structural fork the generic modal
/// supports, and the thing its key map is derived from. Both move the highlight
/// with the vertical `↑`/`↓`/`k`/`j`/`Tab`. A `Row` (a button strip) ALSO moves it
/// with the horizontal `←`/`→`/`h`/`l`. A `List` (a vertical picker) gives `←`/`→`
/// a different meaning instead — ADJUST the highlighted row's value, which only the
/// model picker's model rows act on ([`App::adjust_modal_effort`]) — and leaves
/// `h`/`l` unbound. Namespaced under `ModalLayout` so the `Row` variant does not
/// collide with the list-row [`Row`] enum above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalLayout {
    /// A horizontal strip of buttons (the running-session Attach/Fork/Cancel
    /// choice; a delete confirm; the move's lineage scope confirm). Binds the
    /// horizontal keys to move the highlight, on top of the shared vertical ones.
    Row,
    /// A vertical list of rows (the new-session agent picker; a compose's `Ctrl-L`
    /// model picker; the `Ctrl-X w` move picker). The vertical keys move the
    /// highlight; `←`/`→` adjust the highlighted row, which is a no-op on every row
    /// but a model pick.
    List,
}

/// What confirming a [`ModalChoice`] does — a plain tag the ONE generic confirm
/// handler matches on, so a single handler serves every modal: the running-session
/// overlay (`Attach`/`Fork`/`Cancel`), the new-session picker (`New`), the
/// hard-delete confirm (`Delete`/`DeleteLineage`), the model picker
/// (`SetModel`), the move picker (`MoveTo`, or `ChooseMoveScope` on a lineage
/// head) and its scope confirm (`MoveTo`/`MoveLineage`). Carries no borrowed data
/// so it can ride on a choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalAction {
    /// Attach to the running session's background agent (`claude attach <job-id>`),
    /// keyed on the modal's target `session_id`. Only a background (`bg`) agent
    /// carries an attachable job id; an interactive (`live`) session has none, so
    /// the choice refuses with a clear hint (Fork instead).
    Attach,
    /// Fork the target session (`claude -r <id> --fork-session --name "fork:
    /// <label>"`).
    Fork,
    /// Start a brand-new session, optionally bound to the named agent. `None` is
    /// the "default (no agent)" row (a bare `claude`); the agent name rides the
    /// choice so the confirm handler needs no index-to-agent lookup.
    New(Option<String>),
    /// HARD-delete the target session's transcript from disk, keyed on the modal's
    /// `session_id`. The confirm handler runs the pure `delete::can_delete_target`
    /// writer guard first, then the FS removal; the modal only OPENS the prompt, it
    /// never deletes on its own. Default-highlighted on Cancel for safety.
    Delete,
    /// HARD-delete EVERY session in the target's fork lineage — the full-store
    /// lineage, soft-hidden and out-of-scope members included, where `Ctrl-X x`
    /// flips only what a row stands for on screen — carrying the member ids the
    /// choice was BUILT with. Offered only on the HEAD row (the row not drawn
    /// `↳`) of a multi-member lineage ([`App::lineage_choice`]), even one standing
    /// alone on the board, since the confirm counts and discloses; a `↳` row's
    /// confirm is single-id.
    ///
    /// The ids ride the action rather than being re-derived at confirm time, and
    /// that is a correctness property, not a convenience (the precedent is
    /// [`ModalAction::New`], which carries its agent name for the same reason).
    /// `App::lineage_member_ids` resolves the lineage from the CURRENT SELECTION,
    /// while a `SessionsChanged` reload can clamp that selection to an unrelated
    /// row with the modal still open — so re-deriving on confirm could delete a
    /// lineage the user never saw named. Carrying them also makes the `(N)` in the
    /// button label and the set actually deleted the SAME value by construction.
    ///
    /// The confirm handler guards each member individually and deletes the ones
    /// that pass; one busy fork must not block the rest of the family.
    DeleteLineage(Vec<String>),
    /// Set the OPEN compose's model pick ([`super::compose::ComposeState::model`]) to
    /// the carried pick — an alias and its optional `--effort` — or return it to its
    /// default with `None` (the picker's first row, which sends no `--model` at
    /// all). Never a board-wide setting: the picker is opened FROM a compose
    /// (`Ctrl-L`) and writes into that compose alone.
    ///
    /// The pick rides the choice for the same reason [`ModalAction::New`]'s agent
    /// name does — confirm needs no index-to-alias lookup — and the `Option` means
    /// the default and a model are ONE action rather than two, so the picker's first
    /// row is an ordinary row and no handler can implement "back to default"
    /// differently from "set to nothing".
    ///
    /// It is also where the picker's `←`/`→` write: they step the effort INSIDE the
    /// highlighted choice's pick ([`App::adjust_modal_effort`]), so one `Enter`
    /// confirms the model and the effort together, and the `None` row has no pick
    /// for them to change.
    ///
    /// A [`ModalAction`] that hands off NOTHING: it spawns no child and ends no
    /// board session, since the pick applies when that compose is SENT rather than
    /// performing anything itself.
    SetModel(Option<ModelPick>),
    /// Move the target session to the carried worktree folder (`Ctrl-X w`; a
    /// headless `claude` child's `set_cwd` does the move, `crate::claude_move`,
    /// and the board stays up). The folder rides the choice, like
    /// [`ModalAction::New`]'s agent, so a reload while the picker is open cannot
    /// change what is moved. The move picker's row on a `↳` row or a lone
    /// session, and the scope confirm's `Move this`.
    MoveTo(PathBuf),
    /// A move-picker row on a lineage HEAD row ([`App::lineage_choice`]):
    /// confirming it moves nothing and opens the scope confirm
    /// ([`App::open_move_scope_confirm`]) for the carried folder instead. The
    /// lineage's member ids ride it, resolved when the picker opened, for the
    /// reason [`ModalAction::DeleteLineage`] gives.
    ChooseMoveScope {
        /// The picked folder.
        target: PathBuf,
        /// Every member of the head row's lineage (`App::lineage_member_ids`).
        members: Vec<String>,
    },
    /// The scope confirm's `Move lineage (N)`: move every carried id to `target`,
    /// best effort, one member after another on one worker
    /// (`crate::claude_move::MoveJob::Lineage`). The ids ride the action, like
    /// [`ModalAction::DeleteLineage`]'s, so a reload while either modal is open
    /// cannot change membership, and the `(N)` shown is the set moved.
    MoveLineage {
        /// The picked folder.
        target: PathBuf,
        /// Every member of the head row's lineage, hidden ones included.
        ids: Vec<String>,
    },
    /// Dismiss the modal, returning to the board.
    Cancel,
}

/// One selectable choice in a [`Modal`]: its button/row label, an optional dim
/// description (the picker's per-agent blurb; unused by the `Row` layout), and the
/// [`ModalAction`] the confirm handler runs when it is highlighted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModalChoice {
    /// The user-facing button/row label.
    pub label: String,
    /// An optional dim description trailing the label (List layout only).
    pub description: Option<String>,
    /// Whether [`description`](Self::description) WRAPS onto indented, dim
    /// continuation lines instead of trailing the label on one line and clipping
    /// at the border (List layout only).
    ///
    /// Opt-in per choice, and exactly one choice sets it: the model picker's first
    /// (default) row. Its description ([`ComposeDefault::picker_description`]) says
    /// what sending no `--model` means for THIS compose, and it is only honest when
    /// read in full. Every other choice stays one line. That includes the
    /// other model rows and the agent picker's user-written blurbs, where a long
    /// description loses only its clipped tail. The view takes the row's height
    /// from the same wrap that draws it (`view::modal_list_row_lines`).
    pub wrap_description: bool,
    /// What confirming this choice does.
    pub action: ModalAction,
}

/// The open "stop the waiting agent?" confirmation, shown when `Ctrl-R` targets a
/// `needs input` background agent that is not registry-only
/// ([`crate::agents::is_registry_only`]):
/// stopping it to reply in place would abandon a live agent, so the user confirms
/// first (`Enter`) or cancels (`Esc`). A simple yes/no gate (no navigation), so it
/// holds only what a confirmed stop-then-reply needs — the target session and the
/// job id to `claude stop` — and the one fact the box draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingStop {
    /// Stable `session_id` the reply will target once confirmed.
    pub session_id: String,
    /// Short agent-view job id to `claude stop` before the reply.
    pub job_id: String,
    /// What the agent reported it waits on, as the hand-off probe's record carried
    /// it ([`crate::agents::waiting_reason`]). Drawn by the confirm and read by
    /// nothing else: it decides no gate.
    pub waiting_for: Option<String>,
}

/// WHICH of `Ctrl-K`'s two stop mechanisms the open confirmation will run on
/// `Enter` — the handle [`crate::send::interrupt_gate`] already chose.
///
/// A sum type rather than two `Option`s on [`PendingInterrupt`], so the two
/// IMPOSSIBLE states cannot be constructed at all: a pending interrupt carrying
/// BOTH a job id and a pid (which would leave the confirm handler free to pick the
/// blunter of the two) or NEITHER (a confirm with nothing behind it). The gate reads
/// a record's `pid` only where its job id is absent, and this keeps that decision
/// made once, at the gate, rather than re-derivable at the `Enter` keypress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterruptRoute {
    /// Run `claude stop <job-id>`: claude ends its own job, by a handle it issued.
    Job {
        /// Short agent-view job id to `claude stop` on confirm.
        job_id: String,
    },
    /// Send this pid a SIGTERM — the only handle a reported session with NO
    /// attachable job leaves.
    ///
    /// The pid is the one CAPTURED when the confirm opened, kept so the `Enter` arm
    /// can compare it against a FRESH probe rather than trust it: the confirm can
    /// sit open indefinitely, and a pid can be reused inside that unbounded window.
    /// It is a value to RE-VERIFY, not a target.
    Signal {
        /// The pid `claude agents --json` reported when the confirm opened.
        pid: u32,
    },
}

/// The open "stop this agent?" confirmation, shown when `Ctrl-K` (interrupt) targets
/// a LIVE agent that is not already finished: stopping it abandons live work, so the
/// user confirms first (`Enter`) or cancels (`Esc`). A simple yes/no gate (no
/// navigation). Distinct from [`PendingStop`], which is the reply's stop-THEN-reply
/// pre-step; this one resolves into an actual `claude stop` — or, on the pid
/// [`route`](Self::route), a SIGTERM — and nothing more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInterrupt {
    /// Stable `session_id` the interrupt targets — the modal's label, and the id the
    /// pid route's confirm-time re-probe asks about.
    pub session_id: String,
    /// The handle this confirm resolves into, and the only difference between its
    /// two shapes.
    pub route: InterruptRoute,
}

/// Declares [`KeyboardOwner`] and its [`KeyboardOwner::PRECEDENCE`] from ONE
/// variant list, so no owner can exist without being asked, and the order the
/// variants are written in IS the order a key reaches them. Plain Rust has no way
/// to iterate an enum's variants; this is what keeps the list from being kept by
/// hand.
macro_rules! keyboard_owners {
    ($(#[$enum_attr:meta])* pub enum KeyboardOwner {
        $($(#[$attr:meta])* $owner:ident,)+
    }) => {
        $(#[$enum_attr])*
        pub enum KeyboardOwner {
            $($(#[$attr])* $owner,)+
        }

        impl KeyboardOwner {
            /// Every owner, in the order [`App::keyboard_owner`] asks them: the
            /// first one open owns the key.
            pub const PRECEDENCE: &'static [Self] = &[$(Self::$owner,)+];
        }
    };
}

keyboard_owners! {
    /// A surface that owns the keyboard ahead of the board's `key_to_action`, as
    /// [`App::keyboard_owner`] names it. The ONE list of them: `update::dispatch`
    /// and `update::handle_paste` route by an exhaustive `match` on it, so a new
    /// owner fails to compile until both route it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum KeyboardOwner {
        /// A [`Modal`]: the Attach/Fork/Cancel choice, the agent picker, a
        /// compose's model picker (which therefore outranks the compose it is
        /// open over), the move picker and its lineage scope confirm, the delete
        /// confirm.
        Modal,
        /// The key-map modal ([`App::show_key_map`]), opened from the bare board
        /// only (`F1`, `Ctrl-X ?`, `Ctrl+Shift+/`).
        KeyMap,
        /// A pending `Ctrl-X` leader chord ([`App::pending_chord`]).
        Chord,
        /// The stop-then-reply confirmation ([`App::pending_stop`]).
        StopConfirm,
        /// The `Ctrl-K` interrupt confirmation ([`App::pending_interrupt`]).
        InterruptConfirm,
        /// An open compose box, any target ([`App::is_composing`]).
        Compose,
    }
}

impl KeyboardOwner {
    /// Whether this owner is open on `app`.
    fn is_open(self, app: &App) -> bool {
        match self {
            Self::Modal => app.modal.is_some(),
            Self::KeyMap => app.show_key_map,
            Self::Chord => app.pending_chord,
            Self::StopConfirm => app.pending_stop.is_some(),
            Self::InterruptConfirm => app.pending_interrupt.is_some(),
            Self::Compose => app.is_composing(),
        }
    }
}

/// A quick-reply send that is IN FLIGHT (dispatched, not yet finished).
///
/// Carries everything the preview needs to render the reply OPTIMISTICALLY while
/// `claude -p -r` runs: the target session, the message that was sent, and the
/// session's turn count AT SEND TIME. The count is the dedup signal — while the
/// reloaded session still reports `baseline_msg_count`, claude has not yet written
/// the user turn, so the preview echoes a synthetic one; the moment the real turn
/// lands (count grows) the echo yields to it, so the swap never doubles the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sending {
    /// Authoritative `sessionId` the reply targets (re-read from the file at Send
    /// time, so it is what identifies the in-flight row — STABLE-ID STATE).
    pub session_id: String,
    /// The message text that was sent, echoed under a synthetic `▶ you` turn until
    /// claude writes the real one to disk.
    pub message: String,
    /// The target session's [`Session::msg_count`](crate::store::Session::msg_count)
    /// when the send was dispatched. The echo shows only while the reloaded count
    /// still equals this — i.e. nothing new has landed on disk yet.
    pub baseline_msg_count: usize,
}

/// The pair a fork send leaves behind so the cursor can follow it: the row the fork
/// was made from and the id the fork was given before claude ran.
///
/// Lives on [`App::fork_jump`] from the fork box's `Enter` until the first reload
/// that shows `fork` in the store (or the fork's send fails), and is forgotten then
/// whether or not the cursor moved — it is never a standing preference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkJump {
    /// The row the fork box was opened on (the board's id for it).
    pub origin: String,
    /// The id snapback generated and passed as `--session-id`.
    pub fork: String,
}

/// A `claude stop` interrupt that is IN FLIGHT (dispatched, not yet finished).
///
/// Carries the session id the interrupt targeted so a completion event can be
/// attributed to the surface that dispatched it and ignored if the board has
/// moved on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupting {
    /// Authoritative `sessionId` the interrupt targeted.
    pub session_id: String,
}

/// The open NEW-SESSION draft — the PANE-level twin of the compose editor.
///
/// Its whole job is to let the VIEW know a background draft is open WITHOUT
/// reading [`super::compose::ComposeState`]: the compose editor answers "what does
/// the keyboard do", this answers "what does the preview pane show". Keeping them
/// apart is the point — while this is set the preview renders a placeholder card
/// instead of the SELECTED session's transcript, so a docked compose box can never
/// sit over an unrelated conversation and read as a reply to it.
///
/// Deliberately holds NOTHING about a session: a brand-new agent has no
/// `sessionId` yet, no row on the board, and no transcript. The agent name is here
/// only because the card names it; once the agent exists, its own `agent-setting`
/// record (already rendered by [`crate::store::preview`]) is what says which agent
/// it was.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewSessionDraft {
    /// The picked agent, or `None` for the picker's "default (no agent)" row.
    pub agent: Option<String>,
    /// The launch this card is reporting, or `None` while it is still being typed.
    ///
    /// Stamped by [`App::dispatch_draft`] the moment `Enter` hands a
    /// [`crate::send::BgLaunchRequest`] to the driver, and cleared when THAT
    /// launch's one-shot
    /// [`AppEvent::BgLaunchFinished`](crate::watch::AppEvent::BgLaunchFinished)
    /// lands. Exactly the shape of [`Sending`] — set at dispatch, cleared by the
    /// completion event already on the channel — so the card can report the launch
    /// without a tick, thread, or event source of its own.
    ///
    /// It is an ID rather than a flag for the same reason [`Sending`] carries a
    /// `session_id`: the card outlives the editor, so by the time a result arrives
    /// the surface underneath may be something else entirely (a quick reply, a
    /// second draft). [`App::launching_draft`] is the matching identity check, and
    /// without it a completing launch tears down whatever is open — including a
    /// half-typed reply.
    pub launch_id: Option<u64>,
}

impl NewSessionDraft {
    /// Whether this card is reporting a DISPATCHED launch (rather than an editable
    /// draft). The rendering predicate behind the card's in-flight line — one
    /// reading of [`launch_id`](Self::launch_id), so "in flight" and "which launch"
    /// can never disagree.
    #[must_use]
    pub fn is_launching(&self) -> bool {
        self.launch_id.is_some()
    }
}

/// A cell of the preview TRANSCRIPT in CONTENT coordinates — what a mouse
/// selection's two ends are anchored to, so the selection stays on the same text
/// while the pane scrolls under it.
///
/// `row` counts wrapped rows from the top of the WHOLE wrapped transcript, the row
/// domain [`App::preview_scroll`] and [`CachedPreview::row_prefix`] already share,
/// so screen row `y` of the transcript rect is content row `preview_scroll + (y -
/// rect.y)` — exactly ([`content_at`] / [`screen_at`]). `col` counts cells from
/// the transcript rect's left edge. Both describe the transcript as wrapped at ONE
/// width, which is why a resize clears the selection (a new width re-wraps
/// everything, and the same row number then names other text).
///
/// The field order is the reading order, so the derived `Ord` orders two ends
/// top-to-bottom, then left-to-right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ContentPos {
    /// Wrapped row from the top of the whole transcript.
    pub row: usize,
    /// Cell from the transcript rect's left edge.
    pub col: u16,
}

/// An in-progress (or just-completed) mouse text selection over the preview
/// TRANSCRIPT, anchored in CONTENT coordinates ([`ContentPos`]).
///
/// `anchor` is the content cell the left button was pressed on; `cursor` is the
/// content cell under the latest pointer position, clamped into the preview's
/// TRANSCRIPT rect (`view::preview_transcript_rect`, the one rect every pointer
/// hit-test over the preview reads, so the banner row, the running list and a
/// docked compose zone are never in it) and converted through the scroll the pane
/// last RESOLVED, never a raw requested one.
///
/// Content-anchored rather than screen cells, so it survives the pane moving under
/// it: a held drag past the transcript's top or bottom edge AUTOSCROLLS, a small
/// step every [`AUTOSCROLL_FRAME`] ([`App::autoscroll_preview_selection`]), and the
/// selection keeps growing with it, to rows that were never on screen at the
/// press. What ends it is the user acting elsewhere or its rows coming to name
/// other text: a new press, any keypress, a wheel notch, a resize (a new width
/// re-wraps every row), or a reload that re-read the previewed transcript or moved
/// the row selection ([`App::clear_preview_selection`]).
///
/// The selection is FLOWING (reading order): the first row runs from the anchor
/// column, the last row stops at the cursor column, and the rows between reach
/// across the pane. What it SELECTS is only the drawn text in that reach, the way
/// an editor highlights a selection: each row ends at its last drawn cell rather
/// than at the pane's edge, blank rows at either end drop out, and a blank LINE
/// between two drawn ones copies as an empty line with nothing highlighted. A drag
/// over blank cells alone selects nothing, so its release copies nothing. The press
/// may still land on a blank cell (below a short transcript, inside a line's
/// indent): only what ends up selected is limited, never where a drag may start. It
/// selects TRANSCRIPT rows only: an in-flight reply's tail drawn below them is never
/// highlighted or copied.
///
/// Each frame, the view highlights the part of it that is VISIBLE, mapped into the
/// current transcript rect (`view::overlay_preview_selection`); the release copies
/// all of it by redrawing the selected rows off screen with the pane's own widget
/// and width (`view::preview_selection_copy`). Both apply the same blank rule and
/// the same per-row cut, so the copy holds the text the highlight covers; only the
/// joins between rows differ from the screen: a `\n` at each of the transcript's
/// own line breaks, and a soft-wrapped line's rows joined by that line's own text
/// (`view::copied_text`; PATTERNS.md §5 owns the rule, and why a grid table's
/// wrapped cells still copy row by row unless the drag is confined to one cell).
///
/// A DOUBLE-CLICK records a [`SelectionUnit::Word`] selection instead: `anchor` and
/// `cursor` are both the clicked cell, and the view expands it to the UAX #29 word
/// under that cell on its drawn row (one run, blank words select nothing).
/// Highlight and copy walk that run exactly as they walk a drag's runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewSelection {
    /// Content cell the drag began on (the button-down position, always inside
    /// the transcript rect since the press arm gates on it).
    pub anchor: ContentPos,
    /// Content cell under the latest pointer, clamped into the transcript rect.
    pub cursor: ContentPos,
    /// How `anchor`/`cursor` are read: a flowing character range (a drag) or the
    /// one word under `anchor` (a double-click).
    pub unit: SelectionUnit,
}

/// The granularity a [`PreviewSelection`] is read at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionUnit {
    /// The flowing character range between `anchor` and `cursor` — a drag.
    Chars,
    /// The UAX #29 word under `anchor` — a double-click.
    Word,
}

/// The last left press the selection gate admitted: where and when, so the next
/// press can be told apart as a double-click (`update::is_double_click`). Cleared
/// by [`App::clear_preview_selection`] and by any press that became a drag — but
/// NOT by a fold toggle, which is the first click's own effect
/// (see [`App::drop_preview_selection`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClickRecord {
    pub pos: Position,
    pub at: Instant,
}

/// The pointer of a held left press over the preview: its RAW screen position and
/// the autoscroll clock of a drag held past the transcript's edge.
///
/// The clock lives HERE, inside the held press, so nothing can end the drag and
/// leave it behind: every path that lets go of the pointer — a release, a lost
/// one, a key, a wheel notch, a resize, a reload that re-read the transcript —
/// drops the clock with it, carry included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldPointer {
    /// Where the pointer is, NOT clamped into the transcript rect.
    pos: Position,
    /// `Some` while the pointer sits past the transcript's edge and a step has
    /// timed it; `None` inside the rect, so leaving it again starts afresh.
    autoscroll: Option<AutoscrollClock>,
}

impl HeldPointer {
    /// A pointer at `pos` with no autoscroll timed yet.
    fn at(pos: Position) -> Self {
        Self {
            pos,
            autoscroll: None,
        }
    }
}

/// How much of a held drag's autoscroll is paid: the instant elapsed time was last
/// turned into rows, and the part of a row owed beyond them ([`autoscroll_rows`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AutoscrollClock {
    paid_at: Instant,
    carry: u64,
}

/// A titled, centered prompt with N labelled choices and a wrapping-cycle
/// highlight — the ONE overlay model behind the running-session choice, the
/// new-session agent picker, the hard-delete confirm, a compose's `Ctrl-L`
/// model picker, and the `Ctrl-X w` move picker with its lineage scope confirm.
///
/// Modeled as explicit state so the whole overlay is a small, unit-testable state
/// machine that owns the keyboard while open. `selected` is a `rem_euclid` index
/// over `choices` (wraps both directions, both layouts). `session_id` is the
/// target a session-addressed action routes to (`Some` for Attach/Fork/delete and
/// the move picker); the agent and model pickers leave it `None` — a new session
/// has no source, and a model pick addresses the open compose rather than any row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Modal {
    /// The bordered box title (rendered padded with a space either side).
    pub title: String,
    /// The prompt line drawn above the choices.
    pub message: String,
    /// The layout — and, with it, the key map — this modal renders in.
    pub layout: ModalLayout,
    /// The dim key-hint line drawn at the foot of the box.
    ///
    /// Named by each constructor, one const per overlay kind
    /// ([`MODAL_ROW_FOOTER`], [`AGENT_PICKER_FOOTER`], [`MODEL_PICKER_FOOTER`],
    /// [`MOVE_PICKER_FOOTER`]),
    /// rather than derived from [`layout`](Self::layout): the layout fixes which
    /// keys are BOUND, not what they DO. The three `List` pickers bind the same keys to
    /// different verbs — `Enter` drafts a new session, sets the compose's model, or
    /// moves a session, `←`/`→` step an effort only in the model picker, and
    /// `Ctrl-O` acts only in the agent picker — so a footer read off the layout can
    /// be true of at most one of them. It rides the modal the way its title and
    /// message do, and `view::render_modal` only draws it.
    pub footer: &'static str,
    /// The selectable choices in display order.
    pub choices: Vec<ModalChoice>,
    /// The highlighted choice, an index into `choices` (wraps via `rem_euclid`).
    pub selected: usize,
    /// The session a session-addressed action (Attach/Fork/delete/move) targets;
    /// `None` for the agent and model pickers, which target no existing row.
    pub session_id: Option<String>,
    /// First VISIBLE choice — the `List` layout's scroll offset, so a picker with
    /// more rows than the terminal can hold still reaches all of them.
    ///
    /// Seeded at 0 and owned end to end by the view, exactly as `App::scroll` is
    /// owned by `view::render_list` and `App::preview_scroll` by
    /// `view::render_preview`: only the render knows the viewport height, so
    /// [`view::render_modal`](crate::tui::view) resolves this against the CLAMPED
    /// box and writes the resolved value back (PATTERNS §5). Inert for the `Row`
    /// layout, which has no list to scroll.
    ///
    /// It is an offset rather than a derived function of `selected` for the same
    /// reason the board list keeps one: a memoryless window would have to re-centre
    /// on every keypress, where an offset only moves when the selection actually
    /// leaves it.
    pub scroll: usize,
}

impl Modal {
    /// The action of the highlighted choice, or `None` if `selected` somehow
    /// points past `choices` — the safe fallback (confirm treats it as a no-op)
    /// rather than a panic. `selected` is kept in range by [`App::cycle_modal`] and
    /// seeded in range by every constructor, so the `None` arm is purely defensive
    /// (the folded-in equivalent of the picker's old `checked_sub` launch-bare
    /// fallback: an out-of-range highlight never launches or panics).
    #[must_use]
    pub fn selected_action(&self) -> Option<&ModalAction> {
        self.choices.get(self.selected).map(|c| &c.action)
    }
}

/// Choose the picker row to pre-highlight when it opens.
///
/// Returns the row matching `last` (offset by 1 for the leading default entry),
/// or `0` (the default "no agent" row) when `last` is `None` or no longer among
/// `agents` (its defining file was removed since the last pick). Pure so the
/// "pick default vs. last" decision is unit-tested; keeps `Ctrl-N` then `Enter`
/// a one-keystroke fast path onto whatever was chosen last.
#[must_use]
pub fn pick_default_index(last: Option<&str>, agents: &[DefinedAgent]) -> usize {
    match last {
        Some(name) => agents
            .iter()
            .position(|a| a.name == name)
            .map_or(0, |i| i + 1),
        None => 0,
    }
}

/// The `--model` aliases the picker offers at COLD START — a SEED, not the source
/// of truth.
///
/// [`crate::model_aliases::installed_model_aliases`] reads the accepted set out of
/// the INSTALLED `claude` binary, off the UI thread, and delivers it as
/// [`AppEvent::ModelAliases`](crate::watch::AppEvent::ModelAliases). From that
/// moment the probe's answer is what the picker offers, verbatim. This list is only
/// what the board can show in the frames before that lands — and what it falls back
/// to when the probe finds nothing (see [`offered_model_aliases`]).
///
/// **A stale seed is now COSMETIC rather than a bug, and it must NOT be
/// hand-refreshed.** It used to be the picker's entire vocabulary, so a missing
/// alias was simply unreachable and re-syncing this list against each `claude`
/// release was the fix; that hand-synced artifact is exactly what the probe exists
/// to delete, and re-adopting the habit would quietly restore it. As it stands the
/// seed is wrong on four of the installed binary's nine entries (`best` and the
/// three `[1m]` long-context variants are missing) and that costs nothing: the
/// probe corrects it within the first frames of a board session.
///
/// It carries no `default` entry, and that is a SHAPE agreement rather than a
/// trim: the probe never emits one — the accepted set the binary carries has no
/// `default`, which is snapback's own synthetic word for "no pick" — so the seed
/// and the live answer are the same kind of list and the row builder has one case,
/// not two. The picker's DEFAULT row is [`ComposeDefault`]'s, which states it more
/// strictly by emitting no flag at all.
/// (NO MAGIC VALUES: the set is named here, never spelled inline.)
pub const MODEL_ALIASES: [&str; 5] = ["fable", "haiku", "opus", "opusplan", "sonnet"];

/// The word for "no pick": the model picker's first row whenever it names no
/// particular model, and a compose box's `model:` value in that case.
///
/// It is NOT an alias and has no counterpart in the probe's output: the accepted
/// set read off the binary carries no `default`, so this row asks for no model at
/// all, by emitting no `--model` flag ([`ModalAction::SetModel`]`(None)`). Mirrors
/// the agent picker's "default (no agent)" row. Shared by the picker row
/// ([`ComposeDefault::picker_label`]) and the compose label (`view`), so the two
/// surfaces call the one state by one name.
pub const MODEL_DEFAULT_LABEL: &str = "default";

/// The picker's first-row label for a REPLY claude will restore the session's own
/// model for: `session's model (<label>)`. It names the model rather than saying
/// `default`, because with no `--model` that model is exactly what the reply runs
/// on — the one the session last answered with.
pub const MODEL_SESSION_ROW_LABEL: &str = "session's model";

/// The tag the picker's first row puts after a DRAFT's settings value —
/// `default (opus[1m]) (settings)` — saying where the value came from.
pub const MODEL_SETTINGS_TAG: &str = "(settings)";

/// The model picker's prompt line when opened from a REPLY box. It says the pick
/// is for this reply ALONE — nothing is remembered, and claude normally keeps the
/// session on whatever model answers — and names `←`/`→` beside the question they
/// answer. [`MODEL_PICKER_FOOTER`] lists them too, among the picker's other keys. Kept
/// within one line of the modal's 60-column inner width, so naming the keys costs
/// the box no height.
pub const MODEL_PICKER_REPLY_MESSAGE: &str = "Model for this reply only (←/→ effort):";

/// The model picker's prompt line when opened from a `Ctrl-X f` FORK box: the pick is
/// for this fork alone, and the original session is untouched. Same one-line budget
/// as [`MODEL_PICKER_REPLY_MESSAGE`].
pub const MODEL_PICKER_FORK_MESSAGE: &str = "Model for this fork only (←/→ effort):";

/// The model picker's prompt line when opened from a `Ctrl-N` DRAFT: the pick is
/// for the session this draft starts, whichever key starts it. Same one-line budget
/// as [`MODEL_PICKER_REPLY_MESSAGE`].
pub const MODEL_PICKER_DRAFT_MESSAGE: &str = "Model for this new session (←/→ effort):";

/// The footer of every `Row`-layout [`Modal`] — the running-session
/// Attach/Fork/Cancel choice, the hard-delete confirm and the move's lineage
/// scope confirm. All are button strips whose choices sit side by side, so
/// `←`/`→` move the highlight and `Enter` runs whichever button it is on; none
/// has a second verb to name.
pub const MODAL_ROW_FOOTER: &str = "←/→ choose · Enter confirm · Esc cancel";

/// The new-session agent picker's footer. The picker has TWO verbs, so its footer
/// names both: `Enter` drafts the session's first message (staying on the board),
/// `Ctrl-O` starts the agent interactively at once (leaving it). One key each —
/// neither is buried.
pub const AGENT_PICKER_FOOTER: &str = "↑/↓ choose · Enter draft · ^O interactive · Esc cancel";

/// Footer of the `Ctrl-X w` move picker: `Enter` moves the session; the board
/// stays up and says where it went. On a lineage head row `Enter` reaches the
/// move through one more confirm ([`App::open_move_scope_confirm`]), whose every
/// button but `Cancel` moves, so one footer stays true for every row.
pub const MOVE_PICKER_FOOTER: &str = "↑/↓ choose · Enter move · Esc cancel";

/// The title of both `Ctrl-X w` modals — the move picker and, on a lineage head,
/// the scope confirm that follows it — so the second reads as a step of the first.
const MOVE_MODAL_TITLE: &str = "move session";

/// Refusal: `Ctrl-X w` on a session outside the launch project, whose worktrees
/// are not in the cached set (resolving them would put `git` on a keypress).
pub const MOVE_OUTSIDE_PROJECT: &str =
    "This session is outside the launch project, so it cannot be moved to one of its worktrees.";

/// Refusal: the cached worktree set names no folder other than the session's own.
pub const MOVE_NO_TARGET: &str = "The project's worktree list names no other folder to move the \
     session to.";

/// Refusal: no worktree list was resolved (git unavailable, or not a repository),
/// so there is nothing to offer — distinct from a list that has only this folder.
pub const MOVE_WORKTREES_UNKNOWN: &str =
    "The project's worktrees could not be listed, so there is nowhere to move the session to.";

/// The move picker's row label for `target`: the main checkout reads
/// `<project label> (main)`, a worktree under the main root its path relative to it,
/// and any other folder its absolute path. Pure so the three cases are testable
/// without a board.
fn move_choice_label(target: &Path, main: Option<&Path>, project_label: &str) -> String {
    if main == Some(target) {
        return format!("{project_label} (main)");
    }
    main.and_then(|m| target.strip_prefix(m).ok())
        .unwrap_or(target)
        .display()
        .to_string()
}

/// The compose model picker's (`Ctrl-L`) footer. The picker shares the agent
/// picker's `List` layout but none of its verbs: `Enter` SETS the highlighted row
/// as the open compose's pick — model and effort together — sending and drafting
/// nothing, and `←`/`→` step the highlighted model row's effort
/// ([`App::adjust_modal_effort`]). `Esc` returns to the compose unchanged.
///
/// `^O` is absent because it is INERT here. `update::modal_key` binds `Ctrl-O` on
/// every `List` modal, but `update::launch_pick_interactively` acts only on a
/// [`ModalAction::New`] choice, and every row of this picker is a
/// [`ModalAction::SetModel`]; the key returns to the board loop having launched
/// nothing and left the picker open (pinned by `update`'s
/// `ctrl_o_on_the_model_picker_launches_nothing`). Naming it would advertise a verb
/// the picker does not have.
pub const MODEL_PICKER_FOOTER: &str = "↑/↓ choose · ←/→ effort · Enter set · Esc cancel";

/// What joins a model and its effort — `opus · high` — in a compose's `model:`
/// label (a pick's and a session's carried effort alike) and on a model-picker row.
/// The middot with ONE space either side is the preview's turn marker separator (`● claude · Opus 5.5 · xhigh`), so a picked
/// effort reads exactly like the effort a turn records; it is deliberately tighter
/// than [`HEADER_SEPARATOR`], which parts whole header SEGMENTS rather than the two
/// halves of one value.
pub const MODEL_EFFORT_SEPARATOR: &str = " · ";

/// The scope a DRAFT's settings-default model carries on its compose label:
/// `model: default (opus[1m]) (new sessions only)`. It is its own parenthesized
/// part, drawn AFTER the value's rather than folded into it, and it only ever
/// follows a value — with no value known there is nothing to scope.
///
/// It is the honest part of the label: the value comes from the user's `claude`
/// settings, which decide a NEW session's model, while a `-r` launch normally
/// restores the session's own model instead — so the settings value, unscoped,
/// would read as a model the board's other launches run on, which it is not.
pub const MODEL_NEW_SESSION_SCOPE: &str = "(new sessions only)";

/// What a compose runs on when NO model is picked in it — the ONE decision behind
/// both its `model:` label (`view`) and the model picker's first row
/// ([`ComposeDefault::picker_label`] / [`ComposeDefault::picker_description`]).
/// Produced by [`resolve_compose_default`].
///
/// Five cases rather than a string, because the two surfaces word each one
/// differently (the label is terse, the picker row explains itself) and because
/// the three reasons a reply says `default` are three different facts to explain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeDefault {
    /// A REPLY or FORK that claude restores the session's own model for: carries
    /// that model's label (`Opus 5.5`), as the preview's turn markers spell it, and
    /// the effort its last turn ran at when that is a known level.
    ///
    /// The ONLY case that carries an effort: the reply, the fork box's `Enter` and
    /// its `Ctrl-O` send it as `--effort` when the box has no pick
    /// ([`ComposeDefault::carried_effort`]), so the label names exactly what the
    /// launch sends. `effort` is already checked against [`EFFORT_LEVELS`]
    /// ([`resolve_compose_default`]), which is why it is one of their `'static`
    /// entries.
    SessionModel {
        /// The model's label.
        label: String,
        /// The level the session's last turn ran at, if a known one.
        effort: Option<&'static str>,
    },
    /// A REPLY where an environment override (`ANTHROPIC_MODEL` or an
    /// `ANTHROPIC_DEFAULT_*_MODEL`) makes claude skip the restore and use its
    /// startup model.
    RestoreOverridden,
    /// A REPLY whose session has no answering model on record, so claude has
    /// nothing to restore and uses its startup model.
    NoSessionModel,
    /// A `Ctrl-N` DRAFT whose `claude` settings name a model for a new session:
    /// carries the value spelled exactly as the settings spell it (`opus[1m]`).
    Settings(String),
    /// A `Ctrl-N` DRAFT whose settings name no model: claude's own default.
    BuiltIn,
}

impl ComposeDefault {
    /// The picker's first-row LABEL: `session's model (<label>)` for a reply claude
    /// restores, `default (<value>) (settings)` for a draft with a settings model,
    /// and plain [`MODEL_DEFAULT_LABEL`] otherwise. Pure.
    #[must_use]
    pub fn picker_label(&self) -> String {
        match self {
            Self::SessionModel { label, effort } => format!(
                "{MODEL_SESSION_ROW_LABEL} ({})",
                session_model_text(label, *effort)
            ),
            Self::Settings(value) => {
                format!("{MODEL_DEFAULT_LABEL} ({value}) {MODEL_SETTINGS_TAG}")
            }
            Self::RestoreOverridden | Self::NoSessionModel | Self::BuiltIn => {
                MODEL_DEFAULT_LABEL.to_string()
            }
        }
    }

    /// The effort a launch from this compose sends when no model is picked in it,
    /// or `None`: only [`ComposeDefault::SessionModel`] has one. The ONE place that
    /// decides "carried", so the label, the picker row and the argv agree. Pure.
    #[must_use]
    pub fn carried_effort(&self) -> Option<&'static str> {
        match self {
            Self::SessionModel { effort, .. } => *effort,
            _ => None,
        }
    }

    /// The picker's first-row DESCRIPTION: what sending no `--model` means for
    /// this compose, and — for the three `default` cases — why. Drawn WHOLE,
    /// wrapped under the label ([`ModalChoice::wrap_description`]), so it may be
    /// honest rather than short. A session-model row's names the effort too: claude
    /// restores a session's model but not its effort, so it says whether snapback
    /// sends the last turn's (`--effort`) or the settings' applies. Pure.
    #[must_use]
    pub fn picker_description(&self) -> &'static str {
        /// A reply claude restores: the session's model, and its effort only when the
        /// transcript records a known one.
        const SESSION_MODEL: &str = "no --model · claude restores the model this session \
             last answered with; the effort comes from your settings";
        /// The same, with the effort the session's last turn ran at sent as
        /// `--effort`.
        const SESSION_MODEL_EFFORT: &str = "no --model · claude restores the model this \
             session last answered with, and --effort repeats the level its last turn ran at";
        /// A reply an environment override takes the restore away from.
        const RESTORE_OVERRIDDEN: &str = "no --model · ANTHROPIC_MODEL or an \
             ANTHROPIC_DEFAULT_*_MODEL is set, so claude uses its startup model, not \
             the session's";
        /// A reply with nothing on record to restore.
        const NO_SESSION_MODEL: &str = "no --model · this session has no answering \
             model on record, so claude uses its startup model";
        /// A draft whose settings name its model.
        const SETTINGS: &str = "no --model · a new session starts on the model your \
             claude settings name";
        /// A draft whose settings name none.
        const BUILT_IN: &str = "no --model · your claude settings name no model, so \
             claude uses its own default";
        match self {
            Self::SessionModel { effort: None, .. } => SESSION_MODEL,
            Self::SessionModel { .. } => SESSION_MODEL_EFFORT,
            Self::RestoreOverridden => RESTORE_OVERRIDDEN,
            Self::NoSessionModel => NO_SESSION_MODEL,
            Self::Settings(_) => SETTINGS,
            Self::BuiltIn => BUILT_IN,
        }
    }
}

/// The `model: session (…)` text for a session's model `label` and carried `effort`:
/// `Opus 5.5 · xhigh`, or just `Opus 5.5` with none. The ONE spelling, shared by the
/// compose's `model:` label (`view`) and the picker's first row
/// ([`ComposeDefault::picker_label`]), and joined as the turn markers join their
/// annotations (` · `). Pure.
#[must_use]
pub fn session_model_text(label: &str, effort: Option<&str>) -> String {
    match effort {
        Some(level) => format!("{label}{MODEL_EFFORT_SEPARATOR}{level}"),
        None => label.to_string(),
    }
}

/// What a compose runs on when no model is picked in it: the PURE decision over
/// the five facts it depends on, each already in hand.
///
/// * `target` — a quick reply restores; a `Ctrl-N` draft starts fresh.
/// * `session_model` — for a reply, the label of the model its session last
///   answered with, read off the preview the board already parsed
///   (`store::preview`'s `last_model`), or `None` when the transcript records no
///   answering model. Ignored for a draft.
/// * `session_effort` — the effort that same record ran at (`last_effort`), as the
///   transcript wrote it. Carried ONLY when it is one of [`EFFORT_LEVELS`]: anything
///   else is dropped here, so the label never names a level the launch would not
///   send. Ignored with no `session_model`, for an override and for a draft.
/// * `restore_overridden` — whether an environment override makes claude skip the
///   restore (`claude_settings::resolve_restore_overridden`). Ignored for a draft.
/// * `settings_model` — the model the user's `claude` settings name for a new
///   session (`claude_settings::resolve_new_session_model`). Ignored for a reply.
///
/// A reply names the session's model ONLY when claude would restore it: an
/// override outranks the transcript, and a transcript with no answering model has
/// nothing to restore — both say `default` (claude's startup model) instead.
///
/// KNOWN LIMITS. The label is display-only: with no pick snapback sends no
/// `--model`, so a wrong answer here misnames what runs and never changes it. For a
/// reply this models only the environment override and a transcript with nothing to
/// restore, so a reply still reads as the session's model when claude runs another,
/// for example for a model it declines at resume time (retired, of an unknown
/// family, or not allowed for the account — only claude knows, at that moment), a
/// non-first-party provider, a session bound to an agent whose frontmatter names its
/// own `model:`, or an `opusplan`/`haiku` settings model compatible with the
/// session's (claude keeps the alias). `restore_overridden` is read from the LAUNCH
/// dir's project settings, not the reply's `cwd`. A draft names the settings value
/// (or `default`) even when a defined agent's `model:` frontmatter outranks it, and
/// misses the settings sources `claude_settings` does not read.
/// `docs/agents/DOMAIN.md`, "Known limits — the label is display-only", lists the
/// known cases with the `claude` rule behind each.
#[must_use]
pub fn resolve_compose_default(
    target: &super::compose::ComposeTarget,
    session_model: Option<&str>,
    session_effort: Option<&str>,
    restore_overridden: bool,
    settings_model: Option<&str>,
) -> ComposeDefault {
    use super::compose::ComposeTarget;
    match target {
        ComposeTarget::Reply { .. } | ComposeTarget::Fork { .. } if restore_overridden => {
            ComposeDefault::RestoreOverridden
        }
        ComposeTarget::Reply { .. } | ComposeTarget::Fork { .. } => {
            session_model.map_or(ComposeDefault::NoSessionModel, |label| {
                ComposeDefault::SessionModel {
                    label: label.to_string(),
                    effort: session_effort
                        .and_then(|level| EFFORT_LEVELS.iter().find(|known| **known == level))
                        .copied(),
                }
            })
        }
        ComposeTarget::NewBackgroundAgent { .. } => settings_model
            .map_or(ComposeDefault::BuiltIn, |value| {
                ComposeDefault::Settings(value.to_string())
            }),
    }
}

/// The aliases the picker offers: the runtime `probed` set when there is one, the
/// [`MODEL_ALIASES`] seed when there is not.
///
/// Pure, so the one decision this feature turns on is unit-tested rather than only
/// observed through a rendered modal. `probed` is
/// [`crate::model_aliases::installed_model_aliases`]' answer as delivered by
/// [`App::set_model_aliases`], and it is EMPTY in two situations — the probe has
/// not answered yet, and the probe answered with nothing (no `claude` on `PATH`, an
/// unreadable binary, no match). Collapsing them is deliberate: both say "there is
/// no live answer", the board's move is the same either way, and folding them makes
/// seed-until-delivered and degrade-on-failure the SAME line of code rather than
/// two that could drift apart.
///
/// The probe's answer is passed through **UNFILTERED and in UPSTREAM ARRAY
/// ORDER** — not sorted, not deduplicated, not screened against the seed, and not
/// stripped of entries snapback does not recognise. That restraint is the whole
/// point of the change. Any curated filter here would re-create the hand-synced
/// artifact this replaced (a list snapback must be re-released to widen) and would
/// do it INVISIBLY, since a newly-shipped alias would simply never appear. An alias
/// snapback has never heard of is precisely the case the probe exists to serve: it
/// renders bare (see [`model_alias_hint`]) and reaches `--model` raw, which is
/// claude's to accept or reject.
#[must_use]
fn offered_model_aliases(probed: &[String]) -> Vec<&str> {
    if probed.is_empty() {
        return MODEL_ALIASES.to_vec();
    }
    probed.iter().map(String::as_str).collect()
}

/// The dim one-line blurb the picker trails a KNOWN alias with, or `None`.
///
/// BEST-EFFORT COSMETIC, and deliberately partial. The rows come from the runtime
/// probe ([`offered_model_aliases`]), so the picker routinely offers aliases this
/// match has never heard of; those render BARE, and that is correct behaviour
/// rather than a gap to fill. It must NEVER gate which rows appear: a hint table
/// that decided the vocabulary would be the hand-synced list all over again, and it
/// would fail CLOSED — hiding exactly the newly-shipped alias the probe went to the
/// trouble of finding.
///
/// Only `opusplan` earns one today, and it is the reason the picker exists at all:
/// it runs Opus for PLAN mode and the resting model otherwise — "plan with Opus,
/// implement with Sonnet" as one alias — and it is absent from `claude --help`, so
/// a user cannot discover that from the CLI. Pure so the wording is assertable.
#[must_use]
fn model_alias_hint(alias: &str) -> Option<&'static str> {
    match alias {
        "opusplan" => Some("Opus while planning, the resting model otherwise"),
        _ => None,
    }
}

/// The effort the model picker's `→` (`forward`) or `←` steps a pick to from
/// `current`.
///
/// The cycle is UNSET (`None`: no `--effort`, so the model's own level from the
/// user's settings applies) followed by every [`EFFORT_LEVELS`] entry in its
/// ascending order, and it WRAPS both ways: `→` from `max` lands on unset, `←`
/// from unset lands on `max`. Unset comes first because it is where a pick with
/// no effort starts, so the first `→` is the lowest level and the first `←` the
/// highest. A `current` that is not in the list (nothing in the board can produce
/// one) is read as unset rather than rejected. Pure, so the whole cycle is
/// asserted without a modal.
#[must_use]
fn cycle_effort(current: Option<&'static str>, forward: bool) -> Option<&'static str> {
    // Position 0 is unset; position `i + 1` is `EFFORT_LEVELS[i]`.
    let positions = EFFORT_LEVELS.len() + 1;
    let at = current
        .and_then(|level| EFFORT_LEVELS.iter().position(|known| *known == level))
        .map_or(0, |index| index + 1);
    let next = if forward {
        (at + 1) % positions
    } else {
        (at + positions - 1) % positions
    };
    next.checked_sub(1).map(|index| EFFORT_LEVELS[index])
}

/// The folder-scoping predicate: is `session` in `scope`?
///
/// [`Scope::All`] always matches. [`Scope::CurrentFolder`] matches only when the
/// session's resolved `cwd` is byte-equal to `launch` — an EXACT canonical match
/// (design decision: precise, a repo's other worktree folders do not appear).
/// [`Scope::Project`] matches on EITHER of two independent answers to "is this
/// folder part of my project", and needs both:
///
/// * MEMBERSHIP in `worktrees`, the launch project's LIVE worktree roots as git
///   reports them. Authoritative, and the only answer that can relate two
///   folders no path rule could — a worktree parked anywhere on the filesystem.
/// * A shared REPO ROOT ([`crate::worktrees::project_root`]). Weaker, but it
///   answers for a worktree that has been REMOVED, which git structurally
///   cannot: `git worktree list` reports what exists NOW, so a deleted
///   worktree's sessions match no live root and were reachable only in the all
///   scope. On this repo's own store that was a third of the project's history.
///
/// Roots are compared, never [`crate::store::group::repo_of`] LABELS: that
/// function spells a plain checkout `<base>` and a worktree `<parent>/<base>`,
/// so a repo and its own worktree carry different labels and a label comparison
/// is silently wrong exactly where it matters most.
///
/// `launch` MUST already be resolved via [`resolve_dir`], and so must every root
/// in `worktrees` (which [`crate::worktrees::resolve`] guarantees) — every side
/// of every comparison is canonicalized by the same function or membership
/// silently misses across symlinks. `session.cwd` is passed RAW to
/// `project_root`, which owns the derive-then-canonicalize order for the deleted
/// case; see its docs.
///
/// The root arm has NO git dependency, so an EMPTY `worktrees` — "could not
/// resolve", never "nothing matches" — still scopes the project to its whole
/// repo root rather than collapsing to the launch folder. That is a change of
/// the old fail-soft posture, and a deliberate one: the folder the user launched
/// in was never the honest answer to "show me this project", only the answer
/// available without git.
///
/// PURE: the worktree set is a parameter rather than something this reaches for,
/// so the predicate never resolves git and stays testable from a seeded set. It
/// does canonicalize, which is why the board runs it on reload / scope-toggle only
/// (`App::recompute_scope`); the one keypress caller is `App::open_move_picker`, a
/// bounded one-shot for the single selected session (PATTERNS.md §6).
#[must_use]
pub fn in_scope(scope: Scope, session: &Session, launch: &Path, worktrees: &WorktreeSet) -> bool {
    match scope {
        Scope::All => true,
        Scope::CurrentFolder => resolve_dir(&session.cwd) == launch,
        Scope::Project => {
            worktrees.contains(&resolve_dir(&session.cwd))
                || project_root(&session.cwd) == project_root(launch)
        }
    }
}

/// The three numbers the header's counter is built from — ALL THREE COUNTED IN
/// LINEAGES (conversations), never in session files.
///
/// The unit is the whole point. A fork lineage is ONE unit everywhere on this
/// line: head plus the members it folds away counts once in `visible`, once in
/// `total`, and — when every one of them is hidden — once in `hidden`. The
/// counter used to mix units, taking its numerator from the post-fold display
/// list (already lineages) and its denominator from the population's session
/// FILES, and read `115 / 146` on a board that could never draw more than 115
/// rows.
///
/// Invariants, all pinned by tests:
///
/// - `total + hidden` == the number of lineages in [`App::population`],
///   whatever the scope and whatever is hidden. (The replacement for the old
///   `total + hidden == population.len()`, which counted files.)
/// - With an EMPTY query and show-hidden off, `visible == total` in
///   [`Scope::Project`] and [`Scope::All`] — the board is drawing exactly the
///   population it counts.
/// - [`Scope::CurrentFolder`] is the deliberate exception: `visible` counts the
///   folder's lineages while `total` counts the PROJECT's, and the gap is the
///   feature (see [`App::population`]).
/// - Expanding or collapsing a lineage moves NEITHER number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCounts {
    /// How many lineages the board is DRAWING — the NUMERATOR of
    /// `N / M sessions`, and the one number a query moves.
    pub visible: usize,
    /// How many lineages the board could show — the DENOMINATOR. See
    /// [`App::population`] for which sessions those are grouped from.
    pub total: usize,
    /// How many lineages of that population the user has SOFT-HIDDEN ENTIRELY,
    /// and which `total` therefore leaves out. A PARTIALLY hidden lineage still
    /// draws a row, so it counts in `total` (and in `visible`), never here.
    /// Always `0` while [`show_hidden`](App::show_hidden) is on, because the
    /// rows are back on the board and are counted INSIDE `total` there —
    /// reporting them again would count visible rows twice.
    pub hidden: usize,
}

/// Count the header's three numbers over ONE grouping rule, so the two sides of
/// `N / M` can never be assembled from different units at a call site. That
/// separation is exactly what produced the `115 / 146` the type's doc describes,
/// which is why the numerator is computed HERE and not read off `filtered.len()`
/// by the renderer.
///
/// `population` is [`App::population`]: the counted set, ALREADY grouped into
/// lineages. `filtered` is the display list — post-fold, so a collapsed lineage
/// is one entry and an expanded one is its head plus its children — which is why
/// the numerator re-groups it instead of taking its length.
///
/// A lineage is HIDDEN only when EVERY member is in `hidden_ids`. A hide flips at
/// most what one row stands for on screen (`App::hide_choice` ->
/// `on_screen_lineage`), never the members a query, the scope or an earlier hide
/// keeps off the board, and a `↳` row or a row standing alone hides itself
/// alone; so a partly hidden lineage is common, and the strict test is what keeps
/// one — a member hidden, another still drawing — counted as the visible row it
/// is. `all` over an empty group would answer `true`; it cannot arise,
/// because [`lineage::group_members`] only ever emits non-empty groups.
///
/// Pure so the arithmetic is assertable without an [`App`], a store or a
/// terminal, and cheap BY CONSTRUCTION: it walks sets someone else already
/// decided and asks `hidden_ids` a hash question per member, never a path one.
/// That is what lets a hide/un-hide or a show-hidden flip re-derive the counter
/// on the spot, with none of the canonicalization [`App::recompute_scope`] pays
/// for the population itself.
#[must_use]
fn count_lineages(
    sessions: &[Session],
    population: &[Vec<usize>],
    filtered: &[usize],
    hidden_ids: &HashSet<String>,
    show_hidden: bool,
) -> SessionCounts {
    let visible = lineage::group_members(sessions, filtered).len();
    if show_hidden {
        return SessionCounts {
            visible,
            total: population.len(),
            hidden: 0,
        };
    }
    let hidden = population
        .iter()
        .filter(|members| {
            members
                .iter()
                .all(|&i| hidden_ids.contains(&sessions[i].session_id))
        })
        .count();
    SessionCounts {
        visible,
        total: population.len() - hidden,
        hidden,
    }
}

/// The session indices in `filtered` that are EXPANDED lineage members standing
/// beneath a visible head — i.e. every member of a lineage that still shows more
/// than one row, except that lineage's own head.
///
/// Derived from what is VISIBLE rather than from `folded_lineages`, and the two agree
/// by construction: [`lineage::fold`] leaves a folded lineage exactly one visible
/// member, so a lineage with two or more visible members is an open one. Reading
/// visibility keeps this honest even if the caller hands over a `filtered` built
/// some other way — a row is a child iff its head is really on screen with it.
///
/// The head is [`lineage::head_of`], never "whichever member came first", so the
/// D1 rule lives in exactly one place and this cannot drift from the head
/// [`lineage::fold`] chose. Pure so the child marking is unit-testable on its own.
///
/// Groups through [`lineage::group_members`], the SAME partition
/// [`count_lineages`] counts — so "this row is a child" and "this row is not its
/// own conversation" are one decision, and the header can never disagree with
/// the indent about how many lineages are on screen. Rootless sessions come back
/// as lineages of one there and are dropped by the `len() > 1` test below,
/// exactly as a keyed map that never held them would.
fn child_indices(sessions: &[Session], filtered: &[usize]) -> HashSet<usize> {
    lineage::group_members(sessions, filtered)
        .into_iter()
        .filter(|group| group.len() > 1)
        .flat_map(|group| {
            let head = lineage::head_of(sessions, &group);
            group.into_iter().filter(move |&i| i != head)
        })
        .collect()
}

/// Whether the row for `sessions[index]` is drawn as a `↳` lineage CHILD — the
/// row role [`App::lineage_choice`] reads to decide whether an action on it may
/// cover its whole fork lineage (a child row acts on itself alone). Delete and
/// move read it there. Hide reads [`stands_for_others`] instead, which is `false`
/// on every `↳` row by the same partition.
///
/// The board position decides, never ancestry: this IS membership in
/// [`child_indices`], the set [`build_rows`] marks `Row::Session { child }`
/// with, so it cannot drift from the indent on screen. `filtered` is the
/// post-hide-filter, post-fold visible list, which is what makes show-hidden mode
/// and a live query count by construction. A folded lineage shows only its head,
/// so a folded row is never a child; an index absent from `filtered` is not a
/// child either. Pure.
fn is_lineage_child(sessions: &[Session], filtered: &[usize], index: usize) -> bool {
    child_indices(sessions, filtered).contains(&index)
}

/// Whether the row for `sessions[index]` VISIBLY stands for other members of its
/// fork lineage: a folded head showing `(+N)`, or an expanded head with `↳` rows
/// drawn beneath it. The WHEN of `Ctrl-X x` ([`App::hide_choice`]):
/// [`on_screen_lineage`] is the WHICH, the members such a row stands for.
///
/// Reads only the two facts the board renders, and adds no grouping of its own:
/// `folded` is the fold's head -> folded-count map ([`App::hidden`]), which
/// [`build_rows`] draws as `Row::Session { hidden }`, the `(+N)` marker; and the
/// expanded case is the [`lineage::group_members`] partition of `filtered` with
/// its [`lineage::head_of`] head — exactly what [`child_indices`] indents by.
/// [`App::recompute_filtered`] builds both in order: the query, then the hide
/// filter (skipped while show-hidden is on), then the fold. So a live query,
/// soft-hidden members and the scope all count by construction, and while
/// show-hidden is on hidden members take part in the fold.
///
/// `false` for a `↳` row, a lone or rootless session, a head whose other members
/// are all off the board, and an index absent from `filtered`. `true` implies
/// `!is_lineage_child` and a `Some` [`App::lineage_choice`]. Pure.
fn stands_for_others(
    sessions: &[Session],
    filtered: &[usize],
    folded: &HashMap<usize, usize>,
    index: usize,
) -> bool {
    if folded.get(&index).is_some_and(|&count| count > 0) {
        return true;
    }
    lineage::group_members(sessions, filtered)
        .into_iter()
        .any(|group| group.len() > 1 && lineage::head_of(sessions, &group) == index)
}

/// The members `Ctrl-X x` flips from the row for `sessions[index]`: the row
/// itself plus every member it stands for ON SCREEN, or `None` when the session
/// flips alone. [`stands_for_others`] is the WHEN, unchanged; this adds only the
/// WHICH.
///
/// The set is the [`lineage::group_members`] group of `unfolded` that holds
/// `index` ([`App::unfolded`], the very list [`lineage::fold`] received), kept
/// only with more than one member. That is the same partition [`child_indices`]
/// and [`stands_for_others`] read, over the same lineage key, so this adds no
/// grouping of its own. For a folded head the group is exactly the head plus the
/// `hidden[head]` members the fold counted into its `(+N)`; for an expanded head
/// it is exactly the head plus its `↳` rows.
///
/// `unfolded` never holds a member that is off the board — one the query filtered
/// out, one outside the scope, or, with show-hidden off, one already hidden — so
/// none of them is ever in the set. With show-hidden on, hidden members are in
/// `unfolded` and take part. Whether the list is kept before or after the hide
/// filter makes no difference to a hide or an un-hide: re-inserting an
/// already-hidden id is a no-op, and un-hiding needs show-hidden on, where the
/// filter is skipped. Pure.
fn on_screen_lineage(
    sessions: &[Session],
    unfolded: &[usize],
    filtered: &[usize],
    folded: &HashMap<usize, usize>,
    index: usize,
) -> Option<Vec<usize>> {
    if !stands_for_others(sessions, filtered, folded, index) {
        return None;
    }
    lineage::group_members(sessions, unfolded)
        .into_iter()
        .find(|group| group.contains(&index))
        .filter(|group| group.len() > 1)
}

/// What `Ctrl-X z` does to the selected row's fork lineage — the decision
/// [`App::toggle_selected_lineage`] carries out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineageToggle {
    /// The lineage is open on screen: fold it back to its head.
    Collapse,
    /// The row is a folded `(+N)` head: bring its members back.
    Expand,
    /// There is nothing to toggle.
    Nothing,
}

/// Decide the `Ctrl-X z` toggle from the two facts the list holds about the
/// selected row: whether it is a head currently standing in for folded members
/// (`folded_head`, an entry in the fold's `hidden` map), and how many members of
/// its lineage are on screen (`visible_members`, `0` with no lineage at all).
///
/// A folded head always shows exactly one member — itself — so the two facts
/// never both call for a change and the order of the checks is not a precedence
/// rule. A lineage of one, a rootless row and an empty list all land on
/// [`LineageToggle::Nothing`]: the cases [`App::collapse_selected`] and
/// [`App::expand_selected`] each refuse on their own anyway. Pure.
fn lineage_toggle(folded_head: bool, visible_members: usize) -> LineageToggle {
    if folded_head {
        LineageToggle::Expand
    } else if visible_members > 1 {
        LineageToggle::Collapse
    } else {
        LineageToggle::Nothing
    }
}

/// The `(repo, branch)` group a session renders under.
///
/// The branch half is always the session's own. The repo half is normally
/// [`Session::repo`] too — but `project_head`, when `Some`, REPLACES it for
/// every session, which is what makes one project draw as one head.
///
/// It has to, because [`Session::repo`] is not a project identity: it is
/// [`crate::store::group::repo_of`]'s label for the session's own FOLDER,
/// assigned once at parse time, and that function deliberately renders a plain
/// checkout as `<base>` while rendering a worktree as `<parent>/<base>`. The
/// main checkout and its worktrees therefore carry different labels even though
/// they are one project, and heading groups by that field splits the project in
/// two on screen. Only [`Scope::Project`] can fix it: there, and only there, the
/// board KNOWS which project it is showing, because git resolved the membership
/// set — and membership is already restricted to that one project's worktrees,
/// so an override can only ever unify heads that belong together, never merge
/// two projects.
///
/// The row builder and the display ordering share this one function on purpose:
/// [`App::order_filtered`] sorts same-key rows together and
/// [`build_rows`] emits one head per contiguous run of equal keys, so a second
/// notion of "the same group" would let a group's rows scatter and re-emit its
/// head.
#[must_use]
fn group_key(session: &Session, project_head: Option<&str>) -> (String, String) {
    (
        project_head.unwrap_or(&session.repo).to_string(),
        session.branch_display().to_string(),
    )
}

/// Flatten `filtered` (indices into `sessions`, in scope-aware display order)
/// into rows for the list.
///
/// In [`Scope::All`] and [`Scope::Project`] this emits a group head the first
/// time a repo->branch group appears, then that group's session rows. Because
/// `filtered` is kept in display order (group-most-recent-desc, then
/// timestamp-desc within a group) same-group rows are contiguous, so each group
/// yields exactly ONE head. [`Scope::CurrentFolder`] suppresses heads entirely
/// and yields a flat, timestamp-desc list — and it is the ONLY scope that does,
/// because it is the only one that cannot span more than one folder. Where rows
/// come from several folders, the head is what tells them apart.
///
/// `scope` is the scope the user selected, unconditionally. There used to be a
/// `render_scope` translation here, on the premise that an UNRESOLVED project
/// scope matched a single folder and therefore had to draw flat like
/// [`Scope::CurrentFolder`]. That premise is gone: [`in_scope`]'s repo-root arm
/// has no git dependency, so an unresolved project scope still spans every
/// folder of the repo and still needs its heads.
///
/// Folding cannot disturb that one-head-per-group invariant, because a lineage is
/// keyed by `(repo, branch, root)` (D4): every member of one lineage shares the
/// group its head sits in, so hiding members or drawing them back can only ever
/// add or remove rows INSIDE a single group's contiguous run.
///
/// `hidden` is [`lineage::fold`]'s head-index -> hidden-count map; an index absent
/// from it hides nothing and renders as a plain row.
///
/// `project_head` overrides the repo half of every group key — see
/// [`group_key`]. Pass [`App::project_head`]'s answer: it is `Some` for EVERY
/// row in the project scope — resolved worktree set or not, for the same reason
/// the paragraph above gives — and `None` in every other scope. So `Some` and
/// "draws grouped" arrive together, and there is no state in which this emits
/// project heads with no project label to head them by.
#[must_use]
pub fn build_rows(
    sessions: &[Session],
    filtered: &[usize],
    scope: Scope,
    hidden: &HashMap<usize, usize>,
    project_head: Option<&str>,
) -> Vec<Row> {
    let children = child_indices(sessions, filtered);
    // One place builds a session row, so the flat and grouped lists can never
    // disagree about a row's marker or indent.
    let session_row = |i: usize| Row::Session {
        index: i,
        hidden: hidden.get(&i).copied().unwrap_or(0),
        child: children.contains(&i),
    };

    let mut rows = Vec::with_capacity(filtered.len() + 8);
    // Current-folder scope is a flat, head-less list — and it ALONE, which is why
    // this asks for that one scope rather than excluding `All`: a scope that can
    // span folders (`Project`, `All`) must keep its heads.
    if scope == Scope::CurrentFolder {
        rows.extend(filtered.iter().map(|&i| session_row(i)));
        return rows;
    }
    let mut current: Option<(String, String)> = None;
    for &i in filtered {
        let session = &sessions[i];
        let key = group_key(session, project_head);
        if current.as_ref() != Some(&key) {
            rows.push(Row::Group {
                repo: key.0.clone(),
                branch: key.1.clone(),
            });
            current = Some(key);
        }
        rows.push(session_row(i));
    }
    rows
}

/// How the board's body divides its width between the session list and the
/// preview: FIVE stops on one ladder, read list:preview.
///
/// Declared in ladder order — preview-most first — so the variant order IS the
/// order `Shift-←` / `Shift-→` walk ([`stepped`](Self::stepped)). The three SPLIT
/// stops are stored as a share of the body in percent, never as a column count:
/// [`resolve_list_width`] turns the share into columns on EVERY render, against
/// that frame's width, so there is no stored width for a resize to leave stale.
///
/// It is the whole of the layout state. "Is the preview on screen?" is
/// [`shows_preview`](Self::shows_preview), not a flag beside it, so the answer
/// cannot disagree with the layout the view actually drew.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaneLayout {
    /// 0:1 — the preview takes the whole body and the list is not drawn.
    PreviewOnly,
    /// 1:3 — [`PREVIEW_WIDE_LIST_PERCENT`] of the body for the list.
    PreviewWide,
    /// 1:1 — [`DEFAULT_LIST_PERCENT`] for the list. Where the board starts.
    #[default]
    Even,
    /// 3:1 — [`LIST_WIDE_LIST_PERCENT`] for the list.
    ListWide,
    /// 1:0 — the list takes the whole body and the preview is not drawn.
    ListOnly,
}

impl PaneLayout {
    /// The layout one stop further along the ladder: toward
    /// [`ListOnly`](Self::ListOnly) when `toward_list` (`Shift-→`), toward
    /// [`PreviewOnly`](Self::PreviewOnly) otherwise (`Shift-←`).
    ///
    /// SATURATES at both ends rather than wrapping: another press at an end does
    /// nothing, so a held key cannot flip a full-width preview straight into a
    /// full-width list. Written as an exhaustive match rather than as arithmetic
    /// on the discriminant, so a sixth stop cannot be added without the compiler
    /// asking where it goes. Pure.
    #[must_use]
    pub fn stepped(self, toward_list: bool) -> Self {
        match (self, toward_list) {
            (Self::PreviewOnly | Self::PreviewWide, false) => Self::PreviewOnly,
            (Self::Even, false) => Self::PreviewWide,
            (Self::ListWide, false) => Self::Even,
            (Self::ListOnly, false) => Self::ListWide,
            (Self::PreviewOnly, true) => Self::PreviewWide,
            (Self::PreviewWide, true) => Self::Even,
            (Self::Even, true) => Self::ListWide,
            (Self::ListWide | Self::ListOnly, true) => Self::ListOnly,
        }
    }

    /// Whether the preview pane is drawn at all — every stop but
    /// [`ListOnly`](Self::ListOnly).
    #[must_use]
    pub fn shows_preview(self) -> bool {
        self != Self::ListOnly
    }

    /// The list's share of the body in percent for the three SPLIT stops, and
    /// `None` for the two that give one pane the whole body.
    fn list_percent(self) -> Option<u32> {
        match self {
            Self::PreviewWide => Some(PREVIEW_WIDE_LIST_PERCENT),
            Self::Even => Some(DEFAULT_LIST_PERCENT),
            Self::ListWide => Some(LIST_WIDE_LIST_PERCENT),
            Self::PreviewOnly | Self::ListOnly => None,
        }
    }
}

/// Clamp a requested list-pane width into `[MIN_PANE_WIDTH, body_width -
/// MIN_PANE_WIDTH]`, so the preview pane always keeps at least
/// `MIN_PANE_WIDTH` columns too. A `body_width` too narrow to fit both
/// minimums degrades to an even half-split rather than inverting the panes or
/// underflowing. Pure, and applied to every SPLIT layout on every render
/// ([`resolve_list_width`], called from `tui::view::render_body`), so a narrow
/// terminal cannot squeeze either pane out of a 1:3 or 3:1 split.
#[must_use]
pub fn clamp_list_width(requested: u16, body_width: u16) -> u16 {
    if body_width < MIN_PANE_WIDTH * 2 {
        return body_width / 2;
    }
    requested.clamp(MIN_PANE_WIDTH, body_width - MIN_PANE_WIDTH)
}

/// The list pane's width in columns under `layout`, for a body `body_width`
/// columns wide.
///
/// Total over the five stops: [`PaneLayout::PreviewOnly`] gives the list NOTHING,
/// [`PaneLayout::ListOnly`] gives it the whole body, and a split stop takes its
/// percentage of THIS `body_width` through [`clamp_list_width`]. Resolved on every
/// render (`tui::view::render_body`) from the layout alone — there is no stored
/// column count to go stale when the terminal is resized. Pure.
#[must_use]
pub fn resolve_list_width(layout: PaneLayout, body_width: u16) -> u16 {
    match layout.list_percent() {
        Some(percent) => {
            // `percent <= 100`, so the share never exceeds `body_width` and the
            // conversion back cannot fail; saturating anyway rather than `as`.
            let requested =
                u16::try_from(u32::from(body_width) * percent / 100).unwrap_or(u16::MAX);
            clamp_list_width(requested, body_width)
        }
        None if layout == PaneLayout::PreviewOnly => 0,
        None => body_width,
    }
}

/// Clamp `pos` to the last selectable cell inside `rect`, so a mouse drag past
/// the transcript edge extends the selection to the boundary rather than off it.
/// An empty `rect` (zero width or height) collapses to its origin — harmless,
/// since a press is only ever started over a non-empty transcript. Pure so the
/// selection geometry is unit-testable without a terminal.
fn clamp_to_rect(pos: Position, rect: Rect) -> Position {
    // `right`/`bottom` are the last valid cell indices (exclusive edge minus one),
    // saturating so a zero-width/height rect clamps to its own origin.
    let right = rect.x + rect.width.saturating_sub(1);
    let bottom = rect.y + rect.height.saturating_sub(1);
    Position {
        x: pos.x.clamp(rect.x, right),
        y: pos.y.clamp(rect.y, bottom),
    }
}

/// The CONTENT cell ([`ContentPos`]) drawn at screen cell `pos` of a transcript
/// rect scrolled to `scroll` — the pane's resolved offset, so screen row `rect.y`
/// is content row `scroll`. `pos` is expected inside `rect` (the callers clamp it
/// first); saturating, so one outside cannot underflow. Pure.
pub(crate) fn content_at(pos: Position, rect: Rect, scroll: u32) -> ContentPos {
    let top = usize::try_from(scroll).unwrap_or(usize::MAX);
    ContentPos {
        row: top.saturating_add(usize::from(pos.y.saturating_sub(rect.y))),
        col: pos.x.saturating_sub(rect.x),
    }
}

/// The screen cell content cell `at` is drawn on in a transcript rect scrolled to
/// `scroll` — the inverse of [`content_at`] — or `None` when it is not on screen
/// (a row above or below the viewport, or a column past the rect). Pure.
pub(crate) fn screen_at(at: ContentPos, rect: Rect, scroll: u32) -> Option<Position> {
    let top = usize::try_from(scroll).unwrap_or(usize::MAX);
    let dy = u16::try_from(at.row.checked_sub(top)?).ok()?;
    (dy < rect.height && at.col < rect.width).then(|| Position {
        x: rect.x + at.col,
        y: rect.y + dy,
    })
}

/// Which way a held drag's autoscroll moves the pane, and how fast: `(direction,
/// distance)`, where `direction` is `-1` (up, toward older turns) for a pointer
/// row `pointer_y` above `transcript` and `1` below it, and `distance` is how many
/// rows past that edge it sits. `None` inside the rect's rows — the only place a
/// drag never scrolls — and for an EMPTY rect (no pane drawn), which has no rows
/// to scroll through. Pure.
pub(crate) fn autoscroll_edge(pointer_y: u16, transcript: Rect) -> Option<(i32, u16)> {
    if transcript.height == 0 {
        None
    } else if pointer_y < transcript.y {
        Some((-1, transcript.y - pointer_y))
    } else if pointer_y >= transcript.bottom() {
        Some((1, pointer_y - transcript.bottom() + 1))
    } else {
        None
    }
}

/// The whole rows a held drag's autoscroll owes after `elapsed` with the pointer
/// `distance` rows past the transcript's edge, and the part of a row still owed
/// after them. Pure.
///
/// The speed is `page × min(distance, AUTOSCROLL_MAX_DISTANCE)` rows per
/// [`AUTOSCROLL_PAGE_PERIOD`] — a page a second per row past the edge — so the
/// rows are that rate times `elapsed`, however the time was sliced: the speed is
/// set by WHERE the pointer is and how long it stayed, never by how often the
/// loop woke up or the mouse reported a move. `carry` is the part of a row the
/// previous payout left, in units of `1 / AUTOSCROLL_PAGE_PERIOD.as_nanos()` of a
/// row, and the second value returned is the new one — kept so a slow speed
/// accumulates into a row over several frames instead of rounding to nothing on
/// every one of them.
///
/// One payout never exceeds a `page`, and one that would (a loop stalled far
/// longer than a frame) pays exactly a page and drops the carry: every row still
/// passes through the viewport on its way, never jumped over unseen. At
/// [`AUTOSCROLL_FRAME`] that cap is never reached.
pub(crate) fn autoscroll_rows(
    elapsed: Duration,
    distance: u16,
    page: u16,
    carry: u64,
) -> (u16, u64) {
    let period = AUTOSCROLL_PAGE_PERIOD.as_nanos();
    let per_period = u128::from(page) * u128::from(distance.min(AUTOSCROLL_MAX_DISTANCE));
    let owed = per_period
        .saturating_mul(elapsed.as_nanos())
        .saturating_add(u128::from(carry));
    match u16::try_from(owed / period) {
        // `owed % period < period`, one AUTOSCROLL_PAGE_PERIOD in nanoseconds: it fits.
        Ok(rows) if rows <= page => (rows, u64::try_from(owed % period).unwrap_or(0)),
        _ => (page, 0),
    }
}

/// How the board asks claude which sessions are LIVE right now.
///
/// Boxed so it is injectable at the one seam that matters — see
/// [`App::live_probe`]. Returns claude's ACTIVE agents keyed by full
/// `sessionId`; an empty map means "none, or we could not ask", which both
/// resolve to the same fail-soft answer: not live, let claude decide.
///
/// It yields the RECORDS, not bare ids, so ONE probe answers both hand-off
/// questions — *is it live* (membership) and *what is its attach job `id`* (the
/// matched record's own). See [`crate::agents::live_agents`].
type LiveProbe = Box<dyn Fn() -> HashMap<String, ReportedAgent>>;

/// The probe a fresh [`App`] starts with: the real shell-out to claude.
#[cfg(not(test))]
fn default_live_probe() -> HashMap<String, ReportedAgent> {
    crate::agents::live_agents()
}

/// The probe a fresh [`App`] starts with UNDER TEST: none. Panics.
///
/// Two things this makes impossible, both of which this seam exists to prevent:
///
/// 1. **A test spawning `claude`.** The suite never spawns it (PATTERNS.md), and
///    the real default would — the gate calls it on every Enter, and the Attach
///    hand-off calls it again.
/// 2. **A test passing for the wrong reason.** Defaulting to an empty map would
///    silently mean "nothing is live", so a test that forgot to seed would
///    plain-resume and look correct while asserting nothing about the gate. This
///    forces every test that reaches a liveness decision to STATE what claude
///    reports, via [`App::set_live_probe`].
#[cfg(test)]
fn default_live_probe() -> HashMap<String, ReportedAgent> {
    panic!(
        "a test reached the liveness gate without seeding the live set — call \
         App::set_live_probe to state what claude reports (never spawn `claude`)"
    )
}

/// How the board asks git which worktrees the launch project has right now.
///
/// Boxed for the same one reason [`LiveProbe`] is — see [`App::worktree_probe`]:
/// the answer comes from a subprocess, and a test must be able to STATE it
/// instead of running one. Takes the launch dir rather than closing over it so
/// the reload path can re-ask with the same probe.
type WorktreeProbe = Box<dyn Fn(&Path) -> WorktreeSet>;

/// The probe a fresh [`App`] starts with: the real shell-out to git.
#[cfg(not(test))]
fn default_worktree_probe(launch_dir: &Path) -> WorktreeSet {
    crate::worktrees::resolve(launch_dir)
}

/// The probe a fresh [`App`] starts with UNDER TEST: none resolved, ever.
///
/// Returns the EMPTY set rather than panicking like [`default_live_probe`],
/// because the two seams guard opposite failures. A liveness answer that
/// defaulted to "nothing is live" would let a test pass for the wrong reason, so
/// that one demands a decision. An empty worktree set demands nothing: it is the
/// documented "could not resolve" answer, under which [`in_scope`] carries
/// [`Scope::Project`] on its git-free repo-root arm — so the ~40 [`App::new`]
/// call sites that say nothing about worktrees still get the answer a user with
/// no `git` on `PATH` would, and NONE of them spawns git.
///
/// A test that means to exercise the cross-worktree scope seeds the set through
/// [`App::set_worktree_probe`].
#[cfg(test)]
fn default_worktree_probe(_launch_dir: &Path) -> WorktreeSet {
    WorktreeSet::empty()
}

/// The board's own process id, read from the OS ONCE, here, for [`App::own_pid`]. The
/// pure `Ctrl-K` gate is handed that value ([`crate::send::interrupt_gate`]) rather
/// than reading ambient state itself.
#[cfg(not(test))]
fn own_process_id() -> u32 {
    std::process::id()
}

/// The board's own process id UNDER TEST: [`TEST_OWN_PID`], never the test runner's.
///
/// The runner's pid is whatever the OS handed out, so reading it here would make any
/// `Ctrl-K` test that seeds a real-looking pid fail on the one run where the two
/// happen to match — the same reason no test reads a clock. A test about the board's
/// own pid states it by setting [`App::own_pid`].
#[cfg(test)]
fn own_process_id() -> u32 {
    TEST_OWN_PID
}

/// The stand-in for the board's pid under test: Linux's `PID_MAX_LIMIT` (2^22). Every
/// Linux pid stays below `pid_max`, whose ceiling this is, and macOS pids stop far
/// below it, so no real process and no fixture carries it. It is still a strictly
/// positive `pid_t`, so the rule's board half is not masked by its range half.
#[cfg(test)]
const TEST_OWN_PID: u32 = 1 << 22;

/// Whose text the preview's marks are computed from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MarkSource {
    /// The board's search query — the default, and the only source a pane that is
    /// not being searched has.
    #[default]
    Board,
    /// The preview's find bar ([`FindBar`]), while it is open.
    Find,
}

/// A [`CachedPreview`]'s recompute key: which source the marks were computed
/// for and the text it held. The default is the EMPTY board key, so a fresh
/// entry with an empty map reads as "never searched": a non-empty text, or the
/// find source, recomputes on the call that built it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MarkKey {
    source: MarkSource,
    text: String,
}

impl MarkKey {
    /// Whether this key describes `(source, text)`, without building one.
    fn is(&self, source: MarkSource, text: &str) -> bool {
        self.source == source && self.text == text
    }
}

/// Where every line of `entry` holds an atom of `index`: line index -> matched
/// CHAR positions. The ONE walk behind both [`MarkSource`]s.
///
/// Shared by both sources: the matcher call and the caller's [`MarkScratch`]
/// (one set of buffers for the whole pane). Specific to `Board`: the lines the
/// list's admission never counted (an open injected-context node's body), which
/// exist only to keep a board mark from being a hit the filter did not count. An
/// empty query marks nothing, so the walk is skipped outright.
fn walk_preview_matches(
    entry: &CachedPreview,
    index: &SearchIndex,
    source: MarkSource,
) -> HashMap<usize, HashSet<usize>> {
    if index.query().is_empty() {
        return HashMap::new();
    }
    let mut scratch = MarkScratch::new();
    entry
        .rendered
        .text
        .lines
        .iter()
        .enumerate()
        .filter(|(i, _)| source == MarkSource::Find || entry.rendered.is_indexed_line(*i))
        .filter_map(|(i, line)| {
            let matched = index.atom_match_positions_with(&line_text(line), &mut scratch);
            if matched.is_empty() {
                None
            } else {
                Some((i, matched.into_iter().collect()))
            }
        })
        .collect()
}

/// One session's preview as rendered at [`App::preview_width`] — the styled text
/// and its link regions, plus everything else that is a function of that same
/// (session, width) pair.
///
/// The derived count lives INSIDE the entry rather than in a second map on the side
/// so it cannot outlive what it describes: the entry is the unit that is inserted and
/// dropped, so every existing invalidation (a width change, a reload) already carries
/// the count with it and no future one can remember half of it.
struct CachedPreview {
    /// The styled transcript + clickable link regions + turn marker lines from
    /// one `preview::render`.
    rendered: preview::RenderedPreview,
    /// Where every rendered line STARTS once WORD-wrapped at
    /// [`App::preview_width`]: entry `n` is the screen row `rendered.text.lines[n]`
    /// begins on, so the map is one longer than the transcript and its LAST entry is
    /// the transcript's whole wrapped height (see
    /// [`wrapped_rows`](Self::wrapped_rows)).
    ///
    /// Measured by `view::wrapped_row_prefix`, i.e. by the same wrapper that paints
    /// the pane, never by a model of our own. Cached because that wrapper walks the
    /// whole transcript and the pane redraws several times a second — and kept as a
    /// MAP rather than a total because that is what lets the draw hand the widget
    /// only the lines the viewport can reach, and lets a search jump read a matched
    /// line's first row as one index instead of re-wrapping everything above it.
    row_prefix: Vec<usize>,
    /// Where the active MARK SOURCE's text occurs in `rendered`: line index -> the
    /// matched CHAR positions within THAT line's plain text.
    ///
    /// Two sources write it ([`MarkSource`]): the board's query and the preview's
    /// find bar. Both walk through ONE function ([`walk_preview_matches`]) and so
    /// mark by the same per-atom, smart-case, folded rule; only the BOARD source is
    /// held to the list's admission, which is the open injected-context node's body
    /// ([`preview::RenderedPreview::is_indexed_line`]): the content index does not
    /// hold it, so a board mark there would be a hit the filter never counted. The
    /// find admits nothing, so it marks that body too.
    ///
    /// Derived by re-searching the RENDERED lines through
    /// [`SearchIndex::atom_match_positions_with`] — never by projecting a position
    /// out of `Session::content_index`, which is a different, lossy extraction with
    /// no offset function into these lines (see
    /// [DOMAIN.md](../../docs/agents/DOMAIN.md#a-content-index-position-never-projects-into-preview-coordinates)).
    /// Only lines with at least one match are present, so an unmatched transcript
    /// costs an empty map.
    ///
    /// That seam marks PER ATOM, with the FILTER's own memmem finders, so the marks
    /// reproduce the rule the row was admitted by: a multi-atom query marks each
    /// atom on whichever line carries it, and MULTIPLE runs on one line are normal.
    /// The row LABEL is the other case — one string, matched as a whole — and takes
    /// the WHOLE-STRING rule over the same finders.
    matches: HashMap<usize, HashSet<usize>>,
    /// The source and text [`matches`](Self::matches) was computed for — the
    /// recompute key.
    ///
    /// The SOURCE is part of it because the same text marks differently under the
    /// two (the board's admission filter), so a map served across a source change
    /// would be the other source's. The search MODE is deliberately not: the seam
    /// searches the atoms in the display string alone, so widening the filter to
    /// content cannot move where the text occurs in these lines.
    matches_key: MarkKey,
    /// The ids `· failed` was drawn for on its delegation lines
    /// ([`App::failed_subagent_ids`] at the render): the key that evicts this
    /// entry when the set moves, and only then.
    failed: HashSet<String>,
}

impl CachedPreview {
    /// Screen rows the whole transcript occupies at [`App::preview_width`] — the
    /// LAST entry of [`row_prefix`](Self::row_prefix), which is exactly what a
    /// whole-text `view::wrapped_text_rows` would answer for the same lines.
    fn wrapped_rows(&self) -> usize {
        self.row_prefix.last().copied().unwrap_or(0)
    }
}

/// Why `Ctrl-X ↓`, or a `←`/`→` / `↑`/`↓` step in the subagent view, switched to
/// no subagent ([`App::open_subagent_target`], [`App::step_subagent_view`],
/// [`App::step_running_subagent_view`]): the key handler says so on the status
/// line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentsUnavailable {
    /// The background refresh has not answered for the selected session yet.
    NotRead,
    /// Its record lists no subagent.
    None,
    /// Its record lists some, and none is running: only the `↑`/`↓` step, which
    /// walks the running ones alone, can meet this.
    NoneRunning,
}

/// The preview pane's SUBAGENT VIEW: the transcript of one subagent the selected
/// session launched, shown in the pane in place of the session's own until the
/// user leaves it (`Esc`, `Ctrl-X ↓`), changes the selected session (the routes:
/// the `App::subagent_view` field), or opens a reply or fork box.
///
/// Keyed by STABLE ids, never a list index (AGENTS.md STABLE-ID STATE): the
/// session whose `subagents/` dir holds the transcript, and the subagent's own id.
/// Its render is cached HERE, apart from [`App::preview_cache`], so nothing that
/// reads the session's own entry — its `last_model`, and with it the reply box's
/// model label — can ever be handed a subagent's render. Which of the two the pane
/// shows is decided in ONE place, [`App::live_subagent_view`], which
/// [`App::ensure_preview`] and its read-only twin [`App::peek_preview`] both ask.
///
/// IN MEMORY ONLY, like the fold state: a view is a transient look at one pane,
/// never persisted (AGENTS.md SNAPBACK-OWNED STATE).
struct SubagentView {
    /// The session the view was opened on, whose `subagents/` dir holds the
    /// transcript. Only shown while it is still the selection.
    session_id: String,
    /// The subagent's id: its transcript is `agent-<agent_id>.jsonl`.
    agent_id: String,
    /// The subagent's `agentType`, which the pane's title names.
    agent_type: String,
    /// Where the session's OWN transcript was scrolled when the view opened —
    /// `App::preview_scroll` and `App::preview_follow_bottom` — so leaving the view
    /// puts the reader back where they clicked. Carried over a drill-down, since
    /// the place to return to is the session's, never another subagent's.
    return_to: (u32, bool),
    /// The view's render at [`App::preview_width`], or `None` until the next
    /// [`App::ensure_preview`] fills it. Never carries search marks: the content
    /// index never held a subagent's text, so `matches` stays empty. It carries
    /// the run's ended verdict the title's state reads
    /// ([`App::subagent_view_status`]), which every eviction takes with it.
    cached: Option<CachedPreview>,
}

/// Everything ONE preview click resolves against, borrowed out of a single
/// [`CachedPreview`] entry: the per-line wrapped-row prefix map, the rendered lines,
/// and every clickable region list — links, fold headers and delegation lines.
///
/// Named because it travels as one value and is returned as one — see
/// [`App::preview_hit_context`], which owns why they are inseparable and why they
/// are borrowed rather than cloned.
type PreviewHitContext<'a> = (
    &'a [usize],
    &'a [Line<'static>],
    &'a [preview::LinkRegion],
    &'a [preview::FoldRegion],
    &'a [preview::SubagentRegion],
);

/// The slice of a rendered preview a viewport can actually reach, cloned out of the
/// width-scoped cache so the draw can style it without touching what is cached.
///
/// The pane hands the widget THIS rather than the whole transcript: a `Paragraph`
/// re-wraps every line it is given on every frame, so drawing a 16,000-line
/// transcript through a 40-row viewport spent all of that work on rows nobody could
/// see. Which lines those are is a binary search over
/// [`CachedPreview::row_prefix`] (see `view::row_window`).
pub(crate) struct PreviewWindow {
    /// The logical lines to draw, in transcript order.
    pub lines: Vec<Line<'static>>,
    /// Index of `lines[0]` in the WHOLE rendered transcript.
    ///
    /// Load-bearing, and the one thing a window is easy to get silently wrong:
    /// everything else keyed to the transcript — the marks from
    /// [`App::preview_matches`] above all — is keyed ABSOLUTELY, so a window that
    /// does not start at line 0 must add this back before looking one up. Reading a
    /// mark at the window-relative index instead paints the right emphasis on the
    /// wrong words, with nothing to notice it by.
    pub start: usize,
    /// Wrapped rows to skip INSIDE `lines[0]`: what is left of the pane's absolute
    /// offset once the window has absorbed every whole line above it. This is the
    /// offset the `Paragraph` itself is scrolled by, and it is bounded by ONE
    /// logical line's wrapped height rather than by the transcript's.
    pub residual: usize,
}

/// One rendered preview line as PLAIN text: its spans' contents, concatenated.
///
/// This is the string the mark seam is asked about, so the char positions it
/// answers with address exactly this concatenation — which is what lets the view
/// split the line's spans at them.
fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Which matched line a `Shift-Up` / `Shift-Down` step lands on.
///
/// `lines` is the ascending set of matched line indices; `current` is where the
/// pane is parked, with `None` meaning "not parked", read as the LAST match — the
/// same place [`App::preview_match_target`] sends an un-stepped jump, so the first
/// `Shift-Up` after typing a query moves off the last match rather than back to it.
///
/// `current` is treated as a BOUNDARY, not as a set member: the step takes the
/// nearest match strictly beyond it in the chosen direction. That is what makes a
/// stale index harmless — a reload can re-render the transcript under a parked
/// line, and the step still lands on a real match rather than on nothing.
///
/// Clamped at both ends: stepping past the last match returns the last match
/// again (and the caller still jumps, re-centering the pane), never `None` and
/// never a wrap to the far end, which would teleport the reader.
fn step_match_line(lines: &[usize], current: Option<usize>, forward: bool) -> Option<usize> {
    let last = lines.last().copied()?;
    let current = current.unwrap_or(last);
    if forward {
        lines
            .iter()
            .copied()
            .find(|&line| line > current)
            .or(Some(last))
    } else {
        lines
            .iter()
            .rev()
            .copied()
            .find(|&line| line < current)
            .or_else(|| lines.first().copied())
    }
}

/// The preview pane's FIND BAR: a second single-line input, and the matcher its
/// text compiles into.
///
/// `input` is built like the board's [`query_input`](App::query_input) (one line,
/// the same edit helpers), and `marker` is a [`SearchIndex`] that holds ZERO
/// entries: it admits and filters nothing, it only carries the compiled atoms the
/// preview's per-atom mark rule reads. So the bar marks by exactly the board's
/// rule without ever re-filtering the session list.
///
/// The marking rule reads the compiled ATOMS alone. The search mode and the
/// entries only decide LIST admission, so on this base there is no matching-rule
/// setting to mirror from the board's index onto `marker`; one that is added
/// later must be copied here when the bar opens and on every toggle.
pub struct FindBar {
    /// The typed text — one line, written only through the `input_*` helpers.
    pub input: TextArea<'static>,
    /// Compiled with `set_query` (the board's whitespace-atom rule), never
    /// `set_atoms`, which is the compose pick list's.
    pub marker: SearchIndex,
}

/// The full TUI state model.
///
/// Selection is stored as a stable `session_id` (never a list index) so it
/// survives an autorefresh reload; `scroll` is likewise preserved across
/// reloads and only clamped to bounds.
pub struct App {
    /// Every loaded session, in the store's stable repo->branch->timestamp
    /// order.
    pub sessions: Vec<Session>,
    /// Indices into [`sessions`](Self::sessions) that pass scope+query, kept in
    /// scope-aware DISPLAY order: flat timestamp-desc for the current-folder
    /// scope; group-most-recent-desc then timestamp-desc for the project and the
    /// all scope. Whether the worktree set resolved does not enter into it —
    /// [`order_filtered`](Self::order_filtered) owns that rule and argues why.
    pub filtered: Vec<usize>,
    /// Stable id of the selected session (survives reload); `None` when the
    /// filtered list is empty.
    pub selected: Option<String>,
    /// First visible list row (scroll offset); preserved across reloads.
    pub scroll: usize,
    /// Live search query text, held in a ONE-LINE editor rather than a `String`.
    ///
    /// The widget buys two things a `String` could not: under `WrapMode::None`
    /// (its default, deliberately left alone) it scrolls HORIZONTALLY to follow
    /// the caret, so a query wider than the row stops clipping — and the caret
    /// was the first thing to go, since it drew after the text; and a whole
    /// pasted query is ONE undo-history entry, so a single `undo()` reverses it.
    ///
    /// SINGLE LINE is an INVARIANT, not a setting. [`query`](Self::query) reads
    /// `lines()[0]` and the search row is one row tall, so a second line would be
    /// dropped from the filter while the widget tried to paint it into a row that
    /// does not exist. Every write goes through the mutators below, and the one
    /// path that can carry a newline — a terminal paste — flattens it to a space
    /// before it arrives (`update::flatten_for_query`).
    ///
    /// The board NEVER drives this through `TextArea::input`. That key map binds
    /// `Ctrl-C` to copy, `Ctrl-K` to delete-to-line-end, `Ctrl-X` to cut and
    /// `Tab` to insert-tab — which are the board's quit, stop, leader chord and
    /// search-mode toggle. Explicit method calls only.
    pub query_input: TextArea<'static>,
    /// The preview's find bar, `Some` while it is open.
    ///
    /// Like [`query_input`](Self::query_input) it is NOT a keyboard owner
    /// (PATTERNS §10): while open it takes printable keys, edits and pastes, and
    /// every other key keeps its board meaning. It is never persisted, and its
    /// [`marker`](FindBar::marker) only marks. Open only while the pane draws it:
    /// [`open_find`](Self::open_find) refuses over a draft card, and a step to the
    /// list-only layout or a draft card opening closes it.
    pub find: Option<FindBar>,
    /// Name-only vs. name+content search (mirrors the search index mode).
    pub search_mode: SearchMode,
    /// Which sessions the board is showing: current folder, project, or all.
    pub scope: Scope,
    /// Whether [`Scope::All`] is on the `Ctrl-A` cycle at all — the second
    /// meaning of the `--all`/`-a` launch flag
    /// ([`crate::cli::Args::all_scope_enabled`]), which is why it is state
    /// rather than a fact about [`scope`](Self::scope): a board launched
    /// `-a -p` starts in the project scope and can still reach the whole store.
    ///
    /// Read ONLY where the user asks "what does this key do next" —
    /// [`Scope::toggled`] and the empty list's advice — and passed to both as a
    /// parameter, never consulted from inside them. It filters nothing, so
    /// setting it after [`App::new`] (as the launch path does) cannot leave the
    /// list disagreeing with it.
    pub all_scope_enabled: bool,
    /// Canonicalized launch directory for the current-folder predicate.
    pub launch_dir: PathBuf,
    /// Names of DEFINED agents (`~/.claude/agents/*.md` + project overrides),
    /// discovered ONCE at construction. Gates the preview's `agent-name` fallback
    /// so a free-form background-job title never renders as a bogus `@handle`
    /// (see [`store::preview::render`]). A DISPLAY-only allowlist, never a launch
    /// gate — kept distinct from the picker's on-demand [`DefinedAgent`] list.
    ///
    /// [`store::preview::render`]: crate::store::preview::render
    pub agent_names: Vec<String>,
    /// How the body divides its width between the list and the preview — see
    /// [`PaneLayout`]. Private, and written ONLY by
    /// [`set_pane_layout`](Self::set_pane_layout): every layout change (a
    /// `Shift-←`/`Shift-→` step, compose bringing a hidden preview back) owes the
    /// preview the same bookkeeping, and one writer is what makes that structural.
    /// Read it through [`pane_layout`](Self::pane_layout).
    pane_layout: PaneLayout,
    /// Vertical scroll offset (in WRAPPED rows) of the preview pane. Requested by
    /// the scroll keys and clamped to content bounds by `view::render_preview`,
    /// which writes the clamped value back (mirroring `scroll`/`ListState`).
    ///
    /// `u32`, not `u16`, because a wrapped-row count is a function of the
    /// TRANSCRIPT's length and the pane's width, and neither is bounded by
    /// anything this type could rely on: a long session wrapped into a narrow pane
    /// passes 65,535 rows, at which point a `u16` offset wraps silently and the
    /// pane jumps to the top mid-scroll.
    ///
    /// It counts rows from the top of the WHOLE TRANSCRIPT, and it is never the
    /// number handed to a widget. `view::render_preview` draws a WINDOW of logical
    /// lines and scrolls the `Paragraph` by the RESIDUAL inside the first of them —
    /// a value bounded by ONE logical line's wrapped height, which is what the `u16`
    /// `Paragraph::scroll` demands and what makes this field's own width free to be
    /// the honest one. Everything else derived from this stays absolute too: the
    /// clamp, the scrollbar and `view::link_at`'s hit-test all count transcript rows.
    pub preview_scroll: u32,
    /// When set, the preview stays pinned to the BOTTOM (newest turn): the next
    /// render resolves the offset to `max_offset`. Cleared, it means the READER
    /// positioned this pane and [`preview_scroll`](Self::preview_scroll) says where.
    ///
    /// That second reading is why nothing else may decide to follow the bottom for a
    /// frame of its own: this is the ONE piece of state answering "is the pane still
    /// anchored?", so a condition that is true over an INTERVAL — a quick reply in
    /// flight — follows the tail by going THROUGH this flag, never by overriding it
    /// per frame (see `view::render_preview`). The complete set of transitions:
    ///
    /// * ARMED at construction, on a real selection change, when a layout change
    ///   brings the preview back from [`PaneLayout::ListOnly`], by `End`
    ///   ([`preview_bottom`](Self::preview_bottom)), and when a send to the
    ///   previewed row FINISHES (so the reply lands in view) — which `End` is how it
    ///   is said, so that is one site, not two — and when a click switches the pane
    ///   to a subagent's transcript ([`open_subagent_view`](Self::open_subagent_view)),
    ///   which opens at its newest turn like a newly selected row.
    /// * PUT BACK, with [`preview_scroll`](Self::preview_scroll), to what it was when
    ///   that view opened, when the view is left
    ///   ([`leave_subagent_view`](Self::leave_subagent_view): `Esc`,
    ///   `Ctrl-X ↓` again, or a reply or fork box opening).
    /// * CLEARED by ANY explicit scroll ([`preview_scroll_by`](Self::preview_scroll_by),
    ///   [`preview_top`](Self::preview_top)), in either direction — a held drag's
    ///   autoscroll included, through that same funnel, on a step that actually
    ///   moves the pane — and by a resolved match jump, which is a position the
    ///   reader asked for exactly as a scroll is.
    ///
    /// A scroll states a POSITION, never a subscription: even one that lands on the
    /// last row leaves the pane to the reader, because the alternative cannot be
    /// expressed honestly. Whether an offset "reached the last row" is a fact about
    /// the last DRAWN frame's width and height, so a keypress can only guess it, and
    /// the draw site's clamp — the one place that knows — cannot tell a reader
    /// scrolling past the end from a pane widened by a resize or a transcript that
    /// shrank, and would take a deliberately positioned pane away with no key pressed.
    ///
    /// Every transition above is a USER ACT, and that is the invariant to keep: the
    /// RENDER writes this field for the match jump alone — the one thing it resolves
    /// that a keypress could not.
    pub preview_follow_bottom: bool,
    /// Last inner viewport height of the preview (rows), written back by the view
    /// so page / quarter-page scrolling can size a page without knowing the layout.
    pub preview_viewport_h: u16,
    /// Last-rendered list-pane rectangle, written back by the view each frame so
    /// a mouse wheel can be hit-tested to the list without a terminal. Empty
    /// (`Rect::default`) until the first render.
    pub list_rect: Rect,
    /// Last-rendered preview-pane rectangle (mouse hit-testing). Set to an EMPTY
    /// rect when the preview is hidden ([`PaneLayout::ListOnly`]) so it never
    /// matches a hit-test — as [`list_rect`](Self::list_rect) is under
    /// [`PaneLayout::PreviewOnly`].
    pub preview_rect: Rect,
    /// Last wrapped height of everything the preview pane scrolls over — the
    /// transcript plus an in-flight reply's tail — written back by the view with
    /// [`preview_scroll`](Self::preview_scroll), so a held drag's autoscroll clamps
    /// its step through `view::clamp_preview_offset` exactly as the next frame will
    /// and derives its cursor from THAT scroll, never from one past the end. Left
    /// alone under a draft card, like the scroll itself.
    pub preview_content_h: usize,
    /// The active preview text selection, if the user is (or just finished)
    /// dragging inside the transcript. Drives the reverse-video highlight and the
    /// copy. `None` whenever nothing is selected. See [`PreviewSelection`].
    preview_selection: Option<PreviewSelection>,
    /// The CONTENT cell the left button went down on inside the transcript, while
    /// the button is held, or `None`. Distinguishes a plain CLICK (press + release,
    /// no drag → toggle a fold, switch to a subagent or open a link) from a DRAG
    /// (press + move → select): the selection materializes only once the pointer
    /// moves off this cell (see [`extend_preview_selection`]).
    ///
    /// [`extend_preview_selection`]: Self::extend_preview_selection
    preview_press: Option<ContentPos>,
    /// The pointer while the button is held — at the press cell, then the latest
    /// drag, its RAW screen position NOT clamped into the transcript rect — or
    /// `None` with no press held. How far it is past the transcript's edge is what
    /// sets the autoscroll's direction and speed, and every autoscroll step
    /// re-derives the cursor from it (see [`autoscroll_preview_selection`]). It
    /// carries that autoscroll's clock too, so the two end together
    /// ([`HeldPointer`]).
    ///
    /// [`autoscroll_preview_selection`]: Self::autoscroll_preview_selection
    preview_pointer: Option<HeldPointer>,
    /// The previous admitted left press, for double-click timing. See
    /// [`ClickRecord`]; `None` at rest.
    last_click: Option<ClickRecord>,
    /// Transient board status (e.g. a resume refusal for a deleted worktree).
    /// Rendered on the help line and cleared on the next actionable keypress, OR
    /// when its sibling `status_ttl` counts down to zero.
    ///
    /// `status` and `status_ttl` are written only by `set_status`,
    /// `set_status_transient`, `clear_status`, and `tick_status`, so they cannot
    /// drift apart — the same invariant that keeps `compose`/`draft` paired.
    pub status: Option<String>,
    /// Remaining ticks for a **transient** status, or `None` for a sticky one.
    ///
    /// `None` means "cleared only by the next actionable keypress" (today's
    /// behaviour for refusals and failures). `Some(n)` decrements on every
    /// `AppEvent::Tick` and clears `status` when it reaches zero. Paired with
    /// `status` by the single-writer invariant above.
    pub status_ttl: Option<u16>,
    /// Count of `AppEvent::Tick`s since launch, advanced at the `watch::TICK`
    /// cadence and wrapping rather than overflowing.
    ///
    /// The board's only PHASE clock (a held drag's autoscroll times its motion by
    /// elapsed time and phases nothing), and it exists for exactly one reason: it
    /// phases the live-badge pulse via [`super::view::blink_visible`]. The pulse is
    /// APP-driven because the terminal-driven alternative does not work — most
    /// modern terminals ignore the ANSI blink attribute, so a `SLOW_BLINK` dot
    /// renders steady. This reuses the redraw cadence that already exists; it
    /// adds no tick, thread, or event source of its own.
    pub tick: u64,
    /// Sessions claude REPORTED as agents, keyed by full `session_id` (joined
    /// from `claude agents --json --all`). Refreshed OFF the UI thread; drives
    /// the badges and the list row's worded qualifier. It does NOT decide whether
    /// the preview reserves its pinned banner row (every selected session does —
    /// see `view::preview_banner`); that row's CONTENT is the marker of the turn
    /// under the viewport's top, which this map touches only twice: the status and
    /// age a LIVE agent's marker carries after it (a live agent being one whose
    /// record here carries a `pid`, and the suffix drawn only when
    /// [`reported_at_ms`](Self::reported_at_ms) can measure its age),
    /// and the fallback for a transcript with no marker to pin (an empty one, or a
    /// session file that can no longer be read). Empty when the signal is
    /// unavailable.
    ///
    /// A DISPLAY signal only, and that is the WHOLE of its authority: `--all`
    /// includes agents that reported completion, so membership here does not mean
    /// the session is running. **Nothing may hand off on it** — not the resume
    /// gate (ask [`is_live_now`](Self::is_live_now)) and not the Attach job `id`
    /// either (ask [`live_agent_now`](Self::live_agent_now)). Both once read this
    /// map; both now re-ask claude at the moment they act, because a hand-off
    /// decided from a ~5.3s-stale (unboundedly stale while idle past
    /// `AGENTS_IDLE_AFTER`) snapshot is the bug shape this seam exists to
    /// prevent. It renders badges and the banner, nothing more.
    pub reported_agents: HashMap<String, ReportedAgent>,
    /// The wall-clock instant (epoch millis) [`reported_agents`](Self::reported_agents)
    /// was answered at, or `None` before the first poll or when the poller's clock
    /// had no reading. Set ONLY together with that map
    /// ([`set_reported_agents`](Self::set_reported_agents)), so one poll's records
    /// are never measured against another poll's instant.
    ///
    /// The preview banner's age is `reported_at_ms − startedAt`
    /// ([`crate::agents::elapsed_phrase`]), which makes it honest "as of the last
    /// poll". It also keeps the clock out of the render path: the stamp is taken
    /// once per map by the poller, and the render only subtracts. A DISPLAY fact,
    /// with this map's authority and no more. An interval fact too, so it lives
    /// here and on the banner, never on [`status`](Self::status) (STATUS-LINE
    /// OWNERSHIP).
    pub reported_at_ms: Option<i64>,
    /// How [`live_agent_now`](Self::live_agent_now) and
    /// [`is_live_now`](Self::is_live_now) ask claude which sessions are live.
    /// Defaults to the real [`crate::agents::live_agents`] shell-out.
    ///
    /// A seam, not a strategy: it exists so tests seed the live set directly
    /// rather than spawning `claude` (which the suite never does), in the spirit
    /// of `resume::build_argv`. Production swaps it exactly never.
    live_probe: LiveProbe,
    /// The launch project's live worktree roots — the membership set
    /// [`Scope::Project`] scopes by, CACHED so the scope predicate never runs
    /// git.
    ///
    /// Resolved ONCE in [`App::new`] and refreshed on reload, never on a
    /// keystroke: `toggle_scope` reaches this scope through a key, and a
    /// subprocess on a key press is exactly the blocking work that may not sit on
    /// the UI thread. Empty means "could not resolve" (see [`WorktreeSet`]): the
    /// live-membership arm then contributes nothing and [`Scope::Project`] rests
    /// on [`in_scope`]'s repo-root arm alone, which needs no git and still spans
    /// the project.
    pub worktrees: WorktreeSet,
    /// How [`worktrees`](Self::worktrees) is (re-)resolved. Defaults to the real
    /// [`crate::worktrees::resolve`] shell-out.
    ///
    /// A seam, not a strategy, exactly like [`live_probe`](Self::live_probe):
    /// tests seed a worktree set rather than spawning git (which the suite never
    /// does). Production swaps it exactly never.
    worktree_probe: WorktreeProbe,
    /// The open modal overlay, if any. `Some` while a titled prompt owns the
    /// keyboard — the running-session Attach/Fork/Cancel choice, the new-session
    /// agent picker (`Ctrl-N` when defined agents exist), a compose's `Ctrl-L`
    /// model picker, the `Ctrl-X w` move picker, or the `Ctrl-X d` hard-delete
    /// confirm. They are all one `Option<Modal>`, so their mutual exclusion is
    /// structural rather than conventional.
    pub modal: Option<Modal>,
    /// The open compose editor, if any. `Some` while the compose modal owns the
    /// keyboard — for ANY of its targets: a quick reply (`Ctrl-R` on an idle
    /// session), a fork (`Ctrl-X f`) or a new background agent (`Ctrl-N`), told
    /// apart by its [`ComposeTarget`](super::compose::ComposeTarget). Its type
    /// ([`super::compose::ComposeState`]) holds the MULTILINE
    /// `ratatui_textarea` editor — one of exactly THREE `ratatui_textarea` values
    /// on this struct, the others being the one-line
    /// [`query_input`](Self::query_input) beside it and the find bar's
    /// ([`FindBar::input`], under [`find`](Self::find)). The three never share a
    /// buffer, a configuration or a key route: this one is a keyboard owner and
    /// forwards raw keys to the widget, the other two are not and never may
    /// (PATTERNS.md §10).
    pub compose: Option<super::compose::ComposeState>,
    /// The open NEW-SESSION draft, if any — see [`NewSessionDraft`].
    ///
    /// Independent of [`compose`](Self::compose) ON PURPOSE: the view asks THIS
    /// whether the preview pane shows a draft card, and never inspects the compose
    /// target to decide. The two are written only by
    /// [`open_compose`](Self::open_compose) / [`close_compose`](Self::close_compose)
    /// / [`dispatch_draft`](Self::dispatch_draft), so they cannot drift apart.
    pub draft: Option<NewSessionDraft>,
    /// The open "stop the waiting agent?" confirmation, if any. `Some` while that
    /// modal owns the keyboard (`Ctrl-R` on a `needs input` background agent that is
    /// not registry-only, before compose opens).
    pub pending_stop: Option<PendingStop>,
    /// The open "stop this agent?" interrupt confirmation, if any. `Some` while that
    /// modal owns the keyboard (`Ctrl-K` on a live, not-yet-finished agent). Distinct
    /// from [`pending_stop`](Self::pending_stop): this resolves into a bare
    /// `claude stop`, not a reply.
    pub pending_interrupt: Option<PendingInterrupt>,
    /// This board's OWN process id, captured ONCE at construction (from
    /// `std::process::id()`; a fixed stand-in under test, see `own_process_id`) and
    /// handed to [`crate::send::interrupt_gate`] as a value, so that pure gate can
    /// refuse a record naming it without reading ambient state.
    ///
    /// It is the one pid `Ctrl-K` must never signal: snapback installs no SIGTERM
    /// handler, so a SIGTERM to itself would end the board with raw mode and the
    /// alternate screen still on (TERMINAL SAFETY). A process's id never changes while
    /// it runs, so a capture taken once is exact rather than a snapshot that goes
    /// stale. Nothing writes it after construction except a test stating its case.
    pub own_pid: u32,
    /// Every quick-reply send that is IN FLIGHT (dispatched, not yet finished), at
    /// most ONE per session, keyed by each entry's own
    /// [`Sending::session_id`] (so the id is not stored twice). Each entry drives
    /// the optimistic in-preview echo of its message plus the animated `cooking…`
    /// placeholder so the reply feels instant; it is added when the send is handed
    /// off ([`mark_sending`](Self::mark_sending)) and removed when THAT session's
    /// `AppEvent::SendFinished` lands ([`clear_sending`](Self::clear_sending)),
    /// leaving every other session's entry standing. That event lands on the board
    /// that dispatched the send or, when that board session ended first, on the
    /// next one, through [`undelivered`](Self::undelivered). Either way an entry is
    /// removed only once its reply child has finished. See [`Sending`].
    pub sending: Vec<Sending>,
    /// The session ids whose `Ctrl-X w` move is IN FLIGHT (dispatched, its job's
    /// `AppEvent::MoveFinished` not yet landed), at most one entry per session.
    /// Added at the picker's confirm ([`mark_moving`](Self::mark_moving)) and
    /// removed when the completion of the job that dispatched it lands, naming it
    /// ([`clear_moving`](Self::clear_moving)), on this board or, through
    /// [`undelivered`](Self::undelivered), the next one. While an id is here
    /// snapback's own `claude` child may be moving and appending to its
    /// transcript, so `Enter`, `Ctrl-X f`, `Ctrl-R`, `Ctrl-X d` and a second
    /// `Ctrl-X w` refuse that row ([`moving_on`](Self::moving_on)), and the row
    /// wears a `moving…` badge (`view`). A fact true over an interval, so typed
    /// state, never the status line.
    moving: Vec<String>,
    /// The cursor jump a fork send is waiting to make, consumed once by
    /// [`apply_reload`](Self::apply_reload). See [`ForkJump`].
    pub fork_jump: Option<ForkJump>,
    /// Completions a board session ended before it could read, kept here for the
    /// next board: the quick reply's `AppEvent::SendFinished` and the `Ctrl-X w`
    /// move job's `AppEvent::MoveFinished` (which alone clears its ids'
    /// [`moving`](Self::moving) entries).
    ///
    /// It lives on `App` because `tui::run_inner` drops the board's receiver at
    /// every hand-off, while `lib::run` re-enters the board on the SAME `App`: the
    /// model outlives every channel, so the model is where a completion can wait.
    /// Without it, a reply still running across a hand-off reported into a channel
    /// nobody read, and its [`sending`](Self::sending) entry stayed set until
    /// restart. The driver hands each send thread a handle
    /// ([`undelivered_handle`](Self::undelivered_handle)), and the board empties it
    /// on every `Tick` and once at entry
    /// ([`take_undelivered`](Self::take_undelivered), via
    /// `update::replay_undelivered`). The lock rules and the no-gap argument are
    /// [`UndeliveredEvents`]'s.
    undelivered: UndeliveredEvents,
    /// The `claude stop` interrupt that is IN FLIGHT (dispatched, not yet finished),
    /// or `None`. Set when the stop is handed off and cleared when its
    /// `AppEvent::InterruptFinished` lands for the same session id.
    /// See [`Interrupting`].
    pub interrupting: Option<Interrupting>,
    /// The id the NEXT background launch is stamped with, handed out by
    /// [`dispatch_draft`](Self::dispatch_draft).
    ///
    /// Monotonic and board-local: it exists only so a completion event can be told
    /// apart from a later one, which is what
    /// [`launching_draft`](Self::launching_draft) checks. A brand-new agent has no
    /// `sessionId` to key by (that is the whole reason
    /// [`crate::send::BgLaunchRequest`] is thinner than its send sibling), so the
    /// board mints its own identity for the round trip and nothing outside it ever
    /// sees this number.
    next_bg_launch_id: u64,
    /// The agent chosen for the most recent new session (`None` = default / no
    /// agent). In-memory ONLY — never persisted to disk — so the NEXT `Ctrl-N`
    /// pre-highlights it for a one-keystroke repeat.
    last_new_agent: Option<String>,
    /// The `--model` aliases the INSTALLED `claude` accepts, read off that binary at
    /// runtime — EMPTY until the one-shot probe delivers, and empty again if it
    /// found nothing.
    ///
    /// DERIVED, IN-MEMORY state: it describes another program's binary, snapback
    /// owns none of it, and nothing here ever reaches disk. AGENTS.md settles that
    /// category twice over — THE PARSE CACHE keeps derived state in memory, and
    /// SNAPBACK-OWNED STATE keeps the per-session state map the only thing
    /// snapback persists. Written only by
    /// [`set_model_aliases`](Self::set_model_aliases),
    /// from [`AppEvent::ModelAliases`](crate::watch::AppEvent::ModelAliases); read
    /// only by [`offered_model_aliases`], which decides what the picker offers.
    ///
    /// Starting EMPTY is what makes "the picker draws the seed until the probe
    /// delivers" STRUCTURAL rather than incidental. There is no pending flag to
    /// consult and nothing a render could wait on: the field just holds a list, the
    /// picker builds its rows from whatever it holds at the instant `Ctrl-L` opens
    /// it, and an empty list means the seed. That is also why the scan (~125 ms
    /// release, ~2.2 s debug) is allowed to be deliberately unoptimized — nothing
    /// is blocked on it.
    model_aliases: Vec<String>,
    /// The IDE this process runs inside, the one a file link opens in
    /// ([`crate::ide`]): [`IdeState::Detecting`] until the off-thread ancestry walk
    /// delivers.
    ///
    /// DERIVED, IN-MEMORY state about the process's own surroundings: nothing here
    /// reaches disk. Written only by [`set_ide`](Self::set_ide), from
    /// [`AppEvent::IdeDetected`](crate::watch::AppEvent::IdeDetected), and kept across
    /// board sessions (the app outlives them; the walk is memoized per process).
    ide: IdeState,
    /// The model a NEW session in the launch dir would run on with no `--model`,
    /// as the user's `claude` settings files and `ANTHROPIC_MODEL` name it — `None`
    /// until the off-thread read delivers, and when they name none.
    ///
    /// DERIVED, IN-MEMORY state about ANOTHER program's configuration, exactly like
    /// [`model_aliases`](Self::model_aliases): nothing here reaches disk. Written
    /// only by [`set_settings_model`](Self::set_settings_model), from
    /// [`AppEvent::SettingsModel`](crate::watch::AppEvent::SettingsModel), which is
    /// re-read once per board session so a `/model` pick `claude` saved as the
    /// default inside a resumed session shows up on return. Read by
    /// [`compose_default`](Self::compose_default) alone, for a `Ctrl-N` DRAFT —
    /// its `model:` label and its picker's first row.
    ///
    /// It describes NEW sessions only, and the draft's label says so by following
    /// it with [`MODEL_NEW_SESSION_SCOPE`]: a `-r` launch normally restores the
    /// session's own last model instead, so a reply never reads it. Starting at
    /// `None` is what makes "a draft says `model: default` until the read lands"
    /// structural rather than a pending state anything waits on.
    settings_model: Option<String>,
    /// Whether an environment override (`ANTHROPIC_MODEL` or an
    /// `ANTHROPIC_DEFAULT_*_MODEL`, from the process environment or a settings
    /// file's `env` block) is in effect, so that `claude` SKIPS restoring a
    /// session's own model on a `-r` launch and uses its startup model instead.
    ///
    /// The second half of the same off-thread read as
    /// [`settings_model`](Self::settings_model), and the same kind of state:
    /// DERIVED, IN-MEMORY, re-read once per board session, never on a keystroke or
    /// in render, and never written to disk. Written only by
    /// [`set_restore_overridden`](Self::set_restore_overridden); read by
    /// [`compose_default`](Self::compose_default) alone, where it turns a reply's
    /// `model: session (<model>)` into `model: default`. Starting `false` (no
    /// override seen) keeps a reply naming its session's model until the read
    /// lands, which is what claude normally does when no override is set.
    restore_overridden: bool,
    /// Each folder's slash commands and agents as claude's own `initialize`
    /// handshake lists them (`crate::claude_catalog`), keyed by the `cwd` the fetch
    /// ran in: the compose pick list's PRIMARY source.
    ///
    /// DERIVED, IN-MEMORY state about ANOTHER program, like
    /// [`model_aliases`](Self::model_aliases): nothing here reaches disk
    /// (SNAPBACK-OWNED STATE). Kept for the BOARD'S lifetime, never evicted — `App`
    /// survives every resume round trip, so a folder is asked once per run. It
    /// holds only ANSWERS: a fetch that got none is never stored, so a later
    /// compose on that folder can ask again. Written only by
    /// [`finish_catalog_fetch`](Self::finish_catalog_fetch).
    ///
    /// `pub(crate)` so `compose::refresh_completion` can borrow this and
    /// [`compose`](Self::compose) as DISJOINT fields, never cloning a list (~34 KB
    /// measured) per keystroke.
    pub(crate) catalogs: HashMap<PathBuf, Listing>,
    /// The folders whose catalog fetch is IN FLIGHT — spawned, its
    /// `AppEvent::CatalogFetched` not yet handled — so a folder never has two
    /// fetches running at once.
    ///
    /// The same kind of state as [`catalogs`](Self::catalogs): derived, in memory,
    /// never on disk. Marked by `compose::take_catalog_fetch` when it asks the
    /// driver for a fetch (hence `pub(crate)`); cleared for one folder by
    /// [`finish_catalog_fetch`](Self::finish_catalog_fetch) and for all of them by
    /// [`forget_catalog_fetches_in_flight`](Self::forget_catalog_fetches_in_flight)
    /// when the board session ends.
    pub(crate) catalogs_in_flight: HashSet<PathBuf>,
    /// Indices (into `sessions`) that pass the scope predicate, cached so a
    /// per-keystroke query re-filter never re-canonicalizes paths.
    scoped: Vec<usize>,
    /// The population the header COUNTS, GROUPED INTO LINEAGES: one entry per
    /// conversation, holding that conversation's indices into `sessions`. Its
    /// LENGTH is the denominator of `N / M sessions`, and its entries are what
    /// the `· N hidden` segment is taken from.
    ///
    /// Grouped, not flat, because the counter's unit is the CONVERSATION: a
    /// folded fork lineage draws one row and must therefore count once on both
    /// sides of the `/`. A flat index set makes `len()` a file count, and that
    /// is the arithmetic that read `115 / 146` on a board of 115 rows.
    ///
    /// Deliberately WIDER than `scoped` in the default scope. It holds the whole
    /// launch PROJECT — [`Scope::Project`] membership — even while the board is
    /// narrowed to one folder, because the old denominator was `sessions.len()`:
    /// the whole store, which in a worktree advertises hundreds of rows the
    /// board will never draw. `5 / 30` instead states how much the `Ctrl-A`
    /// widen would reveal. [`Scope::All`] is the ONE exception: there the board
    /// is not about a project, so the population stays the whole store and that
    /// header reads as it always did.
    ///
    /// Cached for the same reason `scoped` is, and it is the harder constraint:
    /// deciding project membership canonicalizes every `cwd`, so it is computed
    /// ONLY in [`recompute_scope`](Self::recompute_scope) — never per render,
    /// never per keystroke. The GROUPING is cached in the same place for a
    /// weaker but real reason, argued at that call site: it is pure (no path
    /// work, so it is free to live anywhere) but it allocates a three-`String`
    /// key per member over a set that can be the whole store, which is not work
    /// to repeat on every frame for a number that only a reload or a scope
    /// toggle can change. The hidden SPLIT is deliberately NOT cached beside
    /// either: [`session_counts`](Self::session_counts) derives that from
    /// `hidden_ids` on demand, so a hide, an un-hide or a show-hidden flip stays
    /// truthful without re-resolving a single path.
    population: Vec<Vec<usize>>,
    /// The fork lineages the user has FOLDED this run. EMPTY IS THE DEFAULT, and
    /// it means every lineage is open: a head with its `↳` members beneath it,
    /// background hand-off copies included, until the user folds one (`Ctrl-X z`).
    ///
    /// In memory only: a fold lasts for the current run and `sessions.json` stays
    /// the one persistent state (AGENTS.md "SNAPBACK-OWNED STATE").
    ///
    /// Keyed by the content-derived [`LineageKey`] and NEVER by a list index —
    /// the same discipline `selected` follows, and for the same reason. This set
    /// outlives `apply_sessions`, which replaces `sessions` wholesale and can
    /// reorder every index in it; an index-keyed set would silently start naming
    /// a DIFFERENT lineage on the next autorefresh. The key is derived from what
    /// is inside the files, so it survives any reload that keeps the lineage.
    folded_lineages: HashSet<LineageKey>,
    /// Head session index -> how many lineage members that head is currently
    /// standing in for, rebuilt from scratch by every
    /// [`recompute_filtered`](Self::recompute_filtered) (see [`lineage::fold`]).
    /// Feeds the head's `(+N)` marker.
    ///
    /// Index-keyed is safe here precisely BECAUSE it is derived rather than
    /// persisted: it is discarded and rebuilt alongside the `filtered` indices it
    /// addresses, so no reload can ever leave it pointing at the wrong session.
    /// Contrast `folded_lineages` above, which must cross reloads and therefore may not
    /// be.
    hidden: HashMap<usize, usize>,
    /// The list [`lineage::fold`] folded in the last
    /// [`recompute_filtered`](Self::recompute_filtered): the scoped rows, after
    /// the query and the hide filter (skipped while show-hidden is on), in display
    /// order. So it holds every member the board stands for, each folded head's
    /// `(+N)` members included, which `filtered` (post-fold) and `hidden` (a count
    /// per head) cannot name.
    ///
    /// Derived, and rebuilt together with `filtered` and `hidden`, so index-keyed
    /// is safe for the reason `hidden`'s doc gives; never persisted (AGENTS.md
    /// SNAPBACK-OWNED STATE). Nothing navigates by it: only the hide's reach
    /// ([`on_screen_lineage`]) reads it.
    unfolded: Vec<usize>,
    /// Session ids showing the anthropics/claude-code#80811 downgrade: a
    /// background fork carrying an agent NAME that lost the agent BINDING its own
    /// lineage root still carries (see [`lineage::lost_agent_bindings`]).
    ///
    /// DERIVED, and rebuilt ONCE per reload in
    /// [`apply_reload`](Self::apply_reload) — never per frame and never per row.
    /// The question is about a lineage, so answering it while drawing row `i`
    /// would rescan the whole store for every row and make the board O(n²); one
    /// grouping pass per reload makes it O(n).
    ///
    /// Id-keyed rather than index-keyed because it is read beside
    /// [`hidden_ids`](Self::hidden_ids) with the row's own `session_id` already in
    /// hand, and an id cannot be invalidated by a reordering reload.
    ///
    /// It is a BADGE and nothing else: no key is bound to it, and it gates no
    /// action. A fact true over an INTERVAL lives in typed state and renders on
    /// the surface that owns it — the row — never on the keypress-scoped status
    /// line (AGENTS.md, STATUS-LINE OWNERSHIP).
    pub lost_agent_bindings: HashSet<String>,
    /// The PERSISTED set of user-hidden session ids — snapback's OWN visibility
    /// preference, read from [`config::state_dir`] at construction and again on
    /// every store reload ([`apply_reload`](Self::apply_reload)), and replaced by
    /// what disk holds after each hide/un-hide saves its change
    /// ([`persist_hidden`](Self::persist_hidden)). Disk is the source of truth,
    /// since another snapback window may save to it too. When
    /// [`show_hidden`](Self::show_hidden) is off,
    /// [`recompute_filtered`](Self::recompute_filtered) drops these ids so their
    /// rows leave the board entirely.
    ///
    /// DISTINCT from the fold's [`hidden`](Self::hidden) map directly above, and
    /// named so the two never blur: the fold's is a DERIVED head-index ->
    /// folded-member-COUNT map, rebuilt every recompute to feed the `(+N)` marker;
    /// THIS is a user-chosen, cross-restart set of `session_id`s. Different
    /// vocabulary on purpose — `hidden_ids` / "hide" here vs. the fold's `hidden`
    /// / "fold".
    pub hidden_ids: HashSet<String>,
    /// A test's own state dir for this board, read and saved in place of
    /// [`config::state_dir`] (see [`state_dir`](Self::state_dir)).
    ///
    /// A seam, like [`worktree_probe`](Self::worktree_probe), and absent from
    /// production builds. Every reload re-reads the hidden set from disk, so a
    /// test that needs one across a reload must save it there, and
    /// `SNAPBACK_CONFIG_DIR` is process-wide: a set saved under it reaches every
    /// board a concurrent test builds or reloads, fixture ids (`A`, `lmv-*`)
    /// included.
    #[cfg(test)]
    state_dir_pin: Option<PathBuf>,
    /// Whether user-hidden sessions are currently revealed inline (drawn dimmed
    /// with a `[hidden]` marker). `false` by default: hidden rows stay off the
    /// board until the show-hidden toggle brings them back for review or un-hide.
    pub show_hidden: bool,
    /// Whether a `Ctrl-X` leader chord is pending — the moment between the leader
    /// keypress and its follow-up (`x` hide, `d` hard-delete, `h` show-hidden,
    /// `r` forced rescan, `y` copy session ID, `f` fork box, `z` fold / expand the selected
    /// row's lineage, `w` open the move picker, `↓` open a subagent's transcript
    /// in the preview, or leave it, anything else cancels). While `true`
    /// the view draws the which-key hint and
    /// [`handle_event`](crate::tui::update) routes the NEXT key through the pure
    /// `chord_key` machine BEFORE normal key handling, so a printable follow-up
    /// never leaks into the search query.
    ///
    /// A plain marker rather than a data-carrying enum because there is exactly ONE
    /// leader (`Ctrl-X`) with no per-chord state; folded into
    /// [`preview_pointer_blocked`](Self::preview_pointer_blocked) so mouse actions stay gated while
    /// it is pending (PATTERNS §10).
    pub pending_chord: bool,
    /// Whether the key-map MODAL (`F1`, `Ctrl-X ?`, `Ctrl+Shift+/`) is open: a
    /// read-only table of every binding drawn over the board.
    ///
    /// Owns the keyboard like every modal (`update::handle_key_map_key` takes the
    /// key before the board does) and so gates the pointer
    /// ([`preview_pointer_blocked`](Self::preview_pointer_blocked)) and the paste.
    /// It is opened from the bare board only, so it never coexists with a chord,
    /// compose or [`Modal`]. `false` by default.
    pub show_key_map: bool,
    /// First row of the key-map table the modal shows. Written by
    /// [`scroll_key_map`](Self::scroll_key_map) and clamped back by the render,
    /// which alone knows the viewport (as [`Modal::scroll`]). Reset on close.
    pub key_map_scroll: usize,
    /// Readable, markdown-styled transcript preview, keyed by `session_id`.
    ///
    /// The rendered layout (GFM tables shrink-to-fit) depends on the preview
    /// pane's inner width, so the cache is scoped to a single width tracked in
    /// [`preview_width`](Self::preview_width): a width change CLEARS it rather
    /// than keying every entry by `(id, width)`. This keeps the cache to one
    /// entry per session; re-render on resize is cheap because only the selected
    /// session is ever rendered. A RELOAD is narrower than a resize — it evicts
    /// only the transcripts that moved on disk (see
    /// [`apply_reload`](Self::apply_reload)), since re-rendering a transcript
    /// nothing wrote to would spend the incremental store reload's saving here.
    /// Each entry carries the styled `Text`, its clickable link
    /// regions (see [`preview::RenderedPreview`]) and the transcript's wrapped-row
    /// PREFIX MAP (see [`CachedPreview`]); all three are produced from one pass at
    /// a fixed width, so a region's columns and the row a line starts on always
    /// match the drawn text.
    ///
    /// UNBOUNDED by design, and measured before it was left that way: visiting all
    /// 351 sessions of a real store held ~39.7 MB of rendered lines. That is the
    /// worst case for a board nobody closes, it is reclaimed on any resize, and a
    /// second eviction policy on top of the existing ones would buy back a fraction
    /// of it in exchange for a cache that can be wrong.
    preview_cache: HashMap<String, CachedPreview>,
    /// Inner content width the `preview_cache` entries were rendered for. A
    /// change invalidates the whole cache (see `preview_cache`). `None` until
    /// the first preview render.
    preview_width: Option<u16>,
    /// The fold nodes the user has EXPANDED in the preview pane — peer messages
    /// and injected-context nodes alike. EMPTY IS THE DEFAULT, and it means every
    /// node renders collapsed to its one clickable header line.
    ///
    /// Holds TWO kinds of key, one per node kind (see [`preview::FoldRegion`]): a
    /// peer node's `origin.from` — the SENDING AGENT'S STEM, never the record
    /// `uuid` — and an injected node's record `uuid` behind a fixed prefix, which
    /// keeps the two kinds from ever colliding. The set does not care which is
    /// which: a key is simply open or not.
    ///
    /// A delegation line is NOT one of its nodes, though it names the very agent a
    /// hand-back's key does: a click on it switches the pane to that subagent's
    /// transcript ([`open_subagent_view`](Self::open_subagent_view)) and never
    /// touches this set. That RETIRES the earlier shared-anchor decision — the
    /// launch and the hand-back as two headers driving ONE node, opened in place
    /// together — so a hand-back's key opens that hand-back and nothing else, and
    /// there is one way to read a subagent's transcript, the view.
    ///
    /// IN MEMORY ONLY. It is NEVER written to disk: AGENTS.md SNAPBACK-OWNED
    /// STATE permits exactly one persisted set, the hidden-session ids under
    /// `$SNAPBACK_CONFIG_DIR/state/`, and this is not it. A fold is a transient
    /// view of one pane, not a preference worth surviving the process — and the
    /// store it describes is read-only, so nothing on disk could hold it anyway.
    ///
    /// Read by [`ensure_preview`](Self::ensure_preview) and mutated ONLY by
    /// [`toggle_peer_fold`](Self::toggle_peer_fold), which evicts the cache
    /// entry it invalidates in the same breath so the two cannot drift.
    expanded_peers: HashSet<String>,
    /// The subagent transcript the preview pane shows in place of the selected
    /// session's own, or `None` while it shows the session's ([`SubagentView`]).
    /// Opened ONLY through [`open_subagent_view`](Self::open_subagent_view), by a
    /// click on a `◆ delegated to …` line, `Ctrl-X ↓`, or a `←`/`→` or `↑`/`↓` step
    /// inside the view; left by `Esc`, `Ctrl-X ↓` again, opening a reply or fork
    /// box, and ANY change of the selected session
    /// ([`set_selected`](Self::set_selected) drops it): `↑`/`↓` while the open view
    /// is hidden, the mouse wheel over the list, a search edit, `Tab` or `Ctrl-A`
    /// that filters the row out, `Ctrl-X x` or `Ctrl-X h` hiding it, `Ctrl-X d` or
    /// `Ctrl-X w` taking it off the board, `Ctrl-X z` from a `↳` row, a reload that
    /// drops the row, and the cursor following a headless fork onto its new row.
    subagent_view: Option<SubagentView>,
    /// The SELECTED session's subagents as the background refresh last read them
    /// ([`SubagentRecord`]), keyed by the session they were read for, which only
    /// [`selected_subagents`](Self::selected_subagents) hands out — never for
    /// another row. `None` until the first record lands.
    ///
    /// Typed state, never the status line (STATUS-LINE OWNERSHIP), and IN MEMORY
    /// ONLY (AGENTS.md SNAPBACK-OWNED STATE).
    subagents: Option<(String, SubagentRecord)>,
    /// The selected session — its id and transcript — the background subagent
    /// refresh was last asked for ([`take_subagent_refresh`](Self::take_subagent_refresh)),
    /// or `None` when it must be asked afresh.
    subagents_requested: Option<(String, PathBuf)>,
    /// Whether a watcher batch wrote under the selected session's `subagents/` dir
    /// since that request ([`apply_subagent_writes`](Self::apply_subagent_writes)),
    /// so the record must be read again.
    subagents_written: bool,
    /// Failures already judged, so the title and the delegation lines keep stating
    /// one after the read that made it is gone ([`FailureMemory`]). In memory only.
    failure_memory: FailureMemory,
    /// The wall clock as of the last `Tick` or landed subagent record
    /// ([`note_wall_clock`](Self::note_wall_clock)): the `now` the subagent running
    /// check reads, so nothing on the draw or key path reads a clock. The Unix
    /// epoch until the first event stamps it; no record can land before one does.
    wall_clock: SystemTime,
    /// The `(session_id, query)` the [`MATCH_OUTSIDE_PREVIEW`] nudge was last
    /// fired for, so one state of affairs is reported exactly once.
    ///
    /// The nudge is decided by a KEYPRESS (see
    /// [`note_match_outside_preview`](Self::note_match_outside_preview)), so a live
    /// session's reload churn cannot re-fire it. What this key still answers for is
    /// the keys that RE-ASK the same question: a mode toggled off and back on, or a
    /// selection that leaves the row and comes back, both re-derive a fact the board
    /// has already stated. Announcing it again would squat on a keypress-scoped
    /// surface with something that has not changed.
    preview_match_notice: Option<(String, String)>,
    /// A pending request to scroll the preview onto a search match, ACTED ON by the
    /// next `view::render_preview` (the only place the pane's width and viewport
    /// height are known, so the only place the offset can be computed) and CONSUMED
    /// by the next frame whether or not that frame can act on it (see
    /// [`take_preview_match_jump`](Self::take_preview_match_jump)).
    ///
    /// Armed at exactly five sites. Through the mode-gated
    /// [`request_preview_match_jump`](Self::request_preview_match_jump): when the
    /// selection actually MOVES to a DIFFERENT session, and on a QUERY change —
    /// which the `Tab` mode toggle is, since it makes the same text match more
    /// (skipped while the find bar is open). Directly, past the gate: a find edit
    /// ([`apply_find_change`](Self::apply_find_change)), the explicit match step
    /// ([`preview_match_step`](Self::preview_match_step)) and the subagent view
    /// opening while the bar is open
    /// ([`open_subagent_view`](Self::open_subagent_view)). The selection arm is
    /// the whole point: a live session appends turns at the
    /// watcher's cadence, and a reload that re-reads it must leave the reader's
    /// viewport exactly where they put it. A reload keeps the selection by id, so
    /// [`set_selected`](Self::set_selected) is a no-op there and a growing transcript
    /// cannot arm this. The one reload that DOES reach the arming branch is the one
    /// whose selected row vanished from disk: `restore_selection` then clamps to a
    /// neighbour, which is a different id. That case is benign — the previewed
    /// session changed either way, and the same branch re-anchors the pane anyway.
    preview_match_jump: bool,
    /// The matched preview LINE the pane is parked on, in the coordinates of
    /// [`CachedPreview::matches`]. `None` means "not parked", which the step and
    /// the jump both read as the LAST (most recent) match.
    ///
    /// Moved only by the `Shift-Up`/`Shift-Down` step; cleared whenever the query
    /// or the selection changes, since a line index from one transcript-and-query
    /// means nothing under another. A STALE index (a reload re-rendered the
    /// transcript under it) is harmless by construction: both readers treat it as
    /// a boundary rather than as a set member (see
    /// [`step_match_line`] and [`preview_match_target`](Self::preview_match_target)).
    preview_match_line: Option<usize>,
    /// A pending request to put this logical transcript line back at the TOP of the
    /// preview, set by a layout step and ACTED ON by the next `view::render_preview`
    /// — the same pending-request shape as
    /// [`preview_match_jump`](Self::preview_match_jump), and for the same reason:
    /// the keypress knows WHICH line the reader was looking at, but only the render
    /// knows the pane's NEW width, and so where that line now starts.
    ///
    /// Needed because [`preview_scroll`](Self::preview_scroll) counts WRAPPED rows,
    /// and a row count is a function of the width: carried unchanged across a
    /// narrower or wider pane it points into a different part of the transcript.
    /// The line index is the width-free half, so it is what survives the step.
    ///
    /// Written only by [`set_pane_layout`](Self::set_pane_layout), and only for a
    /// pane the READER positioned: a pane following the newest turn keeps
    /// following it at any width, which already is its reading position. Consumed
    /// by the next frame whether or not it can act on it
    /// ([`take_preview_anchor`](Self::take_preview_anchor)).
    ///
    /// Line-granular by design: a top row inside a long wrapped line comes back as
    /// that line's FIRST row. And exact only while the line INDICES agree across
    /// the two widths, which holds for everything but a GFM table above the anchor
    /// — the one construct `store::preview` lays out differently per width, so a
    /// table that re-flows between grid and records shifts the anchor by the lines
    /// it gained or lost.
    preview_anchor_line: Option<usize>,
    /// How many times the preview match map has been recomputed. Test-only
    /// instrumentation, mirroring [`SearchIndex`]'s own rebuild counter: "the
    /// cached query key is unchanged" is only a claim about the KEY, whereas the
    /// property worth pinning is that no second [`SearchIndex::atom_match_positions`]
    /// pass ran over the rendered lines.
    #[cfg(test)]
    preview_match_rebuilds: usize,
    /// How many times a subagent's transcript has been rendered for the subagent
    /// view. Test-only instrumentation: "no search route reads a subagent
    /// transcript" is a claim about a READ, which a test cannot see in the pane.
    #[cfg(test)]
    subagent_renders: usize,
    /// Live substring index over `sessions` (isolated in [`crate::search`],
    /// which also confines every `memchr` call).
    index: SearchIndex,
}

/// Build the board's query editor: an empty, ONE-LINE [`TextArea`].
///
/// The single place the widget is configured, mirroring
/// [`ComposeState::new`](crate::tui::compose::ComposeState::new). Two settings
/// matter and one non-setting matters more:
///
/// * the cursor-line style is cleared — the crate default is `UNDERLINED`, which
///   would underline the WHOLE query (the compose editor clears it for the same
///   reason), and styling stays ratatui `Style` only (TERMINAL-SAFE STYLING);
/// * the wrap mode is LEFT ALONE at the crate default `WrapMode::None`, because
///   that is precisely what makes the row scroll horizontally to follow the
///   caret. Setting a wrap mode here re-introduces the clipping this field exists
///   to fix.
fn new_query_input() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_cursor_line_style(ratatui::style::Style::default());
    input
}

// --- single-line input edits -------------------------------------------------
//
// The edit mutations behind the board's query widget, over a bare `TextArea` so
// the preview's find bar (a second single-line input, same PATTERNS §10 shape)
// edits by the SAME code. Each returns whether the TEXT changed; the caller
// re-applies what depends on the text only then. A caret move never changes it.

/// Insert `c` at the caret. Always a change.
fn input_insert_char(input: &mut TextArea<'static>, c: char) -> bool {
    input.insert_char(c);
    true
}

/// Insert a whole string at the caret as ONE edit. An empty string changes
/// nothing. The caller owns the single-line shape of `text` (`insert_str` splits
/// on a newline).
fn input_insert_str(input: &mut TextArea<'static>, text: &str) -> bool {
    input.insert_str(text)
}

/// Delete the character BEFORE the caret; a caret at the head changes nothing.
fn input_delete_char(input: &mut TextArea<'static>) -> bool {
    input.delete_char()
}

/// Delete the search ATOM before the caret in ONE edit — the body of
/// [`App::pop_query_word`]'s doc contract. Nothing before the caret changes
/// nothing.
fn input_delete_atom(input: &mut TextArea<'static>) -> bool {
    // Both halves are taken by VALUE: the widget calls below need
    // `&mut input`, so the borrow of its line has to END first.
    let (head, tail) = {
        let text = &input.lines()[0];
        let caret = text
            .char_indices()
            .nth(input.cursor().1)
            .map_or(text.len(), |(byte, _)| byte);
        let boundary = search::last_atom_start(&text[..caret]);
        if boundary == caret {
            return false;
        }
        (text[..boundary].to_string(), text[caret..].to_string())
    };

    // An empty half inserts nothing, and `insert_str` reports that as a no-op.
    input.clear();
    input.insert_str(&tail);
    input.move_cursor(CursorMove::Head);
    input.insert_str(&head);
    true
}

/// Empty the line; an already-empty one changes nothing.
fn input_clear(input: &mut TextArea<'static>) -> bool {
    if input.is_empty() {
        return false;
    }
    input.clear();
    true
}

/// Move the caret one character (`by_word` false) or one word toward the tail
/// (`forward`) or the head. Never a text change.
fn input_move_caret(input: &mut TextArea<'static>, forward: bool, by_word: bool) {
    let step = match (forward, by_word) {
        (true, false) => CursorMove::Forward,
        (false, false) => CursorMove::Back,
        (true, true) => CursorMove::WordForward,
        (false, true) => CursorMove::WordBack,
    };
    input.move_cursor(step);
}

impl App {
    /// Build an app over `sessions` with the given `scope` and canonicalized
    /// `launch_dir`. Computes the initial filter and selects the first row.
    #[must_use]
    pub fn new(sessions: Vec<Session>, scope: Scope, launch_dir: PathBuf) -> Self {
        let index = SearchIndex::build(&sessions);
        let search_mode = index.mode();
        // Derived here for the same reason `index` is: it is a function of the
        // sessions alone, so the very first frame already carries the badge and no
        // render has to ask. `apply_reload` re-derives it with the same call.
        let lost_agent_bindings = lineage::lost_agent_bindings(&sessions);
        // Discover DEFINED agents ONCE (a one-shot FS scan, like the picker's) so
        // the preview can validate the `agent-name` fallback without re-reading disk
        // per render.
        let agent_names: Vec<String> = defined_agents::discover_agents(&launch_dir)
            .into_iter()
            .map(|a| a.name)
            .collect();
        let mut app = App {
            sessions,
            filtered: Vec::new(),
            selected: None,
            scroll: 0,
            query_input: new_query_input(),
            find: None,
            search_mode,
            scope,
            // OFF unless the launch flag says otherwise (`crate::run` sets it
            // from `cli::Args`), so the widest scope stays off the key for every
            // board that did not ask for it.
            all_scope_enabled: false,
            launch_dir,
            agent_names,
            pane_layout: PaneLayout::default(),
            preview_scroll: 0,
            preview_follow_bottom: true,
            preview_viewport_h: 0,
            list_rect: Rect::default(),
            preview_rect: Rect::default(),
            preview_content_h: 0,
            preview_selection: None,
            preview_press: None,
            preview_pointer: None,
            last_click: None,
            status: None,
            status_ttl: None,
            tick: 0,
            reported_agents: HashMap::new(),
            reported_at_ms: None,
            live_probe: Box::new(default_live_probe),
            // Seeded a few lines down, once the probe it is resolved by is in
            // place.
            worktrees: WorktreeSet::empty(),
            worktree_probe: Box::new(default_worktree_probe),
            modal: None,
            pending_interrupt: None,
            own_pid: own_process_id(),
            compose: None,
            draft: None,
            pending_stop: None,
            sending: Vec::new(),
            moving: Vec::new(),
            fork_jump: None,
            undelivered: UndeliveredEvents::default(),
            interrupting: None,
            next_bg_launch_id: 0,
            last_new_agent: None,
            // No live answer yet, so the picker offers the `MODEL_ALIASES` seed. The
            // probe delivers onto the event channel some frames from now; nothing
            // waits for it here (see the field docs).
            model_aliases: Vec::new(),
            // The ancestry walk has not answered: a file-link click is a nudge
            // until it does (see the field docs).
            ide: IdeState::Detecting,
            // Nothing read yet, so a draft says `model: default` and a reply names
            // its session's model; the off-thread settings read delivers both facts
            // onto the event channel, and nothing waits for it. Nothing on disk can
            // seed either: a model pick lives on each compose, never on the board.
            settings_model: None,
            restore_overridden: false,
            // Nothing fetched yet: until a folder's catalog lands, no `/` list shows,
            // a reply's `@` agents come from its transcript and a draft's has none.
            catalogs: HashMap::new(),
            catalogs_in_flight: HashSet::new(),
            scoped: Vec::new(),
            population: Vec::new(),
            folded_lineages: HashSet::new(),
            hidden: HashMap::new(),
            unfolded: Vec::new(),
            lost_agent_bindings,
            // The same dir `state_dir` resolves at reload and save time; no test
            // can have pinned another yet. Fail-soft: a missing/unreadable file
            // is an empty set (nothing hidden yet), never a startup error.
            hidden_ids: hidden::load_hidden(&config::state_dir()),
            #[cfg(test)]
            state_dir_pin: None,
            show_hidden: false,
            pending_chord: false,
            show_key_map: false,
            key_map_scroll: 0,
            preview_cache: HashMap::new(),
            preview_width: None,
            expanded_peers: HashSet::new(),
            subagent_view: None,
            subagents: None,
            subagents_requested: None,
            subagents_written: false,
            failure_memory: FailureMemory::default(),
            wall_clock: SystemTime::UNIX_EPOCH,
            preview_match_notice: None,
            preview_match_jump: false,
            preview_match_line: None,
            preview_anchor_line: None,
            #[cfg(test)]
            preview_match_rebuilds: 0,
            #[cfg(test)]
            subagent_renders: 0,
            index,
        };
        // Resolve the launch project's worktree set ONCE, here, BEFORE the first
        // `recompute_scope`: it is launch context in the same sense `launch_dir`
        // is, so a board started with `Scope::Project` is already scoped on its
        // very first frame instead of one reload later. Going through the probe
        // field (rather than calling the default directly) is what keeps this the
        // SAME resolution path the reload takes.
        app.worktrees = (app.worktree_probe)(&app.launch_dir);
        app.recompute_scope();
        app.recompute_filtered();
        app.select_first();
        app
    }

    // --- selection (by stable id) -----------------------------------------

    /// The selected session, if any.
    #[must_use]
    pub fn selected_session(&self) -> Option<&Session> {
        let id = self.selected.as_ref()?;
        self.sessions.iter().find(|s| &s.session_id == id)
    }

    /// Position of the selected session within [`filtered`](Self::filtered).
    #[must_use]
    pub fn selected_pos(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.filtered
            .iter()
            .position(|&i| &self.sessions[i].session_id == id)
    }

    /// Index into [`sessions`](Self::sessions) of the selected VISIBLE row.
    ///
    /// Distinct from [`selected_session`](Self::selected_session), which finds the
    /// id anywhere in the store: this resolves through `filtered`, so it is the
    /// index `hidden` and [`lineage::fold`] speak in.
    fn selected_index(&self) -> Option<usize> {
        self.filtered.get(self.selected_pos()?).copied()
    }

    /// The fork lineage of the selected row, or `None` when nothing is selected
    /// or the selection has no derivable lineage (FAIL-SOFT: a session with no
    /// root uuid belongs to none and is never folded).
    fn selected_lineage(&self) -> Option<LineageKey> {
        lineage::lineage_key(&self.sessions[self.selected_index()?])
    }

    /// The VISIBLE members of `key`'s lineage, as indices into
    /// [`sessions`](Self::sessions).
    ///
    /// Gathered from `filtered` — the very list [`lineage::fold`] gathers from —
    /// so a head derived from this can never disagree with the head the fold
    /// keeps.
    fn visible_lineage_members(&self, key: &LineageKey) -> Vec<usize> {
        self.filtered
            .iter()
            .copied()
            .filter(|&i| lineage::lineage_key(&self.sessions[i]).as_ref() == Some(key))
            .collect()
    }

    /// Every member of the selected row's fork lineage — the ONE full-store
    /// grouping the lineage-wide actions take: delete and move from a HEAD row
    /// (see [`lineage_choice`](Self::lineage_choice)), so a folded lineage (its
    /// `(+N)` nested forks included) goes as one unit rather than shedding only
    /// its head. Gathered from the FULL store — not the visible `filtered` — so
    /// already-folded or already-hidden forks are swept in too. A selection with
    /// no derivable lineage (a rootless session) is its own singleton.
    fn lineage_member_ids(&self, selected_id: &str) -> Vec<String> {
        match self.selected_lineage() {
            Some(key) => {
                let members: Vec<String> = self
                    .sessions
                    .iter()
                    .filter(|s| lineage::lineage_key(s).as_ref() == Some(&key))
                    .map(|s| s.session_id.clone())
                    .collect();
                if members.is_empty() {
                    vec![selected_id.to_string()]
                } else {
                    members
                }
            }
            None => vec![selected_id.to_string()],
        }
    }

    /// The whole fork lineage a lineage-wide action on the SELECTED row would
    /// cover, or `None` when that row offers no lineage choice: nothing is
    /// selected, the row is a `↳` child ([`is_lineage_child`] — the board position
    /// decides), or the lineage has one member (a lone or rootless session).
    ///
    /// `Some` carries [`lineage_member_ids`](Self::lineage_member_ids) unchanged —
    /// the full store, hidden and out-of-scope members included — so this adds no
    /// grouping of its own. Delete and move ask it; hide does not, and flips only
    /// what a row stands for on screen ([`hide_choice`](Self::hide_choice)).
    fn lineage_choice(&self) -> Option<Vec<String>> {
        let id = self.selected.as_deref()?;
        let index = self.selected_index()?;
        if is_lineage_child(&self.sessions, &self.filtered, index) {
            return None;
        }
        let members = self.lineage_member_ids(id);
        (members.len() > 1).then_some(members)
    }

    /// The ids `Ctrl-X x` flips from the SELECTED row, or `None` when it flips
    /// that session alone. From a row that VISIBLY stands for others
    /// ([`stands_for_others`] — a folded `(+N)` head, or an expanded head with `↳`
    /// rows beneath it) it is that row's on-screen members ([`on_screen_lineage`]):
    /// the row plus its `(+N)` members or its `↳` rows. It never returns the full
    /// store.
    ///
    /// Hide is silent, with no confirm, so in no row role may it reach a row the
    /// user cannot see. A re-head can only promote a member that is on screen, so
    /// flipping the on-screen members is all the whole-lineage hide ever needed.
    /// Delete and move keep [`lineage_choice`](Self::lineage_choice) over the full
    /// store, because they confirm first with a count and a hidden-member
    /// disclosure, and AGENTS.md STORE WRITES requires it. The asymmetry is argued
    /// in `docs/agents/DOMAIN.md` "Row role".
    fn hide_choice(&self) -> Option<Vec<String>> {
        let index = self.selected_index()?;
        let members = on_screen_lineage(
            &self.sessions,
            &self.unfolded,
            &self.filtered,
            &self.hidden,
            index,
        )?;
        Some(
            members
                .into_iter()
                .map(|i| self.sessions[i].session_id.clone())
                .collect(),
        )
    }

    /// The single selection setter: assign the selected id and, when it actually
    /// CHANGES, re-anchor the preview to the newest turn (follow-bottom) so a new
    /// session always opens at its most-recent message. A no-op reassignment of
    /// the same id (common on a query keystroke that keeps the row) leaves any
    /// manual preview scroll intact.
    ///
    /// The bottom anchor is also where a pending match jump is armed, because the
    /// two answer the same question — "where should this transcript open?" — and
    /// a search hit is a better answer than the tail. Arming it HERE, inside the
    /// CHANGED branch, is what keeps a reload from moving the pane under a session
    /// that is merely growing: the reload restores the SAME id, so this whole body
    /// is skipped. A reload whose selected row vanished from disk does reach it,
    /// carrying a neighbour's id — by then the previewed session has changed anyway.
    ///
    /// A CHANGED selection also leaves the subagent view: the view is a look at
    /// one subagent of the session it was opened on, and the pane must show the
    /// newly selected session's own transcript, never a subagent of another. The
    /// background subagent refresh follows the new selection on its own
    /// ([`take_subagent_refresh`](Self::take_subagent_refresh)), so nothing here
    /// asks for it.
    fn set_selected(&mut self, next: Option<String>) {
        if self.selected != next {
            self.selected = next;
            self.subagent_view = None;
            self.preview_follow_bottom = true;
            self.preview_scroll = 0;
            self.request_preview_match_jump();
        }
    }

    /// Select the session at filtered position `pos` (no-op if out of range).
    fn select_pos(&mut self, pos: usize) {
        if let Some(&i) = self.filtered.get(pos) {
            let id = self.sessions[i].session_id.clone();
            self.set_selected(Some(id));
        }
    }

    /// Select the first filtered row, or clear selection when empty.
    fn select_first(&mut self) {
        let next = self
            .filtered
            .first()
            .map(|&i| self.sessions[i].session_id.clone());
        self.set_selected(next);
    }

    /// Move the selection by `delta` rows, clamped to the filtered bounds.
    ///
    /// The other half of the match-gap nudge's trigger, alongside the query funnel:
    /// opening another session is the second way a content hit can turn out to have
    /// nothing to mark. It is asked HERE rather than in
    /// [`set_selected`](Self::set_selected) — the setter every arming shares —
    /// because a RELOAD reaches that setter too when the selected row vanishes from
    /// disk, and a background reload may not write a keypress-scoped surface.
    pub fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            self.set_selected(None);
            return;
        }
        let cur = self.selected_pos().unwrap_or(0) as isize;
        let last = self.filtered.len() as isize - 1;
        let next = (cur + delta).clamp(0, last) as usize;
        self.select_pos(next);
        self.note_match_outside_preview();
    }

    /// Move the list selection one mouse-wheel notch (`up = true` toward the
    /// top), reusing the clamped [`move_selection`](Self::move_selection).
    pub fn list_wheel(&mut self, up: bool) {
        let step = if up {
            -LIST_WHEEL_STEP
        } else {
            LIST_WHEEL_STEP
        };
        self.move_selection(step);
    }

    // --- query / mode / scope ---------------------------------------------

    /// The live query TEXT — the one line of
    /// [`query_input`](Self::query_input).
    ///
    /// The read seam for everything outside this module, so no caller has to know
    /// the query is a widget. It borrows all of `&self`, which is exactly why the
    /// `&mut self` mutators below reach for the FIELD PATH
    /// `self.query_input.lines()[0]` instead: `self.index.set_query(self.query())`
    /// would hold a whole-`self` borrow across a `&mut self.index` one and not
    /// compile.
    ///
    /// Reading line 0 alone is safe because of the SINGLE-LINE invariant
    /// documented on the field, not in spite of it.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query_input.lines()[0]
    }

    /// Where the caret sits in [`query`](Self::query), counted in CHARACTERS from
    /// the head of the line — the widget's own unit, never a byte offset.
    ///
    /// Test-only since the edit helpers read the caret off the widget themselves:
    /// the renderer draws the widget directly, so no runtime path asks for it.
    #[cfg(test)]
    #[must_use]
    pub fn query_caret(&self) -> usize {
        self.query_input.cursor().1
    }

    /// Move the query's caret one character toward the tail (`forward`, `→`) or
    /// the head (`←`); a move past either end of the line does nothing.
    ///
    /// Deliberately NOT routed through
    /// [`apply_query_change`](Self::apply_query_change): the text the filter reads
    /// has not changed, and that funnel would still re-arm the preview's match jump
    /// and forget the parked match line — moving the reader's pane on a key that
    /// edits nothing.
    pub fn move_query_caret(&mut self, forward: bool) {
        input_move_caret(&mut self.query_input, forward, false);
    }

    /// Move the query's caret one WORD toward the tail (`forward`) or the head —
    /// the board's word hop (`Alt-←/→`, `Alt-b/f`, `Ctrl-←/→`).
    ///
    /// The widget's own [`CursorMove::WordForward`] / [`CursorMove::WordBack`], so
    /// a hop lands where the reply box's does: on the START of the next word going
    /// forward, at punctuation as well as at spaces. A hop past either end does
    /// nothing, and it skips the query funnel for the reason
    /// [`move_query_caret`](Self::move_query_caret) gives.
    pub fn move_query_caret_by_word(&mut self, forward: bool) {
        input_move_caret(&mut self.query_input, forward, true);
    }

    /// Re-apply everything that depends on the query TEXT: the matcher's pattern,
    /// the pending preview match jump, the filtered list, and the report of a hit
    /// with nothing to mark.
    ///
    /// The ONE funnel every query mutator below goes through, so a future one
    /// cannot forget the jump (or the pattern rebuild) at a fourth call site.
    /// Callers own the edit to [`query`](Self::query) itself and call this after.
    ///
    /// The nudge goes LAST, after the re-filter has settled which row is selected:
    /// it is a statement about the previewed session, and a query keystroke can
    /// move the preview to another one.
    fn apply_query_change(&mut self) {
        // FIELD PATH, not the `query()` accessor: that borrows all of `self` and
        // cannot be held across the `&mut self.index` this line needs.
        self.index.set_query(&self.query_input.lines()[0]);
        // While finding the marks come from the find's text, not this query, so a
        // re-apply that keeps the previewed transcript (`Tab`'s mode toggle) must
        // not drop the place the user stepped to. A re-filter that moves the
        // selection arms the jump itself, through `set_selected`.
        if !self.is_finding() {
            self.request_preview_match_jump();
        }
        self.reapply_preserving_selection();
        self.note_match_outside_preview();
    }

    /// Insert a character at the query's caret and re-filter (type-to-search).
    pub fn push_query_char(&mut self, c: char) {
        if input_insert_char(&mut self.query_input, c) {
            self.apply_query_change();
        }
    }

    /// Insert a whole STRING at the query's caret and re-filter ONCE — the
    /// terminal-paste sibling of [`push_query_char`](Self::push_query_char).
    ///
    /// A paste arrives as one `Event::Paste`, so it re-filters once for the whole
    /// text rather than once per character; `set_query` rebuilds the pattern and the
    /// per-atom finders on each call, so looping `push_query_char` would pay that
    /// rebuild N times for a single user action. An empty string is a no-op (no
    /// pointless re-filter).
    ///
    /// The caller owns the SHAPE of `text` — the query is a single line, so
    /// `update::flatten_for_query` has already turned any newline into a space
    /// before this is reached. That matters more now than it did against a
    /// `String`: [`TextArea::insert_str`] SPLITS on `\n` and `\r\n`, so an
    /// unflattened newline would open a second line that the filter cannot see
    /// and the one-row search line cannot draw.
    ///
    /// The whole string goes in as ONE edit, so it is also ONE undo-history entry
    /// — a single `undo()` reverses an entire pasted query.
    pub fn push_query_str(&mut self, text: &str) {
        // `insert_str` reports whether anything was inserted; an empty string is a
        // no-op, so there is no pointless re-filter.
        if input_insert_str(&mut self.query_input, text) {
            self.apply_query_change();
        }
    }

    /// Delete the query character before the caret and re-filter.
    ///
    /// [`TextArea::delete_char`] deletes BACKWARD from the caret and reports
    /// whether anything went — so a caret at the head of the line, an empty query
    /// included, re-filters not at all.
    pub fn pop_query_char(&mut self) {
        if input_delete_char(&mut self.query_input) {
            self.apply_query_change();
        }
    }

    /// Delete the search ATOM before the caret and re-filter ONCE — the
    /// word-delete sibling of [`pop_query_char`](Self::pop_query_char).
    ///
    /// The boundary is [`search::last_atom_start`] of the text BEFORE the caret,
    /// which mirrors the splitter the filter itself uses, so one press removes
    /// exactly what the user sees as one word of the query. Everything after the
    /// caret survives, and the caret stays where the cut closed. Cutting in ONE
    /// step rather than looping `pop_query_char` is the same economy
    /// [`push_query_str`](Self::push_query_str) documents: `set_query` rebuilds the
    /// pattern and the per-atom finders on every call, and this is ONE user
    /// action, so it pays that rebuild once instead of once per deleted character.
    ///
    /// Nothing to remove (a caret at the head of the line, an empty query
    /// included) returns without re-filtering at all — a no-op keypress must not
    /// move the preview or the selection.
    ///
    /// The line is REBUILT rather than edited in place from a caret parked on the
    /// boundary, and the rebuild itself is what puts the caret back: clear, insert
    /// the TAIL, move to the line's head, insert the surviving HEAD — the widget
    /// leaves the caret right after what it inserted, which is the boundary. The
    /// obvious shape (jump to the boundary, delete forward to the caret) cannot be
    /// made correct at every length: [`ratatui_textarea::CursorMove::Jump`]
    /// addresses a column as a `u16` and CLAMPS to it, so every boundary past
    /// 65_535 characters is UNREACHABLE and the caret parks SHORT of it — from
    /// there a forward delete runs over the atoms in between and takes many of them
    /// in one press, and a caret restored by a jump lands short of the cut. That
    /// length is reachable in practice rather than theoretical: every paste adds
    /// to the query and `update`'s paste cap is 4096 characters, so a run of
    /// maximal pastes crosses the ceiling. [`TextArea::clear`], `insert_str` and
    /// `CursorMove::Head` (column 0) all count in `usize`, so the rebuild — caret
    /// included — is exact at EVERY length.
    ///
    /// What that exactness costs is up to THREE undo-history entries per press
    /// (the clear and the two re-inserts; an empty tail or head records none) and
    /// one pass over the surviving text. Both are per-PRESS constants, which is the
    /// economy that matters here; looping [`pop_query_char`](Self::pop_query_char)
    /// would cost one history entry AND one pattern rebuild per CHARACTER, and
    /// stepping the caret back with `CursorMove::Back` one widget pass per
    /// character stepped over.
    pub fn pop_query_word(&mut self) {
        if input_delete_atom(&mut self.query_input) {
            self.apply_query_change();
        }
    }

    /// Empty the query and re-filter ONCE (`Esc` on the board while a query is
    /// typed). Already-empty returns without re-filtering, so a no-op keypress
    /// cannot move the preview or the selection. Selection follows the session id
    /// through the shared funnel, like every other query edit.
    pub fn clear_query(&mut self) {
        if input_clear(&mut self.query_input) {
            self.apply_query_change();
        }
    }

    // --- preview find bar ---------------------------------------------------

    /// Whether the preview's find bar is open.
    #[must_use]
    pub fn is_finding(&self) -> bool {
        self.find.is_some()
    }

    /// Open the find bar over an empty input (a no-op while it is open).
    ///
    /// INVARIANT: the bar is open only while its pane draws it — the preview is
    /// shown and no draft card replaces the transcript. A draft card has nothing
    /// to search and the view draws no bar over it, so typed text would land in an
    /// input nobody can see: while `draft` is set (the card outlives its editor
    /// during a background launch, [`dispatch_draft`](Self::dispatch_draft)) this
    /// does nothing, as on any surface that has no target for the key. The other
    /// side is held by [`set_pane_layout`](Self::set_pane_layout) and
    /// [`open_compose`](Self::open_compose), which close the bar.
    ///
    /// Brings a hidden preview back at [`PaneLayout::Even`], as
    /// [`open_compose`](Self::open_compose) does: the bar is drawn on the pane's
    /// border, so it must not open on a pane that is not there. It does NOT leave
    /// the subagent view — the bar searches whatever the pane shows.
    pub fn open_find(&mut self) {
        if self.find.is_some() || self.draft.is_some() {
            return;
        }
        if !self.pane_layout.shows_preview() {
            self.set_pane_layout(PaneLayout::Even);
        }
        self.find = Some(FindBar {
            input: new_query_input(),
            marker: SearchIndex::new(),
        });
    }

    /// Close the find bar, so the next frame marks by the board query again.
    ///
    /// Clears the parked match line: an index into the find's marks means nothing
    /// under the board query's. Closing a bar that is not open does nothing.
    pub fn close_find(&mut self) {
        if self.find.take().is_some() {
            self.preview_match_line = None;
        }
    }

    /// Re-apply what depends on the find TEXT: the compiled atoms, the parked
    /// match line and the pending jump.
    ///
    /// The find's counterpart of [`apply_query_change`](Self::apply_query_change)
    /// and deliberately NOT a caller of it: no re-filter, no selection move, no
    /// "match outside the preview" nudge. The jump is armed DIRECTLY rather than
    /// through the mode-gated `request_preview_match_jump`, because a find edit
    /// is a question about the open transcript in either search mode.
    fn apply_find_change(&mut self) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        find.marker.set_query(&find.input.lines()[0]);
        self.preview_match_line = None;
        self.preview_match_jump = true;
    }

    /// Insert a character at the find caret. No-op while the bar is closed.
    pub fn push_find_char(&mut self, c: char) {
        if self
            .find
            .as_mut()
            .is_some_and(|f| input_insert_char(&mut f.input, c))
        {
            self.apply_find_change();
        }
    }

    /// Insert a whole string at the find caret as ONE edit (a terminal paste).
    /// The caller flattens newlines first, as for the board query.
    pub fn push_find_str(&mut self, text: &str) {
        if self
            .find
            .as_mut()
            .is_some_and(|f| input_insert_str(&mut f.input, text))
        {
            self.apply_find_change();
        }
    }

    /// Delete the find character before the caret.
    pub fn pop_find_char(&mut self) {
        if self
            .find
            .as_mut()
            .is_some_and(|f| input_delete_char(&mut f.input))
        {
            self.apply_find_change();
        }
    }

    /// Delete the search ATOM before the find caret, by the board query's rule.
    pub fn pop_find_word(&mut self) {
        if self
            .find
            .as_mut()
            .is_some_and(|f| input_delete_atom(&mut f.input))
        {
            self.apply_find_change();
        }
    }

    /// Move the find caret one character; never a text change.
    pub fn move_find_caret(&mut self, forward: bool) {
        if let Some(find) = self.find.as_mut() {
            input_move_caret(&mut find.input, forward, false);
        }
    }

    /// Move the find caret one word; never a text change.
    pub fn move_find_caret_by_word(&mut self, forward: bool) {
        if let Some(find) = self.find.as_mut() {
            input_move_caret(&mut find.input, forward, true);
        }
    }

    /// Toggle name-only vs. name+content search and re-filter.
    ///
    /// Goes through the query funnel rather than straight to the re-filter: the
    /// query TEXT does not move, but the same text now matches a different haystack,
    /// which is a query change in every way the rest of the board cares about. The
    /// funnel is what carries the two things a bare re-filter forgets — the pane's
    /// jump onto a match the widened search just admitted (mode-gated at the arming
    /// site, so widening arms it and narrowing does not), and the report of a hit
    /// with nothing to mark. Re-setting the pattern with unchanged text is idempotent
    /// and costs one compile of a query-length string, which is what taking the ONE
    /// funnel is worth: a future query-dependent step cannot be forgotten here.
    pub fn toggle_search_mode(&mut self) {
        self.search_mode = self.index.toggle_mode();
        self.apply_query_change();
    }

    /// Advance one step along [`Scope::toggled`] — current folder <-> project,
    /// or the full three-stop cycle when
    /// [`all_scope_enabled`](Self::all_scope_enabled) — and re-filter
    /// (recomputes the scope membership set, which is what canonicalizes paths).
    pub fn toggle_scope(&mut self) {
        self.scope = self.scope.toggled(self.all_scope_enabled);
        self.recompute_scope();
        self.reapply_preserving_selection();
    }

    // --- fork-lineage fold toggle -----------------------------------------

    /// Expand the selected row's fork lineage, bringing back the members its head
    /// stands for.
    ///
    /// A no-op unless the selection is a head that is CURRENTLY hiding something.
    /// `hidden` carries an entry only for such a head (see [`lineage::fold`]), so
    /// asking it settles every other case at once: a rootless row, a lone
    /// session, an already-expanded lineage and an empty list all fall through
    /// without disturbing the list.
    pub fn expand_selected(&mut self) {
        let Some(index) = self.selected_index() else {
            return;
        };
        if !self.hidden.contains_key(&index) {
            return;
        }
        let Some(key) = lineage::lineage_key(&self.sessions[index]) else {
            return;
        };
        self.folded_lineages.remove(&key);
        self.reapply_preserving_selection();
    }

    /// Collapse the selected row's fork lineage back to its single head.
    ///
    /// A no-op when the selection has no lineage, or when the lineage has nothing
    /// to hide — a lone session, or one already folded, since either way only one
    /// of its members is on screen to begin with.
    pub fn collapse_selected(&mut self) {
        let Some(key) = self.selected_lineage() else {
            return;
        };
        let members = self.visible_lineage_members(&key);
        if members.len() < 2 {
            return;
        }
        let head = lineage::head_of(&self.sessions, &members);
        // Retarget FIRST — this ordering is the correctness of the whole method.
        // Collapsing drops every non-head member from `filtered`, so a selection
        // still pointing at a CHILD would be a selection on a row that no longer
        // exists, and `restore_selection` would clamp it to whatever unrelated row
        // inherited that position. Moving to the head while the children are still
        // visible means the row we are standing on is one the fold is guaranteed
        // to keep, and the user's place can never be lost as a side effect.
        self.set_selected(Some(self.sessions[head].session_id.clone()));
        self.folded_lineages.insert(key);
        self.reapply_preserving_selection();
    }

    /// Fold EVERY lineage the store holds, as a user who pressed `Ctrl-X z` on each
    /// would have. Tests only: the board's default is every lineage open, so a
    /// fixture that needs the `(+N)` shape has to ask for it.
    #[cfg(test)]
    pub(crate) fn fold_every_lineage(&mut self) {
        self.folded_lineages = self
            .sessions
            .iter()
            .filter_map(lineage::lineage_key)
            .collect();
        self.reapply_preserving_selection();
    }

    /// Fold the selected row's lineage if it is open, open it if the row is a
    /// folded `(+N)` head, and otherwise do nothing — the `Ctrl-X z` chord verb.
    pub fn toggle_selected_lineage(&mut self) {
        let folded_head = self
            .selected_index()
            .is_some_and(|index| self.hidden.contains_key(&index));
        let visible_members = self
            .selected_lineage()
            .map_or(0, |key| self.visible_lineage_members(&key).len());
        match lineage_toggle(folded_head, visible_members) {
            LineageToggle::Collapse => self.collapse_selected(),
            LineageToggle::Expand => self.expand_selected(),
            LineageToggle::Nothing => {}
        }
    }

    // --- hide (soft delete) ------------------------------------------------

    /// Toggle the SELECTED session's membership in the persisted hidden set, then
    /// re-filter the board and persist the change.
    ///
    /// Hiding a row while [`show_hidden`](Self::show_hidden) is off drops it from
    /// the visible list; the selection then clamps to the nearest surviving row
    /// (via [`reapply_preserving_selection`](Self::reapply_preserving_selection),
    /// the same clamp a vanished reload id takes). A hidden row is DELIBERATELY
    /// NOT auto-revealed — contrast the fold's
    /// [`reveal_hidden`](Self::reveal_hidden), which re-opens a merely-folded row:
    /// a soft-hidden row is meant to stay off the board. Un-hiding (toggling an
    /// already-hidden id) puts it back on the next re-filter.
    ///
    /// What the board SHOWS decides the reach ([`hide_choice`](Self::hide_choice)):
    ///
    /// - From a row that visibly stands for others — a folded `(+N)` head, or an
    ///   expanded head with `↳` rows beneath it — the row and the members it
    ///   stands for on screen flip together. The row leaves whole, and nothing on
    ///   the board re-heads into its place. Members off the board stay exactly as
    ///   they are: those the query filtered out, those outside the scope, and,
    ///   with show-hidden off, those an earlier hide removed.
    /// - Any other row flips that session alone: a `↳` row, or a head whose other
    ///   members are off the board (filtered out by the query, already hidden with
    ///   show-hidden off, out of scope). Nothing visible could re-head, so this
    ///   silent verb, with no confirm, reaches no row the user cannot see.
    ///
    /// Both pivot on the selected id through [`delete::toggle_hidden`], so
    /// un-hiding from such a head (show-hidden on, where hidden members take part
    /// in the fold) exposes every member it stands for, one hidden on its own
    /// included — an accepted side effect.
    ///
    /// A no-op when nothing is selected. Wired to the `Ctrl-X x` soft-hide chord.
    pub fn toggle_hidden_selected(&mut self) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let members = self.hide_choice().unwrap_or_else(|| vec![id.clone()]);
        let delta = delete::toggle_hidden(&self.hidden_ids, &members, &id);
        self.persist_hidden(&delta);
        self.reapply_preserving_selection();
    }

    /// Toggle whether user-hidden sessions are revealed inline, then re-filter.
    ///
    /// Turning it ON brings the hidden rows back (the view draws them dimmed and
    /// marked); turning it OFF drops them again. The selection is preserved by id
    /// and clamped if it left the newly-recomputed visible set. Pure visibility —
    /// nothing is persisted, since the toggle is a transient view state, not a
    /// stored preference. Wired to the `Ctrl-X h` show-hidden chord.
    pub fn toggle_show_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.reapply_preserving_selection();
    }

    /// Save one hide keystroke's `delta` to snapback's own state dir, then adopt
    /// what disk holds afterwards as [`hidden_ids`](Self::hidden_ids).
    ///
    /// The save merges `delta` alone into the file under a lock
    /// ([`hidden::save_hidden`]), so it keeps every hide another snapback window
    /// saved since this one last read, and adopting the result brings those onto
    /// this board too.
    ///
    /// FAIL-SOFT: a failed save still applies `delta` to this board, so the
    /// keypress does what the user saw, and reports the error on the status line.
    /// Disk stays the source of truth, so the next store reload reverts that
    /// unsaved change.
    fn persist_hidden(&mut self, delta: &hidden::HideDelta) {
        match hidden::save_hidden(&self.state_dir(), delta) {
            Ok(on_disk) => self.hidden_ids = on_disk,
            Err(err) => {
                delta.apply_to(&mut self.hidden_ids);
                self.set_status(format!("{HIDDEN_SAVE_ERROR_PREFIX}: {err}"));
            }
        }
    }

    /// The dir this board reads its hidden set from and saves it to:
    /// [`config::state_dir`], resolved on every call rather than cached, so a
    /// `SNAPBACK_CONFIG_DIR` a test sets is honored. Under test, a dir pinned by
    /// [`set_state_dir`](Self::set_state_dir) answers instead.
    pub(crate) fn state_dir(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(dir) = &self.state_dir_pin {
            return dir.clone();
        }
        config::state_dir()
    }

    // --- pane layout -----------------------------------------------------------

    /// How the body is divided right now — see [`PaneLayout`].
    #[must_use]
    pub fn pane_layout(&self) -> PaneLayout {
        self.pane_layout
    }

    /// Step the layout one stop along the ladder (`Shift-→` toward the list when
    /// `toward_list`, `Shift-←` toward the preview otherwise). A press at either
    /// end changes nothing, because [`PaneLayout::stepped`] saturates there.
    pub fn step_pane_layout(&mut self, toward_list: bool) {
        self.set_pane_layout(self.pane_layout.stepped(toward_list));
    }

    /// The ONE writer of [`pane_layout`](Self::pane_layout), so every route into a
    /// new layout — a `Shift`-arrow step, [`open_compose`](Self::open_compose)
    /// bringing a hidden preview back — leaves the preview in the same state. What
    /// a change owes the preview depends only on whether the pane was on screen
    /// before and after it:
    ///
    /// * **Coming back from [`PaneLayout::ListOnly`]** re-anchors to the NEWEST
    ///   turn, exactly as a fresh selection opens. The pane was not on screen, so
    ///   there is no reading position to keep, and nothing remembers the one from
    ///   before it was hidden.
    /// * **On screen both before and after** — a width change — keeps the reader's
    ///   place: the top visible line is noted now and put back at the top by the
    ///   next render, at the new width ([`preview_anchor_line`](Self::preview_anchor_line)).
    /// * **Going to [`PaneLayout::ListOnly`]** owes the preview nothing; the frame
    ///   that no longer draws it drops anything pending (`view::render_body`).
    ///
    /// Setting the layout it already has is a no-op, which is how a press past
    /// either end of the ladder stays one.
    pub fn set_pane_layout(&mut self, next: PaneLayout) {
        let previous = self.pane_layout;
        if previous == next {
            return;
        }
        self.pane_layout = next;
        if !next.shows_preview() {
            self.close_find();
        }
        if !previous.shows_preview() {
            self.preview_anchor_line = None;
            self.preview_follow_bottom = true;
            self.preview_scroll = 0;
        } else if next.shows_preview() {
            self.note_preview_anchor();
        }
    }

    /// Note the logical line at the top of the preview, for the next render to put
    /// back there at the pane's new width — or clear the note when there is no
    /// position of the READER's to keep.
    ///
    /// Read off the width-scoped cache the last frame was DRAWN from: `preview_width`
    /// is that frame's width and `preview_scroll` its resolved offset, so the one
    /// question left is which line holds that row, and `view::line_at_row` is the
    /// one place that question is answered — the same binary search the windowed
    /// draw starts its window with, so the noted line IS the one that was painted
    /// at the top. An offset scrolled into an in-flight reply's echo turns, past the
    /// transcript, answers one past its last line, whose start row is where the
    /// echo begins — so that position survives too.
    ///
    /// Nothing is noted for a pane that follows the newest turn (it stays pinned
    /// there at any width) or before the pane has ever been drawn (there is no
    /// position yet).
    fn note_preview_anchor(&mut self) {
        self.preview_anchor_line = None;
        if self.preview_follow_bottom {
            return;
        }
        let Some(entry) = self.peek_preview() else {
            return;
        };
        let top_row = usize::try_from(self.preview_scroll).unwrap_or(usize::MAX);
        self.preview_anchor_line = Some(view::line_at_row(&entry.row_prefix, top_row));
    }

    /// Consume the pending reading-position anchor: `Some` at most once per layout
    /// step.
    ///
    /// Taken by EVERY frame, acted on or not — the rule
    /// [`take_preview_match_jump`](Self::take_preview_match_jump) states for its own
    /// one-shot, and for the same reason: a request describes the pane at the moment
    /// of a keypress, and the board draws before it reads the next key.
    pub fn take_preview_anchor(&mut self) -> Option<usize> {
        self.preview_anchor_line.take()
    }

    /// Open or close the key-map modal (`F1`, `Ctrl-X ?`, `Ctrl+Shift+/`). Closing forgets the
    /// scroll, so every opening starts at the top.
    pub fn toggle_key_map(&mut self) {
        self.show_key_map = !self.show_key_map;
        self.key_map_scroll = 0;
    }

    /// Move the key-map modal by `rows` (negative = up), saturating at zero; the
    /// render clamps the far end against the real viewport.
    pub fn scroll_key_map(&mut self, rows: isize) {
        self.key_map_scroll = self.key_map_scroll.saturating_add_signed(rows);
    }

    // --- preview scroll ----------------------------------------------------

    /// Move the preview by `rows` (positive = down/toward newer). Any explicit
    /// scroll drops follow-bottom and sets a concrete offset; the view clamps it
    /// to `[0, max_offset]` on the next render. Saturating so it can never
    /// underflow below zero or overflow `u32`.
    ///
    /// The sum is taken in `i64`, which is the narrowest signed width that can
    /// hold every input pair: the offset spans `0..=u32::MAX` and the delta spans
    /// `i32::MIN..=i32::MAX`, so `|offset + rows| < 2^33`. `i32` — what this used
    /// while the offset was a `u16` — can no longer even represent `u32::MAX`, so
    /// widening the FIELD without widening this arithmetic would have moved the
    /// wrap one line down rather than removing it.
    ///
    /// The ONE funnel for every scroll that moves by a delta — `PgUp`/`PgDn`,
    /// `Ctrl-U`/`Ctrl-D`, the mouse wheel and a held drag's autoscroll
    /// ([`autoscroll_preview_selection`](Self::autoscroll_preview_selection), which
    /// clamps its delta first and skips the call when that leaves nothing to move)
    /// — so the release is stated once, for
    /// every one of them, and in ONE direction: down is a position like any other,
    /// not a request to keep following whatever lands next. `End` is how a reader
    /// asks for that, and it costs one key
    /// ([`preview_follow_bottom`](Self::preview_follow_bottom) owns the argument).
    fn preview_scroll_by(&mut self, rows: i32) {
        self.preview_follow_bottom = false;
        let next = i64::from(self.preview_scroll) + i64::from(rows);
        self.preview_scroll = u32::try_from(next.max(0)).unwrap_or(u32::MAX);
    }

    /// The page size for page/quarter-page scrolling: the last known viewport
    /// height, at least one row so a page always makes progress.
    fn preview_page(&self) -> u16 {
        self.preview_viewport_h.max(1)
    }

    /// Scroll the preview up one page (`PgUp`).
    pub fn preview_page_up(&mut self) {
        self.preview_scroll_by(-i32::from(self.preview_page()));
    }

    /// Scroll the preview down one page (`PgDn`).
    pub fn preview_page_down(&mut self) {
        self.preview_scroll_by(i32::from(self.preview_page()));
    }

    /// Scroll the preview up a quarter page (`Ctrl-U`).
    pub fn preview_half_up(&mut self) {
        self.preview_scroll_by(-i32::from((self.preview_page() / 4).max(1)));
    }

    /// Scroll the preview down a quarter page (`Ctrl-D`).
    pub fn preview_half_down(&mut self) {
        self.preview_scroll_by(i32::from((self.preview_page() / 4).max(1)));
    }

    /// Jump the preview to the top (`Home`); drops follow-bottom.
    pub fn preview_top(&mut self) {
        self.preview_follow_bottom = false;
        self.preview_scroll = 0;
    }

    /// Jump the preview to the bottom (`End`); re-enables follow-bottom so the
    /// view pins the offset to the newest turn.
    pub fn preview_bottom(&mut self) {
        self.preview_follow_bottom = true;
    }

    // --- preview match jump ------------------------------------------------

    /// Ask the next preview render to scroll the transcript onto a search match.
    ///
    /// The AUTOMATIC half of the jump, and the only place its mode gate lives:
    /// autoscrolling is [`SearchMode::NameAndContent`]'s alone, or the find bar's,
    /// whose edit is a question about the open transcript in either mode and so
    /// arms the jump itself ([`apply_find_change`](Self::apply_find_change)). The
    /// find arm here covers a selection change while the bar is open, never a
    /// board-query re-apply, which leaves the previewed transcript where it was
    /// ([`apply_query_change`](Self::apply_query_change)). The other transcript
    /// switch the bar can see, the subagent view opening or stepping, arms the
    /// flag itself in [`open_subagent_view`](Self::open_subagent_view) rather than
    /// through here, so it too skips the mode gate. In name-only mode
    /// a hit IS its label — the row the user is already looking at is marked, and
    /// nothing about the transcript was asked for — so moving the pane there would
    /// answer a question nobody put. Marking stays on in BOTH modes (it costs no
    /// movement), and the explicit `Shift-Up`/`Shift-Down` step
    /// ([`preview_match_step`](Self::preview_match_step)) works in both too, since
    /// a keypress IS the question.
    ///
    /// Clears the parked line: an index into one (transcript, query) means nothing
    /// under another, so the next jump starts from the last match again.
    fn request_preview_match_jump(&mut self) {
        self.preview_match_line = None;
        if self.search_mode == SearchMode::NameAndContent || self.is_finding() {
            self.preview_match_jump = true;
        }
    }

    /// Consume the pending match jump: `true` at most once per request.
    ///
    /// The view takes it whether or not it can act on it — a draft card is showing,
    /// nothing is selected, the transcript has no match left — so a request is
    /// DROPPED rather than deferred onto an unrelated later frame. Every path out of
    /// `view::render_preview` therefore takes it, and the frame that skips that
    /// function entirely (the 1:0 [`PaneLayout::ListOnly`] layout hid the pane)
    /// takes it in `view::render_body` instead: a request describes the pane at the
    /// moment of a keypress, and the board draws before it reads the next key, so a
    /// frame that cannot act on one is the end of it.
    pub fn take_preview_match_jump(&mut self) -> bool {
        std::mem::take(&mut self.preview_match_jump)
    }

    /// The pane's CURRENT match map — the cached one, and only while it describes
    /// the active mark source ([`mark_key`](Self::mark_key)) and holds at least
    /// one match.
    ///
    /// Read without rendering: the board draws before every `recv`, so the entry
    /// is already warm for the selection, the query and the pane's width by the
    /// time a keypress arrives. Two things it must refuse, because the cache
    /// outlives both and a stale `true` here binds a key to nothing the user can
    /// see: a map whose `matches_key` has moved on, and a pane that is not being
    /// drawn at all (the 1:0 [`PaneLayout::ListOnly`] layout hides it without
    /// clearing the cache). The subagent view is never marked by the BOARD query,
    /// so under that source it has none; the find bar marks it.
    fn current_preview_matches(&self) -> Option<&HashMap<usize, HashSet<usize>>> {
        if !self.pane_layout.shows_preview() {
            return None;
        }
        let entry = self.peek_preview()?;
        let (source, text) = self.mark_key();
        (entry.matches_key.is(source, text) && !entry.matches.is_empty()).then_some(&entry.matches)
    }

    /// The ACTIVE mark source and its text: the find bar's while it is open,
    /// otherwise the board query's. The key a [`CachedPreview`]'s map must carry
    /// to be the one on screen.
    fn mark_key(&self) -> (MarkSource, &str) {
        match &self.find {
            Some(find) => (MarkSource::Find, &find.input.lines()[0]),
            None => (MarkSource::Board, &self.query_input.lines()[0]),
        }
    }

    /// Whether there is anything for `Shift-Up`/`Shift-Down` to move between,
    /// under the active mark source.
    ///
    /// The keybinding's gate: with nothing to navigate, those keys FALL THROUGH to
    /// plain selection movement, so a board with no query behaves exactly as it
    /// did before this key existed (see [`crate::tui::update::key_to_action`]).
    #[must_use]
    pub fn has_preview_matches(&self) -> bool {
        self.current_preview_matches().is_some()
    }

    /// The matched preview line indices, ascending.
    ///
    /// Built only on an actual step, never on the per-keystroke gate above.
    fn matched_preview_lines(&self) -> Vec<usize> {
        let mut lines: Vec<usize> = self
            .current_preview_matches()
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        lines.sort_unstable();
        lines
    }

    /// The matched line the next jump should bring into view: the parked one while
    /// it is still a match, else the LAST (most recent) one.
    ///
    /// Newest-first because the transcript is read newest-first: the pane already
    /// bottom-anchors, so the match nearest that anchor is the one the user is
    /// closest to. A stale parked index (a reload re-rendered the transcript under
    /// it) simply is not a key here and falls back to the last match.
    pub(crate) fn preview_match_target(&self) -> Option<usize> {
        let matches = self.current_preview_matches()?;
        match self.preview_match_line {
            Some(line) if matches.contains_key(&line) => Some(line),
            _ => matches.keys().copied().max(),
        }
    }

    /// Step to the next (`forward`) or previous matched LINE and ask for a jump.
    ///
    /// Between matched LINES, not between every textual occurrence: a line can
    /// carry several marked runs (see [`CachedPreview::matches`]) and they are one
    /// stop, because a stop is a place to LOOK and a line is what the jump can
    /// scroll to. Clamped at both ends rather than wrapping — a step past the last
    /// match re-centers on it, which is what makes the key useful again after the
    /// user has scrolled away by hand.
    pub fn preview_match_step(&mut self, forward: bool) {
        let lines = self.matched_preview_lines();
        let Some(next) = step_match_line(&lines, self.preview_match_line, forward) else {
            return;
        };
        self.preview_match_line = Some(next);
        // NOT `request_preview_match_jump`: this is the EXPLICIT half, so it is
        // neither mode-gated nor allowed to clear the line it just chose.
        self.preview_match_jump = true;
    }

    /// Scroll the preview one mouse-wheel notch (`up = true` toward older turns).
    /// Reuses the saturating clamp in [`preview_scroll_by`](Self::preview_scroll_by),
    /// so rapid notches neither underflow below zero nor overflow `u32`.
    pub fn preview_wheel(&mut self, up: bool) {
        let step = if up {
            -PREVIEW_WHEEL_STEP
        } else {
            PREVIEW_WHEEL_STEP
        };
        self.preview_scroll_by(step);
    }

    // --- preview text selection (mouse drag → clipboard) --------------------

    /// The content cell drawn at screen cell `pos` of `transcript` right now —
    /// `pos` clamped into the rect, then converted through
    /// [`preview_scroll`](Self::preview_scroll), which is the offset the last frame
    /// RESOLVED (the render writes it back) or the one the autoscroll just clamped,
    /// never a raw request past the end.
    fn content_under(&self, pos: Position, transcript: Rect) -> ContentPos {
        content_at(
            clamp_to_rect(pos, transcript),
            transcript,
            self.preview_scroll,
        )
    }

    /// Begin a left-button press inside the preview transcript at screen cell
    /// `pos` (the caller has already gated `pos` on `transcript` —
    /// `update::press_starts_selection`, over `view::preview_transcript_rect`),
    /// anchoring it to the CONTENT cell drawn there. Clears any prior selection so
    /// a fresh click deselects like a terminal; the selection only MATERIALIZES once
    /// the pointer drags off this cell (see
    /// [`extend_preview_selection`](Self::extend_preview_selection)).
    pub fn begin_preview_press(&mut self, pos: Position, transcript: Rect) {
        self.preview_selection = None;
        self.preview_press = Some(self.content_under(pos, transcript));
        self.preview_pointer = Some(HeldPointer::at(pos));
    }

    /// Move the held pointer to `pointer` — its RAW screen position, past the
    /// transcript's edge included — and re-derive the selection's cursor from it.
    ///
    /// A no-op unless a press is active, so a drag that began anywhere but the
    /// transcript (the list, the banner, the preview's running list, a docked
    /// compose zone, nowhere) never selects. `transcript` is the SAME rect the
    /// press was gated on (`view::preview_transcript_rect`), passed in rather than
    /// stored so there is no second copy of it to drift. The pointer is kept unclamped (it is what the
    /// autoscroll reads), while the cursor is the content cell under it CLAMPED into
    /// that rect, so dragging past the pane's edge, or down over the compose zone,
    /// selects to the boundary row on screen — and the autoscroll carries that
    /// boundary on through the transcript. This only moves the pointer: it never
    /// scrolls, so how often the mouse reports a move cannot change the speed. It
    /// keeps the autoscroll's clock while the pointer stays past the edge and drops
    /// it, carry included, the moment the pointer is back inside the rect.
    pub fn extend_preview_selection(&mut self, pointer: Position, transcript: Rect) {
        let (Some(_), Some(held)) = (self.preview_press, self.preview_pointer) else {
            return;
        };
        let autoscroll = held
            .autoscroll
            .filter(|_| autoscroll_edge(pointer.y, transcript).is_some());
        self.preview_pointer = Some(HeldPointer {
            pos: pointer,
            autoscroll,
        });
        self.retarget_preview_cursor(transcript);
    }

    /// Put the selection's cursor on the content cell under the held pointer. A drag
    /// back onto the anchor cell de-materializes the selection (nothing is selected
    /// yet), so a jittery click still resolves as a link-open on release.
    fn retarget_preview_cursor(&mut self, transcript: Rect) {
        let (Some(anchor), Some(held)) = (self.preview_press, self.preview_pointer) else {
            return;
        };
        let cursor = self.content_under(held.pos, transcript);
        if cursor != anchor {
            // A real drag: a character selection from the press cell, and the
            // press no longer counts as a first click.
            self.last_click = None;
            self.preview_selection = Some(PreviewSelection {
                anchor,
                cursor,
                unit: SelectionUnit::Chars,
            });
        } else if !self
            .preview_selection
            .is_some_and(|s| s.unit == SelectionUnit::Word)
        {
            // Back on the anchor: nothing selected — except a double-click's word,
            // which a zero-length drag must not erase.
            self.preview_selection = None;
        }
    }

    /// One step of a held drag's AUTOSCROLL at instant `now`: while the button is
    /// held and the raw pointer sits above or below `transcript`, scroll the pane
    /// toward it by the rows the time since the last step owes ([`autoscroll_rows`])
    /// and re-derive the cursor from the pointer, so the selection keeps growing
    /// into rows that were never on screen.
    ///
    /// The run loop calls this after EVERY wake-up — each event, and each
    /// [`AUTOSCROLL_FRAME`] deadline [`autoscroll_due_in`](Self::autoscroll_due_in)
    /// sets while a drag is held past the edge — and it is the ONLY thing that
    /// scrolls a held drag:
    /// [`extend_preview_selection`](Self::extend_preview_selection) only moves the
    /// pointer, and the board tick does not step it. Each step pays out the time
    /// that really passed, so the speed is set by where the pointer IS and how long
    /// it stays there, never by how often the loop wakes or the mouse moves.
    ///
    /// The step that first finds the pointer past the edge only starts the clock;
    /// one that finds it inside the rect stops it and drops the carried part of a
    /// row, so leaving the rect again starts from nothing. That covers the RECT
    /// moving under a still pointer (a banner or a compose zone coming or going);
    /// the pointer moving back inside is dropped at once by
    /// [`extend_preview_selection`](Self::extend_preview_selection).
    ///
    /// The step is clamped here through `view::clamp_preview_offset` against the
    /// last frame's content height ([`preview_content_h`](Self::preview_content_h))
    /// — the SAME clamp the next frame applies — so the cursor is derived from the
    /// scroll that frame will actually show, never from one past the end. Nothing
    /// is written when the clamp leaves the pane where it was, so a drag held below
    /// a pane already at the bottom does not let go of the newest turn.
    pub fn autoscroll_preview_selection(&mut self, transcript: Rect, now: Instant) {
        let Some(held) = self.preview_pointer else {
            return;
        };
        let Some((direction, distance)) = autoscroll_edge(held.pos.y, transcript) else {
            self.preview_pointer = Some(HeldPointer::at(held.pos));
            return;
        };
        // Untimed (the pointer only just went past the edge): start the clock, owe nothing.
        let (rows, carry) = held.autoscroll.map_or((0, 0), |clock| {
            autoscroll_rows(
                now.saturating_duration_since(clock.paid_at),
                distance,
                self.preview_page(),
                clock.carry,
            )
        });
        self.preview_pointer = Some(HeldPointer {
            autoscroll: Some(AutoscrollClock {
                paid_at: now,
                carry,
            }),
            ..held
        });
        let requested = i64::from(self.preview_scroll) + i64::from(direction) * i64::from(rows);
        let next = view::clamp_preview_offset(
            false,
            u32::try_from(requested.max(0)).unwrap_or(u32::MAX),
            self.preview_content_h,
            transcript.height,
        );
        if next != self.preview_scroll {
            // Through the ONE funnel for a scroll by a delta: a scroll the reader
            // asked for by holding the drag there, so it lets go of the bottom anchor
            // like any other. Already clamped, so the funnel lands exactly on `next`;
            // the delta is at most a page, so it always fits.
            let delta = i64::from(next) - i64::from(self.preview_scroll);
            self.preview_scroll_by(i32::try_from(delta).unwrap_or(0));
        }
        self.retarget_preview_cursor(transcript);
    }

    /// How long from `now` until a held drag's next autoscroll step is due —
    /// [`AUTOSCROLL_FRAME`] after the last one, `ZERO` when that has passed or no
    /// step has timed the drag yet — or `None` when no drag is held past
    /// `transcript`'s edge. `None` is the idle answer, and the run loop then blocks
    /// for its next event with no deadline at all, exactly as it always has.
    ///
    /// Derived afresh on every call from the held pointer and the clock it carries
    /// ([`HeldPointer`]), never kept as a timer of its own, so no deadline can
    /// outlive the drag that set it. Pure: `now` is passed in.
    #[must_use]
    pub fn autoscroll_due_in(&self, transcript: Rect, now: Instant) -> Option<Duration> {
        let held = self.preview_pointer?;
        autoscroll_edge(held.pos.y, transcript)?;
        Some(held.autoscroll.map_or(Duration::ZERO, |clock| {
            AUTOSCROLL_FRAME.saturating_sub(now.saturating_duration_since(clock.paid_at))
        }))
    }

    /// The previous admitted press, for the pure double-click decision.
    #[must_use]
    pub fn last_click(&self) -> Option<ClickRecord> {
        self.last_click
    }

    /// Record an admitted press at `pos` at time `now` as the chain's latest click.
    pub fn note_click(&mut self, pos: Position, now: Instant) {
        self.last_click = Some(ClickRecord { pos, at: now });
    }

    /// A double-click at screen cell `pos` of `transcript`: select the word under
    /// that cell, anchored to the CONTENT cell drawn there like a press is. Holds
    /// the press too, so the release reads the selection through the same path a
    /// drag's does (`take_preview_press` -> `has_preview_selection` ->
    /// `view::preview_selection_copy`).
    pub fn begin_word_selection(&mut self, pos: Position, transcript: Rect) {
        let at = self.content_under(pos, transcript);
        self.preview_selection = Some(PreviewSelection {
            anchor: at,
            cursor: at,
            unit: SelectionUnit::Word,
        });
        self.preview_press = Some(at);
        self.preview_pointer = Some(HeldPointer::at(pos));
    }

    /// Take the active press on button-up (or on the move that stands in for a
    /// lost one), ending the held gesture — and with it the autoscroll, its clock
    /// and carry included. `Some(at)` is the CONTENT cell the button went down on,
    /// letting the caller resolve a no-drag click (open the link drawn there)
    /// versus a completed drag (copy the selection). Leaves the selection itself
    /// intact so a finished drag stays highlighted.
    pub fn take_preview_press(&mut self) -> Option<ContentPos> {
        self.preview_pointer = None;
        self.preview_press.take()
    }

    /// Whether a materialized (dragged) selection is currently held.
    #[must_use]
    pub fn has_preview_selection(&self) -> bool {
        self.preview_selection.is_some()
    }

    /// The active selection, if any — read by the view to highlight its visible
    /// part and, on release, to copy all of it.
    #[must_use]
    pub fn preview_selection(&self) -> Option<PreviewSelection> {
        self.preview_selection
    }

    /// Clear any preview selection and the held press with it (so no autoscroll
    /// outlives it either), AND reset the double-click chain ([`ClickRecord`]).
    /// The selection is anchored to CONTENT, so a scroll alone never needs this; it
    /// is called when the user acts on the board or what the anchors name may
    /// change — any keypress, a wheel notch, a resize (a new width re-wraps the
    /// transcript, so a row number names other text), a store reload that
    /// re-read the previewed transcript or moved the selection
    /// ([`apply_reload`](Self::apply_reload) decides which), or a write to the
    /// transcript the subagent view shows
    /// ([`apply_subagent_writes`](Self::apply_subagent_writes)). A new press drops a
    /// prior selection on its own ([`begin_preview_press`](Self::begin_preview_press)),
    /// and a fold node toggled open or closed, or the subagent view switched to,
    /// drops it WITHOUT the chain reset
    /// ([`drop_preview_selection`](Self::drop_preview_selection) owns why).
    pub fn clear_preview_selection(&mut self) {
        self.drop_preview_selection();
        self.last_click = None;
    }

    /// Drop the preview selection and the held press and pointer — everything
    /// [`clear_preview_selection`](Self::clear_preview_selection) clears EXCEPT the
    /// double-click chain ([`ClickRecord`]).
    ///
    /// Its other callers replace the render under the pane:
    /// [`toggle_peer_fold`](Self::toggle_peer_fold), and the subagent view's
    /// [`open_subagent_view`](Self::open_subagent_view) and
    /// [`leave_subagent_view`](Self::leave_subagent_view). A toggle IS a click's own
    /// effect — the release of a plain click on a node header — and it keeps that
    /// header on the row it was clicked on, so the second press of a double-click
    /// lands on the same header and must still find the chain: that press selects
    /// the word under it and toggles nothing. A chain reset here would read it as a
    /// fresh click instead, and a double-click on a header would open the node and
    /// shut it again. The switch a click on a delegation line makes keeps the chain
    /// for the same reason: the second press selects a word in the view, and never
    /// switches again to whatever line now sits under it.
    fn drop_preview_selection(&mut self) {
        self.preview_selection = None;
        self.preview_press = None;
        self.preview_pointer = None;
    }

    // --- transient status --------------------------------------------------

    /// Set a **sticky** board status (e.g. a resume refusal or a failure).
    /// Shown until the next actionable keypress clears it.
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_ttl = None;
    }

    /// Set a **transient** board status (e.g. a confirmation or a gentle nudge).
    /// Shown for [`STATUS_DWELL_TICKS`] ticks, then auto-cleared by
    /// [`tick_status`]. Failures and refusals stay sticky via [`set_status`].
    pub fn set_status_transient(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_ttl = Some(STATUS_DWELL_TICKS);
    }

    /// Clear any board status and its dwell timer. Called at the start of
    /// handling an actionable keypress so a message survives exactly until the
    /// next input.
    pub fn clear_status(&mut self) {
        self.status = None;
        self.status_ttl = None;
    }

    /// Decrement the status dwell timer and clear a transient status that has
    /// expired. Called from the `AppEvent::Tick` arm; uses `saturating_sub` so
    /// it never interacts with the wrapping `app.tick`.
    pub fn tick_status(&mut self) {
        match self.status_ttl {
            None => {}
            Some(0) => self.clear_status(),
            Some(n) => {
                self.status_ttl = Some(n.saturating_sub(1));
                if self.status_ttl == Some(0) {
                    self.clear_status();
                }
            }
        }
    }

    // --- reported agents + running-session choice overlay -----------------

    /// Replace the reported-agent set (delivered off-thread by the agents
    /// poller) together with the wall-clock instant it was answered at. Keyed by
    /// full `session_id`; the poller refreshes the whole map each cycle so stale
    /// entries self-heal without an explicit clear.
    ///
    /// The map and its instant are ONE fact and arrive together, so they are only
    /// ever set together: a `None` instant CLEARS the previous poll's stamp rather
    /// than leaving it behind to date records it never saw.
    pub fn set_reported_agents(
        &mut self,
        agents: HashMap<String, ReportedAgent>,
        reported_at_ms: Option<i64>,
    ) {
        self.reported_agents = agents;
        self.reported_at_ms = reported_at_ms;
    }

    /// The reported-agent record for `session_id`, if claude knows it as an agent
    /// (drives the badge, and the pinned banner's status — its fallback line and
    /// the suffix a live agent's turn marker carries; `None` for a row it never
    /// reported).
    ///
    /// A `Some` says NOTHING about liveness — an agent that reported completion is
    /// reported too, and both the badge and the banner must still see it in order
    /// to render it green and steady. (The pinned row's live suffix reads the
    /// record's `pid` for DISPLAY only, `view::reports_live_process`.) Use
    /// [`is_live_now`](Self::is_live_now) to gate behavior on "running now", and
    /// [`live_agent_now`](Self::live_agent_now) for a hand-off's job `id`.
    ///
    /// RENDERING ONLY. This is the badge/banner accessor: the view draws from the
    /// polled snapshot precisely BECAUSE a render must never shell out. Nothing
    /// that hands off to `claude` may read it.
    #[must_use]
    pub fn reported_agent(&self, session_id: &str) -> Option<&ReportedAgent> {
        self.reported_agents.get(session_id)
    }

    /// Ask claude, RIGHT NOW, for the ACTIVE agent record it holds for
    /// `session_id` — the one authoritative read every hand-off makes.
    ///
    /// `Some(agent)` means claude is holding the session open AND carries its
    /// attach job `id`; `None` means it is not in claude's active list (finished,
    /// or the probe failed — see below). Both answers a hand-off needs come from
    /// this SINGLE read, which is the point: liveness and the job id can never be
    /// resolved against different snapshots.
    ///
    /// Deliberately NOT a read of [`reported_agents`](Self::reported_agents):
    /// that map is a ~5.3s-stale (unboundedly stale while idle past
    /// `AGENTS_IDLE_AFTER`) `--all` snapshot whose `done` qualifier means
    /// "the agent reported completion", not "claude will permit `-r`". The two
    /// can disagree transiently, and claude is the only authority on its own
    /// refusal.
    ///
    /// Routed through [`live_probe`](Self::live_probe) so tests seed the live set
    /// instead of spawning `claude`. Fail-soft: an unavailable signal is an empty
    /// map ⇒ `None` ⇒ the caller degrades toward letting claude decide (see
    /// [`crate::agents::live_agents`]). It SHELLS OUT — call it at a hand-off,
    /// never from a render.
    #[must_use]
    pub fn live_agent_now(&self, session_id: &str) -> Option<ReportedAgent> {
        // The probe hands back an owned, freshly-parsed map, so `remove` lifts the
        // record out without a clone; the map dies at the end of the statement.
        self.live_agents_now().remove(session_id)
    }

    /// Ask claude, RIGHT NOW, for its WHOLE active agent list — the one read a
    /// caller with SEVERAL sessions to judge must use.
    ///
    /// [`live_agent_now`](Self::live_agent_now) is this, narrowed to one id (and
    /// is expressed over it, so the two can never resolve against different
    /// snapshots). Reach for this one when N sessions are decided TOGETHER — the
    /// lineage hard-delete is the case: judging its members through the
    /// single-session accessor would spawn `claude` once PER MEMBER, N blocking
    /// shell-outs deep in the render loop, which is exactly what AGENTS.md's
    /// OFF-UI-THREAD rule forbids. One probe, one map, every member judged against
    /// the same instant — which also makes the verdicts mutually consistent
    /// rather than spread across N moments.
    ///
    /// Same posture as its narrowed sibling: SHELLS OUT, so call it at a hand-off
    /// or a confirm, never from a render; fail-soft to an empty map (see
    /// [`crate::agents::live_agents`]); routed through
    /// [`live_probe`](Self::live_probe) so tests seed it instead of spawning
    /// `claude`.
    #[must_use]
    pub fn live_agents_now(&self) -> HashMap<String, ReportedAgent> {
        (self.live_probe)()
    }

    /// Ask claude, RIGHT NOW, whether it is holding `session_id` open — the
    /// smart-Enter gate's predicate and the race-recovery probe.
    ///
    /// MEMBERSHIP in claude's fresh ACTIVE list, with nothing inferred and no
    /// bucket — expressed over [`live_agent_now`](Self::live_agent_now) so
    /// liveness and the attach job `id` are answered by ONE probe rather than two
    /// notions of "live". `Some` ⇒ live is exactly membership: the bare
    /// `claude agents --json` IS the active list.
    #[must_use]
    pub fn is_live_now(&self, session_id: &str) -> bool {
        self.live_agent_now(session_id).is_some()
    }

    /// Seed the ACTIVE list [`live_agent_now`](Self::live_agent_now) and
    /// [`is_live_now`](Self::is_live_now) read, so a test can state "claude says
    /// these are live" — and what their job ids are — without spawning `claude`.
    ///
    /// `#[cfg(test)]` on purpose: the seam exists ONLY for tests, and gating it
    /// this way is what guarantees the production board can never be handed
    /// anything but the real probe.
    ///
    /// The closure is called ONCE PER PROBE, so a test can hand back a DIFFERENT
    /// answer per call — which is what lets the Attach tests express a session
    /// that was live at the Enter gate and gone by the hand-off.
    #[cfg(test)]
    pub fn set_live_probe(&mut self, probe: impl Fn() -> HashMap<String, ReportedAgent> + 'static) {
        self.live_probe = Box::new(probe);
    }

    /// Seed what git reports as the launch project's worktrees, so a test can
    /// state "these folders are one project" without a repository or a
    /// subprocess.
    ///
    /// `#[cfg(test)]` for the same reason [`set_live_probe`](Self::set_live_probe)
    /// is: the seam exists ONLY for tests, so the production board can never be
    /// handed anything but the real resolver.
    ///
    /// Installing a probe does NOT re-resolve on its own — the cached set is
    /// refreshed at the same two moments production refreshes it (construction
    /// and reload), which is exactly what lets a test prove the scope reads a
    /// CACHE and not git.
    #[cfg(test)]
    pub fn set_worktree_probe(&mut self, probe: impl Fn(&Path) -> WorktreeSet + 'static) {
        self.worktree_probe = Box::new(probe);
    }

    /// Pin this board's state dir to `dir`, a test's own, instead of
    /// `SNAPBACK_CONFIG_DIR`'s (see [`state_dir_pin`](Self::state_dir_pin)).
    ///
    /// Like [`set_worktree_probe`](Self::set_worktree_probe), pinning does NOT
    /// re-read on its own: the hidden set is re-read at the next reload, the
    /// moment production re-reads it.
    #[cfg(test)]
    pub fn set_state_dir(&mut self, dir: PathBuf) {
        self.state_dir_pin = Some(dir);
    }

    /// Look up a loaded session by its stable id.
    #[must_use]
    pub fn session_by_id(&self, session_id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.session_id == session_id)
    }

    /// Open the running-session choice overlay (Attach/Fork/Cancel) for a live
    /// session (Enter on a running row, or the race-recovery path), defaulting the
    /// highlight to the first choice. A `Row`-layout [`Modal`] targeting
    /// `session_id`.
    ///
    /// The Attach choice reconnects to the running session's background agent
    /// (`claude attach <job-id>`), from which it can be watched, continued, or
    /// stopped through claude's OWN agents — never a snapback-owned "completed"
    /// flag. Only background (`bg`) agents carry a job id, so on an interactive
    /// (`live`) session the choice refuses with a clear hint (Fork instead).
    pub fn open_live_choice(&mut self, session_id: String) {
        self.open_modal(Modal {
            title: "session is running".to_string(),
            message: "This session is running — it can't be plain-resumed.".to_string(),
            layout: ModalLayout::Row,
            footer: MODAL_ROW_FOOTER,
            choices: vec![
                ModalChoice {
                    label: "Attach".to_string(),
                    description: None,
                    wrap_description: false,
                    action: ModalAction::Attach,
                },
                ModalChoice {
                    label: "Fork".to_string(),
                    description: None,
                    wrap_description: false,
                    action: ModalAction::Fork,
                },
                ModalChoice {
                    label: "Cancel".to_string(),
                    description: None,
                    wrap_description: false,
                    action: ModalAction::Cancel,
                },
            ],
            selected: 0,
            session_id: Some(session_id),
            // The view resolves and writes back the list window; every modal opens
            // at the top.
            scroll: 0,
        });
    }

    /// Open the HARD-delete confirmation overlay for the selected session — a
    /// `Row`-layout [`Modal`] reading `[Delete this] [Delete lineage (N)] [Cancel]`,
    /// DEFAULT-HIGHLIGHTED ON CANCEL so a stray Enter can never trigger an
    /// irreversible delete. This method only OPENS the prompt — it never deletes.
    /// A no-op when nothing is selected.
    ///
    /// The LINEAGE choice appears only on the HEAD row (the row not drawn `↳`) of
    /// a fork lineage with more than one member, decided by
    /// [`lineage_choice`](Self::lineage_choice) — a head standing alone on the
    /// board included, where [`toggle_hidden_selected`](Self::toggle_hidden_selected)
    /// would hide that row alone, because this confirm counts and discloses
    /// before anything goes — and its `(N)` is that real count. A `↳` row's
    /// confirm is single-id
    /// (`[Delete this] [Cancel]`, the plain prompt, no lineage disclosure). It
    /// exists because hard-deleting a folded HEAD alone left its members behind
    /// and the fold simply re-headed to a surviving fork, so the row never left
    /// the board and the delete read as broken. The member ids are resolved HERE,
    /// from [`lineage_member_ids`](Self::lineage_member_ids) — the ONE full-store
    /// grouping delete and move share, never a second rule — and ride the
    /// [`ModalAction::DeleteLineage`] choice, so the count shown and the set
    /// deleted cannot disagree even if a reload moves the selection while the
    /// modal is open. Hide, which is silent, flips only what a row stands for on
    /// screen, through the same lineage key.
    ///
    /// That grouping sweeps the FULL store, so `(N)` can exceed what is on
    /// screen: a soft-HIDDEN member counts and is deleted. Deliberate — hiding a
    /// copy is a visibility preference, not a claim the copy is gone. `(N)`
    /// therefore states the real size of the family the button takes, which is
    /// exactly the number that must not surprise anyone afterwards — and when
    /// some of that family is off screen, [`delete_confirm_message`] SAYS SO, so
    /// the number is predictable before the confirm rather than only explicable
    /// after it.
    ///
    /// The message states the BLAST RADIUS honestly, because the writer guard now
    /// admits parked background agents: what goes is the transcript on disk, the
    /// agent itself keeps existing in Claude Code until stopped there, and
    /// attaching + replying later can write a fresh transcript under that session.
    pub fn open_delete_confirm(&mut self) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        // `None` on a `↳` row and on a lone session: neither offers a lineage, so
        // neither discloses one.
        let lineage = self.lineage_choice();
        let message = match &lineage {
            // Counted from the SAME member list the button carries, so the
            // disclosure and the set deleted can never describe different
            // families.
            Some(members) => delete_confirm_message(members.len(), self.hidden_count(members)),
            None => DELETE_CONFIRM_PROMPT.to_string(),
        };
        let mut choices = vec![ModalChoice {
            label: "Delete this".to_string(),
            description: None,
            wrap_description: false,
            action: ModalAction::Delete,
        }];
        if let Some(members) = lineage {
            choices.push(ModalChoice {
                label: format!("Delete lineage ({})", members.len()),
                description: None,
                wrap_description: false,
                action: ModalAction::DeleteLineage(members),
            });
        }
        choices.push(ModalChoice {
            label: "Cancel".to_string(),
            description: None,
            wrap_description: false,
            action: ModalAction::Cancel,
        });
        // Derive the default highlight from the Cancel choice's position rather
        // than a bare index, so the safe default survives a choice reorder — and,
        // now, the optional middle button that shifts Cancel's index.
        let selected = choices
            .iter()
            .position(|c| c.action == ModalAction::Cancel)
            .unwrap_or(0);
        self.open_modal(Modal {
            title: "delete session".to_string(),
            message,
            layout: ModalLayout::Row,
            footer: MODAL_ROW_FOOTER,
            choices,
            selected,
            session_id: Some(id),
            // The view resolves and writes back the list window; every modal opens
            // at the top.
            scroll: 0,
        });
    }

    /// How many of `members` are soft-hidden ([`hidden_ids`](Self::hidden_ids)):
    /// the count a lineage confirm discloses ([`lineage_confirm_message`]), taken
    /// from the same list its button carries.
    fn hidden_count(&self, members: &[String]) -> usize {
        members
            .iter()
            .filter(|id| self.hidden_ids.contains(*id))
            .count()
    }

    /// Open `modal` as the active overlay, taking the keyboard until it closes.
    pub fn open_modal(&mut self, modal: Modal) {
        self.modal = Some(modal);
    }

    /// Move the highlighted choice forward (wraps). No-op if no modal is open.
    pub fn modal_next(&mut self) {
        self.cycle_modal(1);
    }

    /// Move the highlighted choice backward (wraps). No-op if no modal is open.
    pub fn modal_prev(&mut self) {
        self.cycle_modal(-1);
    }

    /// Shift the highlighted choice by `delta`, wrapping across `choices` via
    /// `rem_euclid` (serves both layouts, both directions). A choiceless modal is
    /// left untouched so `rem_euclid(0)` can never panic.
    fn cycle_modal(&mut self, delta: isize) {
        if let Some(modal) = self.modal.as_mut() {
            let n = modal.choices.len() as isize;
            if n == 0 {
                return;
            }
            modal.selected = (modal.selected as isize + delta).rem_euclid(n) as usize;
        }
    }

    /// Dismiss the open modal, returning to the board. No-op if none is open.
    pub fn close_modal(&mut self) {
        self.modal = None;
    }

    // --- new-session agent picker -----------------------------------------

    /// Whether the mouse's four actions over the preview — toggling a fold node,
    /// switching the pane to a subagent, opening a link, and starting a selection
    /// (a drag-selection, or a double-click's word) — are shut off. The SINGLE
    /// gate predicate callers use (never `self.modal.is_some()` inline), so a later
    /// gate extension lives in exactly one place. All four begin from a press
    /// `update::press_starts_selection` admits: the PRESS only records where it
    /// landed (a second admitted press on the same cell within
    /// `update::DOUBLE_CLICK_INTERVAL` records the word under it instead), and the
    /// RELEASE resolves it (a drag or a double-clicked word selects and copies; a
    /// plain click toggles the fold under it, else switches to the subagent a
    /// `◆ delegated to …` line there names, else opens the link) — so a press this
    /// gate refuses leaves its release nothing to act on, and is no first half of a
    /// double-click either.
    ///
    /// True while a [`Modal`] or the key-map modal is open, the stop-then-reply confirmation or the
    /// interrupt confirmation owns the keyboard, OR a `Ctrl-X` leader chord is
    /// [pending](Self::pending_chord): each takes the keyboard for a decision, so
    /// each must equally gate the mouse (a stray click mid-chord must not toggle a
    /// fold, switch to a subagent, open a link, or start a selection), per
    /// PATTERNS §10.
    ///
    /// A [`draft`](Self::draft) counts for a different reason: it owns the PANE
    /// rather than the keyboard. While its card is drawn the transcript is not, so
    /// the cached link, fold AND delegation-line regions — all handed out of the
    /// ONE [`preview_hit_context`](Self::preview_hit_context) entry — describe text
    /// that is no longer on screen, and a click resolved against them would open a
    /// link, toggle a fold or switch to a subagent in a session the user cannot
    /// see, while a drag would select the placeholder card rather than any
    /// transcript.
    /// It outlives the editor by AT MOST one in-flight launch (whichever comes
    /// first: that launch's own result, or the end of the board session). While the
    /// editor is up it is also what gates a new-session draft's pointer, because
    /// [`open_compose`](Self::open_compose) installs the two together.
    ///
    /// An open QUICK-REPLY or FORK editor ([`compose`](Self::compose) with no draft
    /// card) is deliberately NOT here, though it owns the keyboard. It previews the
    /// REAL transcript, docked in its own rect that the transcript rect already stops
    /// above, and none of the four actions reads or writes anything the box
    /// holds: not its text or caret, not its target session, not the row selection
    /// that target is addressed by. A selection is mouse state ended by any key, a
    /// fold toggle re-renders the same session's transcript, and a link opens in
    /// the browser. The subagent switch alone would change what the pane shows
    /// beneath the box, so `update::click_effect` refuses that one click itself,
    /// leaving this gate open for the other three. Gating them only made a reply a
    /// reason to lose the mouse.
    #[must_use]
    pub fn preview_pointer_blocked(&self) -> bool {
        self.modal.is_some()
            || self.show_key_map
            || self.draft.is_some()
            || self.pending_stop.is_some()
            || self.pending_interrupt.is_some()
            || self.pending_chord
    }

    /// Open the "stop the waiting agent?" confirmation for a `needs input` agent.
    pub fn open_stop_confirm(
        &mut self,
        session_id: String,
        job_id: String,
        waiting_for: Option<String>,
    ) {
        self.pending_stop = Some(PendingStop {
            session_id,
            job_id,
            waiting_for,
        });
    }

    /// Dismiss the stop confirmation, returning to the board.
    pub fn stop_confirm_cancel(&mut self) {
        self.pending_stop = None;
    }

    /// Open the interrupt confirmation (`Ctrl-K`) for `route`'s handle: a live,
    /// not-yet-finished agent on the job-id route, or a reported session whose only
    /// handle is a pid on the signal route.
    ///
    /// One opener for both, because WHICH handle applies was already decided by
    /// [`crate::send::interrupt_gate`] — see [`InterruptRoute`] for why that decision
    /// travels as a sum type rather than as two nullable fields.
    pub fn open_interrupt_confirm(&mut self, session_id: String, route: InterruptRoute) {
        self.pending_interrupt = Some(PendingInterrupt { session_id, route });
    }

    /// Dismiss the interrupt confirmation, returning to the board.
    pub fn interrupt_confirm_cancel(&mut self) {
        self.pending_interrupt = None;
    }

    /// Whether the compose editor owns the keyboard — ANY target, since which one
    /// is open is a `ComposeTarget` rather than a second piece of state. Gates key
    /// routing in [`super::update::handle_event`] (all keys go to the compose
    /// handler, bypassing `key_to_action`) and drives the compose-zone layout in
    /// [`super::view`].
    ///
    /// NOT the predicate for "the preview pane is a draft card" — that is
    /// [`draft`](Self::draft), which outlives this by one in-flight launch.
    #[must_use]
    pub fn is_composing(&self) -> bool {
        self.compose.is_some()
    }

    /// The surface that owns the next key, or `None` when the board does: the
    /// first [`KeyboardOwner`] open, in [`KeyboardOwner::PRECEDENCE`] order. Pure.
    #[must_use]
    pub fn keyboard_owner(&self) -> Option<KeyboardOwner> {
        KeyboardOwner::PRECEDENCE
            .iter()
            .copied()
            .find(|owner| owner.is_open(self))
    }

    /// Whether any [`KeyboardOwner`] is open. Read by
    /// [`consume_fork_jump`](Self::consume_fork_jump), which must not move the
    /// selection while any of them is acting on the row the user is looking at.
    #[must_use]
    pub fn keyboard_owned(&self) -> bool {
        self.keyboard_owner().is_some()
    }

    // --- the compose surface: editor + draft card, opened and closed as one ---

    /// Open the compose surface: the editor `state`, plus `draft` when this is a
    /// NEW-SESSION draft (`None` for a quick reply, which previews a real session).
    ///
    /// The ONE writer that installs either, so "a background draft always has a
    /// card and a reply never does" is structural rather than a convention each
    /// call site has to remember. Composing BRINGS BACK a hidden preview, since both
    /// the card and the docked editor live in that pane (the renderer falls back to
    /// a full-width bottom bar when the pane is too short): a 1:0
    /// [`PaneLayout::ListOnly`] board opens at the 1:1 [`PaneLayout::Even`], through
    /// the one layout setter like any other change. Every other layout already
    /// shows the pane and is left exactly as the user set it.
    ///
    /// A compose with no draft — a quick reply or a fork box — previews the
    /// selected session's OWN transcript and sends into it, so it leaves the
    /// subagent view first ([`leave_subagent_view`](Self::leave_subagent_view)):
    /// the pane must never show a subagent above a box whose text lands in the
    /// parent session. Here, in the one writer, so no route into either box can
    /// skip it.
    pub fn open_compose(
        &mut self,
        state: super::compose::ComposeState,
        draft: Option<NewSessionDraft>,
    ) {
        if draft.is_none() {
            self.leave_subagent_view();
        } else {
            // A draft card replaces the transcript the bar searches; a reply or
            // fork box previews the real one, so it keeps the bar.
            self.close_find();
        }
        if !self.pane_layout.shows_preview() {
            self.set_pane_layout(PaneLayout::Even);
        }
        self.compose = Some(state);
        self.draft = draft;
    }

    /// Tear the compose surface DOWN — editor and draft card together.
    ///
    /// THE single teardown, so the two can never desync: `Esc`, every refusal, a
    /// vanished session, the interactive hand-off, and the finished background
    /// launch all end here rather than clearing one field and forgetting the other.
    pub fn close_compose(&mut self) {
        self.compose = None;
        self.draft = None;
    }

    /// Hand the drafted launch over to the driver: close the EDITOR but keep the
    /// card, stamped with the id of the launch it now reports (which is returned,
    /// so the request carries the same id back on completion).
    ///
    /// The one point where the two fields deliberately part, and only for as long
    /// as the child runs: there is nothing left to type, but the pane still has no
    /// session to show, so the card stays and reports the launch it just
    /// dispatched. The one-shot `AppEvent::BgLaunchFinished` — which
    /// `send::spawn_bg_launch` emits exactly once, spawn failures included — closes
    /// it, but ONLY through [`launching_draft`](Self::launching_draft): by the time
    /// it lands the surface may be a quick reply or a second draft, and neither is
    /// this launch's to close.
    ///
    /// `#[must_use]` for the same reason as its sibling checks, and more sharply:
    /// the returned id is the WHOLE of that identity guard. A caller that drops it
    /// still stamps the card, but dispatches a launch whose completion carries an id
    /// nothing can match — so `launching_draft` never fires and the card is stranded
    /// for the rest of the board session.
    #[must_use = "the launch id must ride out on the request, or the card is unmatchable"]
    pub fn dispatch_draft(&mut self) -> u64 {
        // `wrapping_add` for the same reason `tick` uses it: a board left running
        // forever must roll over rather than overflow-panic in debug. Two launches
        // 2^64 apart cannot be in flight together, so a wrapped id cannot collide.
        let launch_id = self.next_bg_launch_id;
        self.next_bg_launch_id = self.next_bg_launch_id.wrapping_add(1);
        self.compose = None;
        if let Some(draft) = self.draft.as_mut() {
            draft.launch_id = Some(launch_id);
        }
        launch_id
    }

    /// The in-flight draft card reporting `launch_id`, or `None` when the pane has
    /// moved on to something else.
    ///
    /// The launch twin of [`clear_sending`](Self::clear_sending), and load-bearing for
    /// the same reason: a completion event says only that ONE dispatch finished,
    /// never that whatever is on screen now belongs to it. The card outlives its
    /// editor, so the surface underneath when the result lands may be a quick reply
    /// (`Ctrl-R`) or a second draft — closing either would discard a typed buffer
    /// the user never abandoned.
    #[must_use]
    pub fn launching_draft(&self, launch_id: u64) -> Option<&NewSessionDraft> {
        self.draft
            .as_ref()
            .filter(|d| d.launch_id == Some(launch_id))
    }

    /// The in-flight quick-reply send targeting `session_id`, or `None` when no
    /// send is in flight for that session. The preview's optimistic echo and the
    /// pinned row's live-status suffix and fallback (which step aside for it) key off
    /// this, the hard-delete guard reads it for snapback's own writer
    /// ([`crate::delete::can_delete_target`]), `Ctrl-R` refuses a second reply
    /// to a session it answers `Some` for ([`crate::send::reply_in_flight_refusal`]),
    /// `Enter` refuses to resume it ([`crate::send::resume_in_flight_refusal`]),
    /// and `Ctrl-X w` opens no move picker for it
    /// ([`claude_move::MOVE_SENDING_REFUSAL`], in
    /// [`open_move_picker`](Self::open_move_picker)).
    /// Every one of them asks about ONE session, so a reply in flight elsewhere
    /// never answers for this one.
    #[must_use]
    pub fn sending_to(&self, session_id: &str) -> Option<&Sending> {
        self.sending.iter().find(|s| s.session_id == session_id)
    }

    /// Record a dispatched quick reply as IN FLIGHT, beside any reply already in
    /// flight to another session.
    ///
    /// One entry per session: a send to a session that already has one REPLACES
    /// its entry instead of adding a twin, so [`sending_to`](Self::sending_to) and
    /// [`clear_sending`](Self::clear_sending) always agree on which entry is that
    /// session's. `Ctrl-R` refuses a second reply to a session still in flight
    /// before any compose box opens, so this is the invariant's backstop rather
    /// than a route a keypress takes.
    pub fn mark_sending(&mut self, sending: Sending) {
        self.clear_sending(&sending.session_id);
        self.sending.push(sending);
    }

    /// Arm the one-shot cursor jump from `origin` to the fork `fork` (replacing any
    /// earlier pair: only the latest fork is followed).
    pub fn set_fork_jump(&mut self, origin: String, fork: String) {
        self.fork_jump = Some(ForkJump { origin, fork });
    }

    /// Forget the pending jump when it belongs to `fork` — its send failed, so the
    /// fork may never appear. A different fork's pair is left alone.
    pub fn forget_fork_jump(&mut self, fork: &str) {
        if self.fork_jump.as_ref().is_some_and(|j| j.fork == fork) {
            self.fork_jump = None;
        }
    }

    /// Spend the pending [`ForkJump`], if the reload just applied shows its fork.
    ///
    /// Moves the cursor to the fork only when it is STILL on the origin (a user who
    /// moved on keeps their place) AND nothing owns the keyboard
    /// ([`keyboard_owned`](Self::keyboard_owned)): a box, prompt, picker or chord
    /// open on the origin is acting on the row the user is looking at, and moving
    /// the selection under it would change what it shows or targets. A fork
    /// already drawn beneath its origin — the usual case, since a lineage is open
    /// unless the user folded it — is just selected; one folded away under the
    /// origin, which heads its named forks (`lineage::head_of`), is revealed by
    /// opening its lineage ([`reveal_hidden`](Self::reveal_hidden)) and selected. A fork that is
    /// filtered out (by the query, by hiding) leaves the cursor on the origin, never
    /// on a neighbour, and the lineage as it was. The pair is forgotten as soon as
    /// the fork is in the store, jump or no jump — DROPPED, never held for the owner
    /// to close, so a cancelled box cannot fire a stale jump later; while the fork
    /// is not in the store, the pair waits for a later reload.
    fn consume_fork_jump(&mut self) {
        let Some(jump) = self.fork_jump.as_ref() else {
            return;
        };
        if !self.sessions.iter().any(|s| s.session_id == jump.fork) {
            return;
        }
        let jump = self.fork_jump.take().expect("checked above");
        if self.keyboard_owned() || self.selected.as_deref() != Some(jump.origin.as_str()) {
            return;
        }
        let pos = self
            .filtered
            .iter()
            .position(|&i| self.sessions[i].session_id == jump.fork)
            .or_else(|| self.reveal_hidden(&jump.fork));
        if let Some(pos) = pos {
            self.select_pos(pos);
        }
    }

    /// Forget the in-flight quick reply to `session_id`, because its
    /// `AppEvent::SendFinished` landed: that reply child has finished.
    ///
    /// Only THAT session's entry goes. A reply still running to any other session
    /// keeps its entry, and with it that session's echo and the hard-delete guard
    /// its transcript needs while the child writes. A `session_id` with no entry
    /// (a stale or foreign completion) changes nothing.
    pub fn clear_sending(&mut self, session_id: &str) {
        self.sending.retain(|s| s.session_id != session_id);
    }

    /// Whether `session_id`'s own `Ctrl-X w` move is still in flight. Every gate
    /// that refuses a row while snapback's move child writes it asks this, about
    /// that ONE session: a move in flight elsewhere never answers for it.
    #[must_use]
    pub fn moving_on(&self, session_id: &str) -> bool {
        self.moving.iter().any(|id| id == session_id)
    }

    /// Record `session_id`'s move as IN FLIGHT. Idempotent: a second mark keeps
    /// the one entry, so [`clear_moving`](Self::clear_moving) always clears it.
    /// `Ctrl-X w` refuses a row already moving before any picker opens, so this
    /// is the invariant's backstop rather than a route a keypress takes.
    pub fn mark_moving(&mut self, session_id: &str) {
        if !self.moving_on(session_id) {
            self.moving.push(session_id.to_owned());
        }
    }

    /// Forget `session_id`'s in-flight move, because the `AppEvent::MoveFinished`
    /// of the job that dispatched it landed, naming it: that job's children have
    /// finished. Only that session's entry goes (the event's arm calls this once
    /// per id it names); an id with no entry (a stale completion) changes nothing.
    pub fn clear_moving(&mut self, session_id: &str) {
        self.moving.retain(|id| id != session_id);
    }

    /// Another handle on this board's [`undelivered`](Self::undelivered) queue:
    /// the driver gives one to each quick-reply send thread
    /// ([`crate::send::spawn_send`]) and each move worker
    /// ([`crate::claude_move::spawn_move`]), and uses one for the teardown drain. A handle,
    /// not a copy: whatever a thread queues through it, the board takes here.
    #[must_use]
    pub fn undelivered_handle(&self) -> UndeliveredEvents {
        self.undelivered.clone()
    }

    /// Every completion a previous board session could not read, oldest first,
    /// leaving the queue empty. ONE lock-and-take, released before this returns,
    /// so the caller handles each event with the lock free (see
    /// [`UndeliveredEvents::take`]).
    #[must_use]
    pub fn take_undelivered(&self) -> Vec<AppEvent> {
        self.undelivered.take()
    }

    /// The in-flight `claude stop` interrupt targeting `session_id`, or `None`
    /// when no interrupt is in flight for that session. The interrupt's twin of
    /// [`clear_sending`](Self::clear_sending): a completion event must only clear
    /// the state it belongs to, so a stale result cannot land on a surface that has
    /// moved on.
    #[must_use]
    pub fn interrupting_on(&self, session_id: &str) -> Option<&Interrupting> {
        self.interrupting
            .as_ref()
            .filter(|i| i.session_id == session_id)
    }

    /// Open the new-session agent picker over `agents` as a `List`-layout
    /// [`Modal`], pre-highlighting the last-picked agent (or the default entry when
    /// none was picked or it is gone) via [`pick_default_index`]. Choice 0 is the
    /// synthetic "default (no agent)" entry ([`ModalAction::New`]`(None)`); each
    /// discovered agent follows as `New(Some(name))`, carrying its own name so
    /// confirm needs no index-to-agent lookup.
    ///
    /// The caller only opens this when discovery found at least one agent — an
    /// empty launch dir skips straight to a bare `claude`, so the common no-agent
    /// case keeps its zero-extra-keystroke path.
    pub fn open_agent_picker(&mut self, agents: Vec<DefinedAgent>) {
        let selected = pick_default_index(self.last_new_agent.as_deref(), &agents);
        let mut choices = vec![ModalChoice {
            label: "default (no agent)".to_string(),
            description: None,
            wrap_description: false,
            action: ModalAction::New(None),
        }];
        for agent in agents {
            choices.push(ModalChoice {
                label: agent.name.clone(),
                description: agent.description,
                wrap_description: false,
                action: ModalAction::New(Some(agent.name)),
            });
        }
        self.open_modal(Modal {
            title: "new session".to_string(),
            message: "Start a new session — pick an agent:".to_string(),
            layout: ModalLayout::List,
            footer: AGENT_PICKER_FOOTER,
            choices,
            selected,
            session_id: None,
            // The view resolves and writes back the list window; every modal opens
            // at the top.
            scroll: 0,
        });
    }

    /// Open the `Ctrl-X w` move picker for the selected session: a `List` modal of
    /// the project's worktrees (main first), the session's current folder omitted.
    ///
    /// Refusals are status lines, and the two about snapback's OWN writers come
    /// first: this row's move still in flight
    /// ([`claude_move::MOVE_IN_FLIGHT_REFUSAL`]) and its quick reply still in
    /// flight ([`claude_move::MOVE_SENDING_REFUSAL`]). Refusing here, rather than
    /// at the confirm, means no picker opens for a move that could not start
    /// (the picker is modal, so neither fact can turn true while it is open).
    /// The session's folder is resolved ONCE here, a bounded one-shot on this
    /// keypress like `resume::check`'s existence check; the worktree set is the
    /// cached one, never a fresh `git` call.
    ///
    /// On a lineage HEAD row ([`lineage_choice`](Self::lineage_choice)) every row
    /// carries [`ModalAction::ChooseMoveScope`] with the lineage's members, so
    /// `Enter` asks this session or the whole lineage
    /// ([`open_move_scope_confirm`](Self::open_move_scope_confirm)); on a `↳` row
    /// or a lone session it carries [`ModalAction::MoveTo`] and moves at once.
    /// Only the selected row's own-writer and scope checks run here; each member's
    /// are the lineage job's.
    pub fn open_move_picker(&mut self) {
        let Some(id) = self.selected_session().map(|s| s.session_id.clone()) else {
            return;
        };
        let own_writer =
            claude_move::own_writer_refusal(self.moving_on(&id), self.sending_to(&id).is_some());
        if let Some(refusal) = own_writer {
            self.set_status(refusal.to_string());
            return;
        }
        let Some(session) = self.session_by_id(&id) else {
            return;
        };
        if !in_scope(Scope::Project, session, &self.launch_dir, &self.worktrees) {
            self.set_status(MOVE_OUTSIDE_PROJECT.to_string());
            return;
        }
        let current = resolve_dir(&session.cwd);
        let targets = move_targets(&self.worktrees, &current);
        if targets.is_empty() {
            let message = if self.worktrees.is_empty() {
                MOVE_WORKTREES_UNKNOWN
            } else {
                MOVE_NO_TARGET
            };
            self.set_status(message.to_string());
            return;
        }
        let main = self.worktrees.main().map(Path::to_path_buf);
        let project_label = self.project_label();
        let lineage = self.lineage_choice();
        let choices = targets
            .into_iter()
            .map(|target| {
                let label = move_choice_label(&target, main.as_deref(), &project_label);
                let action = match &lineage {
                    Some(members) => ModalAction::ChooseMoveScope {
                        target,
                        members: members.clone(),
                    },
                    None => ModalAction::MoveTo(target),
                };
                ModalChoice {
                    label,
                    description: None,
                    wrap_description: false,
                    action,
                }
            })
            .collect();
        self.open_modal(Modal {
            title: MOVE_MODAL_TITLE.to_string(),
            message: "Move this session to:".to_string(),
            layout: ModalLayout::List,
            footer: MOVE_PICKER_FOOTER,
            choices,
            selected: 0,
            session_id: Some(id),
            scroll: 0,
        });
    }

    /// Open the move's lineage SCOPE confirm, after the picker's `Enter` on a
    /// lineage HEAD row ([`ModalAction::ChooseMoveScope`]): a `Row` modal reading
    /// `[Move this] [Move lineage (N)] [Cancel]`, DEFAULT-HIGHLIGHTED ON CANCEL like
    /// the delete confirm, targeting `session_id` (the head). `label` is the picked
    /// folder's picker label, named in the prompt.
    ///
    /// `Move this` is the plain single move ([`ModalAction::MoveTo`]); `Move
    /// lineage (N)` carries `members` ([`ModalAction::MoveLineage`]), resolved when
    /// the picker opened. That set sweeps the full store, so the message
    /// discloses its soft-hidden members in delete's shape
    /// ([`lineage_confirm_message`]). This only opens the prompt; nothing is
    /// marked moving or dispatched until a button is confirmed.
    pub fn open_move_scope_confirm(
        &mut self,
        session_id: String,
        target: PathBuf,
        members: Vec<String>,
        label: String,
    ) {
        let message = lineage_confirm_message(
            members.len(),
            self.hidden_count(&members),
            &move_scope_prompt(&label),
        );
        let choices = vec![
            ModalChoice {
                label: "Move this".to_string(),
                description: None,
                wrap_description: false,
                action: ModalAction::MoveTo(target.clone()),
            },
            ModalChoice {
                label: format!("Move lineage ({})", members.len()),
                description: None,
                wrap_description: false,
                action: ModalAction::MoveLineage {
                    target,
                    ids: members,
                },
            },
            ModalChoice {
                label: "Cancel".to_string(),
                description: None,
                wrap_description: false,
                action: ModalAction::Cancel,
            },
        ];
        // The safe default by the Cancel choice's position, as the delete confirm
        // derives it, so a reorder cannot move it onto a button that moves.
        let selected = choices
            .iter()
            .position(|c| c.action == ModalAction::Cancel)
            .unwrap_or(0);
        self.open_modal(Modal {
            title: MOVE_MODAL_TITLE.to_string(),
            message,
            layout: ModalLayout::Row,
            footer: MODAL_ROW_FOOTER,
            choices,
            selected,
            session_id: Some(session_id),
            scroll: 0,
        });
    }

    /// Remember the agent chosen for the last new session (`None` = default / no
    /// agent), so the next `Ctrl-N` pre-highlights it. In-memory only.
    pub fn set_last_new_agent(&mut self, agent: Option<String>) {
        self.last_new_agent = agent;
    }

    /// Open the model picker over the OPEN compose (`Ctrl-L`) as a `List`-layout
    /// [`Modal`]: its default row first, then one row per alias
    /// [`offered_model_aliases`] hands back, pre-highlighting whatever THIS compose
    /// has picked. A no-op with no compose open — the picker has nowhere to write.
    ///
    /// The picker is SCOPED TO THE COMPOSE it was opened from, never to the board:
    /// `Enter` writes the highlighted row into that compose's
    /// [`ComposeState::model`](super::compose::ComposeState::model) (through
    /// [`set_compose_model`](Self::set_compose_model), from `update`'s confirm), and
    /// `Esc` returns to it with the text AND the previous pick intact, since the
    /// modal holds its own copy of every row and the compose underneath is never
    /// touched until a confirm.
    ///
    /// The rows are built HERE, at open time, from whatever
    /// [`model_aliases`](Self::model_aliases) holds at that instant — the runtime
    /// probe's answer once it has landed, the [`MODEL_ALIASES`] seed before then.
    /// That is the whole of the seed-until-delivered behaviour: no waiting, no
    /// pending state, and a picker opened in the first frames of a session simply
    /// shows the seed. Nothing rebuilds an ALREADY-OPEN picker either — a modal is a
    /// snapshot of the choice it was opened on, and re-writing its rows underneath
    /// the user would move the selection they are looking at.
    ///
    /// Choice 0 is the compose's DEFAULT ([`ModalAction::SetModel`]`(None)`), which
    /// sends no `--model` at all. Its label and its description come from
    /// [`compose_default`](Self::compose_default): for a reply, the session's own
    /// model (`session's model (Opus 5.5)`) — or `default` when claude would not
    /// restore it — and for a draft, the settings' model
    /// (`default (opus[1m]) (settings)`) or plain `default`. It is the only row not
    /// drawn from the alias list, because "no pick" is not something `--model` can
    /// express, and the only row that sets [`ModalChoice::wrap_description`], so the
    /// whole explanation is drawn over as many lines as it needs.
    ///
    /// The pre-highlight is found by matching the built choices against the
    /// compose's current pick rather than by index arithmetic, so it cannot drift
    /// from the rows (a pick that is no longer offered falls back to row 0, never
    /// panics) — which covers a real case: the offered set can CHANGE mid-session,
    /// the moment the probe replaces the seed. Mirrors
    /// [`open_agent_picker`](Self::open_agent_picker) throughout — same layout, same
    /// "synthetic default first" shape, same one-key confirm.
    ///
    /// **Each model row carries its OWN effort while the picker is open.** A row
    /// starts with no effort, except the row naming the compose's picked model,
    /// which starts at the picked effort — so the pre-highlighted row shows the pick
    /// exactly (and it is what makes the equality match above land on it). `←`/`→`
    /// change the highlighted row's effort only
    /// ([`adjust_modal_effort`](Self::adjust_modal_effort)). Moving the highlight
    /// neither carries an effort to the next row nor resets the one left behind:
    /// each row keeps whatever it was set to until the picker closes, so coming back
    /// to a row finds it as it was left. `Enter` applies the highlighted row's model
    /// and effort together; `Esc` discards every row's changes.
    pub fn open_model_picker(&mut self) {
        let Some(default) = self.compose_default() else {
            return;
        };
        let Some(compose) = self.compose.as_ref() else {
            return;
        };
        let message = match compose.target {
            super::compose::ComposeTarget::Reply { .. } => MODEL_PICKER_REPLY_MESSAGE,
            super::compose::ComposeTarget::Fork { .. } => MODEL_PICKER_FORK_MESSAGE,
            super::compose::ComposeTarget::NewBackgroundAgent { .. } => MODEL_PICKER_DRAFT_MESSAGE,
        };
        let current = compose.model.clone();
        let mut choices = vec![ModalChoice {
            label: default.picker_label(),
            description: Some(default.picker_description().to_string()),
            // The one row whose description wraps instead of clipping: it explains
            // what sending no `--model` means here, and a clipped version leaves out
            // the part that says why.
            wrap_description: true,
            action: ModalAction::SetModel(None),
        }];
        for alias in offered_model_aliases(&self.model_aliases) {
            // Only the picked model's row starts at the picked effort; every other
            // row starts unset.
            let effort = current
                .as_ref()
                .filter(|pick| pick.model == alias)
                .and_then(|pick| pick.effort);
            choices.push(ModalChoice {
                label: alias.to_string(),
                description: model_alias_hint(alias).map(ToOwned::to_owned),
                wrap_description: false,
                action: ModalAction::SetModel(Some(ModelPick {
                    model: alias.to_string(),
                    effort,
                })),
            });
        }
        let current = ModalAction::SetModel(current);
        let selected = choices
            .iter()
            .position(|choice| choice.action == current)
            .unwrap_or(0);
        self.open_modal(Modal {
            title: "model".to_string(),
            message: message.to_string(),
            layout: ModalLayout::List,
            footer: MODEL_PICKER_FOOTER,
            choices,
            selected,
            session_id: None,
            // The view resolves and writes back the list window; every modal opens
            // at the top.
            scroll: 0,
        });
    }

    /// Step the highlighted model row's effort one level up (`→`, `forward`) or
    /// down (`←`) through [`cycle_effort`]'s wrapping cycle — the model picker's
    /// `←`/`→`.
    ///
    /// The layout owns the KEY (`update::modal_key` gives `←`/`→` this meaning on
    /// every `List` modal); this owns what it DOES, and narrows it to a
    /// [`ModalAction::SetModel`]`(Some(_))` choice — a model row. Everywhere else it
    /// is a no-op that leaves the modal exactly as it was: the model picker's
    /// default row (which carries no pick, so it has no effort to change), every
    /// agent-picker row, and no modal at all. The `Ctrl-O` precedent, the other way
    /// round: that key acts only on a `New` row.
    ///
    /// It edits the highlighted CHOICE, not the compose: nothing reaches the
    /// compose's pick until `Enter` confirms that choice, so `Esc` still leaves the
    /// compose's pick untouched. Each row keeps its own effort while the picker is
    /// open (see [`open_model_picker`](Self::open_model_picker)).
    pub fn adjust_modal_effort(&mut self, forward: bool) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let Some(choice) = modal.choices.get_mut(modal.selected) else {
            return;
        };
        if let ModalAction::SetModel(Some(pick)) = &mut choice.action {
            pick.effort = cycle_effort(pick.effort, forward);
        }
    }

    /// Set (or, with `None`, return to its default) the OPEN compose's model pick,
    /// together with the `--effort` it carries. A no-op with no compose open.
    ///
    /// The single writer of
    /// [`ComposeState::model`](super::compose::ComposeState::model), reached from
    /// the model picker's [`ModalAction::SetModel`] confirm. It writes the compose
    /// and nothing else: no board-wide model exists, nothing here touches disk
    /// (AGENTS.md SNAPBACK-OWNED STATE), and the pick dies with the compose — the
    /// next compose starts on its default again.
    ///
    /// **A pick whose model is BLANK or whitespace-only normalizes to `None` — no
    /// value asked for is no pick,** and its effort goes with it, since an effort
    /// means nothing without the model it was picked for. The picker offers no blank
    /// row, and the argv seam ([`crate::resume::push_model_flag`]'s shared trim/blank
    /// guard) would emit nothing for one anyway; this keeps the compose's `model:`
    /// label from naming a pick that changes nothing.
    ///
    /// **It is NOT validation and must not become one.** Nothing about the model is
    /// inspected beyond it being blank: an unknown-but-non-blank value is stored
    /// verbatim and stays claude's to reject, because snapback holds no list it
    /// could check one against without going stale on the next claude release.
    pub fn set_compose_model(&mut self, pick: Option<ModelPick>) {
        if let Some(compose) = self.compose.as_mut() {
            compose.model = pick.filter(|pick| !pick.model.trim().is_empty());
        }
    }

    /// What the OPEN compose runs on when no model is picked in it —
    /// [`resolve_compose_default`] over this board's state — or `None` with no
    /// compose open.
    ///
    /// Reads only state already in hand: the compose's target, the model the
    /// reply's session last answered with ([`session_model_label`](Self::session_model_label),
    /// off the CACHED preview), and the two answers of the off-thread settings read
    /// ([`settings_model`](Self::settings_model),
    /// [`restore_overridden`](Self::restore_overridden)). So it may be asked on a
    /// keystroke (the picker's first row) and in render (the compose's `model:`
    /// label) alike: it reads no file and no environment.
    #[must_use]
    pub fn compose_default(&self) -> Option<ComposeDefault> {
        let compose = self.compose.as_ref()?;
        let (session_model, session_effort) = match &compose.target {
            super::compose::ComposeTarget::Reply { session_id, .. }
            | super::compose::ComposeTarget::Fork { session_id } => (
                self.session_model_label(session_id),
                self.session_effort_label(session_id),
            ),
            super::compose::ComposeTarget::NewBackgroundAgent { .. } => (None, None),
        };
        Some(resolve_compose_default(
            &compose.target,
            session_model,
            session_effort,
            self.restore_overridden,
            self.settings_model.as_deref(),
        ))
    }

    /// The label of the model `session_id` last ANSWERED with — the model a `-r`
    /// launch without `--model` normally restores — as the preview already parsed it
    /// (`preview::RenderedPreview::last_model`), or `None` when its transcript
    /// records none or it has not been previewed at the current width.
    ///
    /// Read off the width-scoped preview CACHE and never through
    /// [`ensure_preview`](Self::ensure_preview): it must not read or parse a file,
    /// because it is asked on a keystroke and in render. A reply is always about the
    /// session its compose was opened on, and opening a compose force-shows the
    /// preview, so that session's entry is the one the pane renders — in the same
    /// frame, before the compose box is drawn. Keyed by the compose's own
    /// `session_id` rather than the current selection (STABLE-ID STATE), so a reload
    /// that moves the selection cannot relabel the reply.
    #[must_use]
    fn session_model_label(&self, session_id: &str) -> Option<&str> {
        self.preview_cache
            .get(session_id)
            .and_then(|entry| entry.rendered.last_model.as_deref())
    }

    /// The effort `session_id`'s last answering turn ran at, as the preview parsed it
    /// (`preview::RenderedPreview::last_effort`) — UNCHECKED, so
    /// [`resolve_compose_default`] screens it before anything sends it. Read off the
    /// same width-scoped cache, for the same reasons, as
    /// [`session_model_label`](Self::session_model_label): it comes from the
    /// transcript on every load and is stored nowhere (no field here, nothing in
    /// `sessions.json`).
    #[must_use]
    fn session_effort_label(&self, session_id: &str) -> Option<&str> {
        self.preview_cache
            .get(session_id)
            .and_then(|entry| entry.rendered.last_effort.as_deref())
    }

    /// Adopt the `--model` alias set read off the installed `claude` binary.
    ///
    /// The single writer of [`model_aliases`](Self::model_aliases), and a plain swap
    /// — the blocking scan ran on its own thread and its answer arrived as
    /// [`AppEvent::ModelAliases`](crate::watch::AppEvent::ModelAliases), so there is
    /// no I/O here. Mirrors
    /// [`set_reported_agents`](Self::set_reported_agents): an off-thread reading
    /// lands in one field and the surfaces that care read it later.
    ///
    /// An EMPTY `aliases` is accepted as-is rather than rejected. It is the probe's
    /// documented "could not read it" answer, and storing it changes nothing —
    /// [`offered_model_aliases`] reads empty as "keep the seed", so a failed probe
    /// can never produce an empty picker.
    ///
    /// It deliberately touches NO other state. In particular it sets no status:
    /// which aliases are on offer is a fact true over an INTERVAL, so it renders on
    /// the surface that owns it — the picker — never on the keypress-scoped help
    /// line (AGENTS.md: STATUS-LINE OWNERSHIP). Nothing on disk learns it either.
    pub fn set_model_aliases(&mut self, aliases: Vec<String>) {
        self.model_aliases = aliases;
    }

    /// The IDE this process runs inside, as far as the board knows it.
    pub fn ide(&self) -> &IdeState {
        &self.ide
    }

    /// Adopt the host-IDE answer ([`AppEvent::IdeDetected`](crate::watch::AppEvent::IdeDetected)):
    /// a plain swap, the walk having run on its own thread. Sets no status — which
    /// IDE owns the terminal is a fact true over an INTERVAL, and a click states
    /// its own outcome (STATUS-LINE OWNERSHIP).
    pub fn set_ide(&mut self, ide: Option<Ide>) {
        self.ide = ide.map_or(IdeState::Absent, IdeState::Found);
    }

    /// Adopt the model the user's `claude` settings name for a NEW session, read
    /// off the UI thread (`None` = they name none).
    ///
    /// The single writer of [`settings_model`](Self::settings_model), fed by
    /// [`AppEvent::SettingsModel`](crate::watch::AppEvent::SettingsModel) and
    /// mirroring [`set_model_aliases`](Self::set_model_aliases): the blocking reads
    /// ran on their own thread, so this is a plain store. A BLANK value is stored
    /// as `None`, the same "no value is no value" rule
    /// [`set_compose_model`](Self::set_compose_model) applies, so no reader can
    /// ever draw an empty value (a label `default ()`, a picker row's bare
    /// `(settings)`) with a scope after it — the resolver already never produces
    /// one, and this keeps that true for any future caller.
    ///
    /// It deliberately touches NO other state and sets no status: the settings
    /// default is a fact true over an INTERVAL, rendered by the draft's compose box
    /// and its picker, never by the keypress-scoped help line (AGENTS.md:
    /// STATUS-LINE OWNERSHIP).
    pub fn set_settings_model(&mut self, model: Option<String>) {
        self.settings_model = model.filter(|value| !value.trim().is_empty());
    }

    /// Adopt whether an environment override makes `claude` skip restoring a
    /// session's own model on `-r` — the second answer of the same off-thread read
    /// as [`set_settings_model`](Self::set_settings_model), and its sibling in every
    /// respect: the single writer of
    /// [`restore_overridden`](Self::restore_overridden), a plain store, NO other
    /// state touched and no status set (a fact true over an interval, rendered by
    /// the reply's compose box and its picker).
    pub fn set_restore_overridden(&mut self, overridden: bool) {
        self.restore_overridden = overridden;
    }

    /// Settle one catalog fetch for `cwd`, delivered off the UI thread as
    /// [`AppEvent::CatalogFetched`](crate::watch::AppEvent::CatalogFetched): the
    /// folder is no longer in flight, and a `Some` becomes its list for the rest of
    /// the board's life.
    ///
    /// A `None` is "no answer" (no `claude`, a timeout, a bad reply), NOT a verdict
    /// about the folder, so it is never stored: a stored failure would stand in for
    /// the list until restart. The in-flight mark is cleared EITHER way — kept on a
    /// `None`, it would block the very retry that dropping the failure allows.
    ///
    /// Sets no status (STATUS-LINE OWNERSHIP): what a folder's list holds is a fact
    /// true over an interval, and the pick list is the surface that shows it.
    pub fn finish_catalog_fetch(&mut self, cwd: PathBuf, listing: Option<Listing>) {
        self.catalogs_in_flight.remove(&cwd);
        if let Some(listing) = listing {
            self.catalogs.insert(cwd, listing);
        }
    }

    /// Drop every in-flight catalog mark, because the board session that spawned
    /// those fetches is ending and their answers can no longer arrive. Cached lists
    /// stay: they are answers, and `App` outlives the session. Sets no status.
    pub fn forget_catalog_fetches_in_flight(&mut self) {
        self.catalogs_in_flight.clear();
    }

    // --- autorefresh reload -----------------------------------------------

    /// Replace the session list from a list that did NOT come through the store
    /// cache, so every row counts as changed.
    ///
    /// A thin statement of that fact over [`apply_reload`](Self::apply_reload),
    /// which is the funnel proper.
    // Only tests build a session list by hand; every runtime reload has a
    // `Reload` in hand already (PATTERNS §9, the binary-crate lint quirk).
    #[allow(dead_code)]
    pub fn apply_sessions(&mut self, sessions: Vec<Session>) {
        self.apply_reload(Reload::everything(sessions));
    }

    /// Apply one store reload: re-apply the active query+scope and PRESERVE the
    /// selection by stable id and the scroll offset. If the selected id
    /// vanished, the selection clamps to the nearest surviving row.
    ///
    /// This is also where the launch project's worktree set is RE-RESOLVED and the
    /// hidden set RE-READ from disk, and neither needs wiring at any caller:
    /// every reload path already funnels through here — the `SessionsChanged`
    /// watcher event and the post-resume reload in `lib::run` (the two the
    /// autoreload exists for), plus the post-delete reload, the post-move reload
    /// (`MoveFinished`) and the `Ctrl-X r` rescan — so all of them pick up a
    /// worktree created mid-run, and a hide another snapback window saved, by
    /// construction, and a future reload path gets the same behavior for free.
    /// Off-UI-thread: a reload is a bounded one-shot, unlike `recompute_scope` /
    /// `toggle_scope`, which run on a keystroke and must never ask git.
    ///
    /// The [`Reload`] says WHICH transcripts were re-read, and that is what keeps
    /// the derived caches honest without throwing them away: an incremental
    /// reload hands back byte-identical sessions for everything it reused, so
    /// re-rendering those transcripts would spend the saved parse one layer up.
    /// The preview cache therefore drops only the entries this reload actually
    /// re-read (plus any whose session left the board, which would otherwise
    /// never be collected), and the search index reuses the rest on its own
    /// fingerprint (see
    /// [`SearchIndex::refresh`](crate::search::SearchIndex::refresh)).
    pub fn apply_reload(&mut self, reload: Reload) {
        let prev_id = self.selected.clone();
        let prev_pos = self.selected_pos();

        self.sessions = reload.sessions;
        self.index.refresh(&self.sessions);
        // The #80811 badge set, derived ONCE here from the sessions just applied.
        // This is the only reload funnel, so every path that can change the store
        // refreshes the badge by construction — and no render ever recomputes it.
        self.lost_agent_bindings = lineage::lost_agent_bindings(&self.sessions);
        // Drop stale preview text for the transcripts that moved on disk, and
        // only those. `changed` is a SUPERSET of what really differs, so this
        // errs toward re-rendering rather than toward showing stale text.
        let live: HashSet<&str> = self
            .sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect();
        self.preview_cache
            .retain(|id, _| live.contains(id.as_str()) && !reload.changed.contains(id));
        // The subagent view goes with the session it was opened on: a reload that
        // re-read that session — its own write, or `Ctrl-X r`, which re-reads every
        // one — re-renders the view as well, so the rescan catches it up too.
        if let Some(view) = self.subagent_view.as_mut() {
            if reload.changed.contains(&view.session_id) {
                view.cached = None;
            }
        }
        // Re-resolve BEFORE `recompute_scope` so this reload is already scoped by
        // the CURRENT worktree set rather than one reload behind it. The same
        // expression `App::new` seeds with, on purpose: launch and reload must not
        // be able to disagree about what a project is.
        self.worktrees = (self.worktree_probe)(&self.launch_dir);
        // Another snapback window may have saved hides since this one last read
        // them. One small-file read per reload, never per frame or keystroke, and
        // no lock: every save lands by an atomic rename, so this sees a whole
        // file. Before `recompute_filtered`, which drops the hidden rows.
        self.hidden_ids = hidden::load_hidden(&self.state_dir());
        // Whether the transcript under the preview was re-read — asked of the
        // SAME `changed` set the cache eviction above reads.
        let preview_reread = prev_id
            .as_ref()
            .is_some_and(|id| reload.changed.contains(id));
        self.recompute_scope();
        self.recompute_filtered();

        self.restore_selection(prev_id.clone(), prev_pos);
        self.consume_fork_jump();
        self.clamp_scroll();
        // A mouse selection is anchored to rows of the previewed transcript as
        // it was RENDERED, so it goes when those rows may name other text — the
        // previewed transcript was re-read (and will be re-rendered), or the
        // selection landed on another row — and ONLY then, exactly as the preview
        // cache is evicted only for what was re-read. The watcher reloads whenever
        // ANY transcript in the store is written, so clearing on every reload
        // cancelled a drag mid-gesture whenever some other agent wrote a line.
        if preview_reread || self.selected != prev_id {
            self.clear_preview_selection();
        }
    }

    // --- internals --------------------------------------------------------

    /// Recompute the scope membership set (`scoped`) and the header's counted
    /// [`population`](Self::population). This is the only path that
    /// canonicalizes EVERY session's `cwd`, so it runs on reload / scope-toggle,
    /// never on a per-keystroke query change. The one other canonicalization is
    /// bounded to ONE session: [`open_move_picker`](Self::open_move_picker)
    /// resolves the selected session's `cwd` on its `Ctrl-X w` keypress.
    fn recompute_scope(&mut self) {
        let scope = self.scope;
        let launch = self.launch_dir.as_path();
        // The CACHED worktree set, never a fresh one: this runs on a keystroke
        // (`toggle_scope`), and resolving git here would put a subprocess on the UI
        // thread. The set is refreshed at launch and on reload instead.
        let worktrees = &self.worktrees;
        self.scoped = (0..self.sessions.len())
            .filter(|&i| in_scope(scope, &self.sessions[i], launch, worktrees))
            .collect();
        let counted: Vec<usize> = match scope {
            // The whole store — the counter's original denominator, kept because
            // a board showing every repo on the machine is not about one project.
            Scope::All => (0..self.sessions.len()).collect(),
            // Already exactly this membership: reuse the pass above rather than
            // canonicalizing every `cwd` a second time on one `Ctrl-A`.
            Scope::Project => self.scoped.clone(),
            // The one scope whose counted population is WIDER than its rows, and
            // the only arm that costs a second pass. It is the default scope, so
            // this is the pass that matters — and it is affordable exactly
            // because it lands here and not on a keystroke or a frame.
            Scope::CurrentFolder => (0..self.sessions.len())
                .filter(|&i| in_scope(Scope::Project, &self.sessions[i], launch, worktrees))
                .collect(),
        };
        // Group the counted set into conversations HERE rather than per call.
        // Unlike the membership above, this is PURE — it reads no path and could
        // legally sit in `session_counts` — but it allocates a `(repo, branch,
        // root)` key per member, and under `All` that member set is the entire
        // store. The result changes only when the population does, i.e. on
        // exactly the two events that reach this function, so paying for it on a
        // frame or a keystroke would buy nothing. What must stay per-call is the
        // hidden split, and that one does (`count_lineages`).
        self.population = lineage::group_members(&self.sessions, &counted);
    }

    /// Recompute `filtered` from the cached scope set and the active query, sort
    /// it into scope-aware display order via
    /// [`order_filtered`](Self::order_filtered), then FOLD each lineage the user
    /// folded down to its head (every other lineage stays open).
    ///
    /// An empty query takes the whole scope set; a non-empty query pushes the
    /// scope membership set INTO the search pass
    /// ([`results_within`](crate::search::SearchIndex::results_within)), so only
    /// in-scope sessions are ever scanned — an out-of-scope match is never
    /// searched just to be discarded. Both paths funnel through
    /// [`order_filtered`](Self::order_filtered), so display ordering is applied
    /// uniformly and the result is never left in raw store order.
    ///
    /// [`order_filtered`](Self::order_filtered) is the SOLE source of display
    /// order — the search pass deliberately returns candidates in the order given
    /// and ranks nothing, because this key is a tie-free total order that would
    /// discard any rank anyway.
    ///
    /// The fold is deliberately LAST, AFTER the ordering: it leaves `filtered`
    /// holding only the indices the user can actually SEE. That single choice is
    /// what lets `selected_pos`, `move_selection`, `clamp_scroll` and the mouse
    /// wheel keep working untouched and know nothing about lineages — every one
    /// of them would otherwise have to skip hidden rows by hand. Folding earlier
    /// would also hand `order_filtered` a list it no longer decides the shape of.
    /// The list the fold received is kept as [`unfolded`](Self::unfolded) for the
    /// hide's reach.
    fn recompute_filtered(&mut self) {
        if self.query_input.is_empty() {
            self.filtered = self.scoped.clone();
        } else {
            self.filtered = self.index.results_within(&self.scoped);
        }
        // Drop user-hidden sessions unless the show-hidden toggle is on. Slotted
        // AFTER the query pass and BEFORE ordering + folding, so hidden rows never
        // reach `order_filtered` or `lineage::fold`: to the rest of the pipeline a
        // hidden row simply is not in the visible set. When `show_hidden` is on the
        // rows stay and the view marks them (see `render_list`). This is a
        // PRESENTATION filter — the sessions are still loaded, parsed and indexed;
        // only their visibility changes.
        if !self.show_hidden {
            self.filtered
                .retain(|&i| !self.hidden_ids.contains(&self.sessions[i].session_id));
        }
        self.order_filtered();
        let unfolded = std::mem::take(&mut self.filtered);
        let folded = lineage::fold(&self.sessions, &unfolded, &self.folded_lineages);
        self.filtered = folded.visible;
        self.hidden = folded.hidden;
        self.unfolded = unfolded;
    }

    /// Sort [`filtered`](Self::filtered) into scope-aware DISPLAY order.
    ///
    /// [`Scope::CurrentFolder`] is a flat list ordered by timestamp DESC (with
    /// `None` last), tie-broken by `session_id` ascending for determinism.
    /// [`Scope::All`] AND [`Scope::Project`] order groups by each group's
    /// most-recent (max) timestamp DESC (a group whose sessions are all `None`
    /// sorts last), then by group key ascending so same-group rows stay
    /// contiguous, then by session timestamp DESC (`None` last), then
    /// `session_id` ascending. The per-group max is precomputed once so the sort
    /// stays O(n log n).
    ///
    /// The flat arm is [`Scope::CurrentFolder`]'s ALONE, because it is the only
    /// scope that cannot span more than one folder: a project's worktrees are
    /// several folders on several branches, so [`Scope::Project`] needs the same
    /// repo->branch grouping [`Scope::All`] does to stay readable. That holds
    /// whether or not git resolved — [`in_scope`]'s repo-root arm spans the
    /// repo either way — which is why the arm is chosen from `self.scope`
    /// directly, with no fallback translation in between.
    ///
    /// The grouped arm keys on [`group_key`], the SAME function
    /// [`build_rows`] heads on, so the project scope's unified head cannot sort
    /// rows apart that it then draws under one head — which would re-emit that
    /// head once per run.
    fn order_filtered(&mut self) {
        // Taken before the sort, which borrows `self.filtered` mutably; the head
        // is owned already, so nothing here keeps a borrow of `self` alive.
        let project_head = self.project_head();
        match self.scope {
            Scope::CurrentFolder => {
                let sessions = &self.sessions;
                self.filtered.sort_by_cached_key(|&i| {
                    let s = &sessions[i];
                    (Reverse(s.timestamp), s.session_id.clone())
                });
            }
            Scope::All | Scope::Project => {
                let head = project_head.as_deref();
                // Precompute each group's most-recent timestamp once. Option's
                // Ord gives `Some > None` and later-time-greater, so `max`
                // yields the group's newest session (or `None` if all are).
                let mut group_max: HashMap<(String, String), Option<OffsetDateTime>> =
                    HashMap::new();
                for &i in &self.filtered {
                    let s = &self.sessions[i];
                    let entry = group_max.entry(group_key(s, head)).or_default();
                    *entry = (*entry).max(s.timestamp);
                }
                let sessions = &self.sessions;
                self.filtered.sort_by_cached_key(|&i| {
                    let s = &sessions[i];
                    let key = group_key(s, head);
                    let gmax = group_max.get(&key).copied().flatten();
                    (
                        Reverse(gmax),
                        key,
                        Reverse(s.timestamp),
                        s.session_id.clone(),
                    )
                });
            }
        }
    }

    /// Re-filter after a query/mode/scope change while preserving the selection
    /// by id (clamping to nearest if it left the filtered set).
    fn reapply_preserving_selection(&mut self) {
        let prev_id = self.selected.clone();
        let prev_pos = self.selected_pos();
        self.recompute_filtered();
        self.restore_selection(prev_id, prev_pos);
        self.clamp_scroll();
    }

    /// Restore the selection after `filtered` was recomputed: keep the same id if
    /// it survived; auto-expand its lineage if it was merely FOLDED away; else
    /// clamp the previous position into the new list.
    fn restore_selection(&mut self, prev_id: Option<String>, prev_pos: Option<usize>) {
        let survived = prev_id.as_ref().and_then(|id| {
            self.filtered
                .iter()
                .position(|&i| &self.sessions[i].session_id == id)
        });
        if let Some(pos) = survived {
            self.select_pos(pos);
            return;
        }
        // Absent from `filtered` is not the same as GONE. An autorefresh that
        // introduces a newer fork into a lineage the user FOLDED hides the user's
        // row under a head that did not exist a moment ago — the session is still
        // right there on disk. Clamping to a neighbour would move the user's place
        // because a BACKGROUND job wrote a file, which is precisely the surprise
        // the fold is supposed to prevent. Open the lineage instead.
        if let Some(pos) = prev_id.as_deref().and_then(|id| self.reveal_hidden(id)) {
            self.select_pos(pos);
            return;
        }
        if self.filtered.is_empty() {
            self.set_selected(None);
            return;
        }
        let pos = prev_pos.unwrap_or(0).min(self.filtered.len() - 1);
        self.select_pos(pos);
    }

    /// Reveal `id` when it is FOLDED away rather than filtered out, by opening
    /// its lineage; reports its position in the recomputed `filtered`.
    ///
    /// Returns `None` — leaving `folded_lineages` EXACTLY as it found it — when the
    /// id is missing for any other reason: deleted on disk, out of scope, or not a
    /// query match. That rollback is what stops a vanishing row from quietly
    /// opening a lineage the user folded (a scope toggle would otherwise leave one
    /// open behind their back); only an opening that genuinely PUT THE ROW BACK
    /// is allowed to stick.
    fn reveal_hidden(&mut self, id: &str) -> Option<usize> {
        let key = lineage::lineage_key(self.sessions.iter().find(|s| s.session_id == id)?)?;
        if !self.folded_lineages.remove(&key) {
            // Not folded, so nothing was folding this row away: it is gone.
            return None;
        }
        self.recompute_filtered();
        let pos = self
            .filtered
            .iter()
            .position(|&i| self.sessions[i].session_id == id);
        if pos.is_none() {
            self.folded_lineages.insert(key);
            self.recompute_filtered();
        }
        pos
    }

    /// Clamp the scroll offset into the current row bounds.
    fn clamp_scroll(&mut self) {
        let max = self.filtered.len().saturating_sub(1);
        self.scroll = self.scroll.min(max);
    }

    // --- render helpers (consumed by tui::view) ---------------------------

    /// The header counter's three numbers — ALL of them, in LINEAGES — over the
    /// current scope's counted [`population`](Self::population) and the board's
    /// current display list.
    ///
    /// The numerator comes from here too, and that is the fix: `tui::view` used
    /// to pair `filtered.len()` with this call's `total`, which put a post-fold
    /// row count over a session-FILE count. One accessor, one grouping rule, one
    /// unit — see [`SessionCounts`].
    ///
    /// An ACCESSOR rather than a public field because the population is a cache
    /// with an invariant — it is only ever written by
    /// [`recompute_scope`](Self::recompute_scope) — and `tui::view` is a SIBLING
    /// module that would otherwise be able to hand out a stale one.
    ///
    /// Derived per call, not cached: the split depends on
    /// [`hidden_ids`](Self::hidden_ids) and [`show_hidden`](Self::show_hidden),
    /// which change on keypresses that must never re-canonicalize a path, and
    /// [`count_lineages`] costs a hash lookup per counted session plus one
    /// grouping pass over the (already narrow) display list. The expensive half
    /// is the population and its grouping, and those ARE cached.
    #[must_use]
    pub fn session_counts(&self) -> SessionCounts {
        count_lineages(
            &self.sessions,
            &self.population,
            &self.filtered,
            &self.hidden_ids,
            self.show_hidden,
        )
    }

    /// The ONE repo head every row groups and renders under in the project
    /// scope, or `None` when the rows keep their own [`Session::repo`] labels.
    ///
    /// UNCONDITIONAL in [`Scope::Project`], and that is the whole invariant: a
    /// project-scoped list is grouped (see [`build_rows`]), and a grouped list
    /// with no head override falls back to [`Session::repo`] — which spells a
    /// checkout and its own worktree differently, splitting one project into a
    /// `snapback` head and an `ilfroloff/snapback` head. That split is what the
    /// override exists to remove, so there is no state in which the scope draws
    /// grouped and this may answer `None`.
    ///
    /// It used to require a RESOLVED worktree set as well, matched by a
    /// `render_scope` that drew an unresolved project flat. Both halves of that
    /// went together, and both are gone: [`in_scope`]'s repo-root arm needs no
    /// git, so an unresolved project scope still spans the repo and still draws
    /// grouped. Naming it is [`Self::project_label`]'s job, and it is TOTAL
    /// precisely so this can be unconditional.
    ///
    /// Owned (`Option<String>`), because the name it carries is not always a
    /// substring of anything `&self` holds — see [`Self::project_label`].
    #[must_use]
    pub fn project_head(&self) -> Option<String> {
        match self.scope {
            Scope::Project => Some(self.project_label()),
            _ => None,
        }
    }

    /// What to CALL this project: the label git resolved for the whole worktree
    /// set, else the name of the REPO ROOT the launch dir sits in.
    ///
    /// That is the same preference — and the same fallback function,
    /// [`project_root_name`] — that `tui::view`'s `project_name` applies to the
    /// HEADER, so the one group head and the header name the project identically
    /// for EVERY launch dir, degenerate ones included. Two compositions of one
    /// naming rule are two chances to drift, so the agreement is asserted, not
    /// assumed: three `tui::view` tests compare the two answers directly —
    /// `head_and_header_name_a_non_utf8_launch_dir_the_same_way`,
    /// `project_scope_header_names_the_launch_dir_when_a_resolved_set_has_no_label`
    /// and `project_scope_header_names_the_repo_root_not_the_worktree_launched_from`.
    ///
    /// The resolved label wins because the scope spans several folders; naming
    /// the one worktree that happened to launch snapback would misdescribe a list
    /// drawn from all of them. The fallback names the repo ROOT for exactly that
    /// reason — a worktree dir is named after its BRANCH — and for a plain
    /// checkout the two are the same directory.
    ///
    /// Total (a `String`, never `None`) — see [`Self::project_head`] for why an
    /// absent head is not an option here: it is not "one unnamed head", it is the
    /// per-folder heads coming back.
    ///
    /// ALLOCATES, and that is what buys the agreement: a lossy repair is a new
    /// `String` that cannot be borrowed back out of `&self`. The cost is ONE
    /// allocation per [`App::rows`] / [`App::order_filtered`] call, not one per
    /// row — [`group_key`] already builds two `String`s for every row it keys
    /// (from this very label), and `order_filtered` already had to own the label
    /// to sort under it.
    fn project_label(&self) -> String {
        self.worktrees
            .label()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| project_root_name(&self.launch_dir))
    }

    /// The rows for the current filtered list: grouped under repo->branch heads
    /// in the all and project scopes, flat and head-less in the current-folder
    /// scope alone. In the project scope every head is the one project label
    /// ([`project_head`](Self::project_head)).
    #[must_use]
    pub fn rows(&self) -> Vec<Row> {
        build_rows(
            &self.sessions,
            &self.filtered,
            self.scope,
            &self.hidden,
            self.project_head().as_deref(),
        )
    }

    /// The row index (into [`rows`](Self::rows)) of the selected session, for
    /// driving the `ListState` highlight.
    #[must_use]
    pub fn selected_row(&self, rows: &[Row]) -> Option<usize> {
        let sel = self.selected_pos()?;
        let target = *self.filtered.get(sel)?;
        rows.iter()
            .position(|r| matches!(r, Row::Session { index, .. } if *index == target))
    }

    /// The CHAR indices within `display` (a row's visible label) that the
    /// active query matches, for search-match highlighting in the list.
    ///
    /// Delegates to the WHOLE-STRING seam in [`crate::search`], which asks the
    /// filter's own memmem finders about the display string itself (decoupled
    /// from the filtering haystack) and returns sorted, deduplicated char
    /// positions. Empty when the query is empty, or when any atom of it is
    /// missing from the visible label (e.g. a content-only hit).
    #[must_use]
    pub fn match_indices(&self, display: &str) -> Vec<u32> {
        self.index.match_indices(display)
    }

    /// The width-scoped cache entry the preview pane shows, rendering and inserting
    /// it on a miss (read on the UI thread; PATTERNS.md §6). Beside a first frame
    /// after a selection, a width change, a reload that re-read the session and a
    /// fold toggle, a miss follows a landing subagent record or a subagent view's
    /// render that moved the failed set
    /// ([`evict_renders_of_a_moved_failed_set`](Self::evict_renders_of_a_moved_failed_set)),
    /// which evicts the SESSION's render and the view's; an unchanged set evicts
    /// neither. What it renders is the selected session's own transcript, or —
    /// while the subagent view is live — that subagent's
    /// ([`ensure_subagent_preview`](Self::ensure_subagent_preview)).
    ///
    /// A change in `inner_width` CLEARS the whole cache first, the subagent view's
    /// render included: GFM tables shrink-to-fit, so the layout, the link-region
    /// columns AND the wrapped row count all depend on the width (see
    /// `preview_cache`). `None` when nothing is selected or the selected id is no
    /// longer among the loaded sessions.
    ///
    /// This is the single source EVERY preview accessor reads, so the lines drawn,
    /// the marks laid on them, the height scrolled against and the regions
    /// hit-tested can never come from different renders — and it is the ONE place
    /// the pane switches between the session and a subagent, through
    /// [`live_subagent_view`](Self::live_subagent_view), so no reader can show one
    /// while another hit-tests the other. The complete set, since a partial
    /// enumeration is a wrong one:
    /// [`preview_window`](Self::preview_window) (the lines drawn),
    /// [`preview_matches`](Self::preview_matches) (the marks on them),
    /// [`preview_wrapped_rows`](Self::preview_wrapped_rows) (the height),
    /// [`preview_line_count`](Self::preview_line_count) (is there a transcript at
    /// all), [`preview_rows_above`](Self::preview_rows_above) (the match jump and
    /// the layout step's reading-position anchor),
    /// [`preview_hit_context`](Self::preview_hit_context) (the click hit-test),
    /// [`preview_marker_at`](Self::preview_marker_at) (the pinned row),
    /// [`preview_transcript`](Self::preview_transcript) (a released selection's
    /// off-screen redraw), [`toggle_peer_fold`](Self::toggle_peer_fold) (a fold's
    /// scroll anchor),
    /// [`note_match_outside_preview`](Self::note_match_outside_preview) (whether the
    /// query occurs in the pane), and the test-only
    /// [`preview_text`](Self::preview_text). The keystroke-time readers that must
    /// not render ask [`peek_preview`](Self::peek_preview), which switches the
    /// same way.
    fn ensure_preview(&mut self, inner_width: u16) -> Option<&CachedPreview> {
        if self.preview_width != Some(inner_width) {
            self.preview_cache.clear();
            if let Some(view) = self.subagent_view.as_mut() {
                view.cached = None;
            }
            self.preview_width = Some(inner_width);
        }
        if self.live_subagent_view().is_some() {
            return self.ensure_subagent_preview(inner_width);
        }
        let id = self.selected.clone()?;
        if !self.preview_cache.contains_key(&id) {
            let failed_ids = self.failed_subagent_ids();
            let session = self.sessions.iter().find(|s| s.session_id == id)?;
            // Defined-agent names gate the preview's `agent-name` fallback so a
            // free-form background-job title never renders as a bogus handle.
            let known_agents: HashSet<&str> = self.agent_names.iter().map(String::as_str).collect();
            // Open fold keys of BOTH node kinds, borrowed out of the app's own set
            // (`expanded_peers`). The renderer only ever READS it, which is what
            // keeps `preview::render` pure; a key is added or removed by
            // `toggle_peer_fold` alone, and that evicts this entry so the next
            // miss re-renders under the new set.
            let expanded: HashSet<&str> = self.expanded_peers.iter().map(String::as_str).collect();
            let rendered = {
                let failed: HashSet<&str> = failed_ids.iter().map(String::as_str).collect();
                preview::render(
                    session,
                    usize::from(inner_width),
                    &known_agents,
                    &expanded,
                    &failed,
                )
            };
            // Measure ONCE, here, where the text and the width it was rendered for
            // are both in hand — the wrapper walks every line, so a per-frame
            // measurement would put a whole-transcript pass on the draw path.
            //
            // KNOWN COST, deliberately unsolved: this map is the one remaining
            // whole-transcript pass, and it runs on the FIRST FRAME AFTER A ROW IS
            // SELECTED. Measured at ~24 ms for a 16,000-line transcript, so a
            // pathological one stalls exactly one frame on selection — visible as a
            // hitch while arrowing onto that row, and gone by the next frame because
            // the entry is then cached until something evicts it (a width change, a
            // reload, a fold toggle, a moved failed set). Moving it off
            // the UI thread would buy one frame at the price of a partially-measured
            // pane (the scroll clamp, the scrollbar and the jump all read this map),
            // which is a worse trade than the hitch.
            //
            // Every render also builds the session's `subagents::index_for`: one
            // dir listing and one read per meta file. Measured 2026-10-11 (Apple M4
            // Max, release build) over the real store's largest `subagents/` dir,
            // 254 meta files among 508 entries: ~3.6 ms warm (median of 21 runs),
            // ~27 ms on a first, cold read.
            let row_prefix = view::wrapped_row_prefix(&rendered.text.lines, inner_width);
            self.preview_cache.insert(
                id.clone(),
                CachedPreview {
                    rendered,
                    row_prefix,
                    // Left for `refresh_preview_matches` below: an empty map keyed by
                    // the EMPTY query is exactly "no query has been searched here
                    // yet", so a non-empty query recomputes on this same call.
                    matches: HashMap::new(),
                    matches_key: MarkKey::default(),
                    failed: failed_ids,
                },
            );
        }
        self.refresh_preview_matches(&id);
        self.preview_cache.get(&id)
    }

    /// [`ensure_preview`](Self::ensure_preview)'s subagent half: the live subagent
    /// view's render, rendering it on a miss ([`preview::render_subagent`]) under
    /// the same width, known agents and open folds as the session's own. Its
    /// `matches` stay EMPTY under the BOARD query — the content index never held a
    /// subagent's text, so the view takes no board-query marks, stops or jump — and
    /// are computed only for the FIND bar ([`refresh_subagent_matches`](Self::refresh_subagent_matches)).
    ///
    /// The miss reads the subagent's transcript ON THE UI THREAD, in the class
    /// PATTERNS.md §6 gives the session's own cache-miss render, and only ever
    /// because a click on a delegation line, `Ctrl-X ↓` or a `←`/`→` / `↑`/`↓`
    /// step opened the view: the view is its only caller, and `open_subagent_view` its only
    /// opener. It pays both passes, the
    /// render and the row map, and is redone whenever the entry is evicted while
    /// the view stays up: a write to the viewed transcript itself
    /// (`apply_subagent_writes`, over the watcher's `SubagentsWritten`), a click
    /// toggling a fold node in it (`toggle_peer_fold`), a reload that re-reads the
    /// parent session (`apply_reload` over `Reload::changed` — each write to it,
    /// and `Ctrl-X r`), a pane-width change (above), and a landing record that
    /// moves the failed set it was drawn with
    /// ([`evict_renders_of_a_moved_failed_set`](Self::evict_renders_of_a_moved_failed_set)).
    /// So while the subagent
    /// RUNS, its writes re-read its whole transcript as often as once per watcher
    /// batch (`watch::DEBOUNCE`), the cadence a live session's own render is
    /// redone at, and once more in a batch that wrote its parent session as well.
    /// Measured 2026-10-11 (Apple M4 Max, release build, width
    /// 100, median of 9 runs): a 10.6 MB synthetic subagent transcript (assistant
    /// text, tool_use, tool_result and thinking records, all `isSidechain`) renders
    /// 27,804 lines in ~44 ms and maps them (54,077 wrapped rows) in ~70 ms, ~114 ms
    /// in all, about seven 60 Hz frames; an all-text 10.6 MB one takes ~240 ms. The
    /// largest real one (14.5 MB, nearly all tool_result bytes the render drops)
    /// took ~6 ms. Why a large RUNNING subagent paying that on every write is
    /// accepted, and the known fix if it bites, is PATTERNS.md §6's.
    fn ensure_subagent_preview(&mut self, inner_width: u16) -> Option<&CachedPreview> {
        let session_id = self.live_subagent_view()?.session_id.clone();
        let session_file = self
            .sessions
            .iter()
            .find(|s| s.session_id == session_id)?
            .file
            .clone();
        let known_agents: HashSet<&str> = self.agent_names.iter().map(String::as_str).collect();
        let expanded: HashSet<&str> = self.expanded_peers.iter().map(String::as_str).collect();
        let failed_ids = self.failed_subagent_ids();
        let failed: HashSet<&str> = failed_ids.iter().map(String::as_str).collect();
        let listed = self
            .selected_subagents()
            .and_then(|record| record.get(&self.subagent_view.as_ref()?.agent_id))
            .cloned();
        let subagent = self.subagent_view.as_mut()?;
        if subagent.cached.is_none() {
            #[cfg(test)]
            {
                self.subagent_renders += 1;
            }
            let rendered = preview::render_subagent(
                &session_file,
                &subagent.agent_id,
                usize::from(inner_width),
                &known_agents,
                &expanded,
                &failed,
            );
            // The render read the whole transcript to its end: a verdict the record
            // may never get (no tail is read past `RUNNING_WINDOW`), kept for the
            // title and the delegation lines after the view is left.
            if let (Some(listed), Some(verdict)) = (&listed, rendered.run_ended) {
                self.failure_memory.note_render(listed, verdict);
            }
            let row_prefix = view::wrapped_row_prefix(&rendered.text.lines, inner_width);
            subagent.cached = Some(CachedPreview {
                rendered,
                row_prefix,
                matches: HashMap::new(),
                matches_key: MarkKey::default(),
                failed: failed_ids.clone(),
            });
            // The viewed run's own verdict names no line of its own transcript, so
            // the set it was just drawn with is the one the view now stands on.
            let current = self.failed_subagent_ids();
            if let Some(cached) = self
                .subagent_view
                .as_mut()
                .and_then(|view| view.cached.as_mut())
            {
                cached.failed = current;
            }
            self.evict_renders_of_a_moved_failed_set();
        }
        self.refresh_subagent_matches();
        self.subagent_view.as_ref()?.cached.as_ref()
    }

    /// Evict the cached renders whose delegation lines were drawn for a failed set
    /// that is no longer [`failed_subagent_ids`](Self::failed_subagent_ids): the
    /// selected session's own and the subagent view's. A render drawn for the
    /// current set stays, so re-selecting a session or a refresh that moved nothing
    /// costs no re-render.
    fn evict_renders_of_a_moved_failed_set(&mut self) {
        let current = self.failed_subagent_ids();
        if let Some(id) = self.selected.as_ref() {
            if self
                .preview_cache
                .get(id)
                .is_some_and(|cached| cached.failed != current)
            {
                self.preview_cache.remove(id);
            }
        }
        if let Some(view) = self.subagent_view.as_mut() {
            if view
                .cached
                .as_ref()
                .is_some_and(|cached| cached.failed != current)
            {
                view.cached = None;
            }
        }
    }

    /// The cached render the preview pane shows — the live subagent view's, else
    /// the selected session's own — WITHOUT rendering anything: the read-only twin
    /// of [`ensure_preview`](Self::ensure_preview), for the readers that run on a
    /// keystroke ([`current_preview_matches`](Self::current_preview_matches),
    /// [`note_preview_anchor`](Self::note_preview_anchor)), which must never read
    /// a file. It switches through the same
    /// [`live_subagent_view`](Self::live_subagent_view), so the two cannot pick
    /// different renders. `None` on a cold cache, which those readers treat as
    /// "nothing to act on".
    fn peek_preview(&self) -> Option<&CachedPreview> {
        match self.live_subagent_view() {
            Some(view) => view.cached.as_ref(),
            None => self.preview_cache.get(self.selected.as_ref()?),
        }
    }

    /// The subagent view while it applies: open, and opened on the session that is
    /// still selected. The ONE switch between the session's transcript and a
    /// subagent's, asked by [`ensure_preview`](Self::ensure_preview) and
    /// [`peek_preview`](Self::peek_preview) alike. A view whose session is no
    /// longer the selection is never shown ([`set_selected`](Self::set_selected)
    /// drops it on every change anyway).
    fn live_subagent_view(&self) -> Option<&SubagentView> {
        self.subagent_view
            .as_ref()
            .filter(|view| self.selected.as_deref() == Some(view.session_id.as_str()))
    }

    /// Whether the preview pane shows a subagent's transcript rather than the
    /// selected session's own: what `Esc` leaves before it quits
    /// (`update::key_to_action`), and what keeps the session's in-flight reply
    /// tail and its live status off the pane (`view::render_preview`).
    #[must_use]
    pub fn in_subagent_view(&self) -> bool {
        self.live_subagent_view().is_some()
    }

    /// Whether the subagent view is DRAWN: open ([`in_subagent_view`](Self::in_subagent_view)),
    /// the layout draws the preview pane at all (not the 1:0 `ListOnly` stop) and
    /// no `Ctrl-N` draft card holds the pane ([`draft`](Self::draft), the fact
    /// `view::running_subagents` hides the running list on). The view stays OPEN
    /// behind the list-only layout or a card, but nothing of it shows, so the plain
    /// arrows are the view's (`update::key_to_action`) and the help line names them
    /// so ([`view::board_hint`]) only while this holds. PURE.
    #[must_use]
    pub fn subagent_view_on_screen(&self) -> bool {
        self.in_subagent_view() && self.pane_layout.shows_preview() && self.draft.is_none()
    }

    /// The `agentType` of the subagent the pane shows, for its title, or `None`
    /// while it shows the session's own transcript.
    #[must_use]
    pub fn subagent_view_type(&self) -> Option<&str> {
        self.live_subagent_view()
            .map(|view| view.agent_type.as_str())
    }

    /// The agent id of the subagent the pane shows, which the preview's running
    /// list marks, or `None` while it shows the session's own transcript.
    #[must_use]
    pub fn subagent_view_id(&self) -> Option<&str> {
        self.live_subagent_view().map(|view| view.agent_id.as_str())
    }

    /// Switch the preview pane to the transcript of the selected session's
    /// subagent `agent_id` (`agentType` `agent_type`): the answer to a click on a
    /// `◆ delegated to …` line ([`preview::SubagentRegion`]), whether the pane
    /// showed the session or another of its subagents (the drill-down — one
    /// session's `subagents/` dir holds every agent it launched at any depth).
    ///
    /// The ONLY opener of the view, and it has exactly four callers: the click
    /// route (`update::click_effect`), `Ctrl-X ↓`
    /// ([`open_subagent_target`](Self::open_subagent_target)), a `←`/`→` step
    /// inside the view ([`step_subagent_view`](Self::step_subagent_view)) and a
    /// `↑`/`↓` step ([`step_running_subagent_view`](Self::step_running_subagent_view)). No search
    /// route — typing, `Tab`, `Shift-Up` / `Shift-Down` — can switch the pane to a
    /// subagent or read a subagent's transcript. The read itself waits for the
    /// next [`ensure_preview`](Self::ensure_preview).
    ///
    /// The view opens at its newest turn, as a newly selected session does, and
    /// remembers where the SESSION's own transcript was scrolled — kept across a
    /// drill-down — for [`leave_subagent_view`](Self::leave_subagent_view). Any
    /// mouse selection goes (its anchors name lines of the render being replaced),
    /// but the click chain stays, as for a fold toggle: a quick second press on the
    /// same cell selects a word in the view rather than switching again. While the
    /// find bar is open it also arms the match jump DIRECTLY, past
    /// [`request_preview_match_jump`](Self::request_preview_match_jump)'s mode
    /// gate, so the pane lands on the newest find match of the new transcript. A
    /// no-op when nothing is selected.
    pub(crate) fn open_subagent_view(&mut self, agent_id: &str, agent_type: &str) {
        let Some(session_id) = self.selected.clone() else {
            return;
        };
        let return_to = self
            .live_subagent_view()
            .map_or((self.preview_scroll, self.preview_follow_bottom), |view| {
                view.return_to
            });
        self.subagent_view = Some(SubagentView {
            session_id,
            agent_id: agent_id.to_string(),
            agent_type: agent_type.to_string(),
            return_to,
            cached: None,
        });
        self.preview_scroll = 0;
        self.preview_follow_bottom = true;
        self.preview_anchor_line = None;
        self.drop_preview_selection();
        // A parked match line indexes the transcript this view replaces; the find
        // searches the NEW one, so it jumps to that one's newest match.
        self.preview_match_line = None;
        self.preview_match_jump |= self.is_finding();
    }

    /// Leave the subagent view for the selected session's own transcript, scrolled
    /// where it was when the view opened. `true` when a view was open — `Esc`'s middle step, between clearing the query and
    /// quitting — and `false`, changing nothing, when none was. Any mouse
    /// selection goes with the render it was anchored to.
    pub(crate) fn leave_subagent_view(&mut self) -> bool {
        let live = self.live_subagent_view().is_some();
        let Some(view) = self.subagent_view.take() else {
            return false;
        };
        if live {
            (self.preview_scroll, self.preview_follow_bottom) = view.return_to;
        }
        self.preview_anchor_line = None;
        self.drop_preview_selection();
        // The parked line indexed the view's transcript. No jump: the reader's
        // saved place was just restored.
        self.preview_match_line = None;
        true
    }

    /// Draw the subagent view again when a settled watcher batch wrote the
    /// transcript it shows ([`AppEvent::SubagentsWritten`], at most once per
    /// debounce batch), so a running subagent's view updates as it writes.
    ///
    /// Only the view's own render is evicted, and the next
    /// [`ensure_preview`](Self::ensure_preview) reads the transcript again. The
    /// view is matched by the session FILE its transcript sits beside and the
    /// agent id — the pair `preview::render_subagent` opens it through, the file
    /// found as [`ensure_subagent_preview`](Self::ensure_subagent_preview) finds
    /// it — never by a folder name. The session's own `preview_cache` entry (and
    /// with it `last_model`), the rows and the selection stay as they are: a
    /// subagent is never a session. A batch that wrote only OTHER subagents, or
    /// any batch while no view is up, reads nothing.
    ///
    /// A batch that wrote under the SELECTED session's `subagents/` dir, the view
    /// up or not, also marks its subagent record for the background refresh to
    /// read again ([`take_subagent_refresh`](Self::take_subagent_refresh)); that
    /// read runs off this thread.
    ///
    /// A mouse selection goes with the render it was anchored to, by the rule a
    /// reload that re-read the previewed transcript follows
    /// ([`apply_reload`](Self::apply_reload)). Sets no status (STATUS-LINE
    /// OWNERSHIP): the redrawn transcript is the surface.
    pub fn apply_subagent_writes(&mut self, written: &[SubagentTranscript]) {
        if let Some(session) = self.selected_session() {
            if written.iter().any(|w| w.session_file == session.file) {
                self.subagents_written = true;
            }
        }
        let Some(view) = self.live_subagent_view() else {
            return;
        };
        let Some(session) = self.session_by_id(&view.session_id) else {
            return;
        };
        let shown = written
            .iter()
            .any(|w| w.agent_id == view.agent_id && w.session_file == session.file);
        if !shown {
            return;
        }
        if let Some(view) = self.subagent_view.as_mut() {
            view.cached = None;
        }
        self.clear_preview_selection();
    }

    /// The background subagent refresh to request NOW, if any: the selected
    /// session's id and transcript, whenever they differ from the last request —
    /// or a watcher batch wrote under its `subagents/` dir since
    /// ([`apply_subagent_writes`](Self::apply_subagent_writes)). Marks it
    /// requested, so one state asks once. `None` with no session selected, which
    /// also forgets the last request, so selecting that session again asks again.
    ///
    /// The ONE choke point for the refresh. The driver asks it after every event,
    /// so whatever moved the selection — a key, the wheel, a search keystroke, a
    /// reload, a scope or filter change — is seen here, and no route asks for a
    /// read itself, or reads a file (AGENTS.md OFF-UI-THREAD). No I/O: a decision
    /// over `App` alone, so a test drives it with no driver.
    #[must_use = "the refresh must be requested, or the record never arrives"]
    pub fn take_subagent_refresh(&mut self) -> Option<(String, PathBuf)> {
        let Some(session) = self.selected_session() else {
            self.subagents_requested = None;
            return None;
        };
        let wanted = (session.session_id.clone(), session.file.clone());
        if !self.subagents_written && self.subagents_requested.as_ref() == Some(&wanted) {
            return None;
        }
        self.subagents_written = false;
        self.subagents_requested = Some(wanted.clone());
        Some(wanted)
    }

    /// Forget the last subagent refresh request, so the next
    /// [`take_subagent_refresh`](Self::take_subagent_refresh) asks again: the
    /// answer to it reports on a board session's channel that is ending, so it
    /// can never land, and the next board session has to ask anew.
    pub fn forget_subagent_request(&mut self) {
        self.subagents_requested = None;
    }

    /// Land the background refresh's record for `session_id`
    /// ([`AppEvent::SubagentRuns`]). A record for a session that is no longer
    /// selected is DROPPED, so it can never show for another row. Sets no status
    /// (STATUS-LINE OWNERSHIP).
    ///
    /// The cached renders draw a delegation line's `· failed` from the failed set
    /// ([`failed_subagent_ids`](Self::failed_subagent_ids)), so a landing record
    /// that changes WHICH subagents failed evicts the renders drawn for another
    /// set ([`evict_renders_of_a_moved_failed_set`](Self::evict_renders_of_a_moved_failed_set)),
    /// and the next draw re-renders them: the one read the render already pays, on
    /// a miss, never one more. An unchanged set (the common case, every refresh,
    /// and a re-selection) keeps them.
    pub fn apply_subagent_record(&mut self, session_id: &str, record: SubagentRecord) {
        if self.selected.as_deref() != Some(session_id) {
            return;
        }
        for subagent in record.subagents() {
            self.failure_memory.note_record(subagent);
        }
        self.subagents = Some((session_id.to_string(), record));
        self.evict_renders_of_a_moved_failed_set();
    }

    /// The selected session's subagent record, or `None` while the background
    /// refresh has not answered for it. Never another session's record.
    #[must_use]
    pub fn selected_subagents(&self) -> Option<&SubagentRecord> {
        let (session_id, record) = self.subagents.as_ref()?;
        (self.selected.as_deref() == Some(session_id.as_str())).then_some(record)
    }

    /// Stamp the wall clock the subagent running check reads (`App::wall_clock`),
    /// from an event handler: the `Tick` and a landed record. Never earlier than
    /// the stamp it replaces, so a stamp taken out of order cannot step it back.
    pub fn note_wall_clock(&mut self, now: SystemTime) {
        self.wall_clock = self.wall_clock.max(now);
    }

    /// `Ctrl-X ↓` from the board: switch the preview to the selected session's
    /// subagent its record names as the target
    /// ([`SubagentRecord::open_target`], as of `App::wall_clock`) — the first
    /// RUNNING one in launch order, else the most recently written — through
    /// [`open_subagent_view`](Self::open_subagent_view), bringing a hidden preview
    /// back at `1:1` first so the switch shows. The query stays as typed.
    ///
    /// Reads no file and no clock: it asks the record the background refresh
    /// already landed. Switches nothing, and says why, while that record has not
    /// arrived ([`SubagentsUnavailable::NotRead`] — never "none", which it does not
    /// know yet) and when it lists none ([`SubagentsUnavailable::None`]). With no
    /// session selected, nothing at all.
    pub fn open_subagent_target(&mut self) -> Result<(), SubagentsUnavailable> {
        if self.selected.is_none() {
            return Ok(());
        }
        let record = self
            .selected_subagents()
            .ok_or(SubagentsUnavailable::NotRead)?;
        let ledger = self.selected_ledger();
        let target = record
            .open_target(
                &ledger,
                |subagent| self.judged_end(subagent),
                self.wall_clock,
            )
            .ok_or(SubagentsUnavailable::None)?;
        let (agent_id, agent_type) = (target.agent_id.clone(), target.agent_type.clone());
        if !self.pane_layout.shows_preview() {
            self.set_pane_layout(PaneLayout::Even);
        }
        self.open_subagent_view(&agent_id, &agent_type);
        Ok(())
    }

    /// `←` / `→` inside the subagent view: switch to the previous / next
    /// (`forward`) subagent of the selected session in launch order, wrapping
    /// round ([`SubagentRecord::step`], which also says where a subagent the
    /// record does not list yet steps to). Like a drill-down, it keeps where the
    /// session's own transcript was scrolled, for `Esc`. Nothing changes
    /// outside the view, or when the step lands on the subagent already shown; nothing
    /// changes either, and it says why, while the record has not arrived or lists
    /// none.
    pub fn step_subagent_view(&mut self, forward: bool) -> Result<(), SubagentsUnavailable> {
        let Some(view) = self.live_subagent_view() else {
            return Ok(());
        };
        let record = self
            .selected_subagents()
            .ok_or(SubagentsUnavailable::NotRead)?;
        let next = record
            .step(&view.agent_id, forward)
            .ok_or(SubagentsUnavailable::None)?;
        if next.agent_id != view.agent_id {
            let (agent_id, agent_type) = (next.agent_id.clone(), next.agent_type.clone());
            self.open_subagent_view(&agent_id, &agent_type);
        }
        Ok(())
    }

    /// `↑` / `↓` inside the subagent view: switch to the previous / next
    /// (`forward`) RUNNING subagent of the selected session in launch order,
    /// wrapping round ([`SubagentRecord::step_running`]). "Running" is asked of
    /// [`Subagent::is_running`] over the very inputs the running list draws from
    /// (the selected ledger, [`judged_end`](Self::judged_end), `App::wall_clock`),
    /// so the step never lands on a row that list omits. The subagent shown need
    /// not be running itself. Otherwise as [`step_subagent_view`](Self::step_subagent_view):
    /// nothing changes outside the view or when the walk lands on the subagent
    /// already shown, and it says why while the record has not arrived, lists
    /// none, or lists none running ([`SubagentsUnavailable::NoneRunning`]).
    pub fn step_running_subagent_view(
        &mut self,
        forward: bool,
    ) -> Result<(), SubagentsUnavailable> {
        let Some(view) = self.live_subagent_view() else {
            return Ok(());
        };
        let record = self
            .selected_subagents()
            .ok_or(SubagentsUnavailable::NotRead)?;
        if record.subagents().is_empty() {
            return Err(SubagentsUnavailable::None);
        }
        let ledger = self.selected_ledger();
        let wall_clock = self.wall_clock;
        let next = record
            .step_running(&view.agent_id, forward, |subagent| {
                subagent.is_running(&ledger, self.judged_end(subagent), wall_clock)
            })
            .ok_or(SubagentsUnavailable::NoneRunning)?;
        if next.agent_id != view.agent_id {
            let (agent_id, agent_type) = (next.agent_id.clone(), next.agent_type.clone());
            self.open_subagent_view(&agent_id, &agent_type);
        }
        Ok(())
    }

    /// Where the subagent the pane shows stands in launch order, `(k, n)`, for
    /// the view's title: `None` outside the view, and while the selected session's
    /// record has not arrived or does not list it.
    #[must_use]
    pub fn subagent_view_position(&self) -> Option<(usize, usize)> {
        let view = self.live_subagent_view()?;
        self.selected_subagents()?.position(&view.agent_id)
    }

    /// The selected session's record entry for the subagent the pane shows — its
    /// description, launch time and newest write, for the view's title — or
    /// `None` outside the view and while the record has not arrived or does not
    /// list it.
    #[must_use]
    pub fn viewed_subagent(&self) -> Option<&Subagent> {
        let view = self.live_subagent_view()?;
        self.selected_subagents()?.get(&view.agent_id)
    }

    /// Where the run of the subagent the pane shows stands as of
    /// `App::wall_clock`, for the view's title: [`SubagentStatus::of`] over its
    /// record entry's `newest_write`, whether the selected session's ledger holds
    /// a `failed` notice for it, and the verdict [`judged_end`](Self::judged_end)
    /// stands on: its cached render's (`preview::RenderedPreview::run_ended`),
    /// else a failure remembered for an unmoved transcript, else the record's own
    /// `ended` — the render reads the whole transcript, where the record reads no
    /// tail once the subagent cannot be running. Evicting the render (a
    /// `SubagentsWritten` naming the transcript among the rest) takes its verdict
    /// with it, so the next render judges again. `None` where
    /// [`viewed_subagent`](Self::viewed_subagent) is: without its `newest_write`
    /// no running can be told. Reads no file and no clock.
    #[must_use]
    pub fn subagent_view_status(&self) -> Option<SubagentStatus> {
        let listed = self.viewed_subagent()?;
        let notified = self.selected_ledger().is_failed(&listed.agent_id);
        Some(SubagentStatus::of(
            self.judged_end(listed),
            listed.newest_write,
            self.wall_clock,
            notified,
        ))
    }

    /// The verdict on how `listed`'s own run ended that every failure surface
    /// stands on ([`FailureMemory::judged_end`]): the subagent view's cached full
    /// render when `listed` is the subagent it shows, a failure remembered for an
    /// unmoved transcript, else the record's own. Reads no file and no clock.
    pub fn judged_end(&self, listed: &Subagent) -> Option<RunVerdict> {
        let rendered = self
            .live_subagent_view()
            .filter(|view| view.agent_id == listed.agent_id)
            .and_then(|view| view.cached.as_ref())
            .and_then(|cached| cached.rendered.run_ended);
        self.failure_memory.judged_end(listed, rendered)
    }

    /// The selected session's task ledger, or an empty one with nothing selected:
    /// the notifications [`Subagent::is_failed`] reads with the record, and the one
    /// place that choice is made. Pure.
    #[must_use]
    pub fn selected_ledger(&self) -> Cow<'_, TaskLedger> {
        self.selected_session().map_or_else(
            || Cow::Owned(TaskLedger::default()),
            |s| Cow::Borrowed(&s.task_ledger),
        )
    }

    /// The ids of the selected session's subagents that FAILED
    /// ([`SubagentRecord::failed_ids`], each over [`judged_end`](Self::judged_end))
    /// as its record stands: the set the session's and the subagent view's
    /// delegation lines draw `· failed` from, and the one the session title counts.
    /// EMPTY while the record has not arrived, so a task notice naming no listed
    /// subagent (a background shell's) marks nothing. Reads no file and no clock.
    #[must_use]
    pub fn failed_subagent_ids(&self) -> HashSet<String> {
        let ledger = self.selected_ledger();
        self.selected_subagents()
            .map_or_else(HashSet::new, |record| {
                record.failed_ids(&ledger, |subagent| self.judged_end(subagent))
            })
    }

    /// Bring the cached entry's [`matches`](CachedPreview::matches) up to date with
    /// the active query, recomputing ONLY when the query moved off the entry's key.
    ///
    /// The match source is the RENDERED preview lines, re-searched PER ATOM through
    /// [`SearchIndex::atom_match_positions_with`] — the filter's own finders, so the
    /// pane marks by the rule the row was admitted by, and the only rule that can be
    /// right: a position in `Session::content_index` does not project into these
    /// lines (see [`CachedPreview::matches`]). The `_with` form is the same
    /// function as its one-shot sibling, over a scratch this pass owns: a whole
    /// transcript's lines share ONE set of working buffers rather than allocating a
    /// set each.
    ///
    /// Cost is bounded by ONE SESSION, not by the corpus: this walks the selected
    /// transcript's rendered lines and runs at most once per query change per cached
    /// entry. That is the boundary the per-keystroke nucleo regression lived on the
    /// other side of — scoring EVERY session's megabyte-scale haystack — so keep the
    /// recompute keyed and keep it here.
    fn refresh_preview_matches(&mut self, id: &str) {
        let (source, text) = self.mark_key();
        match self.preview_cache.get(id) {
            // Already computed for this source and text: nothing to do (the common
            // case — the pane redraws several times a second while the text sits
            // still).
            Some(entry) if entry.matches_key.is(source, text) => return,
            Some(_) => {}
            None => return,
        }
        #[cfg(test)]
        {
            self.preview_match_rebuilds += 1;
        }
        // DISJOINT field borrows, so the matcher can be asked while the cached lines
        // are still borrowed: the matcher takes `&self`, so the walk reads the
        // cached lines in place instead of copying the transcript per change.
        let Self {
            preview_cache,
            index,
            query_input,
            find,
            ..
        } = self;
        let (source, key, marker) = match find {
            Some(find) => (MarkSource::Find, &find.input.lines()[0], &find.marker),
            None => (MarkSource::Board, &query_input.lines()[0], &*index),
        };
        let matches = preview_cache.get(id).map_or_else(HashMap::new, |entry| {
            walk_preview_matches(entry, marker, source)
        });
        if let Some(entry) = preview_cache.get_mut(id) {
            entry.matches = matches;
            entry.matches_key = MarkKey {
                source,
                text: key.clone(),
            };
        }
    }

    /// [`refresh_preview_matches`](Self::refresh_preview_matches) for the subagent
    /// view's render. Only the FIND source marks it: the BOARD query never does,
    /// because the content index never held a subagent's text, so a board mark
    /// there would be a hit the list did not count. The find admits nothing, so
    /// that reason does not bind it. Under the board source the entry holds an
    /// empty map under the empty board key, which is also what evicts a find's marks
    /// once the bar closes.
    fn refresh_subagent_matches(&mut self) {
        let Self {
            subagent_view,
            find,
            ..
        } = self;
        let Some(entry) = subagent_view.as_mut().and_then(|view| view.cached.as_mut()) else {
            return;
        };
        match find {
            Some(find) => {
                let text = &find.input.lines()[0];
                if entry.matches_key.is(MarkSource::Find, text) {
                    return;
                }
                entry.matches = walk_preview_matches(entry, &find.marker, MarkSource::Find);
                entry.matches_key = MarkKey {
                    source: MarkSource::Find,
                    text: text.clone(),
                };
            }
            None => {
                if entry.matches_key == MarkKey::default() {
                    return;
                }
                entry.matches = HashMap::new();
                entry.matches_key = MarkKey::default();
            }
        }
    }

    /// Say ONCE, transiently, that a content hit's match is not in the preview.
    ///
    /// Called from the KEYPRESS that could have changed the answer — the query
    /// funnel ([`apply_query_change`](Self::apply_query_change)) and the selection
    /// move ([`move_selection`](Self::move_selection)) — and from nowhere else.
    /// `App::status` is a keypress-scoped surface (AGENTS: STATUS-LINE OWNERSHIP)
    /// whose every other writer is a key handler; deciding this while DRAWING would
    /// put a message on it that the user's last key did not ask about, and re-put it
    /// there on every frame that recomputed the map.
    ///
    /// A keypress does not know the pane's viewport, and does not need to: the
    /// question is whether ANY rendered preview LINE holds ANY atom, which is a fact
    /// about the transcript's rendered TEXT and not about where the pane is scrolled
    /// to. The one piece of geometry it does need is the WIDTH those lines were
    /// rendered at, which the width-scoped preview cache already carries
    /// (`preview_width`). Two honest limits follow. Before the first frame there is
    /// no width — so a query typed at a board that has never drawn stays unexplained
    /// until the user's next key, which is the same key that would have re-asked it
    /// anyway. And a terminal RESIZED between the last frame and this key is
    /// answered at the previous width; that changes only what a shrink-to-fit table
    /// looks like, never which turns survived into the preview, and the next frame
    /// re-renders at the true width regardless.
    ///
    /// Only for a NAME+CONTENT hit whose query is also absent from the row label:
    /// in name-only mode a hit IS its label, and a label hit is right there on the
    /// row the user is looking at, so there is nothing unexplained to explain.
    /// What is left is the content hits — roughly one in eight, measured once —
    /// whose text lives in a turn the preview collapses or drops,
    /// where an unmarked pane would otherwise read as a broken highlight. A
    /// COLLAPSED peer-message node is exactly such a turn: it contributes its one
    /// `◆ message from …` header line and NOTHING of the subagent's `origin.body`,
    /// so a hit that matched only inside a hand-back has no marked line until a
    /// click expands the node — and that click re-renders through
    /// [`toggle_peer_fold`](Self::toggle_peer_fold), whose `ensure_preview` pass
    /// recomputes the marks over the now-longer text. It takes
    /// NO rendered line holding any atom: a query whose words landed on different
    /// lines has marks on screen and explains itself.
    ///
    /// The label is asked through [`SearchIndex::atom_match_positions`] — the SAME
    /// seam the pane's own marks come from — and deliberately NOT through
    /// [`match_indices`](Self::match_indices), which draws the row's highlight. This
    /// is a question about the label's TEXT, and the highlight answers a narrower
    /// one: it applies the WHOLE-STRING rule, requiring EVERY atom in the one string
    /// it was given, so `deploy pipeline` over a label reading `deploy the gateway`
    /// comes back empty even though `deploy` is right there. That miss would let the
    /// board announce a match "outside the previewed transcript" while it sat in the
    /// row's own label. Per atom the refusal is exact: nothing gets said unless NO
    /// atom is in the label AND no atom is in the rendered pane, which is precisely
    /// when the hit really is somewhere neither shows.
    ///
    /// The checks run cheapest-first, because the last of them can render a
    /// transcript that has not been previewed yet. Keyed by `(session, query)` so
    /// the same state of affairs, re-reached by a later key (a mode toggled off and
    /// back on, a selection returning to the row), is stated once rather than on
    /// every visit.
    ///
    /// Nothing is said while the pane shows the subagent view: the view is never
    /// marked, so an unmarked pane there explains itself, and asking the render
    /// would let a keystroke read a subagent's transcript.
    ///
    /// [`SearchIndex::atom_match_positions`]: crate::search::SearchIndex::atom_match_positions
    fn note_match_outside_preview(&mut self) {
        // While the find bar is open the cached map holds ITS marks, which say
        // nothing about where the board query occurs.
        if self.is_finding()
            || self.query_input.is_empty()
            || self.search_mode != SearchMode::NameAndContent
            || !self.pane_layout.shows_preview()
            || self.in_subagent_view()
        {
            return;
        }
        let (Some(id), Some(width)) = (self.selected.clone(), self.preview_width) else {
            return;
        };
        let key = (id, self.query_input.lines()[0].clone());
        if self.preview_match_notice.as_ref() == Some(&key) {
            return;
        }
        let Some(label) = self
            .sessions
            .iter()
            .find(|s| s.session_id == key.0)
            .map(|s| s.label.as_str())
        else {
            return;
        };
        if !self.index.atom_match_positions(label).is_empty() {
            return;
        }
        if !self
            .ensure_preview(width)
            .is_some_and(|entry| entry.matches.is_empty())
        {
            return;
        }
        self.preview_match_notice = Some(key);
        self.set_status_transient(MATCH_OUTSIDE_PREVIEW);
    }

    /// How many rendered transcripts the preview cache holds.
    ///
    /// Test-only: the cache is an internal, but its EVICTION rule is a boundary
    /// worth pinning — a leaked entry for a departed session is invisible
    /// otherwise.
    #[cfg(test)]
    fn preview_cache_len(&self) -> usize {
        self.preview_cache.len()
    }

    /// The wall clock the subagent running check reads (`App::wall_clock`): the
    /// `now` the preview's running list is drawn against, so the draw reads no
    /// clock of its own.
    #[must_use]
    pub fn wall_clock(&self) -> SystemTime {
        self.wall_clock
    }

    /// How many times a subagent's transcript has been rendered for the subagent
    /// view. Test-only, for the module's siblings: the field is private.
    #[cfg(test)]
    pub(crate) fn subagent_renders(&self) -> usize {
        self.subagent_renders
    }

    /// Readable, markdown-styled transcript for the selected session, fit to
    /// `inner_width` (the preview pane's inner content width, in columns) so GFM
    /// tables shrink-to-fit and never wrap. Lazily rendered and cached by id;
    /// a change in `inner_width` clears the cache first (see `preview_cache`).
    /// Empty `Text` when nothing is selected.
    ///
    /// TEST-ONLY, and only since the draw was windowed: this clones the WHOLE
    /// transcript, which is exactly the per-frame cost
    /// [`preview_window`](Self::preview_window) exists to avoid. What is left are
    /// the tests that legitimately want all of it — measuring a whole transcript,
    /// or asserting what the renderer produced — plus warming the cache.
    #[cfg(test)]
    pub fn preview_text(&mut self, inner_width: u16) -> Text<'static> {
        self.ensure_preview(inner_width)
            .map(|p| p.rendered.text.clone())
            .unwrap_or_default()
    }

    /// Screen rows the selected session's transcript occupies once WORD-wrapped at
    /// `inner_width` — the transcript's true content height, which is what the
    /// bottom anchor, the scroll clamp and the scrollbar are all derived from.
    ///
    /// Read off the SAME width-scoped cache the text is drawn from
    /// ([`ensure_preview`](Self::ensure_preview)) as the last entry of the prefix map
    /// measured there by `view::wrapped_row_prefix`, so the height can never describe
    /// a different render than the one on screen. `0` when nothing is selected.
    ///
    /// It counts the TRANSCRIPT and nothing else. A pane showing something else —
    /// the new-session draft card — or showing more than that — the optimistic tail
    /// of an in-flight reply — measures the difference itself at the draw site, since
    /// neither was ever in this cache.
    pub fn preview_wrapped_rows(&mut self, inner_width: u16) -> usize {
        self.ensure_preview(inner_width)
            .map_or(0, CachedPreview::wrapped_rows)
    }

    /// How many LOGICAL lines the selected session's rendered transcript holds.
    ///
    /// The draw asks this — rather than the wrapped height — for the one question
    /// "is there a transcript here at all?", because a wrapped height cannot answer
    /// it: at a degenerate zero-width pane EVERY line measures zero rows, and a
    /// real transcript would read as an empty one.
    pub fn preview_line_count(&mut self, inner_width: u16) -> usize {
        self.ensure_preview(inner_width)
            .map_or(0, |p| p.rendered.text.lines.len())
    }

    /// The screen row the selected session's `line`-th rendered line STARTS on, once
    /// word-wrapped at `inner_width` — an O(1) read of the cached prefix map.
    ///
    /// This is what a search jump scrolls to. It used to be measured by re-wrapping
    /// the transcript's whole prefix on the keypress, which cloned every line above
    /// the target and ran the wrapper over all of them; on a held key that repeated
    /// per repeat. The map already knows the answer.
    ///
    /// `None` when nothing is selected or `line` is past the transcript — a stale
    /// target from a reload that re-rendered under it, which must NOT be jumped to.
    pub(crate) fn preview_rows_above(&mut self, inner_width: u16, line: usize) -> Option<usize> {
        self.ensure_preview(inner_width)?
            .row_prefix
            .get(line)
            .copied()
    }

    /// The selected session's rendered lines a `viewport_h`-row viewport at absolute
    /// wrapped-row `offset` can reach — see [`PreviewWindow`] for what comes back and
    /// why the absolute `start` matters.
    ///
    /// The window is resolved by binary search over the cached prefix map, so the
    /// cost of a frame is the viewport's height and not the transcript's. An empty
    /// window (nothing selected, or an offset past the end) is a pane that draws
    /// nothing, which is what those states show anyway.
    pub(crate) fn preview_window(
        &mut self,
        inner_width: u16,
        offset: usize,
        viewport_h: u16,
    ) -> PreviewWindow {
        let Some(entry) = self.ensure_preview(inner_width) else {
            return PreviewWindow {
                lines: Vec::new(),
                start: 0,
                residual: 0,
            };
        };
        let (range, residual) = view::row_window(&entry.row_prefix, offset, viewport_h);
        PreviewWindow {
            start: range.start,
            lines: entry.rendered.text.lines[range].to_vec(),
            residual,
        }
    }

    /// Where the active mark source's text occurs in the RENDERED preview the pane
    /// shows: line index -> matched CHAR positions (see [`CachedPreview::matches`]).
    ///
    /// Read off the SAME width-scoped cache the text is drawn from, so a marked
    /// position can never describe a different render than the one on screen.
    /// Borrowed rather than cloned: the pane redraws several times a second and
    /// nothing here needs a copy. Empty when nothing is selected, when the source's
    /// text is empty, or when it occurs nowhere in the rendered lines.
    pub fn preview_matches(&mut self, inner_width: u16) -> Option<&HashMap<usize, HashSet<usize>>> {
        self.ensure_preview(inner_width).map(|p| &p.matches)
    }

    /// The wrapped-layout context needed to hit-test a mouse click into a preview:
    /// the per-line wrapped-row PREFIX MAP
    /// ([`row_prefix`](CachedPreview::row_prefix)), the rendered LINES, and EVERY kind
    /// of clickable region — the [`LinkRegion`](preview::LinkRegion)s, the fold-node
    /// [`FoldRegion`](preview::FoldRegion)s (peer messages and injected context
    /// alike) and the delegation lines' [`SubagentRegion`](preview::SubagentRegion)s
    /// — all pulled from the SAME width-scoped cache the view drew from, so a
    /// hit-test can never disagree with what is on screen. `None` when nothing is
    /// selected.
    ///
    /// The region kinds come back TOGETHER, out of ONE cache entry, for the same
    /// reason the renderer emits them from one pass: a click is resolved to a row
    /// once, and a fold whose row was read from a different render than the link
    /// beside it would toggle a node the user did not click. Asking once per kind
    /// is the shape that makes that possible, so do not split this up.
    ///
    /// It hands over the very map the DRAW windows by, and that shared identity is
    /// the point: `view::link_at`, `view::fold_at` and `view::subagent_at` resolve a clicked row to a
    /// logical line through the same binary search `view::row_window` starts the
    /// window with, so the two cannot disagree about which line was painted where.
    /// Answering that from a per-line model instead — as a walk over each line's
    /// display WIDTH did — makes the click's error grow with every wrapping line
    /// above it, without limit on a long transcript.
    ///
    /// The LINES come along because resolving which CELL of that line was clicked is
    /// answered that way on the LINK side — by re-rendering the line rather than by
    /// modelling the wrap (see `view::region_paints_cell`); the fold and delegation
    /// sides need only the map, and `view::content_hit` owns why the cheaper column
    /// answer is enough for them. Everything here is BORROWED, never cloned: a click would otherwise
    /// copy a whole transcript to read one line of it, and every region list rides
    /// in that same borrow rather than paying a clone of its own.
    pub fn preview_hit_context(&mut self, inner_width: u16) -> Option<PreviewHitContext<'_>> {
        self.ensure_preview(inner_width).map(|p| {
            (
                &p.row_prefix[..],
                &p.rendered.text.lines[..],
                &p.rendered.links[..],
                &p.rendered.folds[..],
                &p.rendered.subagents[..],
            )
        })
    }

    /// Open or close the fold node — a peer message or an injected-context node —
    /// keyed by `key`, then keep it on the screen row it was clicked on.
    ///
    /// The ONE place `expanded_peers` is mutated, and it evicts the selected
    /// session's `preview_cache` entry — and the subagent view's render, which
    /// draws its fold nodes from the same set — in the same breath. That pairing is
    /// the whole design: the fold set is deliberately NOT part of the cache key (a
    /// second key component buys a retained collapsed render nobody asks for —
    /// YAGNI), so an entry that outlived a toggle would serve the OLD shape forever,
    /// and the two steps drifting apart is exactly the bug the single call site
    /// prevents.
    ///
    /// It also drops any mouse text selection
    /// ([`drop_preview_selection`](Self::drop_preview_selection)): the re-render
    /// re-numbers the wrapped rows below the node, so the selection's content
    /// anchors — and the text a release would copy — would name other lines.
    /// Here rather than at a caller, so no toggle route can skip it. The
    /// double-click chain survives it, so a quick second press on the header
    /// selects a word instead of toggling the node back.
    ///
    /// `preview_follow_bottom` is deliberately left alone. Expanding grows the
    /// transcript BELOW the node, so a pane pinned to the bottom stays pinned by the
    /// existing clamp, and a pane the user has anchored mid-transcript keeps its
    /// anchor through [`fold_scroll_delta`] — neither wants the follow flag touched.
    ///
    /// Fail-soft throughout: nothing selected, or a key with no region in the
    /// current render, toggles the set and re-renders but moves no scroll.
    pub(crate) fn toggle_peer_fold(&mut self, key: &str, inner_width: u16) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        // Read the BEFORE geometry off the entry that is on screen, so the row the
        // anchor is measured against is the row the user actually clicked.
        let Some(entry) = self.ensure_preview(inner_width) else {
            return;
        };
        let row_prefix_before = entry.row_prefix.clone();
        let content_row = entry
            .rendered
            .folds
            .iter()
            .find(|f| f.key == key)
            .map(|f| f.content_row);

        // Mutate AND evict together. `remove` answers whether the key was open, so
        // one call covers both directions of the toggle (resolved decision 4).
        if !self.expanded_peers.remove(key) {
            self.expanded_peers.insert(key.to_string());
        }
        self.preview_cache.remove(&id);
        if let Some(view) = self.subagent_view.as_mut() {
            view.cached = None;
        }
        // The toggle re-renders the transcript — its lines, its row map and the
        // scroll below all move — so a mouse selection's content anchors would now
        // name other text. Drop it here, beside the mutation, so no route into a
        // toggle can leave a stale highlight (or copy the wrong text on release):
        // the same rule a resize and a re-reading reload follow. The click
        // chain is NOT reset: this toggle is the first click of a possible
        // double-click, whose second press must select a word, not toggle again.
        self.drop_preview_selection();

        let scroll = self.preview_scroll;
        let next = self
            .ensure_preview(inner_width)
            .zip(content_row)
            .map(|(entry, row)| {
                fold_scroll_delta(&row_prefix_before, &entry.row_prefix, row, scroll)
            });
        if let Some(next) = next {
            self.preview_scroll = next;
        }
    }

    /// The marker [`Line`] of the turn sitting at the wrapped visual row `offset` —
    /// the resolved scroll offset the preview pane is drawn at — or `None` when
    /// nothing is selected or the transcript carries no marker at or before that row.
    ///
    /// Pulled from the SAME width-scoped cache the draw windows by: the turn markers
    /// (see [`preview::MarkerLine`]) and the per-line wrapped-row PREFIX MAP that
    /// translates a wrapped row back into a content row (`view::marker_at_top`), so
    /// the sticky banner's pinned row can never describe a different render — or a
    /// different wrap — than the transcript on screen. It is the very map
    /// [`preview_window`](Self::preview_window) takes its window from and
    /// [`preview_hit_context`](Self::preview_hit_context) hit-tests against, so the
    /// banner names the turn whose line the pane actually painted on its top row.
    ///
    /// `offset` is a `usize` row, not a `u16`: it is the same absolute wrapped-row
    /// offset the draw resolves (`App::preview_scroll` is a `u32`), and narrowing it
    /// here would silently pin the wrong turn past 65,535 rows.
    ///
    /// The active query's marks come along ([`view::marker_at_top_marked`]), read from
    /// the SAME [`matches`](CachedPreview::matches) map the window marks its own rows
    /// by — so a query that hits a marker line cannot draw that one line two ways at
    /// once, marked in the transcript and unmarked in the pinned row above it. WHICH
    /// turn is still `view::marker_at_top`'s answer alone.
    pub(crate) fn preview_marker_at(
        &mut self,
        inner_width: u16,
        offset: usize,
    ) -> Option<Line<'static>> {
        let cached = self.ensure_preview(inner_width)?;
        view::marker_at_top_marked(
            &cached.rendered.markers,
            &cached.row_prefix,
            &cached.matches,
            offset,
        )
    }

    /// The selected session's WHOLE rendered transcript at `inner_width` — its
    /// logical lines, their wrapped-row prefix map and its grid table cells' regions — BORROWED from the SAME
    /// width-scoped cache the pane draws from, or `None` when nothing is selected.
    ///
    /// What a released selection is copied from: `view::preview_selection_copy`
    /// redraws the selected rows off screen, a bounded chunk at a time, with the
    /// pane's own widget over these very lines — so rows the pane never drew copy
    /// exactly as it would have drawn them. Borrowed, not cloned: the redraw clones
    /// only the lines each chunk can reach (`view::row_window`), never the whole.
    ///
    /// The table cells' regions ride along from the SAME entry: the highlight reads
    /// them through here too, so what it covers and what the copy takes cannot come
    /// from two renders (`view::TableCells::confine`).
    pub(crate) fn preview_transcript(
        &mut self,
        inner_width: u16,
    ) -> Option<(&[Line<'static>], &[usize], &[preview::CellRegion])> {
        self.ensure_preview(inner_width).map(|p| {
            (
                p.rendered.text.lines.as_slice(),
                p.row_prefix.as_slice(),
                p.rendered.cells.as_slice(),
            )
        })
    }
}

/// The preview scroll offset that holds a toggled node on the SCREEN ROW it was
/// clicked on, given the wrapped-row prefix maps from BEFORE and AFTER the
/// re-render and the node's header line index.
///
/// A node sits on screen row `row_prefix[content_row] - scroll`. Holding that
/// constant across a re-render means moving `scroll` by exactly as much as the
/// node's first wrapped row moved, which is the whole formula:
/// `scroll + after[content_row] - before[content_row]`.
///
/// `content_row` is the node's own header and is STABLE across the toggle — the
/// header line occupies the same content index either way, because expanding only
/// appends body lines BELOW it and nothing above it moves. So in today's renderer
/// the difference is zero and the pane holds still on its own. That is a property
/// of the render, not a guarantee of it: this function is what keeps the anchor
/// correct if a node ever grows a line above its header, and it is the reason the
/// anchoring cannot fail SILENTLY — a wrong answer here shows up as a test failure
/// rather than as a pane that jumps.
///
/// Saturating throughout and index FAIL-SOFT: a `content_row` past either map (a
/// node that stopped existing between the two renders) returns `scroll` untouched
/// rather than guessing, and no arithmetic can wrap past `0` or `u32::MAX`.
fn fold_scroll_delta(
    row_prefix_before: &[usize],
    row_prefix_after: &[usize],
    content_row: usize,
    scroll: u32,
) -> u32 {
    let (Some(&before), Some(&after)) = (
        row_prefix_before.get(content_row),
        row_prefix_after.get(content_row),
    ) else {
        return scroll;
    };
    // Add before subtracting so a node that moved DOWN cannot underflow a
    // small offset on the way, and clamp back into `u32` at the end: the maps
    // are `usize` row counts and the offset every scroll path shares is a `u32`.
    let next = usize::try_from(scroll)
        .unwrap_or(usize::MAX)
        .saturating_add(after)
        .saturating_sub(before);
    u32::try_from(next).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Synthetic session with an explicit id, repo, branch, and cwd.
    fn session(id: &str, repo: &str, branch: Option<&str>, cwd: &str) -> Session {
        Session {
            file: PathBuf::from(format!("/tmp/{id}.jsonl")),
            session_id: id.to_string(),
            cwd: PathBuf::from(cwd),
            git_branch: branch.map(str::to_string),
            timestamp: None,
            repo: repo.to_string(),
            label: format!("label for {id}"),
            root_uuid: None,
            later_roots: Vec::new(),
            lineage_root: None,
            msg_count: 0,
            content_index: String::new(),
            background: false,
            has_agent_name: false,
            has_agent_setting: false,
            failure: None,
            custom_title: None,
            task_ledger: Default::default(),
        }
    }

    /// Like [`session`] but with a concrete timestamp (unix seconds), for
    /// exercising the scope-aware display ordering.
    fn session_ts(
        id: &str,
        repo: &str,
        branch: Option<&str>,
        cwd: &str,
        unix_secs: i64,
    ) -> Session {
        let mut s = session(id, repo, branch, cwd);
        s.timestamp = Some(OffsetDateTime::from_unix_timestamp(unix_secs).unwrap());
        s
    }

    /// An app over `sessions` in [`Scope::All`] (scope does not interfere) with
    /// a throwaway launch dir.
    fn app_all(sessions: Vec<Session>) -> App {
        App::new(sessions, Scope::All, PathBuf::from("/tmp/launch"))
    }

    /// A member of a fork lineage: like [`session_ts`] but carrying the `root`
    /// uuid every member of a lineage copies verbatim.
    ///
    /// Every lineage session is pinned to ONE repo+branch, because the lineage
    /// key is scoped to them (D4) — a fixture that let the branch vary would be
    /// testing the scoping rather than the fold.
    fn session_fork(id: &str, cwd: &str, root: &str, unix_secs: i64) -> Session {
        let mut s = session_ts(id, "repo", Some("main"), cwd, unix_secs);
        s.root_uuid = Some(root.to_string());
        s
    }

    /// The session ids the board would DRAW, in display order — i.e. `filtered`
    /// after the fold, which is the whole point of folding there (D6).
    fn visible_ids(app: &App) -> Vec<&str> {
        app.filtered
            .iter()
            .map(|&i| app.sessions[i].session_id.as_str())
            .collect()
    }

    /// How many lineage members the row for `id` hides — `None` when it hides
    /// nothing and would therefore render no `(+N)` marker.
    fn hidden_for(app: &App, id: &str) -> Option<usize> {
        let index = app.sessions.iter().position(|s| s.session_id == id)?;
        app.hidden.get(&index).copied()
    }

    // --- fork-lineage folding ---------------------------------------------

    #[test]
    fn folding_hides_members_and_keeps_the_head() {
        // The real background-fork shape: ONE conversation in two files sharing a
        // root uuid under one repo+branch. The bg copy kept growing after the
        // fork, so it is the newer member and therefore the head (D1).
        let mut app = app_all(vec![
            session_fork("ancestor", "/tmp/w", "fork-root", 100),
            session_fork("bg", "/tmp/w", "fork-root", 200),
            session_fork("lone", "/tmp/w", "other-root", 50),
        ]);

        // OPEN IS THE DEFAULT: `folded_lineages` starts empty, so the lineage
        // shows its `↳` member without the user doing anything.
        assert_eq!(
            visible_ids(&app),
            vec!["bg", "ancestor", "lone"],
            "the stalled ancestor sits beneath its newest fork by default"
        );
        assert_eq!(
            hidden_for(&app, "bg"),
            None,
            "an open head is standing in for nobody, so it shows no `(+N)`"
        );

        // Folding hides the ancestor behind its head — nothing is dropped.
        app.collapse_selected();
        assert_eq!(visible_ids(&app), vec!["bg", "lone"]);
        assert_eq!(
            hidden_for(&app, "bg"),
            Some(1),
            "the head must report the one member it stands for, so `(+N)` can \
             say the row is not the whole story"
        );
        assert_eq!(
            hidden_for(&app, "lone"),
            None,
            "a session with a lineage of one hides nothing and must never claim \
             a (+N)"
        );

        // Expanding brings the ancestor back.
        app.expand_selected();
        assert_eq!(visible_ids(&app), vec!["bg", "ancestor", "lone"]);
        assert_eq!(hidden_for(&app, "bg"), None);
    }

    #[test]
    fn j_k_walk_an_expanded_head_into_its_own_children() {
        // D6: `filtered`'s order IS the navigation order — `selected_pos`,
        // `move_selection`, `clamp_scroll` and the wheel all read positions in it.
        // So gathering has to leave `j` walking head -> its children -> next head.
        // The interloper is what gives this teeth: it is NEWER than the ancestor,
        // so an ungathered list would read bg -> interloper -> ancestor and `j`
        // would step off the lineage and back onto it.
        let mut app = app_all(vec![
            session_fork("ancestor", "/tmp/w", "fork-root", 100),
            session_fork("bg", "/tmp/w", "fork-root", 300),
            session_fork("interloper", "/tmp/w", "other-root", 200),
        ]);
        app.select_first();
        assert_eq!(
            visible_ids(&app),
            vec!["bg", "ancestor", "interloper"],
            "the ancestor gathers under its head, ahead of the newer interloper"
        );

        // Walk down with `j`, then back up with `k`.
        let mut walk = vec![app.selected.clone().unwrap()];
        for _ in 0..2 {
            app.move_selection(1);
            walk.push(app.selected.clone().unwrap());
        }
        assert_eq!(
            walk,
            vec!["bg", "ancestor", "interloper"],
            "`j` must walk the head into its OWN child before the next head"
        );
        app.move_selection(-1);
        assert_eq!(
            app.selected.as_deref(),
            Some("ancestor"),
            "`k` retraces the same order"
        );
    }

    #[test]
    fn collapsing_with_a_child_selected_retargets_to_the_head() {
        let mut app = app_all(vec![
            session_fork("ancestor", "/tmp/w", "fork-root", 100),
            session_fork("bg", "/tmp/w", "fork-root", 200),
            session_fork("neighbour", "/tmp/w", "other-root", 50),
        ]);
        // Stand on the CHILD — precisely the row the collapse is about to hide.
        app.move_selection(1);
        assert_eq!(app.selected.as_deref(), Some("ancestor"));

        app.collapse_selected();

        assert_eq!(
            app.selected.as_deref(),
            Some("bg"),
            "collapsing must retarget the selection to the lineage head; a \
             selection left on a row the fold removes cannot survive it"
        );
        assert_eq!(
            app.selected_pos(),
            Some(0),
            "the head is a row that is actually on screen"
        );
        assert_eq!(visible_ids(&app), vec!["bg", "neighbour"]);
    }

    #[test]
    fn fold_state_survives_apply_sessions_reorder() {
        // STABLE-ID STATE, applied to the fold. Two lineages of two, open by
        // default; the user folds only the SECOND.
        let a_head = session_fork("a-head", "/tmp/w", "root-a", 400);
        let a_child = session_fork("a-child", "/tmp/w", "root-a", 300);
        let b_head = session_fork("b-head", "/tmp/w", "root-b", 200);
        let b_child = session_fork("b-child", "/tmp/w", "root-b", 100);

        let mut app = app_all(vec![
            a_head.clone(),
            a_child.clone(),
            b_head.clone(),
            b_child.clone(),
        ]);
        app.set_selected(Some("b-head".to_string()));
        app.collapse_selected();
        assert_eq!(visible_ids(&app), vec!["a-head", "a-child", "b-head"]);

        // Reload the SAME four sessions with lineage B first. Every index moves,
        // and A's head index (0) now addresses B's head — so a fold set keyed by
        // index would fold the WRONG lineage and re-open the user's.
        app.apply_sessions(vec![b_head, b_child, a_head, a_child]);

        assert_eq!(
            visible_ids(&app),
            vec!["a-head", "a-child", "b-head"],
            "the fold state names a lineage by its CONTENT, so reordering the \
             sessions vec must not move it onto a different lineage"
        );
        assert_eq!(
            hidden_for(&app, "b-head"),
            Some(1),
            "the lineage the user folded is still folded"
        );
        assert_eq!(
            hidden_for(&app, "a-head"),
            None,
            "and the one they left alone is still open"
        );
    }

    #[test]
    fn a_reload_that_hides_the_selection_auto_expands_its_lineage() {
        // A lineage the user FOLDED: `mine` heads it and shows `(+1)`.
        let mut app = app_all(vec![
            session_fork("mine", "/tmp/w", "fork-root", 100),
            session_fork("older", "/tmp/w", "fork-root", 50),
            session_fork("neighbour", "/tmp/w", "other-root", 40),
        ]);
        app.set_selected(Some("mine".to_string()));
        app.collapse_selected();
        assert_eq!(visible_ids(&app), vec!["mine", "neighbour"]);

        // Now a background hand-off forks the transcript. The autorefresh brings
        // in a NEWER copy sharing the root, which takes over as head and would
        // fold the user's own row away underneath their cursor.
        app.apply_sessions(vec![
            session_fork("mine", "/tmp/w", "fork-root", 100),
            session_fork("older", "/tmp/w", "fork-root", 50),
            session_fork("neighbour", "/tmp/w", "other-root", 40),
            session_fork("forked-off", "/tmp/w", "fork-root", 200),
        ]);

        assert_eq!(
            app.selected.as_deref(),
            Some("mine"),
            "the selected session still exists, so a fork appearing in the \
             background must never move the user's place"
        );
        assert_eq!(
            visible_ids(&app),
            vec!["forked-off", "mine", "older", "neighbour"],
            "its lineage auto-opens, rather than the selection clamping to a \
             neighbour"
        );
    }

    /// The default case of the test above: a lineage the user never folded takes
    /// a new fork in as another `↳` row, and the cursor stays where it was.
    #[test]
    fn a_fork_appearing_in_the_background_joins_an_open_lineage() {
        let mut app = app_all(vec![
            session_fork("mine", "/tmp/w", "fork-root", 100),
            session_fork("neighbour", "/tmp/w", "other-root", 50),
        ]);
        assert_eq!(app.selected.as_deref(), Some("mine"));

        app.apply_sessions(vec![
            session_fork("mine", "/tmp/w", "fork-root", 100),
            session_fork("neighbour", "/tmp/w", "other-root", 50),
            session_fork("forked-off", "/tmp/w", "fork-root", 200),
        ]);

        assert_eq!(app.selected.as_deref(), Some("mine"));
        assert_eq!(
            visible_ids(&app),
            vec!["forked-off", "mine", "neighbour"],
            "the new copy heads an open lineage, with the user's row beneath it"
        );
        assert_eq!(hidden_for(&app, "forked-off"), None, "no `(+N)` fold");
    }

    #[test]
    fn scope_toggle_preserves_fold_state() {
        let here = unique_temp_dir("fold-scope");
        let launch = resolve_dir(&here);
        let cwd = here.to_str().unwrap();
        let mut app = App::new(
            vec![
                session_fork("ancestor", cwd, "fork-root", 100),
                session_fork("bg", cwd, "fork-root", 200),
                session_fork("out-head", "/tmp/somewhere-else", "out-root", 60),
                session_fork("out-child", "/tmp/somewhere-else", "out-root", 50),
            ],
            Scope::All,
            launch,
        );
        // The board starts in the all scope, so it is a `-a` board: the flag
        // that put it there is also what keeps that scope on the key.
        app.all_scope_enabled = true;
        // Fold the out-of-folder lineage; leave the in-folder one open. Standing
        // on a row the scope is about to drop makes the restore path run against a
        // selection that is GONE rather than merely folded.
        app.set_selected(Some("out-head".to_string()));
        app.collapse_selected();
        assert_eq!(visible_ids(&app), vec!["bg", "ancestor", "out-head"]);
        assert_eq!(app.selected.as_deref(), Some("out-head"));

        // Walk the WHOLE three-scope cycle back to where it started, so every
        // step of the key is covered rather than just the first two.
        app.toggle_scope();
        assert_eq!(app.scope, Scope::CurrentFolder);
        assert_eq!(
            visible_ids(&app),
            vec!["bg", "ancestor"],
            "scoping to the folder drops the outside rows, but says nothing \
             about lineages and must not touch the one the user left open"
        );

        app.toggle_scope();
        assert_eq!(app.scope, Scope::Project);
        assert_eq!(
            visible_ids(&app),
            vec!["bg", "ancestor"],
            "the project scope spans the launch dir's repo ROOT, and the \
             outside rows sit in an unrelated root, so neither arm admits them \
             — and it likewise leaves the fold alone"
        );

        app.toggle_scope();
        assert_eq!(app.scope, Scope::All);
        assert_eq!(
            visible_ids(&app),
            vec!["bg", "ancestor", "out-head"],
            "back in the all scope the open lineage is still open AND the \
             folded one is still folded: a row leaving the scope must never \
             unfold its own lineage behind the user's back"
        );

        let _ = std::fs::remove_dir_all(&here);
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!("snapback-app-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    // --- selection preservation by id across a reload ---------------------

    #[test]
    fn reload_preserves_selection_by_id_not_index() {
        // Distinct single-session groups; All-scope display order is driven by
        // each group's timestamp, most-recent first -> [a, b, c, d].
        let v1 = vec![
            session_ts("a", "r1", Some("main"), "/tmp/a", 400),
            session_ts("b", "r2", Some("main"), "/tmp/b", 300),
            session_ts("c", "r3", Some("main"), "/tmp/c", 200),
            session_ts("d", "r4", Some("main"), "/tmp/d", 100),
        ];
        let mut app = app_all(v1);
        // Select "c" at display position 2.
        app.move_selection(2);
        assert_eq!(app.selected.as_deref(), Some("c"));
        assert_eq!(app.selected_pos(), Some(2));

        // Reload with the SAME ids but new timestamps that float "c" to the top
        // (display order becomes [c, d, b, a]); the raw array index of "c" (2)
        // no longer matches its display position.
        let v2 = vec![
            session_ts("a", "r1", Some("main"), "/tmp/a", 100),
            session_ts("b", "r2", Some("main"), "/tmp/b", 200),
            session_ts("c", "r3", Some("main"), "/tmp/c", 400),
            session_ts("d", "r4", Some("main"), "/tmp/d", 300),
        ];
        app.apply_sessions(v2);

        // The stable id survived; its position tracked the new display order.
        assert_eq!(
            app.selected.as_deref(),
            Some("c"),
            "selection must follow the stable id across a reorder"
        );
        assert_eq!(app.selected_pos(), Some(0));
    }

    #[test]
    fn reload_clamps_to_nearest_when_selected_id_vanishes() {
        // Display order [a, b, c, d] by timestamp desc.
        let v1 = vec![
            session_ts("a", "r1", Some("main"), "/tmp/a", 400),
            session_ts("b", "r2", Some("main"), "/tmp/b", 300),
            session_ts("c", "r3", Some("main"), "/tmp/c", 200),
            session_ts("d", "r4", Some("main"), "/tmp/d", 100),
        ];
        let mut app = app_all(v1);
        // Select "c" at display position 2.
        app.move_selection(2);
        assert_eq!(app.selected.as_deref(), Some("c"));
        assert_eq!(app.selected_pos(), Some(2));

        // Reload with "c" removed; display order is [a, b, d]. Previous position
        // 2 clamps to the last row, which is "d" — the nearest surviving row.
        let v3 = vec![
            session_ts("a", "r1", Some("main"), "/tmp/a", 400),
            session_ts("b", "r2", Some("main"), "/tmp/b", 300),
            session_ts("d", "r4", Some("main"), "/tmp/d", 100),
        ];
        app.apply_sessions(v3);
        assert_eq!(
            app.selected.as_deref(),
            Some("d"),
            "a vanished id must clamp to the nearest surviving row by position"
        );
        assert_eq!(app.selected_pos(), Some(2));
    }

    // --- soft-hide (persisted visibility) ---------------------------------

    /// Task 3.2: the persisted hidden set is a PRESENTATION filter. A hidden id
    /// is dropped from the visible list by default and kept (for the view to
    /// mark) when the show-hidden toggle is on.
    #[test]
    fn a_hidden_id_is_excluded_by_default_and_present_when_show_hidden() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hidden-filter");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        // Session ids are prefixed so a leaked `SNAPBACK_CONFIG_DIR` (this test
        // sets it process-wide) can never collide with another concurrent test's
        // session ids, since `App::new` loads the hidden set from that env.
        let mut app = app_all(vec![
            session("sbhide-a", "r1", Some("main"), "/tmp/a"),
            session("sbhide-b", "r2", Some("main"), "/tmp/b"),
            session("sbhide-c", "r3", Some("main"), "/tmp/c"),
        ]);
        assert_eq!(
            visible_ids(&app),
            vec!["sbhide-a", "sbhide-b", "sbhide-c"],
            "nothing is hidden yet, so every session is visible"
        );

        // Hide the middle session in the persisted set and re-filter.
        app.hidden_ids.insert("sbhide-b".to_string());
        app.recompute_filtered();
        assert_eq!(
            visible_ids(&app),
            vec!["sbhide-a", "sbhide-c"],
            "a hidden id is dropped from the board by default"
        );

        // Reveal hidden rows: the hidden id returns, still in display order, so
        // the view can render it dimmed and marked.
        app.show_hidden = true;
        app.recompute_filtered();
        assert_eq!(
            visible_ids(&app),
            vec!["sbhide-a", "sbhide-b", "sbhide-c"],
            "show_hidden keeps hidden rows in the visible set"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Task 3.3: hiding the SELECTED row shrinks the visible list and clamps the
    /// selection to the nearest surviving row (never auto-revealing the hidden
    /// row — the contrast with the fold's `reveal_hidden`); toggling show-hidden
    /// brings the row back without un-hiding it.
    #[test]
    fn hiding_the_selected_row_clamps_selection_and_show_hidden_restores_it() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-selected");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        // Prefixed ids: see the note in the filter test above (leaked env dir).
        let mut app = app_all(vec![
            session("sbhide-a", "r1", Some("main"), "/tmp/a"),
            session("sbhide-b", "r2", Some("main"), "/tmp/b"),
            session("sbhide-c", "r3", Some("main"), "/tmp/c"),
        ]);
        // Stand on the LAST row so hiding it must clamp, not stay put.
        app.move_selection(2);
        assert_eq!(app.selected.as_deref(), Some("sbhide-c"));

        app.toggle_hidden_selected();
        assert_eq!(
            visible_ids(&app),
            vec!["sbhide-a", "sbhide-b"],
            "hiding the selected row shrinks the visible list"
        );
        assert_eq!(
            app.selected.as_deref(),
            Some("sbhide-b"),
            "the selection clamps to the nearest surviving row, and the hidden \
             row is NOT auto-revealed to keep the cursor on it"
        );

        // Reveal hidden rows: the hidden row is back, but it stays HIDDEN in the
        // persisted set (show-hidden reveals, it does not un-hide).
        app.toggle_show_hidden();
        assert_eq!(
            visible_ids(&app),
            vec!["sbhide-a", "sbhide-b", "sbhide-c"],
            "toggling show-hidden brings the hidden row back onto the board"
        );
        assert!(
            app.hidden_ids.contains("sbhide-c"),
            "revealing a hidden row must not remove it from the persisted set"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hiding a folded fork lineage hides EVERY nested member, and exposing brings
    /// the whole lineage back — the family flips as a unit and never sheds only its
    /// head (which would let the fold re-head to a surviving fork).
    #[test]
    fn ctrl_x_x_hides_and_exposes_a_whole_fork_lineage_together() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-lineage");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        // A 3-fork lineage (shared root) folds to one visible head; an unrelated
        // singleton must NOT be swept in.
        let mut app = app_all(vec![
            session_fork("sbfork-new", "/tmp/p", "root-1", 300), // newest → head
            session_fork("sbfork-mid", "/tmp/p", "root-1", 200),
            session_fork("sbfork-old", "/tmp/p", "root-1", 100),
            session_ts("sbsolo", "repo", Some("main"), "/tmp/p", 50),
        ]);
        assert!(
            visible_ids(&app).contains(&"sbfork-new"),
            "the folded lineage head is on the board before hiding"
        );

        // Hide the folded lineage head.
        app.set_selected(Some("sbfork-new".to_string()));
        app.toggle_hidden_selected();

        for member in ["sbfork-new", "sbfork-mid", "sbfork-old"] {
            assert!(
                app.hidden_ids.contains(member),
                "{member} must be hidden with the rest of its lineage"
            );
        }
        let visible = visible_ids(&app);
        assert!(
            !["sbfork-new", "sbfork-mid", "sbfork-old"]
                .iter()
                .any(|m| visible.contains(m)),
            "no lineage member survives on the board: {visible:?}"
        );
        assert!(
            visible.contains(&"sbsolo"),
            "the unrelated singleton is untouched"
        );

        // Reveal, then expose the lineage from its head: every member clears.
        app.toggle_show_hidden();
        app.set_selected(Some("sbfork-new".to_string()));
        app.toggle_hidden_selected();
        assert!(
            ["sbfork-new", "sbfork-mid", "sbfork-old"]
                .iter()
                .all(|m| !app.hidden_ids.contains(*m)),
            "exposing the lineage clears every member from the hidden set"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Index into `app.sessions` of the session `id`.
    fn index_of(app: &App, id: &str) -> usize {
        app.sessions
            .iter()
            .position(|s| s.session_id == id)
            .expect("the session is in the store")
    }

    /// The row role [`is_lineage_child`] gives the session `id` on `app`'s board.
    fn is_child_row(app: &App, id: &str) -> bool {
        is_lineage_child(&app.sessions, &app.filtered, index_of(app, id))
    }

    /// The ids among `ids` that are in the hidden set `set`, in `ids`' order.
    fn hidden_among<'a>(set: &HashSet<String>, ids: &[&'a str]) -> Vec<&'a str> {
        ids.iter().copied().filter(|id| set.contains(*id)).collect()
    }

    /// The `↳` indent the board draws and the row role delete and move read
    /// are ONE fact: for every session row `build_rows` emits, `child` equals
    /// `is_lineage_child`, on a folded board and an expanded one.
    #[test]
    fn is_lineage_child_agrees_with_the_rendered_indent() {
        let mut app = app_all(vec![
            session_fork("sbrole-new", "/tmp/p", "role-root", 300),
            session_fork("sbrole-mid", "/tmp/p", "role-root", 200),
            session_fork("sbrole-old", "/tmp/p", "role-root", 100),
            session_fork("sbrole-lone", "/tmp/p", "lone-root", 250),
            session_ts("sbrole-rootless", "repo", Some("main"), "/tmp/p", 50),
        ]);
        app.fold_every_lineage();
        // How many child rows the board draws, asserting on the way that each
        // session row's indent agrees with the helper.
        let drawn_children = |app: &App| -> usize {
            let mut children = 0;
            for row in app.rows() {
                if let Row::Session { index, child, .. } = row {
                    assert_eq!(
                        child,
                        is_lineage_child(&app.sessions, &app.filtered, index),
                        "the indent and the row role disagree for {}",
                        app.sessions[index].session_id
                    );
                    children += usize::from(child);
                }
            }
            children
        };

        assert_eq!(drawn_children(&app), 0, "a folded board draws no `↳` row");
        assert!(!is_child_row(&app, "sbrole-new"), "a folded head");
        assert!(
            !is_child_row(&app, "sbrole-mid"),
            "a member folded away is absent from `filtered`, so it is no child"
        );
        assert!(!is_child_row(&app, "sbrole-lone"), "a lineage of one");
        assert!(!is_child_row(&app, "sbrole-rootless"), "a rootless session");

        app.set_selected(Some("sbrole-new".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(visible_ids(&app).len(), 5, "premise: the lineage is open");
        assert_eq!(drawn_children(&app), 2, "an open lineage draws its members");
        assert!(!is_child_row(&app, "sbrole-new"), "an expanded head");
        assert!(is_child_row(&app, "sbrole-mid"), "an expanded member");
        assert!(is_child_row(&app, "sbrole-old"), "an expanded member");
        assert!(!is_child_row(&app, "sbrole-lone"), "a lineage of one");
        assert!(!is_child_row(&app, "sbrole-rootless"), "a rootless session");
    }

    /// Show-hidden mode decides which member heads a lineage, and the row role
    /// follows it: a hidden newest member is off the board (the next one heads)
    /// until show-hidden is on, when it heads and the old head becomes a `↳` row.
    #[test]
    fn is_lineage_child_follows_show_hidden() {
        let mut app = app_all(vec![
            session_fork("sbshow-new", "/tmp/p", "show-root", 300),
            session_fork("sbshow-mid", "/tmp/p", "show-root", 200),
            session_fork("sbshow-old", "/tmp/p", "show-root", 100),
        ]);
        app.fold_every_lineage();
        app.hidden_ids.insert("sbshow-new".to_string());
        app.recompute_filtered();
        app.set_selected(Some("sbshow-mid".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(
            visible_ids(&app),
            vec!["sbshow-mid", "sbshow-old"],
            "premise: the lineage is open without its hidden member"
        );
        assert!(
            !is_child_row(&app, "sbshow-mid"),
            "mid heads while new is hidden"
        );
        assert!(is_child_row(&app, "sbshow-old"));

        app.toggle_show_hidden();
        assert_eq!(
            visible_ids(&app),
            vec!["sbshow-new", "sbshow-mid", "sbshow-old"],
            "premise: show-hidden brings the hidden member back into the fold"
        );
        assert!(
            !is_child_row(&app, "sbshow-new"),
            "the hidden member now heads"
        );
        assert!(
            is_child_row(&app, "sbshow-mid"),
            "and the old head is a `↳` row"
        );
        assert!(is_child_row(&app, "sbshow-old"));
    }

    /// `Ctrl-X x` on a `↳` row hides, and un-hides, that session ALONE: the head
    /// stays, so nothing re-heads and the rest of the lineage stays on the board.
    #[test]
    fn ctrl_x_x_on_a_child_row_hides_only_that_member() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-child");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbchild-new", "sbchild-mid", "sbchild-old"];
        let mut app = app_all(vec![
            session_fork("sbchild-new", "/tmp/p", "child-root", 300),
            session_fork("sbchild-mid", "/tmp/p", "child-root", 200),
            session_fork("sbchild-old", "/tmp/p", "child-root", 100),
        ]);
        app.fold_every_lineage();
        app.set_selected(Some("sbchild-new".to_string()));
        app.toggle_selected_lineage();
        app.set_selected(Some("sbchild-mid".to_string()));
        assert!(is_child_row(&app, "sbchild-mid"), "premise: a `↳` row");

        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbchild-mid"],
            "only the `↳` row is hidden"
        );
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            vec!["sbchild-mid"],
            "and only it is persisted"
        );
        assert_eq!(
            visible_ids(&app),
            vec!["sbchild-new", "sbchild-old"],
            "the head and the other member stay on the board"
        );

        app.toggle_show_hidden();
        app.set_selected(Some("sbchild-mid".to_string()));
        assert!(
            is_child_row(&app, "sbchild-mid"),
            "premise: still a `↳` row"
        );
        app.toggle_hidden_selected();
        assert!(
            hidden_among(&app.hidden_ids, &members).is_empty(),
            "un-hiding from the `↳` row exposes it alone (nothing else was hidden)"
        );
        assert!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            )
            .is_empty(),
            "the un-hide is persisted"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The accepted side effect of pivoting on the head: un-hiding a lineage from
    /// its head row exposes EVERY member, including a `↳` member hidden on its
    /// own before the lineage was hidden.
    #[test]
    fn unhiding_from_the_head_also_exposes_a_child_hidden_alone() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("unhide-head");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbside-new", "sbside-mid", "sbside-old"];
        let mut app = app_all(vec![
            session_fork("sbside-new", "/tmp/p", "side-root", 300),
            session_fork("sbside-mid", "/tmp/p", "side-root", 200),
            session_fork("sbside-old", "/tmp/p", "side-root", 100),
        ]);
        app.set_selected(Some("sbside-new".to_string()));
        app.toggle_selected_lineage();
        app.set_selected(Some("sbside-mid".to_string()));
        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbside-mid"],
            "premise: the `↳` member is hidden on its own"
        );

        app.set_selected(Some("sbside-new".to_string()));
        assert!(!is_child_row(&app, "sbside-new"), "premise: the head row");
        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            members.to_vec(),
            "hiding from the head hides the whole lineage"
        );

        app.toggle_show_hidden();
        app.set_selected(Some("sbside-new".to_string()));
        assert!(
            !is_child_row(&app, "sbside-new"),
            "premise: still the head row"
        );
        app.toggle_hidden_selected();
        assert!(
            hidden_among(&app.hidden_ids, &members).is_empty(),
            "un-hiding from the head exposes every member, the one hidden alone too"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reach rule [`stands_for_others`] gives the session `id` on `app`'s board.
    fn stands_row(app: &App, id: &str) -> bool {
        stands_for_others(&app.sessions, &app.filtered, &app.hidden, index_of(app, id))
    }

    /// The `(+N)` and `↳` rows the board draws and the reach `Ctrl-X x` reads are
    /// ONE fact: for every session row `build_rows` emits, `stands_for_others`
    /// holds exactly when the row is not a `↳` row and either shows `(+N)` or has
    /// a `↳` row of its own lineage drawn on the same board — folded, expanded,
    /// with members hidden (show-hidden off and on), and under a query.
    #[test]
    fn stands_for_others_agrees_with_the_rendered_rows() {
        let mut app = app_all(vec![
            session_fork("sbstand-new", "/tmp/p", "stand-root", 300),
            session_fork("sbstand-mid", "/tmp/p", "stand-root", 200),
            session_fork("sbstand-old", "/tmp/p", "stand-root", 100),
            session_fork("sbstand-lone", "/tmp/p", "lone-root", 250),
            session_ts("sbstand-rootless", "repo", Some("main"), "/tmp/p", 50),
        ]);
        app.fold_every_lineage();
        // The oracle reads the RENDERED rows alone, never the helper's inputs.
        // Asserts every session row and returns how many stand for others.
        let standing_rows = |app: &App| -> usize {
            let rows = app.rows();
            let child_keys: Vec<LineageKey> = rows
                .iter()
                .filter_map(|row| match *row {
                    Row::Session {
                        index, child: true, ..
                    } => lineage::lineage_key(&app.sessions[index]),
                    _ => None,
                })
                .collect();
            let mut standing = 0;
            for row in &rows {
                if let Row::Session {
                    index,
                    hidden,
                    child,
                } = *row
                {
                    let has_child_rows = lineage::lineage_key(&app.sessions[index])
                        .is_some_and(|key| child_keys.contains(&key));
                    let drawn = !child && (hidden > 0 || has_child_rows);
                    assert_eq!(
                        stands_for_others(&app.sessions, &app.filtered, &app.hidden, index),
                        drawn,
                        "the rendered rows and the reach rule disagree for {}",
                        app.sessions[index].session_id
                    );
                    standing += usize::from(drawn);
                }
            }
            standing
        };

        // (i) Folded.
        assert_eq!(standing_rows(&app), 1);
        assert!(stands_row(&app, "sbstand-new"), "a folded `(+N)` head");
        assert!(
            !stands_row(&app, "sbstand-mid"),
            "an index absent from `filtered`"
        );
        assert!(!stands_row(&app, "sbstand-lone"), "a lone session");
        assert!(!stands_row(&app, "sbstand-rootless"), "a rootless session");

        // (ii) The lineage expanded.
        app.set_selected(Some("sbstand-new".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(visible_ids(&app).len(), 5, "premise: the lineage is open");
        assert_eq!(standing_rows(&app), 1);
        assert!(stands_row(&app, "sbstand-new"), "an expanded head");
        assert!(!stands_row(&app, "sbstand-mid"), "a `↳` row");
        assert!(!stands_row(&app, "sbstand-old"), "a `↳` row");
        app.toggle_selected_lineage();
        assert_eq!(visible_ids(&app).len(), 3, "premise: folded again");

        // (iii) The newest member hidden: show-hidden off, then on.
        app.hidden_ids.insert("sbstand-new".to_string());
        app.recompute_filtered();
        assert_eq!(hidden_for(&app, "sbstand-mid"), Some(1), "premise");
        assert_eq!(standing_rows(&app), 1);
        assert!(
            stands_row(&app, "sbstand-mid"),
            "the next member heads `(+1)`"
        );
        assert!(!stands_row(&app, "sbstand-new"), "a hidden member is off");
        app.toggle_show_hidden();
        assert_eq!(hidden_for(&app, "sbstand-new"), Some(2), "premise");
        assert_eq!(standing_rows(&app), 1);
        assert!(
            stands_row(&app, "sbstand-new"),
            "hidden members take part in the fold under show-hidden"
        );
        assert!(!stands_row(&app, "sbstand-mid"), "folded away again");

        // Every other member hidden, show-hidden off: the head stands alone.
        app.toggle_show_hidden();
        app.hidden_ids.clear();
        app.hidden_ids.insert("sbstand-mid".to_string());
        app.hidden_ids.insert("sbstand-old".to_string());
        app.recompute_filtered();
        assert_eq!(hidden_for(&app, "sbstand-new"), None, "premise: no `(+N)`");
        assert_eq!(standing_rows(&app), 0);
        assert!(
            !stands_row(&app, "sbstand-new"),
            "a head whose copies are all hidden"
        );

        // (iv) A live query matching only the OLDEST member's label.
        app.hidden_ids.clear();
        app.recompute_filtered();
        app.push_query_str("sbstand-old");
        assert_eq!(
            visible_ids(&app),
            vec!["sbstand-old"],
            "premise: only the oldest member matches"
        );
        assert_eq!(standing_rows(&app), 0);
        assert!(
            !stands_row(&app, "sbstand-old"),
            "the lone-looking match under a query"
        );
        assert!(
            !stands_row(&app, "sbstand-new"),
            "a head the query filtered out is absent from `filtered`"
        );
    }

    /// The reported bug: searching for an old copy and pressing `Ctrl-X x` must
    /// hide THAT row alone. Nothing else of its lineage is on the board, so the
    /// newest session must not vanish with it.
    #[test]
    fn ctrl_x_x_under_a_query_hides_only_the_lone_looking_row() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-query");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbquery-new", "sbquery-mid", "sbquery-old"];
        let mut app = app_all(vec![
            session_fork("sbquery-new", "/tmp/p", "query-root", 300),
            session_fork("sbquery-mid", "/tmp/p", "query-root", 200),
            session_fork("sbquery-old", "/tmp/p", "query-root", 100),
        ]);
        app.fold_every_lineage();
        app.push_query_str("sbquery-old");
        app.set_selected(Some("sbquery-old".to_string()));
        assert_eq!(
            visible_ids(&app),
            vec!["sbquery-old"],
            "premise: the only member on the board"
        );
        assert_eq!(hidden_for(&app, "sbquery-old"), None, "premise: no `(+N)`");

        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbquery-old"],
            "only the lone-looking row is hidden"
        );
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            vec!["sbquery-old"],
            "and only it is persisted"
        );

        app.clear_query();
        assert_eq!(
            visible_ids(&app),
            vec!["sbquery-new"],
            "the newest session is back on the board"
        );
        assert_eq!(
            hidden_for(&app, "sbquery-new"),
            Some(1),
            "heading the one member still visible"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Delete lineage (N)` and `Move lineage (N)` both take their set from
    /// `lineage_choice`, so this pins what they now cover: forks made AFTER the
    /// parent compacted (their first root is one of the parent's later roots) are
    /// members, read off the committed compaction fixture through the real store.
    /// Before roots were linked the parent's row offered no lineage at all.
    #[test]
    fn lineage_choice_from_the_parents_head_row_includes_post_compaction_forks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("compaction_store");
        let mut app = app_all(crate::store::SessionStore::load_from(&root));
        app.fold_every_lineage();
        app.set_selected(Some("sess-compact-parent-1".to_string()));

        assert_eq!(
            hidden_for(&app, "sess-compact-parent-1"),
            Some(2),
            "premise: the parent's folded row stands for both forks"
        );
        let mut members = app.lineage_choice().expect("a head row offers its lineage");
        members.sort();
        assert_eq!(
            members,
            vec![
                "sess-compact-fork-1".to_string(),
                "sess-compact-fork-2".to_string(),
                "sess-compact-parent-1".to_string(),
            ],
            "the unrelated session in the same folder is not swept in"
        );
    }

    /// A head whose copies are all already hidden (show-hidden off) stands alone,
    /// so `Ctrl-X x` reaches that row alone.
    ///
    /// For this shape the resulting set equals what the whole-lineage rule
    /// produces, because the siblings were already in it. So the REACH assertion
    /// before the toggle is the one that can fail; a set assertion alone could not.
    #[test]
    fn ctrl_x_x_on_a_head_whose_copies_are_all_hidden_hides_only_itself() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-lone-head");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbalone-new", "sbalone-mid", "sbalone-old"];
        // Hidden on DISK before the board loads: a hide's save adopts what disk
        // holds, so a copy hidden only in memory would not survive it.
        crate::hidden::seed_hidden(&crate::config::state_dir(), &["sbalone-mid", "sbalone-old"]);
        let mut app = app_all(vec![
            session_fork("sbalone-new", "/tmp/p", "alone-root", 300),
            session_fork("sbalone-mid", "/tmp/p", "alone-root", 200),
            session_fork("sbalone-old", "/tmp/p", "alone-root", 100),
        ]);
        app.set_selected(Some("sbalone-new".to_string()));
        assert_eq!(
            visible_ids(&app),
            vec!["sbalone-new"],
            "premise: the head alone on the board"
        );
        assert_eq!(hidden_for(&app, "sbalone-new"), None, "premise: no `(+N)`");
        assert!(
            app.lineage_choice().is_some(),
            "premise: delete and move would still offer the lineage"
        );

        assert_eq!(
            app.hide_choice(),
            None,
            "the reach is the row alone: nothing on the board stands with it"
        );
        app.toggle_hidden_selected();
        assert!(app.hidden_ids.contains("sbalone-new"), "the head is hidden");
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            members.to_vec(),
            "persisted beside the copies hidden before"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With show-hidden on, hidden members take part in the fold, so a fully
    /// hidden lineage draws a `(+N)` head, and un-hiding from it brings the WHOLE
    /// lineage back.
    #[test]
    fn ctrl_x_x_unhides_a_whole_lineage_from_its_plus_n_head_under_show_hidden() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("unhide-plus-n");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbplus-new", "sbplus-mid", "sbplus-old"];
        // Hidden on DISK, so the un-hide below has a persisted hide to remove.
        crate::hidden::seed_hidden(&crate::config::state_dir(), &members);
        let mut app = app_all(vec![
            session_fork("sbplus-new", "/tmp/p", "plus-root", 300),
            session_fork("sbplus-mid", "/tmp/p", "plus-root", 200),
            session_fork("sbplus-old", "/tmp/p", "plus-root", 100),
        ]);
        app.fold_every_lineage();
        app.toggle_show_hidden();
        app.set_selected(Some("sbplus-new".to_string()));
        assert_eq!(
            hidden_for(&app, "sbplus-new"),
            Some(2),
            "premise: the hidden members fold under a `(+N)` head"
        );

        app.toggle_hidden_selected();
        assert!(
            hidden_among(&app.hidden_ids, &members).is_empty(),
            "every member is un-hidden"
        );
        assert!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            )
            .is_empty(),
            "the un-hide is persisted"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The session rows the board draws, as `(id, (+N) count, drawn ↳)`, in
    /// display order; group rows are skipped.
    fn drawn_rows(app: &App) -> Vec<(&str, usize, bool)> {
        app.rows()
            .into_iter()
            .filter_map(|row| match row {
                Row::Session {
                    index,
                    hidden,
                    child,
                } => Some((app.sessions[index].session_id.as_str(), hidden, child)),
                Row::Group { .. } => None,
            })
            .collect()
    }

    /// The ids [`on_screen_lineage`] gives the session `id` on `app`'s board, in
    /// the order it returns them.
    fn on_screen_ids<'a>(app: &'a App, id: &str) -> Option<Vec<&'a str>> {
        on_screen_lineage(
            &app.sessions,
            &app.unfolded,
            &app.filtered,
            &app.hidden,
            index_of(app, id),
        )
        .map(|members| {
            members
                .into_iter()
                .map(|i| app.sessions[i].session_id.as_str())
                .collect()
        })
    }

    /// The oracle of [`on_screen_lineage_agrees_with_the_rendered_rows`]: it reads
    /// the RENDERED rows alone, never the helper's inputs. Every session row's
    /// on-screen set must be `None` exactly when the row stands for no other, and
    /// otherwise hold the row plus as many members of its own lineage as its
    /// `(+N)` counts or its `↳` rows show. Each folded head is then OPENED, and the
    /// ids drawn (the head and its `↳` rows) must be the ids its call named; it is
    /// folded back after, and the selection restored, so a later show-hidden flip
    /// cannot auto-reveal a lineage from where this left it. Returns how many rows
    /// stand for others.
    fn assert_on_screen_matches_the_rows(app: &mut App) -> usize {
        let selected = app.selected.clone();
        let rows = app.rows();
        let child_keys: Vec<LineageKey> = rows
            .iter()
            .filter_map(|row| match *row {
                Row::Session {
                    index, child: true, ..
                } => lineage::lineage_key(&app.sessions[index]),
                _ => None,
            })
            .collect();
        let mut standing = 0;
        let mut folded_heads: Vec<(String, Vec<String>)> = Vec::new();
        for row in &rows {
            let Row::Session {
                index,
                hidden,
                child,
            } = *row
            else {
                continue;
            };
            let id = app.sessions[index].session_id.clone();
            let key = lineage::lineage_key(&app.sessions[index]);
            let child_rows = key
                .as_ref()
                .map_or(0, |key| child_keys.iter().filter(|k| *k == key).count());
            let stands = !child && (hidden > 0 || child_rows > 0);
            let got = on_screen_lineage(
                &app.sessions,
                &app.unfolded,
                &app.filtered,
                &app.hidden,
                index,
            );
            assert_eq!(
                got.is_some(),
                stands,
                "the rendered rows and the on-screen set disagree for {id}"
            );
            let Some(members) = got else {
                continue;
            };
            standing += 1;
            assert!(members.contains(&index), "{id} stands for itself too");
            assert!(
                members
                    .iter()
                    .all(|&m| lineage::lineage_key(&app.sessions[m]) == key),
                "every member shares {id}'s lineage"
            );
            assert_eq!(
                members.len(),
                1 + if hidden > 0 { hidden } else { child_rows },
                "{id} stands for exactly what its `(+N)` or `↳` rows show"
            );
            if hidden > 0 {
                let mut ids: Vec<String> = members
                    .iter()
                    .map(|&m| app.sessions[m].session_id.clone())
                    .collect();
                ids.sort();
                folded_heads.push((id, ids));
            }
        }
        for (head, stood_for) in folded_heads {
            app.set_selected(Some(head.clone()));
            app.toggle_selected_lineage();
            let key = lineage::lineage_key(&app.sessions[index_of(app, &head)]);
            let mut drawn: Vec<String> = app
                .rows()
                .into_iter()
                .filter_map(|row| match row {
                    Row::Session { index, child, .. }
                        if app.sessions[index].session_id == head
                            || (child && lineage::lineage_key(&app.sessions[index]) == key) =>
                    {
                        Some(app.sessions[index].session_id.clone())
                    }
                    _ => None,
                })
                .collect();
            drawn.sort();
            assert_eq!(
                drawn, stood_for,
                "opening {head}'s `(+N)` draws exactly what it stood for"
            );
            app.toggle_selected_lineage();
            assert_eq!(
                hidden_for(app, &head),
                Some(stood_for.len() - 1),
                "{head} is folded back"
            );
        }
        app.set_selected(selected);
        standing
    }

    /// What a row stands for ON SCREEN and what the board draws are ONE fact:
    /// folded, expanded, with the newest member hidden (show-hidden off and on),
    /// and under a query that leaves only the two OLDER members, folded into a
    /// `(+N)`. Opening a folded head draws exactly what it stood for.
    #[test]
    fn on_screen_lineage_agrees_with_the_rendered_rows() {
        let mut app = app_all(vec![
            session_fork("sbon-new", "/tmp/p", "on-root", 400),
            session_fork("sbon-mid", "/tmp/p", "on-root", 300),
            session_fork("sbon-old-a", "/tmp/p", "on-root", 200),
            session_fork("sbon-old-b", "/tmp/p", "on-root", 100),
            session_fork("sbon-lone", "/tmp/p", "lone-root", 250),
            session_ts("sbon-rootless", "repo", Some("main"), "/tmp/p", 50),
        ]);
        app.fold_every_lineage();

        // (i) Folded.
        assert_eq!(hidden_for(&app, "sbon-new"), Some(3), "premise: `(+3)`");
        assert_eq!(assert_on_screen_matches_the_rows(&mut app), 1);
        assert_eq!(
            on_screen_ids(&app, "sbon-new"),
            Some(vec!["sbon-new", "sbon-mid", "sbon-old-a", "sbon-old-b"])
        );
        assert_eq!(on_screen_ids(&app, "sbon-lone"), None, "a lone session");
        assert_eq!(
            on_screen_ids(&app, "sbon-rootless"),
            None,
            "a rootless session"
        );

        // (ii) The lineage expanded.
        app.set_selected(Some("sbon-new".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(visible_ids(&app).len(), 6, "premise: the lineage is open");
        assert_eq!(assert_on_screen_matches_the_rows(&mut app), 1);
        assert_eq!(
            on_screen_ids(&app, "sbon-new").map(|ids| ids.len()),
            Some(4),
            "an expanded head stands for its `↳` rows"
        );
        assert_eq!(on_screen_ids(&app, "sbon-mid"), None, "a `↳` row");
        app.set_selected(Some("sbon-new".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(visible_ids(&app).len(), 3, "premise: folded again");

        // (iii) The newest member hidden: show-hidden off, then on.
        app.hidden_ids.insert("sbon-new".to_string());
        app.recompute_filtered();
        assert_eq!(hidden_for(&app, "sbon-mid"), Some(2), "premise");
        assert_eq!(assert_on_screen_matches_the_rows(&mut app), 1);
        assert_eq!(
            on_screen_ids(&app, "sbon-mid"),
            Some(vec!["sbon-mid", "sbon-old-a", "sbon-old-b"]),
            "the hidden newest member is off the board, so not stood for"
        );
        app.toggle_show_hidden();
        assert_eq!(hidden_for(&app, "sbon-new"), Some(3), "premise");
        assert_eq!(assert_on_screen_matches_the_rows(&mut app), 1);
        assert_eq!(
            on_screen_ids(&app, "sbon-new").map(|ids| ids.len()),
            Some(4),
            "hidden members take part under show-hidden"
        );
        app.toggle_show_hidden();
        app.hidden_ids.clear();
        app.recompute_filtered();

        // (iv) The residual: a query that leaves only the two older members.
        app.push_query_str("sbon-old");
        assert_eq!(
            drawn_rows(&app),
            vec![("sbon-old-a", 1, false)],
            "premise: the two older members fold into `(+1)`"
        );
        assert_eq!(assert_on_screen_matches_the_rows(&mut app), 1);
        assert_eq!(
            on_screen_ids(&app, "sbon-old-a"),
            Some(vec!["sbon-old-a", "sbon-old-b"]),
            "only the members the query left on the board"
        );
    }

    /// The reported residual: a query leaves two OLDER copies on the board, folded
    /// into a `(+N)` row. `Ctrl-X x` there hides those two and nothing else — the
    /// copies the query filtered out, the newest among them, stay on the board.
    #[test]
    fn ctrl_x_x_on_a_plus_n_head_under_a_query_hides_only_the_copies_it_stands_for() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-residual");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbres-new", "sbres-mid", "sbres-old-a", "sbres-old-b"];
        let mut app = app_all(vec![
            session_fork("sbres-new", "/tmp/p", "res-root", 400),
            session_fork("sbres-mid", "/tmp/p", "res-root", 300),
            session_fork("sbres-old-a", "/tmp/p", "res-root", 200),
            session_fork("sbres-old-b", "/tmp/p", "res-root", 100),
        ]);
        app.fold_every_lineage();
        app.push_query_str("sbres-old");
        app.set_selected(Some("sbres-old-a".to_string()));
        assert_eq!(
            drawn_rows(&app),
            vec![("sbres-old-a", 1, false)],
            "premise: the two older copies fold into `(+1)`"
        );
        assert_eq!(
            app.hide_choice(),
            Some(vec!["sbres-old-a".to_string(), "sbres-old-b".to_string()]),
            "premise: the hide names exactly the copies on screen"
        );

        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbres-old-a", "sbres-old-b"],
            "only the copies the row stands for are hidden"
        );
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            vec!["sbres-old-a", "sbres-old-b"],
            "and only they are persisted"
        );

        app.clear_query();
        assert_eq!(
            visible_ids(&app),
            vec!["sbres-new"],
            "the newest copy is back on the board"
        );
        assert_eq!(
            hidden_for(&app, "sbres-new"),
            Some(1),
            "heading the lineage visibly, `sbres-mid` folded under it"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The folder scope bounds the hide too: from a `(+N)` head in a narrower
    /// scope, `Ctrl-X x` leaves a copy outside that scope as it is, and widening
    /// the scope shows it still on the board.
    #[test]
    fn ctrl_x_x_from_a_plus_n_head_leaves_an_out_of_scope_copy_alone() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-scope-state");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);
        let here = unique_temp_dir("hide-scope-here");
        let cwd = here.to_str().expect("a UTF-8 temp dir");

        let members = ["sbscope-new", "sbscope-mid", "sbscope-old"];
        let mut app = App::new(
            vec![
                session_fork("sbscope-new", "/tmp/sbscope-elsewhere", "scope-root", 300),
                session_fork("sbscope-mid", cwd, "scope-root", 200),
                session_fork("sbscope-old", cwd, "scope-root", 100),
            ],
            Scope::CurrentFolder,
            resolve_dir(&here),
        );
        app.fold_every_lineage();
        assert_eq!(
            drawn_rows(&app),
            vec![("sbscope-mid", 1, false)],
            "premise: the newest copy is out of scope, the other two fold"
        );
        assert_eq!(app.selected.as_deref(), Some("sbscope-mid"), "premise");

        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbscope-mid", "sbscope-old"],
            "only the copies in scope are hidden"
        );
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            vec!["sbscope-mid", "sbscope-old"],
            "and only they are persisted"
        );

        app.all_scope_enabled = true;
        app.toggle_scope();
        app.toggle_scope();
        assert_eq!(app.scope, Scope::All, "premise: the widest scope");
        assert_eq!(
            visible_ids(&app),
            vec!["sbscope-new"],
            "the out-of-scope copy is on the board, not hidden"
        );
        assert!(!app.hidden_ids.contains("sbscope-new"));

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        for path in [&dir, &here] {
            let _ = std::fs::remove_dir_all(path);
        }
    }

    /// From an EXPANDED head, `Ctrl-X x` hides the head and its `↳` rows only: a
    /// member the query keeps off the board is not among them.
    #[test]
    fn ctrl_x_x_on_an_expanded_head_hides_itself_and_its_child_rows_only() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-expanded");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbexp-keep-new", "sbexp-keep-mid", "sbexp-old"];
        let mut app = app_all(vec![
            session_fork("sbexp-keep-new", "/tmp/p", "exp-root", 300),
            session_fork("sbexp-keep-mid", "/tmp/p", "exp-root", 200),
            session_fork("sbexp-old", "/tmp/p", "exp-root", 100),
        ]);
        app.fold_every_lineage();
        app.push_query_str("sbexp-keep");
        app.set_selected(Some("sbexp-keep-new".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(
            drawn_rows(&app),
            vec![("sbexp-keep-new", 0, false), ("sbexp-keep-mid", 0, true)],
            "premise: an expanded head with one `↳` row"
        );

        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbexp-keep-new", "sbexp-keep-mid"],
            "the head and its `↳` row are hidden, nothing else"
        );
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            vec!["sbexp-keep-new", "sbexp-keep-mid"],
            "and only they are persisted"
        );

        app.clear_query();
        assert_eq!(
            visible_ids(&app),
            vec!["sbexp-old"],
            "the member the query filtered out is on the board"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Un-hiding follows the same rule: with show-hidden on, a query that leaves
    /// two hidden OLDER copies folded into `(+1)` un-hides those two, and the
    /// hidden copy the query filtered out stays hidden.
    #[test]
    fn ctrl_x_x_unhides_from_a_plus_n_head_only_the_copies_it_stands_for() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("unhide-residual");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let members = ["sbun-new", "sbun-old-a", "sbun-old-b"];
        // Hidden on DISK: a save adopts what disk holds, so the newest copy must
        // be hidden there to stay hidden through the un-hide below.
        crate::hidden::seed_hidden(&crate::config::state_dir(), &members);
        let mut app = app_all(vec![
            session_fork("sbun-new", "/tmp/p", "un-root", 300),
            session_fork("sbun-old-a", "/tmp/p", "un-root", 200),
            session_fork("sbun-old-b", "/tmp/p", "un-root", 100),
        ]);
        app.fold_every_lineage();
        app.toggle_show_hidden();
        app.push_query_str("sbun-old");
        app.set_selected(Some("sbun-old-a".to_string()));
        assert_eq!(
            drawn_rows(&app),
            vec![("sbun-old-a", 1, false)],
            "premise: the two hidden older copies fold into `(+1)`"
        );

        app.toggle_hidden_selected();
        assert_eq!(
            hidden_among(&app.hidden_ids, &members),
            vec!["sbun-new"],
            "the two copies on screen are un-hidden, the newest stays hidden"
        );
        assert_eq!(
            hidden_among(
                &crate::hidden::load_hidden(&crate::config::state_dir()),
                &members
            ),
            vec!["sbun-new"],
            "and the persisted set says the same"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Task 3.4: a hide is PERSISTED. After hiding through the public toggle, a
    /// fresh `App` built over the same `SNAPBACK_CONFIG_DIR` loads the hide at
    /// construction, so the session stays hidden across a restart.
    #[test]
    fn a_hidden_session_survives_a_rebuild_from_the_same_state_dir() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-persist");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        // Prefixed ids: see the note in the filter test above (leaked env dir).
        let sessions = vec![
            session("sbhide-a", "r1", Some("main"), "/tmp/a"),
            session("sbhide-b", "r2", Some("main"), "/tmp/b"),
        ];
        // Hide the second session through the public toggle, which writes to the
        // injected dir.
        let mut app = app_all(sessions.clone());
        app.move_selection(1);
        assert_eq!(app.selected.as_deref(), Some("sbhide-b"));
        app.toggle_hidden_selected();
        assert!(app.hidden_ids.contains("sbhide-b"));

        // A fresh App over the SAME sessions and the SAME state dir must read the
        // hide back from disk at construction — before any interaction.
        let rebuilt = app_all(sessions);
        assert!(
            rebuilt.hidden_ids.contains("sbhide-b"),
            "the persisted hide is loaded by App::new from the state dir"
        );
        assert_eq!(
            visible_ids(&rebuilt),
            vec!["sbhide-a"],
            "a session hidden in a previous run stays hidden across a restart"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Three sessions for the two-window tests below, prefixed so a leaked
    /// `SNAPBACK_CONFIG_DIR` cannot collide with another test's ids.
    fn two_window_sessions() -> Vec<Session> {
        vec![
            session("sbwin-a", "r1", Some("main"), "/tmp/a"),
            session("sbwin-b", "r2", Some("main"), "/tmp/b"),
            session("sbwin-c", "r3", Some("main"), "/tmp/c"),
        ]
    }

    /// REGRESSION (lost update): two snapback windows over one state dir, each
    /// loaded before either hides, each hide a DIFFERENT session. Both hides must
    /// land on disk — the second save must not write its stale snapshot over the
    /// first — and the second window adopts the first's hide with its own.
    #[test]
    fn two_windows_hiding_different_sessions_both_persist() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-two-windows");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        // Both windows start from the same (empty) disk state.
        let mut first = app_all(two_window_sessions());
        let mut second = app_all(two_window_sessions());

        first.set_selected(Some("sbwin-a".to_string()));
        first.toggle_hidden_selected();
        second.set_selected(Some("sbwin-b".to_string()));
        second.toggle_hidden_selected();

        let on_disk = crate::hidden::load_hidden(&crate::config::state_dir());
        assert!(
            on_disk.contains("sbwin-a") && on_disk.contains("sbwin-b"),
            "both windows' hides persist, not just the last writer's: {on_disk:?}"
        );
        assert_eq!(
            visible_ids(&second),
            vec!["sbwin-c"],
            "the second window's save adopts the first window's hide too"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The hide-or-un-hide DIRECTION is what THIS window shows, never what disk
    /// says: a stale window still showing a session another window hid must hide
    /// it on its own keypress, not un-hide it.
    #[test]
    fn a_stale_window_hiding_a_session_another_window_hid_keeps_it_hidden() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-stale-direction");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let mut first = app_all(two_window_sessions());
        let mut second = app_all(two_window_sessions());

        first.set_selected(Some("sbwin-a".to_string()));
        first.toggle_hidden_selected();
        // The second window has not reloaded, so it still shows `sbwin-a`.
        second.set_selected(Some("sbwin-a".to_string()));
        assert!(visible_ids(&second).contains(&"sbwin-a"));
        second.toggle_hidden_selected();

        assert!(
            crate::hidden::load_hidden(&crate::config::state_dir()).contains("sbwin-a"),
            "a hide pressed on a visible row stays a hide"
        );
        assert!(
            !visible_ids(&second).contains(&"sbwin-a"),
            "the row leaves the window the user pressed hide in"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store reload re-reads the hidden set from disk, so a window catches up
    /// with another window's hide without a keypress of its own.
    #[test]
    fn a_store_reload_picks_up_another_windows_hide() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-reload");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);

        let mut first = app_all(two_window_sessions());
        let mut second = app_all(two_window_sessions());

        first.set_selected(Some("sbwin-c".to_string()));
        first.toggle_hidden_selected();
        assert_eq!(
            visible_ids(&second),
            vec!["sbwin-a", "sbwin-b", "sbwin-c"],
            "no reload yet, so the second window still shows the row"
        );

        second.apply_sessions(two_window_sessions());
        assert_eq!(
            visible_ids(&second),
            vec!["sbwin-a", "sbwin-b"],
            "the reload re-read the hidden set the first window saved"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hide whose save FAILS still applies on this board and says why, and
    /// writes nothing over the file it could not read. Disk stays the source of
    /// truth, so the next store reload brings the row back.
    #[test]
    fn a_hide_whose_save_fails_holds_only_until_the_next_reload() {
        let _guard = crate::config::env_lock();
        let dir = unique_temp_dir("hide-save-fails");
        std::env::set_var("SNAPBACK_CONFIG_DIR", &dir);
        let state = crate::config::state_dir();
        std::fs::create_dir_all(&state).expect("create the state dir");
        let unreadable = "not a JSON object";
        std::fs::write(state.join("sessions.json"), unreadable).expect("write it");

        let mut app = app_all(two_window_sessions());
        app.set_selected(Some("sbwin-a".to_string()));
        app.toggle_hidden_selected();

        let status = app.status.clone().unwrap_or_default();
        assert!(
            status.starts_with(HIDDEN_SAVE_ERROR_PREFIX) && status.contains("sessions.json"),
            "the failure is reported, naming the file: {status:?}"
        );
        assert_eq!(
            visible_ids(&app),
            vec!["sbwin-b", "sbwin-c"],
            "the keypress still hides the row on this board"
        );
        assert_eq!(
            std::fs::read_to_string(state.join("sessions.json")).expect("still there"),
            unreadable,
            "nothing was written over the file the save could not read"
        );

        app.apply_sessions(two_window_sessions());
        assert_eq!(
            visible_ids(&app),
            vec!["sbwin-a", "sbwin-b", "sbwin-c"],
            "the reload re-reads disk, which never got the hide"
        );

        std::env::remove_var("SNAPBACK_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- preview scroll anchoring + bounds --------------------------------

    #[test]
    fn a_new_app_anchors_the_preview_to_the_bottom() {
        let app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        assert!(
            app.preview_follow_bottom,
            "a fresh app must open the preview at the newest turn"
        );
        assert_eq!(app.preview_scroll, 0);
    }

    #[test]
    fn changing_selection_reanchors_the_preview_to_the_bottom() {
        let mut app = app_all(vec![
            session("a", "r1", Some("main"), "/tmp/a"),
            session("b", "r2", Some("main"), "/tmp/b"),
        ]);
        // Simulate the user having scrolled up in the current preview.
        app.preview_follow_bottom = false;
        app.preview_scroll = 7;

        // Selecting a DIFFERENT session re-anchors to the bottom.
        app.move_selection(1);
        assert_ne!(app.selected.as_deref(), Some("a"));
        assert!(
            app.preview_follow_bottom,
            "a selection change must re-anchor the preview to the bottom"
        );
        assert_eq!(app.preview_scroll, 0);
    }

    #[test]
    fn reselecting_the_same_session_keeps_manual_scroll() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.preview_follow_bottom = false;
        app.preview_scroll = 4;
        // A no-op move (already at the only row) must not disturb the scroll.
        app.move_selection(0);
        assert!(!app.preview_follow_bottom, "same id must not re-anchor");
        assert_eq!(app.preview_scroll, 4);
    }

    /// Bringing the preview back from 1:0 opens it on the newest turn, as a fresh
    /// selection does — the job the retired preview toggle's "show" half did. The
    /// pane was not on screen, so there is no reading position to keep, and
    /// nothing remembers the one from before it was hidden.
    #[test]
    fn leaving_list_only_reanchors_the_preview_to_the_bottom() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.set_pane_layout(PaneLayout::ListOnly);
        app.preview_follow_bottom = false;
        app.preview_scroll = 9;
        app.step_pane_layout(false);
        assert_eq!(
            app.pane_layout(),
            PaneLayout::ListWide,
            "one step toward the preview from 1:0 is 3:1"
        );
        assert!(
            app.preview_follow_bottom,
            "re-showing the preview re-anchors it to the newest turn"
        );
        assert_eq!(app.preview_scroll, 0);
        assert_eq!(
            app.take_preview_anchor(),
            None,
            "a pane coming back from hidden has no reading position to restore"
        );
    }

    /// A step between two layouts that BOTH show the preview is a width change,
    /// and it must not touch the bottom anchor: a pane following the newest turn
    /// keeps following it (that IS its reading position at any width), so there is
    /// no line to note either. And a pane the reader positioned is not re-anchored.
    #[test]
    fn a_layout_step_between_visible_layouts_never_re_anchors_the_preview() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        assert!(app.preview_follow_bottom, "premise: a fresh board follows");
        app.step_pane_layout(false);
        assert!(
            app.preview_follow_bottom,
            "a following pane keeps following"
        );
        assert_eq!(
            app.take_preview_anchor(),
            None,
            "and notes nothing to restore"
        );

        app.preview_follow_bottom = false;
        app.preview_scroll = 9;
        app.step_pane_layout(true);
        assert!(
            !app.preview_follow_bottom,
            "a positioned pane stays the reader's"
        );
        assert_eq!(app.preview_scroll, 9, "the keypress itself moves nothing");
    }

    /// Every stop on the ladder, in both directions, plus the saturation at each
    /// end. Walked as a SEQUENCE from the start (`Even`) rather than asserted pair
    /// by pair, because the property a user feels is the walk: four presses one way
    /// reach the end and a fifth changes nothing.
    #[test]
    fn pane_layout_steps_through_all_five_stops_and_stops_at_both_ends() {
        assert_eq!(
            PaneLayout::default(),
            PaneLayout::Even,
            "the board starts 1:1"
        );

        let mut layout = PaneLayout::default();
        let mut toward_preview = Vec::new();
        for _ in 0..3 {
            layout = layout.stepped(false);
            toward_preview.push(layout);
        }
        assert_eq!(
            toward_preview,
            [
                PaneLayout::PreviewWide,
                PaneLayout::PreviewOnly,
                PaneLayout::PreviewOnly
            ],
            "Shift-← walks 1:1 → 1:3 → 0:1 and then stays"
        );

        let mut toward_list = Vec::new();
        for _ in 0..5 {
            layout = layout.stepped(true);
            toward_list.push(layout);
        }
        assert_eq!(
            toward_list,
            [
                PaneLayout::PreviewWide,
                PaneLayout::Even,
                PaneLayout::ListWide,
                PaneLayout::ListOnly,
                PaneLayout::ListOnly
            ],
            "Shift-→ walks 0:1 → 1:3 → 1:1 → 3:1 → 1:0 and then stays"
        );
        assert_eq!(
            PaneLayout::ListOnly.stepped(false),
            PaneLayout::ListWide,
            "and steps back off the list end"
        );
    }

    /// Only 1:0 hides the preview; every other stop draws it.
    #[test]
    fn only_list_only_hides_the_preview() {
        for layout in [
            PaneLayout::PreviewOnly,
            PaneLayout::PreviewWide,
            PaneLayout::Even,
            PaneLayout::ListWide,
        ] {
            assert!(layout.shows_preview(), "{layout:?} draws the preview");
        }
        assert!(!PaneLayout::ListOnly.shows_preview());
    }

    /// Opening compose from 1:0 lands on 1:1 — the pane the editor docks in has
    /// to be on screen — and from any other stop leaves the user's layout alone.
    #[test]
    fn open_compose_brings_a_hidden_preview_back_at_even_and_keeps_any_other_layout() {
        use super::super::compose::ComposeState;

        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.set_pane_layout(PaneLayout::ListOnly);
        // A position the reader left behind, so the re-anchor below is observable.
        app.preview_follow_bottom = false;
        app.preview_scroll = 7;
        app.open_compose(ComposeState::new_reply("a".to_string(), None), None);
        assert_eq!(app.pane_layout(), PaneLayout::Even);
        assert!(
            app.preview_follow_bottom,
            "it comes back on the newest turn, through the one setter"
        );
        assert_eq!(app.preview_scroll, 0);

        for layout in [
            PaneLayout::PreviewOnly,
            PaneLayout::PreviewWide,
            PaneLayout::ListWide,
        ] {
            let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
            app.set_pane_layout(layout);
            app.open_compose(ComposeState::new_reply("a".to_string(), None), None);
            assert_eq!(
                app.pane_layout(),
                layout,
                "{layout:?} already shows the pane"
            );
        }
    }

    #[test]
    fn preview_scroll_keys_clear_follow_and_saturate_at_bounds() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.preview_viewport_h = 10; // set by the view; sizes a page

        app.preview_page_down();
        assert!(
            !app.preview_follow_bottom,
            "an explicit scroll drops follow"
        );
        assert_eq!(app.preview_scroll, 10, "a page is one viewport height");

        app.preview_half_up();
        assert_eq!(
            app.preview_scroll, 8,
            "Ctrl-U scrolls a quarter page (viewport/4)"
        );
        app.preview_half_down();
        assert_eq!(
            app.preview_scroll, 10,
            "Ctrl-D scrolls a quarter page back down (viewport/4)"
        );

        app.preview_page_up();
        assert_eq!(app.preview_scroll, 0, "cannot scroll above the top");
        app.preview_page_up();
        assert_eq!(app.preview_scroll, 0, "top saturates (no underflow)");

        // The CEILING half, at the widened bound. The offset is a `u32`, so this is
        // where a page down has to stop — and reaching it at all needs the `i64`
        // sum, since the `i32` this used to add in cannot hold `u32::MAX`.
        app.preview_scroll = u32::MAX - 1;
        app.preview_page_down();
        assert_eq!(
            app.preview_scroll,
            u32::MAX,
            "a page down saturates at the ceiling"
        );
        app.preview_page_down();
        assert_eq!(
            app.preview_scroll,
            u32::MAX,
            "and stays there (no overflow, no wrap to zero)"
        );
        // Coming back down from the ceiling is ordinary arithmetic, not a second
        // saturation: a widening that silently truncated would land elsewhere.
        app.preview_page_up();
        assert_eq!(
            app.preview_scroll,
            u32::MAX - 10,
            "a page up from the ceiling steps back by exactly one page"
        );

        app.preview_top();
        assert!(!app.preview_follow_bottom);
        assert_eq!(app.preview_scroll, 0);

        app.preview_bottom();
        assert!(
            app.preview_follow_bottom,
            "End re-enables follow-bottom so the view pins to the newest turn"
        );
    }

    /// The band between `u16::MAX` and `u32::MAX` must be SCROLLABLE, not merely
    /// representable.
    ///
    /// A transcript that wraps past 65,535 rows parks the reader here, and the keys
    /// have to move through it by whole pages. Under the pre-widening offset every
    /// position in this band collapsed onto 65,535: a page down did nothing, and a
    /// page up jumped the reader thousands of rows toward the top of the session.
    /// The values are chosen ABOVE `u16::MAX` on purpose — the same assertions with
    /// small numbers pass against the narrow implementation and prove nothing.
    #[test]
    fn preview_scroll_keys_move_through_offsets_above_u16_max() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.preview_viewport_h = 40; // set by the view; sizes a page

        app.preview_scroll = 100_000;
        assert!(
            app.preview_scroll > u32::from(u16::MAX),
            "the fixture must start beyond the old ceiling, or this tests nothing"
        );

        app.preview_page_down();
        assert_eq!(
            app.preview_scroll, 100_040,
            "a page down past u16::MAX advances by a page rather than pinning"
        );
        app.preview_half_down();
        assert_eq!(
            app.preview_scroll, 100_050,
            "and a quarter page advances by a quarter page"
        );
        app.preview_page_up();
        assert_eq!(
            app.preview_scroll, 100_010,
            "a page up steps back through the same band"
        );
    }

    // --- preview cache: the wrapped height rides with the text it describes --

    /// A session whose transcript is a checked-in fixture, so the cache has real
    /// rendered turns to measure rather than an empty `Text` (a synthetic
    /// [`session`] points at a `/tmp` path that does not exist, which renders to
    /// nothing — every height below would be 0 and every assertion vacuous).
    fn fixture_session(id: &str, folder: &str, file: &str) -> Session {
        let mut s = session(id, "project", Some("main"), "/tmp/project");
        s.file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("store")
            .join(folder)
            .join(file);
        s
    }

    /// The longer of the two fixture transcripts (a full four-turn session).
    const LONG_FIXTURE: (&str, &str) = ("-Users-me-project-alpha", "sess-normal-1.jsonl");
    /// The shorter one, so a reload can make a session visibly GROW.
    const SHORT_FIXTURE: (&str, &str) = ("-Users-me-project-beta", "sess-nosummary-1.jsonl");

    /// The cached row count always describes the cached text: same session, same
    /// width, measured the same way the pane measures what it draws.
    ///
    /// This is the whole reason the count lives inside the cache entry instead of a
    /// map beside it — the two cannot be invalidated apart.
    #[test]
    fn the_cached_preview_height_describes_the_cached_preview_text() {
        let (folder, file) = LONG_FIXTURE;
        let mut app = app_all(vec![fixture_session("s1", folder, file)]);
        for width in [80u16, 40, 12] {
            let text = app.preview_text(width);
            assert_eq!(
                app.preview_wrapped_rows(width),
                view::wrapped_text_rows(&text.lines, width),
                "the cached height must be the height of the cached text at {width}"
            );
        }
    }

    /// A width change RE-MEASURES the height rather than serving the one cached for
    /// the old width — the same invalidation the text itself gets, since a narrower
    /// pane both re-lays the text out and re-wraps it.
    #[test]
    fn a_width_change_remeasures_the_cached_preview_height() {
        let (folder, file) = LONG_FIXTURE;
        let mut app = app_all(vec![fixture_session("s1", folder, file)]);

        let wide = app.preview_wrapped_rows(60);
        let narrow = app.preview_wrapped_rows(12);
        assert!(
            narrow > wide,
            "a narrower pane must wrap the same transcript into more rows \
             (wide={wide}, narrow={narrow})"
        );
        assert_eq!(
            app.preview_wrapped_rows(60),
            wide,
            "and widening back must return the wide answer, not a sticky one"
        );
    }

    /// The reload boundary: a transcript the store REUSED keeps its rendered
    /// preview, and one the store RE-READ loses it.
    ///
    /// This is what stops the incremental parse from being spent one layer up —
    /// clearing the whole cache per reload re-renders every transcript the board
    /// touches, at the watcher's cadence, for files nothing wrote to.
    ///
    /// The two fixtures stand in for one transcript before and after a write;
    /// the `changed` set is what decides whether the board notices. Pointing a
    /// "reused" session at the longer file is deliberately a state the store
    /// cannot produce — it is what makes the cache observable at all, since a
    /// served cache and a re-render are otherwise identical by construction.
    #[test]
    fn a_reload_evicts_only_the_previews_it_re_read() {
        let (short_folder, short_file) = SHORT_FIXTURE;
        let (long_folder, long_file) = LONG_FIXTURE;
        let mut app = app_all(vec![fixture_session("s1", short_folder, short_file)]);

        let before = app.preview_wrapped_rows(40);

        app.apply_reload(Reload {
            sessions: vec![fixture_session("s1", long_folder, long_file)],
            changed: HashSet::new(),
        });
        assert_eq!(
            app.preview_wrapped_rows(40),
            before,
            "a session the store reused must keep its rendered preview"
        );

        app.apply_reload(Reload {
            sessions: vec![fixture_session("s1", long_folder, long_file)],
            changed: HashSet::from(["s1".to_string()]),
        });
        assert!(
            app.preview_wrapped_rows(40) > before,
            "a session the store re-read must be re-rendered"
        );
    }

    /// A session that LEFT the board takes its cached preview with it, whatever
    /// the reload reported — the cache would otherwise grow for the life of the
    /// process on a board whose sessions come and go.
    #[test]
    fn a_reload_drops_the_preview_of_a_session_that_left_the_board() {
        let (folder, file) = LONG_FIXTURE;
        let mut app = app_all(vec![
            fixture_session("s1", folder, file),
            fixture_session("s2", folder, file),
        ]);

        app.selected = Some("s1".to_string());
        app.preview_text(40);
        app.selected = Some("s2".to_string());
        app.preview_text(40);
        assert_eq!(app.preview_cache_len(), 2, "both transcripts are cached");

        // s2 is gone from disk, and the reload reports nothing as re-read.
        app.apply_reload(Reload {
            sessions: vec![fixture_session("s1", folder, file)],
            changed: HashSet::new(),
        });
        assert_eq!(
            app.preview_cache_len(),
            1,
            "the departed session's preview must be collected, not stranded"
        );
    }

    /// A reload that re-read EVERYTHING drops the cached height along with the
    /// text it was measured from.
    ///
    /// Specifically the all-changed path: it goes through `apply_sessions` ->
    /// `Reload::everything`, what a caller states when its sessions did not come
    /// through the store's cache at all, so it never exercises the production
    /// `retain` predicate. That predicate — evict only what this reload actually
    /// re-read — is pinned by `a_reload_evicts_only_the_previews_it_re_read`.
    /// Between the two, a height cannot outlive the text it was measured from on
    /// either path.
    #[test]
    fn a_reload_drops_the_cached_preview_height() {
        let (short_folder, short_file) = SHORT_FIXTURE;
        let (long_folder, long_file) = LONG_FIXTURE;
        let mut app = app_all(vec![fixture_session("s1", short_folder, short_file)]);

        let before = app.preview_wrapped_rows(40);
        // The SAME session id, now backed by a longer transcript: the shape of a
        // session that gained turns between reloads.
        app.apply_sessions(vec![fixture_session("s1", long_folder, long_file)]);
        let after = app.preview_wrapped_rows(40);
        assert!(
            after > before,
            "a reloaded transcript must be re-measured, not answered from the \
             pre-reload cache (before={before}, after={after})"
        );
    }

    // --- peer-message fold: the toggle, the eviction, and the anchor --------

    /// The peer-node fixture: one `origin.kind:"peer"` hand-back with a prompt, an
    /// assistant turn and a tool use above it, so the node's header sits well down
    /// the transcript rather than at row 0.
    const PEER_FIXTURE: (&str, &str) = ("-Users-me-project-epsilon", "sess-peer-handback-1.jsonl");
    /// The agent stem that fixture's hand-back was sent FROM — the node's fold key
    /// (`origin.from`, never the record `uuid`).
    const PEER_KEY: &str = "a03505fe4b1c2d3e0";
    /// A pane width wide enough that the fixture's header line does not wrap, so
    /// the geometry under test is the fold's and not the wrapper's.
    const PEER_WIDTH: u16 = 40;

    /// A click TOGGLES: the first opens the node, the second closes it again
    /// (resolved decision 4). Both directions go through the one mutation site, so
    /// an insert-only toggle would leave a node the user cannot re-collapse.
    #[test]
    fn toggling_a_peer_fold_inserts_then_removes_the_same_key() {
        let (folder, file) = PEER_FIXTURE;
        let mut app = app_all(vec![fixture_session("s1", folder, file)]);
        assert!(
            app.expanded_peers.is_empty(),
            "every peer node starts COLLAPSED — an empty set is the default"
        );

        app.toggle_peer_fold(PEER_KEY, PEER_WIDTH);
        assert_eq!(
            app.expanded_peers
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![PEER_KEY],
            "the first click must open exactly the clicked node"
        );

        app.toggle_peer_fold(PEER_KEY, PEER_WIDTH);
        assert!(
            app.expanded_peers.is_empty(),
            "the second click must CLOSE the same node, not re-open it"
        );
    }

    /// A toggle evicts the SELECTED session's preview entry and nothing else.
    ///
    /// Both halves matter and neither shows up as a failing build. Evicting
    /// nothing serves the pre-toggle render forever — the node never opens. Evicting
    /// everything throws away every other transcript the board has rendered, which
    /// is the whole cost the reload's narrow `retain` exists to avoid.
    #[test]
    fn a_peer_fold_toggle_evicts_exactly_one_cached_preview() {
        let (folder, file) = PEER_FIXTURE;
        let (long_folder, long_file) = LONG_FIXTURE;
        let mut app = app_all(vec![
            fixture_session("s1", folder, file),
            fixture_session("s2", long_folder, long_file),
        ]);

        app.selected = Some("s2".to_string());
        app.preview_text(PEER_WIDTH);
        app.selected = Some("s1".to_string());
        let collapsed = app.preview_wrapped_rows(PEER_WIDTH);
        assert_eq!(app.preview_cache_len(), 2, "both transcripts are cached");

        app.toggle_peer_fold(PEER_KEY, PEER_WIDTH);
        assert!(
            app.preview_wrapped_rows(PEER_WIDTH) > collapsed,
            "the selected session's entry must be evicted, so the re-render opens \
             the node's body (collapsed={collapsed})"
        );
        assert_eq!(
            app.preview_cache_len(),
            2,
            "and ONLY that entry: the unselected session's preview must survive"
        );
    }

    /// The anchor arithmetic, in both directions and at both edges.
    ///
    /// Pure, so the maps are synthetic: this is where the formula is pinned,
    /// because the renderer's own node never moves (see the real-render sibling
    /// below) and could therefore not tell a correct delta from a dropped one.
    #[test]
    fn fold_scroll_delta_holds_a_nodes_screen_row_in_both_directions() {
        // A four-line transcript whose node header is line 2, starting on wrapped
        // row 10; the pane is scrolled to 6, so the node sits on screen row 4.
        let before = [0usize, 3, 10, 12];
        // The same transcript after a re-render that pushed the header down 4 rows.
        let after = [0usize, 3, 14, 30];

        assert_eq!(
            fold_scroll_delta(&before, &after, 2, 6),
            10,
            "expanding: the offset must move with the header (14 - 10 == 4), so the \
             node stays on screen row 4"
        );
        assert_eq!(
            fold_scroll_delta(&after, &before, 2, 10),
            6,
            "collapsing: the same movement in reverse returns the original offset"
        );
        assert_eq!(
            fold_scroll_delta(&after, &before, 2, 1),
            0,
            "a node moving UP past the top of a barely-scrolled pane saturates at 0 \
             rather than underflowing"
        );
        assert_eq!(
            fold_scroll_delta(&before, &after, 99, 6),
            6,
            "a row past either map is fail-soft: the offset is left exactly where \
             it was, never guessed"
        );
    }

    /// The real render agrees with the formula: expanding and re-collapsing a node
    /// leaves it on the screen row it was clicked on, and the pane does not jump.
    ///
    /// This is the claim the brief demanded be VERIFIED rather than assumed, and
    /// today's renderer verifies it the strong way — the header's own
    /// `content_row` and its wrapped row are IDENTICAL across the toggle, because
    /// expanding appends body lines BELOW the header and nothing above it moves.
    /// The delta is therefore zero here by construction; the arithmetic that makes
    /// it zero for the right reason is pinned by the pure sibling above. What this
    /// test adds is the WIRING — that the toggle really consults
    /// [`fold_scroll_delta`] against the pre-toggle map, which a mis-derived delta
    /// (dropping the `before` term, say) would move the pane by the node's whole
    /// depth into the transcript.
    /// An OWNED snapshot of the peer-fold half of [`App::preview_hit_context`]: the
    /// row map and the fold regions copied out of the borrowed cache entry.
    ///
    /// The borrow is what production wants — a click reads one line and must not copy
    /// a transcript to do it — but this test compares a BEFORE against an AFTER across
    /// a [`App::toggle_peer_fold`] that re-borrows `app` mutably, so the earlier answer
    /// has to outlive the borrow it came from. Copying here keeps that need in the test
    /// instead of paying for it on every click.
    fn peer_hit_snapshot(app: &mut App) -> (Vec<usize>, Vec<preview::FoldRegion>) {
        let (map, _lines, _links, folds, _) = app
            .preview_hit_context(PEER_WIDTH)
            .expect("the fixture session is selected, so it has a preview");
        (map.to_vec(), folds.to_vec())
    }

    #[test]
    fn a_peer_fold_toggle_keeps_the_node_on_its_screen_row() {
        let (folder, file) = PEER_FIXTURE;
        let mut app = app_all(vec![fixture_session("s1", folder, file)]);
        // Anchored mid-transcript rather than at the top, so an offset the toggle
        // moved cannot be mistaken for the one it left alone.
        app.preview_scroll = 4;

        let (before_map, folds) = peer_hit_snapshot(&mut app);
        let region = folds
            .iter()
            .find(|f| f.key == PEER_KEY)
            .expect("the fixture's hand-back must render a fold region");
        let start_before = before_map[region.content_row];
        assert!(
            start_before > 0,
            "the node must sit BELOW the first row, or a dropped `before` term \
             would be invisible here"
        );
        let screen_row = i64::try_from(start_before).unwrap() - i64::from(app.preview_scroll);

        app.toggle_peer_fold(PEER_KEY, PEER_WIDTH);
        let (open_map, open_folds) = peer_hit_snapshot(&mut app);
        assert!(
            open_map.last() > before_map.last(),
            "the node's body must really have opened below the header"
        );
        let open_region = open_folds
            .iter()
            .find(|f| f.key == PEER_KEY)
            .expect("an expanded node stays clickable");
        assert_eq!(
            i64::try_from(open_map[open_region.content_row]).unwrap()
                - i64::from(app.preview_scroll),
            screen_row,
            "expanding must leave the node on the screen row it was clicked on"
        );

        app.toggle_peer_fold(PEER_KEY, PEER_WIDTH);
        let (closed_map, closed_folds) = peer_hit_snapshot(&mut app);
        let closed_region = closed_folds
            .iter()
            .find(|f| f.key == PEER_KEY)
            .expect("a re-collapsed node is still clickable");
        assert_eq!(
            i64::try_from(closed_map[closed_region.content_row]).unwrap()
                - i64::from(app.preview_scroll),
            screen_row,
            "and re-collapsing must put it back on that same row"
        );
    }

    // --- the subagent view: opened by a click, `Ctrl-X ↓` or a step, never passed off as the session ---

    /// The delegation fixture: a session whose `Agent` launch joins a subagent with
    /// a transcript of its own, answered on a DIFFERENT model than the session's.
    const DELEGATION_FIXTURE: (&str, &str) =
        ("-Users-me-project-epsilon", "sess-delegation-1.jsonl");
    /// That launch's subagent: its agent id and its `agentType`.
    const DELEGATION_AGENT: (&str, &str) = ("a1b2c3d4e5f6a7b8c", "parser-auditor");
    /// A pane wide enough that no fixture line wraps.
    const DELEGATION_WIDTH: u16 = 120;

    /// The delegation fixture as row `id`, labelled so a query of `parser` keeps it
    /// on the board.
    fn delegation_session(id: &str) -> Session {
        let (folder, file) = DELEGATION_FIXTURE;
        let mut s = fixture_session(id, folder, file);
        s.label = "Audit the JSONL parser and refresh its docs".to_string();
        s
    }

    /// Open the subagent view on [`DELEGATION_AGENT`] of the selected session, as a
    /// click on its line does.
    fn open_delegation_view(app: &mut App) {
        let (agent_id, agent_type) = DELEGATION_AGENT;
        app.open_subagent_view(agent_id, agent_type);
    }

    /// A landing subagent record evicts the cached renders only when it changes
    /// WHICH subagents failed: the delegation line's `· failed` is drawn from that
    /// set, and a refresh that leaves it alone (the common case) costs no
    /// re-render.
    #[test]
    fn a_record_evicts_the_cached_render_only_when_the_failed_set_moves() {
        use crate::store::subagents::{RunVerdict, Subagent};

        let subagent = |ended: RunVerdict| Subagent {
            agent_id: DELEGATION_AGENT.0.to_string(),
            agent_type: DELEGATION_AGENT.1.to_string(),
            description: None,
            launched: None,
            newest_write: None,
            ended: Some(ended),
        };
        let mut app = app_all(vec![delegation_session("s1")]);
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.preview_cache_len(), 1, "premise: rendered");

        app.apply_subagent_record("s1", SubagentRecord::new(vec![subagent(RunVerdict::Open)]));
        assert_eq!(app.preview_cache_len(), 1, "no failure either side: kept");
        app.apply_subagent_record(
            "s1",
            SubagentRecord::new(vec![subagent(RunVerdict::Failed)]),
        );
        assert_eq!(app.preview_cache_len(), 0, "a subagent failed: evicted");
        let drawn = app.preview_text(DELEGATION_WIDTH);
        let text: String = drawn
            .lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("\u{b7} failed"), "{text}");
        app.apply_subagent_record(
            "s1",
            SubagentRecord::new(vec![subagent(RunVerdict::Failed)]),
        );
        assert_eq!(app.preview_cache_len(), 1, "still failed: kept");
        app.apply_subagent_record("s1", SubagentRecord::new(vec![subagent(RunVerdict::Open)]));
        assert_eq!(app.preview_cache_len(), 0, "no longer failed: evicted");
    }

    /// Coming back to a session whose render was drawn for the failed set its
    /// landing record now names costs no re-render: the entry is judged by the set
    /// it was drawn with, not by the set the board held in between (none, while
    /// another session's record stood).
    #[test]
    fn re_selecting_a_session_with_an_unchanged_failed_set_keeps_its_render() {
        use crate::store::subagents::{RunVerdict, Subagent};

        let failed = || {
            SubagentRecord::new(vec![Subagent {
                agent_id: DELEGATION_AGENT.0.to_string(),
                agent_type: DELEGATION_AGENT.1.to_string(),
                description: None,
                launched: None,
                newest_write: None,
                ended: Some(RunVerdict::Failed),
            }])
        };
        let mut app = app_all(vec![delegation_session("s1"), delegation_session("s2")]);
        app.set_selected(Some("s1".to_string()));
        app.apply_subagent_record("s1", failed());
        let _ = app.preview_text(DELEGATION_WIDTH);
        app.set_selected(Some("s2".to_string()));
        app.apply_subagent_record("s2", SubagentRecord::default());
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.preview_cache_len(), 2, "premise: both rendered");

        app.set_selected(Some("s1".to_string()));
        app.apply_subagent_record("s1", failed());
        assert_eq!(
            app.preview_cache_len(),
            2,
            "the same set: s1's render stays"
        );
    }

    /// The delegation agent as a record lists it, `Open` and written at a fixed
    /// stamp: what the refresh reads of a run it cannot yet call failed.
    fn open_delegation_record() -> SubagentRecord {
        use crate::store::subagents::{RunVerdict, Subagent};
        SubagentRecord::new(vec![Subagent {
            agent_id: DELEGATION_AGENT.0.to_string(),
            agent_type: DELEGATION_AGENT.1.to_string(),
            description: None,
            launched: None,
            newest_write: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000)),
            ended: Some(RunVerdict::Open),
        }])
    }

    /// A session `s1` in a temp dir whose [`DELEGATION_AGENT`] transcript ENDS IN
    /// AN API ERROR, so the subagent view's full render judges the run failed
    /// where the record (`Open`, [`open_delegation_record`]) cannot. Returns the
    /// app and the dir to remove.
    fn app_with_a_subagent_that_renders_failed() -> (App, PathBuf) {
        let dir = unique_temp_dir("render-failed");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let file = dir.join("sess-fail-1.jsonl");
        let (folder, name) = DELEGATION_FIXTURE;
        std::fs::copy(fixtures.join("store").join(folder).join(name), &file).unwrap();
        let subagents = dir.join("sess-fail-1").join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::copy(
            fixtures.join("subagent_status/api-error.jsonl"),
            subagents.join(format!("agent-{}.jsonl", DELEGATION_AGENT.0)),
        )
        .unwrap();
        let mut session = delegation_session("s1");
        session.file = file;
        let mut app = app_all(vec![session]);
        app.apply_subagent_record("s1", open_delegation_record());
        (app, dir)
    }

    /// WIRING: a view render that judges a run failed moves the failed set the
    /// SESSION's cached render was drawn with, so that render is evicted at once.
    #[test]
    fn a_view_render_that_judges_a_failure_evicts_the_sessions_render() {
        let (mut app, dir) = app_with_a_subagent_that_renders_failed();
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.preview_cache_len(), 1, "premise: the session rendered");
        assert!(app.failed_subagent_ids().is_empty(), "premise: none failed");

        open_delegation_view(&mut app);
        let _ = app.preview_text(DELEGATION_WIDTH);

        assert_eq!(app.failed_subagent_ids().len(), 1, "the render judged it");
        assert_eq!(
            app.preview_cache_len(),
            0,
            "the session's render was drawn for the old set"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// WIRING: the view's own render is restamped with the failed set its verdict
    /// produced, so the next frame reuses it instead of reading the transcript
    /// again.
    #[test]
    fn a_view_render_that_judges_a_failure_is_not_redone_on_the_next_frame() {
        let (mut app, dir) = app_with_a_subagent_that_renders_failed();
        open_delegation_view(&mut app);
        let _ = app.preview_text(DELEGATION_WIDTH);
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.failed_subagent_ids().len(), 1, "premise: it failed");
        assert_eq!(
            app.subagent_renders(),
            1,
            "one read for any number of frames"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// WIRING: a landing record feeds the failure memory, so a failure read from a
    /// tail outlives the refresh that stops reading tails past `RUNNING_WINDOW`
    /// (`ended: None` at the same stamp).
    #[test]
    fn a_failure_a_record_read_outlives_the_record_that_reads_no_tail() {
        use crate::store::subagents::{RunVerdict, Subagent};
        let mut app = app_all(vec![delegation_session("s1")]);
        let failed = SubagentRecord::new(vec![Subagent {
            ended: Some(RunVerdict::Failed),
            ..open_delegation_record().subagents()[0].clone()
        }]);
        app.apply_subagent_record("s1", failed);
        assert_eq!(app.failed_subagent_ids().len(), 1, "premise: failed");

        let unread = SubagentRecord::new(vec![Subagent {
            ended: None,
            ..open_delegation_record().subagents()[0].clone()
        }]);
        app.apply_subagent_record("s1", unread);
        assert_eq!(
            app.failed_subagent_ids().len(),
            1,
            "remembered while the stamp has not moved"
        );
    }

    /// The wall clock only moves forward: a stamp older than the one held never
    /// steps it back.
    #[test]
    fn the_wall_clock_never_steps_back() {
        let mut app = App::new(Vec::new(), Scope::All, PathBuf::from("/tmp"));
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        app.note_wall_clock(at);
        assert_eq!(app.wall_clock, at);
        app.note_wall_clock(at - Duration::from_secs(5));
        assert_eq!(app.wall_clock, at, "an older stamp is ignored");
        app.note_wall_clock(at + Duration::from_secs(5));
        assert_eq!(app.wall_clock, at + Duration::from_secs(5));
    }

    /// `Ctrl-X ↓`'s target is worked out at the HELD wall clock, with no file
    /// read: the subagent running at one stamp is quiet at a later one, and the
    /// most recent write wins then.
    #[test]
    fn the_open_target_follows_the_held_wall_clock() {
        use crate::store::subagents::{RunVerdict, Subagent};

        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let subagent =
            |agent_id: &str, launched: i64, idle_secs: u64, ended: RunVerdict| Subagent {
                agent_id: agent_id.to_string(),
                agent_type: format!("{agent_id}-type"),
                description: None,
                launched: Some(
                    time::OffsetDateTime::from_unix_timestamp(launched).expect("an instant"),
                ),
                newest_write: Some(at - Duration::from_secs(idle_secs)),
                ended: Some(ended),
            };
        let mut app = App::new(
            vec![delegation_session("s1")],
            Scope::All,
            PathBuf::from("/tmp"),
        );
        app.apply_subagent_record(
            "s1",
            SubagentRecord::new(vec![
                subagent("early", 1, 60, RunVerdict::Open),
                subagent("late", 2, 30, RunVerdict::Finished),
            ]),
        );
        app.note_wall_clock(at);
        assert_eq!(app.open_subagent_target(), Ok(()));
        assert_eq!(
            app.subagent_view_type(),
            Some("early-type"),
            "it runs at `at`"
        );

        app.leave_subagent_view();
        app.note_wall_clock(at + Duration::from_secs(3_600));
        assert_eq!(app.open_subagent_target(), Ok(()));
        assert_eq!(
            app.subagent_view_type(),
            Some("late-type"),
            "an hour on nothing runs, and the most recent write wins"
        );
    }

    /// Two `Open` subagents written lately: the delegation agent (launched
    /// first) and `other` (launched second). Whichever of the two the board
    /// judges failed, `Ctrl-X ↓` must name the other.
    fn two_open_subagents() -> SubagentRecord {
        use crate::store::subagents::{RunVerdict, Subagent};
        let subagent = |agent_id: &str, agent_type: &str, wrote: u64| Subagent {
            agent_id: agent_id.to_string(),
            agent_type: agent_type.to_string(),
            description: None,
            launched: None,
            newest_write: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(wrote)),
            ended: Some(RunVerdict::Open),
        };
        SubagentRecord::new(vec![
            subagent(DELEGATION_AGENT.0, DELEGATION_AGENT.1, 1_000),
            subagent("other", "other-type", 1_005),
        ])
    }

    /// WIRING: `Ctrl-X ↓` skips a subagent the board JUDGED failed (here by the
    /// view's own render, remembered after the view is left) though its record
    /// still reads `Open` and lately written: the target stands on
    /// [`App::judged_end`], not the record's `ended`.
    #[test]
    fn the_open_target_skips_a_subagent_the_board_judged_failed() {
        let (mut app, dir) = app_with_a_subagent_that_renders_failed();
        app.apply_subagent_record("s1", two_open_subagents());
        app.note_wall_clock(SystemTime::UNIX_EPOCH + Duration::from_secs(1_010));
        open_delegation_view(&mut app);
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert!(app.leave_subagent_view(), "premise: the view was up");
        assert_eq!(app.failed_subagent_ids().len(), 1, "premise: judged failed");

        assert_eq!(app.open_subagent_target(), Ok(()));
        assert_eq!(app.subagent_view_type(), Some("other-type"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// WIRING: `Ctrl-X ↓` skips a subagent the SESSION's task ledger holds a
    /// `failed` notice for though its record reads `Open` and lately written: the
    /// target is asked with the selected session's ledger.
    #[test]
    fn the_open_target_skips_a_subagent_the_sessions_ledger_failed() {
        use crate::store::tasks;

        let mut session = delegation_session("s1");
        let body = format!(
            "<task-notification>\n<task-id>{}</task-id>\n<status>failed</status>\n\
             </task-notification>",
            DELEGATION_AGENT.0
        );
        tasks::scan_record(
            &serde_json::json!({
                "type": "user",
                "origin": { "kind": tasks::TASK_NOTIFICATION_ORIGIN },
                "message": { "role": "user", "content": body },
            }),
            &mut session.task_ledger,
        );
        let mut app = app_all(vec![session]);
        app.apply_subagent_record("s1", two_open_subagents());
        app.note_wall_clock(SystemTime::UNIX_EPOCH + Duration::from_secs(1_010));

        assert_eq!(app.open_subagent_target(), Ok(()));
        assert_eq!(app.subagent_view_type(), Some("other-type"));
    }

    /// WIRING: the subagent view's render verdict is about the subagent it shows
    /// and no other. With the view open on a subagent its render judges failed, a
    /// sibling the record lists `Open` and lately written is not failed, still
    /// runs, and is `Ctrl-X ↓`'s target once the view is left.
    #[test]
    fn the_views_verdict_judges_only_the_subagent_it_shows() {
        let (mut app, dir) = app_with_a_subagent_that_renders_failed();
        app.apply_subagent_record("s1", two_open_subagents());
        app.note_wall_clock(SystemTime::UNIX_EPOCH + Duration::from_secs(1_010));
        open_delegation_view(&mut app);
        let _ = app.preview_text(DELEGATION_WIDTH);

        assert_eq!(
            app.failed_subagent_ids(),
            HashSet::from([DELEGATION_AGENT.0.to_string()]),
            "only the viewed subagent is judged failed, not its sibling"
        );
        let ledger = app.selected_ledger();
        let record = app.selected_subagents().expect("the record landed");
        let running: Vec<&str> = record
            .subagents()
            .iter()
            .filter(|s| s.is_running(&ledger, app.judged_end(s), app.wall_clock))
            .map(|s| s.agent_id.as_str())
            .collect();
        assert_eq!(running, ["other"], "the sibling still runs");
        drop(ledger);

        app.leave_subagent_view();
        assert_eq!(app.open_subagent_target(), Ok(()));
        assert_eq!(app.subagent_view_type(), Some("other-type"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// WIRING: a nested launch that fails while the subagent view is up moves the
    /// failed set the VIEW's cached render was drawn with, so a landing record
    /// evicts that render too (the view's lines read `· failed` from the set),
    /// while a record that moves nothing costs no re-render.
    #[test]
    fn a_record_that_fails_a_nested_launch_evicts_the_views_render() {
        use crate::store::subagents::{RunVerdict, Subagent};

        let mut app = app_all(vec![delegation_session("s1")]);
        app.apply_subagent_record("s1", open_delegation_record());
        open_delegation_view(&mut app);
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_renders(), 1, "premise: the view rendered");

        app.apply_subagent_record("s1", open_delegation_record());
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_renders(), 1, "nothing moved: kept");

        let mut listed = open_delegation_record().subagents().to_vec();
        listed.push(Subagent {
            agent_id: "b0c1d2e3f4a5b6c7d".to_string(),
            agent_type: "fixture-reviewer".to_string(),
            description: None,
            launched: None,
            newest_write: None,
            ended: Some(RunVerdict::Failed),
        });
        app.apply_subagent_record("s1", SubagentRecord::new(listed));
        let _ = app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_renders(), 2, "a failure landed: re-rendered");
    }

    /// WIRING: a failed subagent LAUNCHED FROM INSIDE the subagent view (a nested
    /// one) keeps its `· failed` on its delegation line there: the view's render is
    /// handed the selected session's failed set, not an empty one.
    #[test]
    fn a_failed_nested_launch_reads_failed_inside_the_subagent_view() {
        use crate::store::subagents::{RunVerdict, Subagent};

        let mut app = app_all(vec![delegation_session("s1")]);
        app.apply_subagent_record(
            "s1",
            SubagentRecord::new(vec![Subagent {
                agent_id: "b0c1d2e3f4a5b6c7d".to_string(),
                agent_type: "fixture-reviewer".to_string(),
                description: None,
                launched: None,
                newest_write: None,
                ended: Some(RunVerdict::Failed),
            }]),
        );
        open_delegation_view(&mut app);
        let drawn = app.preview_text(DELEGATION_WIDTH);
        let line = drawn
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .find(|text| text.contains("delegated to @fixture-reviewer"))
            .expect("the nested launch's delegation line is drawn in the view");
        assert!(line.contains("\u{b7} failed"), "{line}");
    }

    /// A reply or fork box sends into the SESSION, so opening one leaves the view
    /// first and puts the session's own transcript back where it was scrolled. A
    /// `Ctrl-N` draft lands in a NEW session and replaces the pane with its card, so
    /// it leaves the view alone.
    #[test]
    fn opening_a_reply_or_fork_box_leaves_the_subagent_view_but_a_draft_does_not() {
        use super::super::compose::ComposeState;

        for (what, state) in [
            ("reply", ComposeState::new_reply("s1".to_string(), None)),
            ("fork", ComposeState::new_fork("s1".to_string())),
        ] {
            let mut app = app_all(vec![delegation_session("s1")]);
            app.preview_scroll = 3;
            app.preview_follow_bottom = false;
            open_delegation_view(&mut app);
            assert!(app.in_subagent_view(), "{what}: premise");

            app.open_compose(state, None);

            assert!(!app.in_subagent_view(), "{what}: the box leaves the view");
            assert_eq!(
                (app.preview_scroll, app.preview_follow_bottom),
                (3, false),
                "{what}: and the session's pane is where it was"
            );
        }

        let mut app = app_all(vec![delegation_session("s1")]);
        open_delegation_view(&mut app);
        open_draft(&mut app);
        assert!(app.in_subagent_view(), "a draft leaves the view alone");
    }

    /// The view is ON SCREEN only while it is open AND drawn: no view, the 1:0
    /// list-only layout and a `Ctrl-N` draft card each take it off, though the
    /// last two leave it open.
    #[test]
    fn the_subagent_view_is_on_screen_only_while_open_and_drawn() {
        let mut app = app_all(vec![delegation_session("s1")]);
        assert!(!app.subagent_view_on_screen(), "no view is open");

        open_delegation_view(&mut app);
        assert!(app.subagent_view_on_screen());

        for layout in [
            PaneLayout::PreviewOnly,
            PaneLayout::PreviewWide,
            PaneLayout::Even,
            PaneLayout::ListWide,
        ] {
            app.set_pane_layout(layout);
            assert!(app.subagent_view_on_screen(), "{layout:?} draws the pane");
        }

        app.set_pane_layout(PaneLayout::ListOnly);
        assert!(app.in_subagent_view(), "list-only leaves the view open");
        assert!(!app.subagent_view_on_screen(), "but draws none of it");

        app.set_pane_layout(PaneLayout::Even);
        assert!(app.subagent_view_on_screen());
        open_draft(&mut app);
        assert!(app.in_subagent_view(), "a card leaves the view open");
        assert!(!app.subagent_view_on_screen(), "but holds the pane");
    }

    /// The view belongs to the session it was opened on: moving the selection
    /// leaves it, and coming back shows the session's own transcript, not the view.
    #[test]
    fn moving_the_selection_leaves_the_subagent_view() {
        let mut app = app_all(vec![delegation_session("s1"), delegation_session("s2")]);
        let first = app.selected.clone();
        open_delegation_view(&mut app);
        assert!(app.in_subagent_view(), "premise");

        app.move_selection(1);
        assert_ne!(app.selected, first, "premise: the selection moved");
        assert!(
            !app.in_subagent_view(),
            "moving the selection leaves the view"
        );

        app.move_selection(-1);
        assert_eq!(app.selected, first);
        assert!(
            !app.in_subagent_view(),
            "and coming back does not reopen it"
        );
    }

    /// The reply box's model label is read off the SESSION's own render, never the
    /// view's: the subagent answered on Sonnet, the session last on Opus. With the
    /// session's render cold and only the view's warm, there is no label at all
    /// rather than the subagent's.
    #[test]
    fn the_reply_boxs_model_label_never_comes_from_the_subagent_view() {
        let mut app = app_all(vec![delegation_session("s1")]);
        open_delegation_view(&mut app);
        assert!(
            app.preview_text(DELEGATION_WIDTH)
                .lines
                .iter()
                .any(|line| line_text(line).contains("Sonnet 5")),
            "premise: the view's own turns answered on another model"
        );
        assert_eq!(
            app.session_model_label("s1"),
            None,
            "the view's render never stands in for the session's"
        );

        app.leave_subagent_view();
        app.preview_text(DELEGATION_WIDTH);
        open_delegation_view(&mut app);
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.session_model_label("s1"), Some("Opus 5.5"));
    }

    /// The view takes NO search marks: the content index never held a subagent's
    /// text, so a query its lines say still marks nothing there and gives the
    /// `Shift` arrows nothing to step — while the same query marks the session's
    /// own lines once the view is left.
    #[test]
    fn the_subagent_view_takes_no_search_marks() {
        let mut app = app_all(vec![delegation_session("s1")]);
        app.push_query_str("parser");
        assert!(
            app.preview_matches(DELEGATION_WIDTH)
                .is_some_and(|matches| !matches.is_empty())
                && app.has_preview_matches(),
            "premise: the query marks the session's own lines"
        );

        open_delegation_view(&mut app);
        assert!(
            app.preview_text(DELEGATION_WIDTH)
                .lines
                .iter()
                .any(|line| line_text(line).contains("parser")),
            "premise: the view's own lines say the query"
        );
        assert!(app
            .preview_matches(DELEGATION_WIDTH)
            .is_some_and(HashMap::is_empty));
        assert!(
            !app.has_preview_matches(),
            "the session's marks never stand in for the view's"
        );

        app.leave_subagent_view();
        assert!(
            app.has_preview_matches(),
            "back on the session, its marks are"
        );
    }

    /// A search key pressed while the view is up reads no subagent transcript and
    /// says nothing: the view is never marked, so its unmarked pane needs no
    /// "match is outside the previewed transcript" note, and asking would render
    /// the view on a keystroke. Pinned on the one shape where that ask could
    /// render — the view's render evicted by a reload, and a content-only query
    /// its label does not say.
    #[test]
    fn a_query_typed_in_the_subagent_view_reads_no_transcript_and_says_nothing() {
        let mut session = delegation_session("s1");
        session.content_index = "splitting off the fixture review".to_string();
        let mut app = app_all(vec![session.clone()]);
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        open_delegation_view(&mut app);
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_renders(),
            1,
            "premise: the view was drawn once"
        );
        app.apply_reload(Reload {
            sessions: vec![session],
            changed: HashSet::from(["s1".to_string()]),
        });

        app.push_query_str("splitting");

        assert!(
            app.in_subagent_view(),
            "premise: the row survived the filter"
        );
        assert_eq!(app.subagent_renders(), 1, "the keystroke read nothing");
        assert_ne!(app.status.as_deref(), Some(MATCH_OUTSIDE_PREVIEW));
    }

    /// The view's render is cached apart and read once: frames re-use it, and only
    /// a reload that RE-READ its session — that session's write, or `Ctrl-X r` —
    /// renders it again. A reload that re-read nothing of it does not.
    #[test]
    fn only_a_reload_that_rereads_the_session_renders_the_subagent_view_again() {
        let mut app = app_all(vec![delegation_session("s1")]);
        open_delegation_view(&mut app);
        app.preview_text(DELEGATION_WIDTH);
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_renders(),
            1,
            "one read for any number of frames"
        );

        app.apply_reload(Reload {
            sessions: vec![delegation_session("s1")],
            changed: HashSet::new(),
        });
        app.preview_text(DELEGATION_WIDTH);
        assert!(
            app.in_subagent_view(),
            "a reload keeps the selection, and the view"
        );
        assert_eq!(app.subagent_renders(), 1, "nothing of it was re-read");

        app.apply_reload(Reload {
            sessions: vec![delegation_session("s1")],
            changed: HashSet::from(["s1".to_string()]),
        });
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_renders(), 2, "its session was re-read");
    }

    /// The write the watcher reports for the selected session's subagent
    /// [`DELEGATION_AGENT`], named the way the watcher names it.
    fn delegation_write(app: &App) -> SubagentTranscript {
        SubagentTranscript {
            session_file: app.session_by_id("s1").expect("s1 is loaded").file.clone(),
            agent_id: DELEGATION_AGENT.0.to_string(),
        }
    }

    /// A write to the transcript the view shows draws the view again — and
    /// touches nothing of the session's: its own render stays cached, so its
    /// model label stays the session's, and the row and the view stay put.
    #[test]
    fn a_write_to_the_viewed_subagent_draws_the_view_again_and_nothing_else() {
        let mut app = app_all(vec![delegation_session("s1")]);
        app.preview_text(DELEGATION_WIDTH);
        open_delegation_view(&mut app);
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_renders(),
            1,
            "premise: the view was drawn once"
        );

        let write = delegation_write(&app);
        app.apply_subagent_writes(&[write]);

        assert_eq!(
            app.preview_cache_len(),
            1,
            "the session's own render is not the view's, and stays cached"
        );
        assert_eq!(app.session_model_label("s1"), Some("Opus 5.5"));
        assert_eq!(app.selected.as_deref(), Some("s1"));
        assert!(app.in_subagent_view(), "the write keeps the view up");
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_renders(),
            2,
            "the view read its transcript again"
        );
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_renders(), 2, "once per write, not per frame");
    }

    /// A write the view does not show reads nothing: another subagent of the same
    /// session, the same agent id beside another session file, or any write while
    /// no view is up — which leaves the session's own render cached as well.
    #[test]
    fn a_write_the_subagent_view_does_not_show_reads_nothing() {
        let mut app = app_all(vec![delegation_session("s1")]);
        let shown = delegation_write(&app);
        app.preview_text(DELEGATION_WIDTH);
        app.apply_subagent_writes(std::slice::from_ref(&shown));
        assert_eq!(
            app.preview_cache_len(),
            1,
            "with no view up, the session's render stays cached"
        );
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_renders(), 0, "and no subagent was read");

        open_delegation_view(&mut app);
        app.preview_text(DELEGATION_WIDTH);
        app.apply_subagent_writes(&[
            SubagentTranscript {
                agent_id: "b0c1d2e3f4a5b6c7d".to_string(),
                ..shown.clone()
            },
            SubagentTranscript {
                session_file: shown.session_file.with_file_name("sess-other.jsonl"),
                ..shown
            },
        ]);
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_renders(),
            1,
            "neither write is the transcript the view shows"
        );
    }

    /// A mouse selection in the view goes when its transcript is written, by the
    /// rule a reload re-reading the previewed transcript follows, and stays when
    /// another subagent is.
    #[test]
    fn a_write_to_the_viewed_subagent_clears_the_preview_selection() {
        let transcript = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        let mut app = app_all(vec![delegation_session("s1")]);
        open_delegation_view(&mut app);
        app.preview_text(DELEGATION_WIDTH);
        let shown = delegation_write(&app);
        app.begin_preview_press(Position { x: 1, y: 1 }, transcript);
        app.extend_preview_selection(Position { x: 8, y: 2 }, transcript);
        assert!(app.has_preview_selection(), "premise: a selection is held");

        app.apply_subagent_writes(&[SubagentTranscript {
            agent_id: "b0c1d2e3f4a5b6c7d".to_string(),
            ..shown.clone()
        }]);
        assert!(
            app.has_preview_selection(),
            "another subagent's write keeps it"
        );

        app.apply_subagent_writes(&[shown]);
        assert!(
            !app.has_preview_selection(),
            "a write to the viewed transcript clears it"
        );
    }

    /// The view's state is its RENDER's verdict on whether the run ended, over
    /// the record's own `ended` — even one that says otherwise — which it falls
    /// back to whenever the render has no verdict (none is cached yet, or it is
    /// the unreadable one): a write to the transcript evicts the render and its
    /// verdict with it, and the next render judges the new content. Asking
    /// reads nothing: the one read is the render's. Outside the view, or for a
    /// subagent the record does not list, there is no state.
    #[test]
    fn the_subagent_views_state_is_its_renders_verdict_and_goes_with_each_eviction() {
        use crate::store::subagents::{subagents_dir, transcript_path, RunVerdict};
        use SubagentStatus::{Finished, Quiet, Running};

        // A run waiting on the sub-subagent it launched, then the same run
        // handing back: the last turn a hand-back answered.
        const LAUNCHED: &str = concat!(
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"Go."}}"#,
            "\n",
            r#"{"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":"#,
            r#"[{"type":"tool_use","id":"toolu_a","name":"Agent","input":{}}]}}"#,
            "\n",
        );
        const HANDED_BACK: &str = concat!(
            r#"{"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":"#,
            r#"[{"type":"tool_use","id":"toolu_h","name":"SubagentHandback","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"#,
            r#"[{"type":"tool_result","tool_use_id":"toolu_h","content":"ok"}]}}"#,
            "\n",
        );
        let root = unique_temp_dir("subagent-view-status");
        let mut session = delegation_session("s1");
        session.file = root.join("s1.jsonl");
        std::fs::write(&session.file, "{}\n").expect("write the session");
        let dir = subagents_dir(&session.file).expect("a subagents dir");
        std::fs::create_dir_all(&dir).expect("create the subagents dir");
        let transcript = transcript_path(&dir, DELEGATION_AGENT.0);
        std::fs::write(&transcript, LAUNCHED).expect("write it");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut app = app_all(vec![session]);
        app.apply_subagent_record(
            "s1",
            SubagentRecord::new(vec![Subagent {
                agent_id: DELEGATION_AGENT.0.to_string(),
                agent_type: DELEGATION_AGENT.1.to_string(),
                description: None,
                launched: None,
                newest_write: Some(at - Duration::from_secs(30)),
                // A tail the record never read, so its own answer is neither
                // verdict a render can give.
                ended: None,
            }]),
        );
        app.note_wall_clock(at);
        assert_eq!(app.subagent_view_status(), None, "no view");

        open_delegation_view(&mut app);
        assert_eq!(
            app.subagent_view_status(),
            Some(Quiet),
            "no render: the record's"
        );
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_view_status(),
            Some(Running),
            "the render's: open"
        );
        let renders = app.subagent_renders();

        std::fs::write(&transcript, format!("{LAUNCHED}{HANDED_BACK}")).expect("hand back");
        let write = delegation_write(&app);
        app.apply_subagent_writes(&[write]);
        assert_eq!(
            app.subagent_view_status(),
            Some(Quiet),
            "the verdict went with the render"
        );
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(app.subagent_view_status(), Some(Finished), "judged again");
        let stale = Subagent {
            ended: Some(RunVerdict::Open),
            ..app.viewed_subagent().expect("listed").clone()
        };
        app.apply_subagent_record("s1", SubagentRecord::new(vec![stale]));
        assert_eq!(
            app.subagent_view_status(),
            Some(Finished),
            "the render's verdict over a record that says otherwise"
        );
        assert_eq!(
            app.subagent_renders(),
            renders + 1,
            "the one read is the render's"
        );

        app.open_subagent_view("f0f0f0f0f0f0f0f0f", "unlisted");
        app.preview_text(DELEGATION_WIDTH);
        assert_eq!(
            app.subagent_view_status(),
            None,
            "the record does not list it"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // --- injected-context node: the same fold, and search skips its body ----

    /// The command-started fixture: its `/review-branch` skill body is an
    /// `isMeta` record the preview folds to one node.
    const COMMAND_FIXTURE: (&str, &str) = ("-Users-me-project-zeta", "sess-command-prompt-1.jsonl");
    /// That body's fold key — its record `uuid` behind the injected prefix, in
    /// the SAME open set the peer keys live in.
    const SKILL_BODY_KEY: &str = "injected:zeta-5";
    /// A pane wide enough that no line of the fixture wraps.
    const COMMAND_WIDTH: u16 = 80;

    /// The fixture session, labelled with `query` so a name-only filter keeps the
    /// row on the board while the query is typed.
    fn command_app(query: &str) -> App {
        let (folder, file) = COMMAND_FIXTURE;
        let mut s = fixture_session("s1", folder, file);
        s.label = format!("started with {query}");
        app_all(vec![s])
    }

    /// Opening an injected node through the one toggle holds its header on the
    /// screen row it was clicked on, exactly as a peer node's does — the node
    /// keeps its header on row 1 of its block, so `fold_scroll_delta` holds.
    #[test]
    fn an_injected_fold_toggle_keeps_the_node_on_its_screen_row() {
        let mut app = command_app("x");
        app.preview_scroll = 2;
        let (before_map, folds) = app
            .preview_hit_context(COMMAND_WIDTH)
            .map(|(map, _lines, _links, folds, _)| (map.to_vec(), folds.to_vec()))
            .expect("the fixture session is selected, so it has a preview");
        let region = folds
            .iter()
            .find(|f| f.key == SKILL_BODY_KEY)
            .expect("the skill body renders a fold region keyed by its uuid");
        let screen_row =
            i64::try_from(before_map[region.content_row]).unwrap() - i64::from(app.preview_scroll);

        app.toggle_peer_fold(SKILL_BODY_KEY, COMMAND_WIDTH);
        let (open_map, open_folds) = app
            .preview_hit_context(COMMAND_WIDTH)
            .map(|(map, _lines, _links, folds, _)| (map.to_vec(), folds.to_vec()))
            .expect("the fixture session is selected, so it has a preview");
        assert!(
            open_map.last() > before_map.last(),
            "the node's body must really have opened below the header"
        );
        let open_region = open_folds
            .iter()
            .find(|f| f.key == SKILL_BODY_KEY)
            .expect("an open node stays clickable");
        assert_eq!(
            i64::try_from(open_map[open_region.content_row]).unwrap()
                - i64::from(app.preview_scroll),
            screen_row,
            "opening must leave the node on the screen row it was clicked on"
        );
    }

    /// The mark walk skips the body of an OPEN injected node: the content index
    /// never held that text, so a mark there would be a hit the filter did not
    /// count — and this one walk drives the highlights, the `Shift`-arrow stops,
    /// the jump and the "outside the preview" note alike. A line the index DOES
    /// hold, saying the same word, is still marked.
    #[test]
    fn an_open_injected_nodes_body_is_never_marked_by_search() {
        const QUERY: &str = "review";
        let mut app = command_app(QUERY);
        app.push_query_str(QUERY);
        app.toggle_peer_fold(SKILL_BODY_KEY, COMMAND_WIDTH);
        let text = app.preview_text(COMMAND_WIDTH);
        let matches = app
            .preview_matches(COMMAND_WIDTH)
            .expect("a selected session has a match map")
            .clone();

        let line_saying = |needle: &str| {
            text.lines
                .iter()
                .position(|l| line_text(l).contains(needle))
                .unwrap_or_else(|| panic!("the preview must draw a line saying {needle:?}"))
        };
        // The premise: the open body really draws the query on screen.
        let body_line = line_saying("Your task is to review");
        assert!(
            !matches.contains_key(&body_line),
            "the open body's line {body_line} must never be marked: {matches:?}"
        );
        let command_line = line_saying("/review-branch");
        assert!(
            matches.contains_key(&command_line),
            "the typed command's line is indexed and must still be marked: {matches:?}"
        );
    }

    // --- preview match map: keyed recompute + the honest empty answer -------

    /// A word the `sess-normal-1` fixture really says, so a query for it has
    /// something to find in the RENDERED preview.
    const FIXTURE_WORD: &str = "webhook";

    /// The fixture session, labelled so a name-only query for [`FIXTURE_WORD`]
    /// keeps the row on the board (the filter runs before any preview exists).
    fn markable_fixture(id: &str) -> Session {
        let (folder, file) = LONG_FIXTURE;
        let mut s = fixture_session(id, folder, file);
        s.label = "Fix the payment webhook retries".to_string();
        s
    }

    /// The match map is derived from the RENDERED preview lines, and it addresses
    /// them: every marked position must fall inside the line it is keyed to.
    ///
    /// The alternative — projecting a `content_index` offset into these lines —
    /// would pass a "something was found" assertion while pointing at the wrong
    /// text, so the position/line agreement is the thing worth pinning.
    #[test]
    fn preview_matches_address_the_rendered_lines_they_are_keyed_to() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.push_query_str(FIXTURE_WORD);
        let text = app.preview_text(60);
        let matches = app
            .preview_matches(60)
            .expect("a selected session has a match map")
            .clone();
        assert!(
            !matches.is_empty(),
            "the query occurs in this transcript and must be found"
        );
        for (line_idx, positions) in &matches {
            let line: String = line_text(
                text.lines
                    .get(*line_idx)
                    .expect("a match keyed to a line that exists"),
            );
            let chars: Vec<char> = line.chars().collect();
            let marked: String = positions
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .map(|p| *chars.get(p).expect("a position inside its own line"))
                .collect();
            assert_eq!(
                marked.to_lowercase(),
                FIXTURE_WORD,
                "the marked chars of line {line_idx} must spell the query, not \
                 whatever sits at a borrowed offset: {line:?}"
            );
        }
    }

    /// The map is recomputed when the QUERY moves and never when it has not.
    ///
    /// The second half is the load-bearing one: the pane redraws several times a
    /// second, so a recompute per read would re-run the filter's memmem atom scan
    /// over every rendered line on every frame — spending per draw what one keypress
    /// already answered, which is the shape of cost the ranking pass was removed for.
    #[test]
    fn the_preview_match_map_recomputes_only_when_the_query_moves() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.preview_text(60);
        let after_first = app.preview_match_rebuilds;

        for _ in 0..5 {
            app.preview_text(60);
            app.preview_matches(60);
        }
        assert_eq!(
            app.preview_match_rebuilds, after_first,
            "an unchanged query must be answered from the cache, not re-searched"
        );

        app.push_query_str(FIXTURE_WORD);
        app.preview_text(60);
        assert_eq!(
            app.preview_match_rebuilds,
            after_first + 1,
            "a query change must recompute exactly once"
        );
        let found = app
            .preview_matches(60)
            .expect("a selected session has a match map")
            .len();
        assert!(found > 0, "and it must find the query it recomputed for");

        app.preview_text(60);
        assert_eq!(
            app.preview_match_rebuilds,
            after_first + 1,
            "reading the same query again must not recompute"
        );
    }

    #[test]
    fn clamp_to_rect_holds_a_drag_inside_the_transcript_bounds() {
        let rect = Rect {
            x: 5,
            y: 3,
            width: 10,
            height: 4,
        };
        // Last valid cell is (x + width - 1, y + height - 1) = (14, 6).
        assert_eq!(
            clamp_to_rect(Position { x: 100, y: 100 }, rect),
            Position { x: 14, y: 6 }
        );
        // Below/left of the origin clamps up to the origin.
        assert_eq!(
            clamp_to_rect(Position { x: 0, y: 0 }, rect),
            Position { x: 5, y: 3 }
        );
        // A point already inside passes through untouched.
        assert_eq!(
            clamp_to_rect(Position { x: 8, y: 5 }, rect),
            Position { x: 8, y: 5 }
        );
        // A zero-sized rect collapses to its origin rather than underflowing.
        let empty = Rect {
            x: 2,
            y: 2,
            width: 0,
            height: 0,
        };
        assert_eq!(
            clamp_to_rect(Position { x: 9, y: 9 }, empty),
            Position { x: 2, y: 2 }
        );
    }

    #[test]
    fn a_press_then_drag_materializes_a_selection_clamped_to_the_transcript() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect {
            x: 4,
            y: 2,
            width: 20,
            height: 6,
        };
        // Down alone is not yet a selection — it is a pending press (a possible click).
        app.begin_preview_press(Position { x: 6, y: 3 }, transcript);
        assert!(!app.has_preview_selection());
        // The first drag off the anchor materializes it; a far drag clamps to the edge.
        app.extend_preview_selection(Position { x: 999, y: 999 }, transcript);
        let sel = app
            .preview_selection()
            .expect("a drag materializes a selection");
        // Anchored in CONTENT cells: rows from the transcript's top (the pane is
        // unscrolled here), columns from the rect's left edge.
        assert_eq!(sel.anchor, ContentPos { row: 1, col: 2 });
        // Clamped to the rect's last cell (x+w-1, y+h-1) = (23, 7) first.
        assert_eq!(sel.cursor, ContentPos { row: 5, col: 19 });

        // On a SCROLLED pane the same screen cells name rows further down.
        app.preview_scroll = 40;
        app.begin_preview_press(Position { x: 6, y: 3 }, transcript);
        app.extend_preview_selection(Position { x: 999, y: 999 }, transcript);
        let sel = app.preview_selection().expect("a drag");
        assert_eq!(sel.anchor, ContentPos { row: 41, col: 2 });
        assert_eq!(sel.cursor, ContentPos { row: 45, col: 19 });
    }

    #[test]
    fn a_press_with_no_drag_is_a_click_not_a_selection() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        app.begin_preview_press(Position { x: 3, y: 4 }, transcript);
        // A "drag" that never leaves the anchor cell does not materialize a selection,
        // so button-up resolves as a link-open click, not a copy.
        app.extend_preview_selection(Position { x: 3, y: 4 }, transcript);
        assert!(!app.has_preview_selection());
        assert_eq!(
            app.take_preview_press(),
            Some(ContentPos { row: 4, col: 3 })
        );
        assert_eq!(app.take_preview_press(), None, "the press is consumed once");
    }

    #[test]
    fn begin_preview_press_clears_a_prior_selection_like_a_terminal_click() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        app.begin_preview_press(Position { x: 1, y: 1 }, transcript);
        app.extend_preview_selection(Position { x: 5, y: 1 }, transcript);
        assert!(app.has_preview_selection());
        // A fresh press deselects.
        app.begin_preview_press(Position { x: 2, y: 2 }, transcript);
        assert!(!app.has_preview_selection());
    }

    /// A finished selection rides on until it is cleared: reading it is not
    /// consuming it (a finished drag stays highlighted, and its release could copy
    /// it), and clearing it ends the whole gesture with it — the press AND the held
    /// pointer — so neither a later release nor a later tick can act on a
    /// selection that is gone.
    #[test]
    fn a_held_selection_survives_reads_and_clearing_ends_the_drag_with_it() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        app.preview_content_h = 100;
        app.begin_preview_press(Position { x: 1, y: 1 }, transcript);
        app.extend_preview_selection(Position { x: 8, y: 1 }, transcript);
        let held = app.preview_selection().expect("a drag materializes");
        assert_eq!(
            app.preview_selection(),
            Some(held),
            "reading is not consuming"
        );
        assert_eq!(app.preview_selection(), Some(held));

        // Drag below the rect, then clear (a keypress, a wheel notch, a resize).
        app.extend_preview_selection(Position { x: 8, y: 12 }, transcript);
        app.clear_preview_selection();
        assert!(!app.has_preview_selection());
        // The steps first: taking the press below would drop the pointer itself.
        let t0 = Instant::now();
        app.autoscroll_preview_selection(transcript, t0);
        app.autoscroll_preview_selection(transcript, t0 + AUTOSCROLL_PAGE_PERIOD);
        assert_eq!(
            app.preview_scroll, 0,
            "the held pointer went with it: no step scrolls after a clear"
        );
        assert_eq!(app.take_preview_press(), None, "and so did the press");
    }

    /// Screen <-> content: screen row `y` of the rect is content row `scroll + (y -
    /// rect.y)`, column `x` is `x - rect.x`, and the inverse answers `None` for a
    /// cell the pane is not showing.
    #[test]
    fn content_at_and_screen_at_convert_through_the_resolved_scroll() {
        let rect = Rect::new(5, 3, 10, 4);
        assert_eq!(
            content_at(Position { x: 7, y: 5 }, rect, 100),
            ContentPos { row: 102, col: 2 }
        );
        assert_eq!(
            screen_at(ContentPos { row: 102, col: 2 }, rect, 100),
            Some(Position { x: 7, y: 5 })
        );
        for scroll in [0, 1, 37] {
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    let pos = Position { x, y };
                    assert_eq!(
                        screen_at(content_at(pos, rect, scroll), rect, scroll),
                        Some(pos)
                    );
                }
            }
        }
        assert_eq!(
            screen_at(ContentPos { row: 99, col: 0 }, rect, 100),
            None,
            "above"
        );
        assert_eq!(
            screen_at(ContentPos { row: 104, col: 0 }, rect, 100),
            None,
            "below"
        );
        assert_eq!(
            screen_at(ContentPos { row: 101, col: 10 }, rect, 100),
            None,
            "right"
        );
    }

    /// The autoscroll's direction and speed: none inside the rect's rows (or with no
    /// rows at all); up above it, down below it; and over a quarter second — one
    /// board tick, which is what the step used to ride — a quarter page per row
    /// past the edge, growing to a whole page and no further: the speeds the
    /// tick-driven step had.
    #[test]
    fn autoscroll_scrolls_toward_the_pointer_faster_the_further_past_the_edge() {
        let rect = Rect::new(0, 5, 40, 20); // rows 5..25
        for y in rect.y..rect.bottom() {
            assert_eq!(autoscroll_edge(y, rect), None, "row {y} is inside");
        }
        assert_eq!(autoscroll_edge(4, rect), Some((-1, 1)), "one row above");
        assert_eq!(autoscroll_edge(25, rect), Some((1, 1)), "one row below");
        assert_eq!(autoscroll_edge(3, rect), Some((-1, 2)), "two rows above");
        assert_eq!(autoscroll_edge(27, rect), Some((1, 3)), "three rows below");
        assert_eq!(autoscroll_edge(0, rect), Some((-1, 5)), "five rows above");
        assert_eq!(
            autoscroll_edge(7, Rect::new(0, 7, 40, 0)),
            None,
            "no pane drawn: no rows to scroll"
        );

        let page = 20;
        let tick = Duration::from_millis(250);
        let rows = |distance| autoscroll_rows(tick, distance, page, 0).0;
        assert_eq!(rows(1), 5, "one row out: a quarter page");
        assert_eq!(rows(2), 10, "two rows out");
        assert_eq!(rows(3), 15, "three rows out");
        assert_eq!(rows(4), 20, "four rows out: a page");
        let tenth = Duration::from_millis(100);
        for distance in [5, 200] {
            assert_eq!(
                autoscroll_rows(tenth, distance, page, 0),
                autoscroll_rows(tenth, AUTOSCROLL_MAX_DISTANCE, page, 0),
                "{distance} rows out is no faster than {AUTOSCROLL_MAX_DISTANCE}"
            );
        }
        let (first, carry) = autoscroll_rows(tick, 1, 2, 0);
        assert_eq!(first, 0, "a two-row page owes half a row a quarter second");
        assert_eq!(
            autoscroll_rows(tick, 1, 2, carry).0,
            1,
            "and a pane that short still makes progress: the halves add up"
        );
    }

    /// The autoscroll pays out ELAPSED TIME: twice the time or twice the distance
    /// past the edge owes twice the rows, and the same time sliced into
    /// `AUTOSCROLL_FRAME` frames pays the same rows the rate promises — the part of
    /// a row each frame carries forward loses nothing to rounding.
    #[test]
    fn autoscroll_rows_are_proportional_to_the_elapsed_time_and_the_distance_past_the_edge() {
        let page = 20;
        let ms = Duration::from_millis;
        assert_eq!(
            autoscroll_rows(ms(100), 1, page, 0),
            (2, 0),
            "a tenth of a page-second"
        );
        assert_eq!(
            autoscroll_rows(ms(200), 1, page, 0),
            (4, 0),
            "twice the time"
        );
        assert_eq!(
            autoscroll_rows(ms(100), 2, page, 0),
            (4, 0),
            "twice the distance"
        );
        assert_eq!(
            autoscroll_rows(ms(100), 3, page, 0),
            (6, 0),
            "three times it"
        );
        assert_eq!(
            autoscroll_rows(Duration::ZERO, 4, page, 0),
            (0, 0),
            "no time"
        );
        assert_eq!(
            autoscroll_rows(AUTOSCROLL_PAGE_PERIOD, 1, page, 0),
            (page, 0),
            "one row out scrolls a page an AUTOSCROLL_PAGE_PERIOD"
        );

        // 30 frames of 33 ms = 0.99 s: `page × distance × 0.99` rows, rounded down
        // ONCE for the whole stretch rather than once per frame.
        const FRAMES: u32 = 30;
        for (distance, owed) in [(1, 19), (2, 39), (3, 59), (4, 79)] {
            let (mut paid, mut carry) = (0_u32, 0);
            for _ in 0..FRAMES {
                let (rows, left) = autoscroll_rows(AUTOSCROLL_FRAME, distance, page, carry);
                paid += u32::from(rows);
                carry = left;
            }
            assert_eq!(paid, owed, "{distance} rows out over {FRAMES} frames");
        }
    }

    /// Stepped every `AUTOSCROLL_FRAME`, no step moves more than the rows one frame
    /// is worth, rounded up, whatever the page and the distance: small steps many
    /// times a second instead of the tick's quarter-page jump. Even a loop that
    /// stalled far longer than a frame never moves more than a page in one step.
    #[test]
    fn smooth_frames_never_jump_more_than_one_frames_worth_of_rows() {
        for page in [1, 14, 20, 50, 200] {
            for distance in 1..=AUTOSCROLL_MAX_DISTANCE + 1 {
                let rate = u128::from(page) * u128::from(distance.min(AUTOSCROLL_MAX_DISTANCE));
                let one_frame = (rate * AUTOSCROLL_FRAME.as_nanos())
                    .div_ceil(AUTOSCROLL_PAGE_PERIOD.as_nanos());
                let mut carry = 0;
                for frame in 0..60 {
                    let (rows, left) = autoscroll_rows(AUTOSCROLL_FRAME, distance, page, carry);
                    assert!(
                        u128::from(rows) <= one_frame,
                        "page {page}, {distance} rows out, frame {frame}: {rows} rows > \
                         one frame's {one_frame}"
                    );
                    carry = left;
                }
            }
        }
        assert_eq!(
            autoscroll_rows(Duration::from_secs(10), AUTOSCROLL_MAX_DISTANCE, 20, 0),
            (20, 0),
            "a stalled loop's step moves one page and carries nothing past it"
        );
    }

    /// The run loop waits with a deadline ONLY while a drag is held past the
    /// transcript's edge. Every other state answers `None` — the idle loop blocks
    /// exactly as it did — and while one is held the deadline counts down from the
    /// last step to one `AUTOSCROLL_FRAME`, due at once before any step timed it.
    #[test]
    fn no_autoscroll_deadline_is_set_unless_a_drag_is_held_past_the_edge() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect::new(0, 5, 40, 10); // rows 5..15
        app.preview_viewport_h = transcript.height;
        app.preview_content_h = 100;
        app.preview_follow_bottom = false;
        let t0 = Instant::now();
        let due = |app: &App, at| app.autoscroll_due_in(transcript, at);
        assert_eq!(due(&app, t0), None, "no press");

        app.begin_preview_press(Position { x: 2, y: 8 }, transcript);
        assert_eq!(due(&app, t0), None, "a press held inside");
        app.extend_preview_selection(Position { x: 30, y: 14 }, transcript);
        assert_eq!(due(&app, t0), None, "a drag held on the last row");

        app.extend_preview_selection(Position { x: 30, y: 15 }, transcript);
        assert_eq!(
            due(&app, t0),
            Some(Duration::ZERO),
            "past the edge, untimed"
        );
        app.autoscroll_preview_selection(transcript, t0);
        assert_eq!(
            due(&app, t0),
            Some(AUTOSCROLL_FRAME),
            "a frame after the step"
        );
        let ten_ms = Duration::from_millis(10);
        assert_eq!(due(&app, t0 + ten_ms), Some(AUTOSCROLL_FRAME - ten_ms));
        assert_eq!(
            due(&app, t0 + AUTOSCROLL_FRAME * 2),
            Some(Duration::ZERO),
            "overdue"
        );
        assert_eq!(
            app.autoscroll_due_in(Rect::new(0, 5, 40, 0), t0),
            None,
            "no pane drawn"
        );

        app.extend_preview_selection(Position { x: 30, y: 9 }, transcript);
        assert_eq!(due(&app, t0), None, "back inside");
        app.extend_preview_selection(Position { x: 30, y: 4 }, transcript);
        assert_eq!(due(&app, t0), Some(Duration::ZERO), "past the top edge");

        app.take_preview_press();
        assert!(
            app.has_preview_selection(),
            "premise: the finished drag stays"
        );
        assert_eq!(
            due(&app, t0),
            None,
            "released: a finished selection waits on nothing"
        );

        app.begin_preview_press(Position { x: 2, y: 8 }, transcript);
        app.extend_preview_selection(Position { x: 30, y: 15 }, transcript);
        app.autoscroll_preview_selection(transcript, t0);
        app.clear_preview_selection();
        assert_eq!(
            due(&app, t0),
            None,
            "cleared by a key, a wheel notch or a resize"
        );
    }

    /// The part of a row the autoscroll carries between frames belongs to ONE stay
    /// past the edge. The pointer moving back inside the rect drops it; so does the
    /// rect growing back over a still pointer (a compose zone closing); so does the
    /// drag ending. Each next stay starts owing nothing.
    #[test]
    fn the_autoscroll_carry_never_outlives_a_stay_past_the_edge() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect::new(0, 0, 40, 10);
        let taller = Rect::new(0, 0, 40, 12);
        app.preview_viewport_h = transcript.height; // one row out: 10 rows a second
        app.preview_content_h = 100;
        app.preview_follow_bottom = false;
        let half_row = Duration::from_millis(50);
        let (press_at, below) = (Position { x: 2, y: 3 }, Position { x: 30, y: 10 });
        let t0 = Instant::now();
        let stay = |n: u64| t0 + Duration::from_secs(5 * n);

        // Half a row owed, and the pointer moves back inside.
        app.begin_preview_press(press_at, transcript);
        app.extend_preview_selection(below, transcript);
        app.autoscroll_preview_selection(transcript, stay(0));
        app.autoscroll_preview_selection(transcript, stay(0) + half_row);
        assert_eq!(
            app.preview_scroll, 0,
            "premise: half a row owed, none scrolled"
        );
        app.extend_preview_selection(Position { x: 30, y: 5 }, transcript);
        app.extend_preview_selection(below, transcript);
        app.autoscroll_preview_selection(transcript, stay(1));
        app.autoscroll_preview_selection(transcript, stay(1) + half_row);
        assert_eq!(
            app.preview_scroll, 0,
            "moving back inside dropped the half row, or this half would complete it"
        );
        app.autoscroll_preview_selection(transcript, stay(1) + half_row * 2);
        assert_eq!(
            app.preview_scroll, 1,
            "premise: within one stay the halves add up"
        );

        // Half a row owed again, and the rect grows back over the still pointer.
        app.autoscroll_preview_selection(transcript, stay(1) + half_row * 3);
        app.autoscroll_preview_selection(taller, stay(1) + half_row * 3);
        app.autoscroll_preview_selection(transcript, stay(2));
        app.autoscroll_preview_selection(transcript, stay(2) + half_row);
        assert_eq!(
            app.preview_scroll, 1,
            "the pointer inside the grown rect dropped the half row"
        );

        // Half a row owed again, and the drag ends.
        app.autoscroll_preview_selection(transcript, stay(2) + half_row * 2);
        assert_eq!(app.preview_scroll, 2, "premise: the halves add up again");
        app.autoscroll_preview_selection(transcript, stay(2) + half_row * 3);
        app.take_preview_press();
        app.begin_preview_press(press_at, transcript);
        app.extend_preview_selection(below, transcript);
        app.autoscroll_preview_selection(transcript, stay(3));
        app.autoscroll_preview_selection(transcript, stay(3) + half_row);
        assert_eq!(
            app.preview_scroll, 2,
            "the release dropped the half row, so the new drag starts owing nothing"
        );
    }

    /// An autoscroll step clamps like the next frame will: it stops at the last
    /// offset the content allows, and the cursor it re-derives sits on the rect's
    /// last row at THAT offset — never on a row past the end. A step the clamp
    /// swallows writes nothing, so a pane held at the bottom keeps following it.
    #[test]
    fn the_autoscroll_clamps_at_the_end_and_rederives_the_cursor_from_the_clamped_scroll() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect::new(0, 0, 40, 10);
        app.preview_viewport_h = transcript.height;
        app.preview_content_h = 23; // max offset 13
        app.preview_follow_bottom = false;
        app.begin_preview_press(Position { x: 2, y: 3 }, transcript);
        app.extend_preview_selection(Position { x: 30, y: 10 }, transcript);

        let t0 = Instant::now();
        app.autoscroll_preview_selection(transcript, t0);
        assert_eq!(
            app.preview_scroll, 0,
            "the first step only starts the clock"
        );
        let mut at = t0 + Duration::from_millis(200);
        app.autoscroll_preview_selection(transcript, at);
        assert_eq!(
            app.preview_scroll, 2,
            "a fifth of a second at a page (10 rows) a second"
        );
        let sel = app.preview_selection().expect("a drag");
        assert_eq!(sel.cursor, ContentPos { row: 11, col: 30 });

        for _ in 0..20 {
            at += AUTOSCROLL_PAGE_PERIOD;
            app.autoscroll_preview_selection(transcript, at);
        }
        assert_eq!(app.preview_scroll, 13, "clamped at the last offset");
        let sel = app.preview_selection().expect("a drag");
        assert_eq!(
            sel.cursor,
            ContentPos { row: 22, col: 30 },
            "the cursor is the last content row, not one past it"
        );

        app.preview_follow_bottom = true;
        app.autoscroll_preview_selection(transcript, at + AUTOSCROLL_PAGE_PERIOD);
        assert!(
            app.preview_follow_bottom,
            "a step the clamp swallowed moves nothing and lets go of nothing"
        );
    }

    /// A reload drops a mouse selection only when the text under it may have
    /// moved. Another session's transcript being written — which the watcher turns
    /// into a reload every time — keeps it, press included, so a drag survives a
    /// busy store; the previewed transcript being re-read, or the selection
    /// landing on another row, clears it.
    #[test]
    fn a_reload_clears_the_preview_selection_only_when_the_previewed_text_may_move() {
        let transcript = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        let sessions = vec![
            session("a", "r1", Some("main"), "/tmp/a"),
            session("b", "r1", Some("main"), "/tmp/b"),
        ];
        let mut app = app_all(sessions.clone());
        let previewed = app.selected.clone().expect("a row is selected");
        let other = if previewed == "a" { "b" } else { "a" };
        let drag = |app: &mut App| {
            app.begin_preview_press(Position { x: 1, y: 1 }, transcript);
            app.extend_preview_selection(Position { x: 8, y: 2 }, transcript);
            assert!(app.has_preview_selection(), "premise: a selection is held");
        };

        drag(&mut app);
        app.apply_reload(Reload {
            sessions: sessions.clone(),
            changed: HashSet::from([other.to_string()]),
        });
        assert!(
            app.has_preview_selection(),
            "another transcript's write must not cancel the selection"
        );
        assert_eq!(
            app.take_preview_press(),
            Some(ContentPos { row: 1, col: 1 }),
            "nor the press of a drag still in progress"
        );

        drag(&mut app);
        app.apply_reload(Reload {
            sessions: sessions.clone(),
            changed: HashSet::from([previewed.clone()]),
        });
        assert!(
            !app.has_preview_selection(),
            "a re-read of the previewed transcript clears the selection"
        );

        drag(&mut app);
        let without_previewed: Vec<Session> = sessions
            .into_iter()
            .filter(|s| s.session_id != previewed)
            .collect();
        app.apply_reload(Reload {
            sessions: without_previewed,
            changed: HashSet::new(),
        });
        assert_ne!(app.selected.as_deref(), Some(previewed.as_str()));
        assert!(
            !app.has_preview_selection(),
            "the selection moving to another row clears it"
        );
    }

    #[test]
    fn extend_preview_selection_without_a_press_is_a_no_op() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        let transcript = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        // A drag that began outside the transcript (no press) never selects.
        app.extend_preview_selection(Position { x: 5, y: 5 }, transcript);
        assert!(!app.has_preview_selection());
    }

    /// A CONTENT hit whose text did not survive into the rendered preview says so
    /// — once — instead of showing an unmarked pane that reads as a broken
    /// highlight.
    ///
    /// `content_index` and the preview are independent, lossy extractions of one
    /// transcript (collapsed wrappers, dropped sidechain turns), so
    /// a minority of content hits — roughly one in eight, measured once — have
    /// nothing to mark. This is the honest report of that, not a bug to paper over.
    #[test]
    fn a_content_hit_with_nothing_to_mark_is_reported_once() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.sessions[0].content_index = "collapsed wrapper says frobnicate".to_string();
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);

        // The board draws before it reads a key, so the pane's width is already
        // known when the query arrives. That is the seam the nudge is decided over:
        // a keypress can ask what the rendered lines hold without drawing anything.
        app.preview_text(60);

        app.push_query_str("frobnicate");
        assert!(
            app.selected.is_some(),
            "the content hit must keep the row on the board"
        );
        assert_eq!(
            app.status.as_deref(),
            Some(MATCH_OUTSIDE_PREVIEW),
            "the KEYPRESS must say the match is outside what the pane is showing — \
             no frame has been drawn since it"
        );
        app.preview_text(60);
        assert!(
            app.preview_matches(60).is_some_and(HashMap::is_empty),
            "this query must occur nowhere in the rendered preview"
        );
        assert!(
            app.status_ttl.is_some(),
            "a nudge dwells and expires; it is not a sticky refusal"
        );

        // A live session re-reads its transcript at the watcher's cadence, which
        // evicts and rebuilds this entry — the nudge must not fire again for the
        // same session and query.
        app.clear_status();
        app.apply_sessions(app.sessions.clone());
        app.preview_text(60);
        assert_eq!(
            app.status, None,
            "one state of affairs is reported once, not on every reload"
        );
    }

    /// Drawing the pane never writes the status line, however new the answer is to
    /// it.
    ///
    /// `App::status` is keypress-scoped (AGENTS: STATUS-LINE OWNERSHIP) — every
    /// other writer is a key handler — so a render that reports the gap puts a
    /// message on a surface the user's last key did not ask about, and re-puts it
    /// there for as long as the frames keep coming. The board below has drawn
    /// NOTHING when the query arrives, so the keypress cannot answer (there is no
    /// pane width yet, and nothing on screen to be missing from); the frame that
    /// finally does learn the answer must still keep it to itself.
    #[test]
    fn the_render_path_never_writes_the_match_gap_nudge() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.sessions[0].content_index = "collapsed wrapper says frobnicate".to_string();
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        app.push_query_str("frobnicate");

        // Twice: the first frame is where the map is computed, the second is every
        // frame after it — a redraw per tick must not re-announce anything either.
        app.preview_text(60);
        app.preview_text(60);
        assert!(
            app.preview_matches(60).is_some_and(HashMap::is_empty),
            "the fixture must have nothing to mark, or the silence proves nothing"
        );
        assert_eq!(
            app.status, None,
            "the render path may not write the status line"
        );
    }

    /// A hit whose query IS visible marks it and stays quiet, and so does a
    /// NAME-only hit: the label is already highlighted on the row, so there is
    /// nothing unexplained for the status line to explain.
    ///
    /// Every board here DRAWS before it is typed at, as the real one does: without a
    /// pane width the nudge cannot fire at all and each silence below would pass for
    /// a reason that has nothing to do with the rule it names.
    #[test]
    fn a_visible_or_name_only_hit_says_nothing() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.toggle_search_mode();
        app.preview_text(60);
        app.push_query_str(FIXTURE_WORD);
        assert!(
            app.preview_matches(60).is_some_and(|m| !m.is_empty()),
            "this query is visible in the preview"
        );
        assert_eq!(app.status, None, "a visible match needs no nudge");

        // PART of a multi-atom hit is enough. The filter admitted the row because
        // every atom occurs somewhere in the transcript, and one of them landed in
        // a collapsed turn — but the pane still has something marked on screen, so
        // there is no unmarked pane to explain. Only a pane where NO line holds ANY
        // atom is unexplained.
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.sessions[0].content_index =
            format!("{FIXTURE_WORD} in the transcript, frobnicate in a collapsed wrapper");
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        app.preview_text(60);
        app.push_query_str(&format!("{FIXTURE_WORD} frobnicate"));
        assert!(
            app.selected.is_some(),
            "both atoms occur in the content index, so the row is admitted"
        );
        assert!(
            app.preview_matches(60).is_some_and(|m| !m.is_empty()),
            "one atom of the two must be marked, or this is the all-missing case"
        );
        assert_eq!(
            app.status, None,
            "a partly marked pane explains itself; only nothing marked does not"
        );

        // A LABEL-only hit: the query is in the label (which the row highlights)
        // and nowhere in the transcript. Quiet in either mode — name-only because
        // a name hit IS its label, name+content because the row still shows why.
        for widen in [false, true] {
            let mut session = markable_fixture("s1");
            session.label = "Fix the quokka retries".to_string();
            let mut app = app_all(vec![session]);
            if widen {
                app.toggle_search_mode();
            }
            app.preview_text(60);
            app.push_query_str("quokka");
            assert!(
                app.preview_matches(60).is_some_and(HashMap::is_empty),
                "this label word must occur nowhere in the transcript"
            );
            assert_eq!(
                app.status, None,
                "a label hit is explained by its own highlighted row (widen={widen})"
            );
        }

        // The MODE gate, reached on its own. A name-only board normally cannot
        // select a row whose label did not match — the filter dropped it — but the
        // filter and the label highlight are different matchers and DO diverge on
        // non-ASCII input (`search`'s module docs enumerate where), so the
        // selection is forced here to state the rule directly: a board that is not
        // searching content never nudges about a transcript. The decision is asked
        // for directly because no key can reach this state: the keys that ask it
        // would first re-derive the selection the filter just dropped.
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.preview_text(60);
        app.push_query_str("quokka");
        app.selected = Some("s1".to_string());
        assert_eq!(app.search_mode, SearchMode::NameOnly);
        app.note_match_outside_preview();
        assert!(
            app.preview_matches(60).is_some_and(HashMap::is_empty),
            "this query must occur nowhere in the rendered preview"
        );
        assert_eq!(
            app.status, None,
            "a name-only board never nudges about the transcript"
        );
    }

    /// A label hit the ROW HIGHLIGHT misses is still a label hit, and still says
    /// nothing.
    ///
    /// "Is the query in this label?" is a question about the label's TEXT, so it is
    /// asked PER ATOM, over the filter's own finders. The row highlight
    /// (`search::SearchIndex::match_indices`) answers a NARROWER question — it wants
    /// EVERY atom in the one string it was given — so a two-word query with one word
    /// in the label and the other in a collapsed turn draws the row UNHIGHLIGHTED
    /// while the label plainly holds part of the answer. Asking that whole-string
    /// seam here would let the board announce the match missing from the transcript
    /// while it sat in the row's own label, one line away.
    #[test]
    fn a_label_hit_the_row_highlight_misses_still_says_nothing() {
        const LABEL: &str = "Fix the quokka retries";
        let mut session = markable_fixture("s1");
        session.label = LABEL.to_string();
        let mut app = app_all(vec![session]);
        // The OTHER atom lives in a turn the preview collapses away, so the row is
        // admitted on the pair while the pane itself has nothing to mark.
        app.sessions[0].content_index = "collapsed wrapper says frobnicate".to_string();
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        // The board draws before it reads a key, so the pane has a width to answer at.
        app.preview_text(60);

        app.push_query_str("quokka frobnicate");
        assert_eq!(
            app.selected.as_deref(),
            Some("s1"),
            "both atoms occur across label + content index, so the row is on the board"
        );
        assert!(
            app.index.match_indices(LABEL).is_empty(),
            "the row draws UNHIGHLIGHTED here — the highlight requires EVERY atom in \
             the label and `frobnicate` is not in it — which is what makes this the \
             case the nudge would misreport"
        );
        assert!(
            !app.index.atom_match_positions(LABEL).is_empty(),
            "yet one atom IS in the label, and that is the hit the nudge must respect"
        );
        assert!(
            app.preview_matches(60).is_some_and(HashMap::is_empty),
            "and neither atom occurs in the rendered preview, or the silence below \
             has a second reason"
        );
        assert_eq!(
            app.status, None,
            "the match is in the row's own label; the board must not announce it \
             outside the previewed transcript"
        );
    }

    /// Every marked line as `(its text, its marked runs joined by '+')`, sorted by
    /// line — what a reader actually sees emphasised, in a form a failure prints
    /// readably.
    ///
    /// Runs, not positions: per-atom marking puts SEVERAL runs on one line, and a
    /// bare position set cannot tell "marked the query" from "marked whatever sits
    /// at a borrowed offset".
    fn marked_runs(
        text: &Text<'static>,
        matches: &HashMap<usize, HashSet<usize>>,
    ) -> Vec<(String, String)> {
        let mut lines: Vec<usize> = matches.keys().copied().collect();
        lines.sort_unstable();
        lines
            .into_iter()
            .map(|i| {
                let line = line_text(
                    text.lines
                        .get(i)
                        .expect("a match keyed to a line that exists"),
                );
                let positions = &matches[&i];
                let mut runs: Vec<String> = Vec::new();
                let mut run = String::new();
                for (p, ch) in line.chars().enumerate() {
                    if positions.contains(&p) {
                        run.push(ch);
                    } else if !run.is_empty() {
                        runs.push(std::mem::take(&mut run));
                    }
                }
                if !run.is_empty() {
                    runs.push(run);
                }
                (line, runs.join("+"))
            })
            .collect()
    }

    /// A multi-atom query marks EACH atom on the lines that carry it, even when no
    /// single line carries them all.
    ///
    /// This is the filter's own admission rule, reproduced in the pane: the row is
    /// on the board because every atom occurs SOMEWHERE in the transcript, so the
    /// marks have to answer per atom too. A whole-string matcher answers only when
    /// one string holds every atom, which marks nothing here — and then the pane
    /// silently claims the hit is elsewhere.
    #[test]
    fn a_multi_atom_query_marks_each_atom_on_the_line_that_carries_it() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        // The transcript's own words, so the content filter admits this row for
        // exactly the occurrences the pane is then asked to explain.
        app.sessions[0].content_index =
            "The webhook keeps failing, can you fix the retries? Thanks, also add logging."
                .to_string();
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        // The pane's width, known because the board drew before it read this key —
        // which is what lets the KEYPRESS below decide whether anything is marked
        // (`App::status` is keypress-scoped; the render may not write it).
        app.preview_text(60);

        app.push_query_str("webhook logging");
        assert!(
            app.selected.is_some(),
            "both atoms occur in the transcript, so the row must stay on the board"
        );
        assert_eq!(
            app.status, None,
            "the match IS in the preview, so the keypress must not say it is outside it"
        );
        let text = app.preview_text(60);
        let matches = app
            .preview_matches(60)
            .expect("a selected session has a match map")
            .clone();
        let marked = marked_runs(&text, &matches);

        assert!(
            marked
                .iter()
                .any(|(line, runs)| line.contains("keeps failing") && runs == "webhook"),
            "the line carrying only 'webhook' must be marked: {marked:?}"
        );
        assert!(
            marked
                .iter()
                .any(|(line, runs)| line.contains("also add logging") && runs == "logging"),
            "the line carrying only 'logging' must be marked: {marked:?}"
        );
        assert!(
            app.has_preview_matches(),
            "with both atoms marked, Shift-Up/Shift-Down must have somewhere to go"
        );
    }

    /// One line carrying two atoms marks BOTH runs, and a line carrying one of them
    /// is marked for that one alone.
    ///
    /// The second half is what a whole-string matcher gets wrong: it needs every
    /// atom in the SAME string, so a line saying only 'webhook' draws unmarked
    /// while the line above it is marked twice.
    #[test]
    fn a_line_carrying_two_atoms_marks_both_runs() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        // Both atoms live in the label, so the default name-only filter admits the
        // row without a content_index of its own.
        app.push_query_str("webhook retries");
        assert!(app.selected.is_some(), "the label carries both atoms");

        let text = app.preview_text(60);
        let matches = app
            .preview_matches(60)
            .expect("a selected session has a match map")
            .clone();
        let marked = marked_runs(&text, &matches);

        assert!(
            marked
                .iter()
                .any(|(line, runs)| line.contains("keeps failing") && runs == "webhook+retries"),
            "a line carrying both atoms marks both runs: {marked:?}"
        );
        assert!(
            marked
                .iter()
                .any(|(line, runs)| line.contains("retry logic") && runs == "webhook"),
            "a line carrying one atom is marked for that atom alone: {marked:?}"
        );
    }

    // --- in-preview match jump ---------------------------------------------

    /// The step is a BOUNDARY search, not a set-membership walk, and `None` reads
    /// as the last match — the place an un-stepped jump already parked the pane.
    #[test]
    fn step_match_line_walks_the_matches_and_clamps_at_both_ends() {
        let lines = [2usize, 9, 20];

        // Un-parked: back off the LAST match, or stay on it going forward.
        assert_eq!(step_match_line(&lines, None, false), Some(9));
        assert_eq!(step_match_line(&lines, None, true), Some(20));

        // Ordinary steps, both ways.
        assert_eq!(step_match_line(&lines, Some(2), true), Some(9));
        assert_eq!(step_match_line(&lines, Some(9), true), Some(20));
        assert_eq!(step_match_line(&lines, Some(20), false), Some(9));
        assert_eq!(step_match_line(&lines, Some(9), false), Some(2));

        // Clamped at both ends: a step past the edge re-centers rather than
        // wrapping to the far end, which would teleport the reader.
        assert_eq!(step_match_line(&lines, Some(20), true), Some(20));
        assert_eq!(step_match_line(&lines, Some(2), false), Some(2));

        // A STALE index (a reload re-rendered the transcript under a parked line)
        // is treated as a boundary, so the step still lands on a real match.
        assert_eq!(step_match_line(&lines, Some(12), true), Some(20));
        assert_eq!(step_match_line(&lines, Some(12), false), Some(9));
        assert_eq!(step_match_line(&lines, Some(99), false), Some(20));
        assert_eq!(step_match_line(&lines, Some(0), true), Some(2));

        // Nothing marked: nothing to step to.
        assert_eq!(step_match_line(&[], None, true), None);
        assert_eq!(step_match_line(&[], Some(3), false), None);
    }

    /// Typing arms the jump — but only while the board is searching CONTENT.
    ///
    /// In name-only mode a hit IS its label, so the row the user is already looking
    /// at carries the whole answer and moving the pane would answer a question
    /// nobody asked. Marking still happens in both modes; only the MOVEMENT is
    /// mode-gated.
    #[test]
    fn a_query_change_arms_the_jump_only_while_searching_content() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        assert_eq!(app.search_mode, SearchMode::NameOnly, "the default mode");
        app.push_query_str(FIXTURE_WORD);
        assert!(
            !app.take_preview_match_jump(),
            "a name-only board must not scroll the preview"
        );

        let mut app = app_all(vec![markable_fixture("s1")]);
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        app.push_query_str(FIXTURE_WORD);
        assert!(
            app.take_preview_match_jump(),
            "a content search must offer to show where the hit is"
        );
        assert!(
            !app.take_preview_match_jump(),
            "the request is consumed once, not re-fired every frame"
        );

        // Backspacing is a query change too, and so is a paste.
        app.pop_query_char();
        assert!(app.take_preview_match_jump(), "backspace re-arms the jump");

        // So is WIDENING the search with Tab. The query text did not move, but the
        // same text now matches more — including, typically, the session the user
        // could not find by name — so the pane owes the same answer a keystroke
        // gets. Toggling back is the mode gate's own case: a name-only board never
        // moves the pane.
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.push_query_str(FIXTURE_WORD);
        assert!(!app.take_preview_match_jump(), "name-only armed nothing");
        app.toggle_search_mode();
        assert!(
            app.take_preview_match_jump(),
            "widening the search to content must offer to show where the hit is"
        );
        app.toggle_search_mode();
        assert!(
            !app.take_preview_match_jump(),
            "narrowing back to name-only must not move the pane"
        );
    }

    /// A SELECTION change arms the jump; a reload that KEEPS the row does not.
    ///
    /// That asymmetry is the point of the whole mechanism. A live session appends
    /// turns at the watcher's cadence, and the reload that picks them up must leave
    /// the reader exactly where they were. It holds because a reload restores the
    /// selection by id, which makes the selection setter a no-op — so the case worth
    /// pinning is the one this test covers, a reload whose row SURVIVED. The reload
    /// that clamps to a neighbour because the row vanished does arm the jump, and is
    /// benign: it is a different session in the pane by then.
    #[test]
    fn the_jump_fires_on_a_selection_change_and_not_on_a_reload_that_keeps_the_row() {
        let mut app = app_all(vec![markable_fixture("s1"), markable_fixture("s2")]);
        app.toggle_search_mode();
        app.push_query_str(FIXTURE_WORD);
        assert!(app.take_preview_match_jump(), "the query armed it");
        assert_eq!(app.filtered.len(), 2, "both rows must survive the query");

        // A reload that re-reads every transcript — the live-session case.
        app.apply_sessions(app.sessions.clone());
        assert!(
            !app.take_preview_match_jump(),
            "a reload must not yank the reader's viewport"
        );

        // Moving the selection is the user's own act, and does.
        app.move_selection(1);
        assert!(
            app.take_preview_match_jump(),
            "opening another session must offer its match"
        );

        // A selection change also forgets where the pane was parked: a line index
        // from one transcript means nothing in another.
        app.preview_match_line = Some(7);
        app.move_selection(-1);
        assert_eq!(app.preview_match_line, None);
    }

    /// The explicit step is NOT mode-gated: a keypress is the question the
    /// automatic jump refuses to assume.
    #[test]
    fn the_shift_arrow_step_works_in_name_only_mode_too() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        assert_eq!(app.search_mode, SearchMode::NameOnly);
        app.push_query_str(FIXTURE_WORD);
        app.preview_text(60);
        assert!(
            app.has_preview_matches(),
            "the fixture marks this query in both modes"
        );
        let _ = app.take_preview_match_jump();

        app.preview_match_step(false);
        assert!(
            app.take_preview_match_jump(),
            "an explicit step must move the pane whatever the search mode"
        );
        assert!(
            app.preview_match_line.is_some(),
            "and must park on a concrete match"
        );
    }

    /// The keybinding's gate answers from the CACHE the pane was drawn from, and
    /// only while that cache still describes something the user can SEE.
    ///
    /// Both refusals exist because the cache outlives its subject: a map left over
    /// from a previous query, and a pane the user has hidden, would each bind the
    /// shifted arrows to marks that are not on screen — a key that silently does
    /// nothing instead of moving the selection.
    #[test]
    fn the_match_gate_refuses_a_stale_map_and_a_hidden_pane() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        assert!(
            !app.has_preview_matches(),
            "an unsearched board has nothing to navigate"
        );

        app.push_query_str(FIXTURE_WORD);
        app.preview_text(60);
        assert!(app.has_preview_matches(), "the query is in this transcript");

        // Hiding the pane (the 1:0 layout) leaves the cache intact — the gate must
        // not.
        app.set_pane_layout(PaneLayout::ListOnly);
        assert!(!app.pane_layout().shows_preview());
        assert!(
            !app.has_preview_matches(),
            "a hidden pane has nothing to navigate, however warm the cache is"
        );
        app.set_pane_layout(PaneLayout::PreviewOnly);
        assert!(
            app.has_preview_matches(),
            "and showing it again — even full-width, with no list — restores the key"
        );

        // Move the query WITHOUT re-rendering: the cached map still describes the
        // old one, so the gate must refuse it.
        //
        // The edit SHORTENS the query rather than extending it, and that is not
        // incidental: `webhoo` is still in this row's label, so the re-filter the
        // keypress performs leaves the row on the board and leaves it SELECTED.
        // A query the row stopped matching would drop the selection, and the gate
        // would then refuse for want of anything selected — passing this assertion
        // while proving nothing about staleness. The premise below is what holds
        // that door shut.
        app.pop_query_char();
        assert_eq!(
            app.selected.as_deref(),
            Some("s1"),
            "premise: the shortened query still matches, so the ONLY thing wrong \
             with the cached map is that it describes the previous query"
        );
        assert!(
            !app.has_preview_matches(),
            "a stale map must not bind the keys"
        );
    }

    // --- pane layout: width math -------------------------------------------

    #[test]
    fn clamp_list_width_clamps_to_the_minimum_on_both_sides() {
        // A request below the floor clamps to MIN_PANE_WIDTH.
        assert_eq!(clamp_list_width(0, 100), MIN_PANE_WIDTH);
        // A request past the other floor leaves the preview MIN_PANE_WIDTH columns.
        assert_eq!(clamp_list_width(1000, 100), 100 - MIN_PANE_WIDTH);
        // A mid-range request passes through untouched.
        assert_eq!(clamp_list_width(40, 100), 40);
    }

    #[test]
    fn clamp_list_width_degrades_to_a_half_split_when_too_narrow_for_both_minimums() {
        // A body narrower than 2*MIN_PANE_WIDTH cannot fit both minimums;
        // falling back to an even half-split never inverts or underflows.
        let body = MIN_PANE_WIDTH; // less than MIN_PANE_WIDTH * 2
        let width = clamp_list_width(0, body);
        assert_eq!(width, body / 2);
        assert!(width <= body, "must never exceed the body width");
    }

    /// Each stop's share of a 100-column body, so every percentage reads straight
    /// off the result: the three splits at their named shares, and the two
    /// single-pane stops giving the list nothing or everything.
    #[test]
    fn resolve_list_width_maps_each_layout_to_its_share_of_the_body() {
        assert_eq!(resolve_list_width(PaneLayout::PreviewOnly, 100), 0);
        assert_eq!(resolve_list_width(PaneLayout::PreviewWide, 100), 25);
        assert_eq!(resolve_list_width(PaneLayout::Even, 100), 48);
        assert_eq!(resolve_list_width(PaneLayout::ListWide, 100), 75);
        assert_eq!(resolve_list_width(PaneLayout::ListOnly, 100), 100);
    }

    /// A split stop still protects a NARROW terminal: its share is clamped so
    /// neither pane drops below MIN_PANE_WIDTH, and a body too narrow for both
    /// floors degrades to a half split rather than inverting. The single-pane
    /// stops are not splits, so the floor does not apply to them.
    #[test]
    fn resolve_list_width_clamps_a_split_on_a_narrow_body() {
        // 25% of 40 is 10, under the floor; 75% of 40 is 30, past the other one.
        assert_eq!(
            resolve_list_width(PaneLayout::PreviewWide, 40),
            MIN_PANE_WIDTH
        );
        assert_eq!(
            resolve_list_width(PaneLayout::ListWide, 40),
            40 - MIN_PANE_WIDTH
        );
        // Too narrow for both floors: half, never an underflow.
        assert_eq!(resolve_list_width(PaneLayout::Even, 10), 5);
        assert_eq!(resolve_list_width(PaneLayout::PreviewOnly, 10), 0);
        assert_eq!(resolve_list_width(PaneLayout::ListOnly, 10), 10);
        // A zero-width body (before the first render) is safe on every stop.
        for layout in [
            PaneLayout::PreviewOnly,
            PaneLayout::PreviewWide,
            PaneLayout::Even,
            PaneLayout::ListWide,
            PaneLayout::ListOnly,
        ] {
            assert_eq!(resolve_list_width(layout, 0), 0, "{layout:?}");
        }
    }

    #[test]
    fn reload_to_empty_clears_selection() {
        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        assert_eq!(app.selected.as_deref(), Some("a"));
        app.apply_sessions(vec![]);
        assert_eq!(app.selected, None, "an empty reload clears the selection");
        assert!(app.filtered.is_empty());
    }

    // --- scope predicate (exact canonical cwd match) ----------------------

    /// The worktree set a scope test uses when it is not about worktrees: the
    /// UNRESOLVED one, which is also what every `App::new` starts with under
    /// test.
    fn no_worktrees() -> WorktreeSet {
        WorktreeSet::empty()
    }

    #[test]
    fn scope_predicate_matches_exact_canonical_cwd() {
        let here = unique_temp_dir("scope-here");
        let other = unique_temp_dir("scope-other");
        let launch = resolve_dir(&here);

        let inside = session("in", "r", Some("main"), here.to_str().unwrap());
        let outside = session("out", "r", Some("main"), other.to_str().unwrap());

        // Current-folder: only the exact-cwd session is in scope.
        assert!(in_scope(
            Scope::CurrentFolder,
            &inside,
            &launch,
            &no_worktrees()
        ));
        assert!(!in_scope(
            Scope::CurrentFolder,
            &outside,
            &launch,
            &no_worktrees()
        ));

        // All: everything is in scope.
        assert!(in_scope(Scope::All, &inside, &launch, &no_worktrees()));
        assert!(in_scope(Scope::All, &outside, &launch, &no_worktrees()));

        let _ = std::fs::remove_dir_all(&here);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn scope_predicate_falls_back_to_raw_path_for_missing_cwd() {
        // A deleted worktree: the cwd no longer resolves, so resolve_dir falls
        // back to the raw path and an exact raw match still scopes it in.
        let launch = PathBuf::from("/nonexistent/snapback-test/gone");
        let gone = session("gone", "r", Some("main"), "/nonexistent/snapback-test/gone");
        let elsewhere = session(
            "else",
            "r",
            Some("main"),
            "/nonexistent/snapback-test/other",
        );
        assert!(in_scope(
            Scope::CurrentFolder,
            &gone,
            &launch,
            &no_worktrees()
        ));
        assert!(!in_scope(
            Scope::CurrentFolder,
            &elsewhere,
            &launch,
            &no_worktrees()
        ));
    }

    // --- project scope (membership in the launch project's worktrees) -----

    /// The reason the cross-worktree scope exists: a session started in a
    /// SIBLING worktree of the same project is in scope even though its cwd is
    /// nowhere near the launch dir — the exact-match scope can never say yes to
    /// it, and no path heuristic could relate the two folders either.
    #[test]
    fn project_scope_matches_any_worktree_of_the_project() {
        let main = unique_temp_dir("project-main");
        let sibling = unique_temp_dir("project-sibling");
        let stranger = unique_temp_dir("project-stranger");
        let launch = resolve_dir(&main);
        // Seeded ALREADY CANONICALIZED, exactly as `worktrees::resolve` hands
        // them over — raw temp paths would not compare equal on a platform whose
        // temp dir is a symlink (macOS `/tmp` -> `/private/tmp`).
        let worktrees = WorktreeSet::from_resolved(
            [resolve_dir(&main), resolve_dir(&sibling)],
            Some("acme/web".to_string()),
        );

        let here = session("here", "r", Some("main"), main.to_str().unwrap());
        let next_door = session("next", "r", Some("feature"), sibling.to_str().unwrap());
        let outsider = session("out", "r", Some("main"), stranger.to_str().unwrap());

        assert!(in_scope(Scope::Project, &here, &launch, &worktrees));
        assert!(
            in_scope(Scope::Project, &next_door, &launch, &worktrees),
            "a sibling worktree of the same project is the whole case this \
             scope exists for"
        );
        assert!(
            !in_scope(Scope::Project, &outsider, &launch, &worktrees),
            "a folder outside the set stays out: `Project` is not `All`"
        );
        assert!(
            !in_scope(Scope::CurrentFolder, &next_door, &launch, &worktrees),
            "premise: the exact-cwd scope still refuses the sibling, so the \
             assertion above is about `Project` and not about the fixture"
        );

        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&sibling);
        let _ = std::fs::remove_dir_all(&stranger);
    }

    /// FAIL-SOFT: no git, not a repository, or a non-zero exit all arrive here as
    /// an EMPTY set, and an empty set means "could not resolve" — never "nothing
    /// matches". The repo-root arm needs no git, so the scope still spans the
    /// whole repo; it just cannot see worktrees parked outside it.
    ///
    /// This REPLACES an assertion that an unresolved set made `Project` behave
    /// byte-for-byte like `CurrentFolder`. That contract is deliberately gone —
    /// see [`in_scope`] — and it is the launch dir's SIBLING WORKTREE, not the
    /// unrelated repo, that tells the two readings apart.
    #[test]
    fn project_scope_without_a_resolved_set_still_spans_the_repo_root() {
        let repo = unique_temp_dir("project-unresolved-repo");
        let other = unique_temp_dir("project-unresolved-other");
        let launch = resolve_dir(&repo);
        let unresolved = WorktreeSet::empty();
        let sibling = repo.join(".wtp/worktrees/feature/sibling");

        let inside = session("in", "r", Some("main"), repo.to_str().unwrap());
        let next_door = session("next", "r", Some("feature"), sibling.to_str().unwrap());
        let outside = session("out", "r", Some("main"), other.to_str().unwrap());

        assert!(
            in_scope(Scope::Project, &inside, &launch, &unresolved),
            "the launch dir itself is never lost, whatever git says"
        );
        assert!(
            in_scope(Scope::Project, &next_door, &launch, &unresolved),
            "and a sibling worktree of the same repo is in WITHOUT git — this is \
             the arm that carries the scope when nothing resolved"
        );
        assert!(
            !in_scope(Scope::CurrentFolder, &next_door, &launch, &unresolved),
            "premise: the exact-cwd scope refuses that sibling, so the assertion \
             above is a real difference and not a property of the fixture"
        );
        assert!(
            !in_scope(Scope::Project, &outside, &launch, &unresolved),
            "an unrelated repo stays out: `Project` is still not `All`"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&other);
    }

    /// THE CASE THIS WIDENING EXISTS FOR: a worktree that has been REMOVED. Git
    /// reports what exists now, so those sessions match no live root — on this
    /// repo's own store that was a third of the project's history, reachable only
    /// under `All`. The repo-root arm keeps them in the project.
    ///
    /// The fixture also pins the LABEL TRAP inside the same premise: the repo and
    /// its worktree carry DIFFERENT `repo_of` labels, so a scope built on label
    /// equality would answer "different project" for two folders of one project.
    /// Roots are what get compared.
    #[test]
    fn project_scope_keeps_a_deleted_worktrees_sessions_in_the_project() {
        use crate::store::group;

        let repo = unique_temp_dir("deleted-wt-repo");
        let stranger = unique_temp_dir("deleted-wt-stranger");
        let launch = resolve_dir(&repo);
        // Never created: this is a worktree the user has since removed.
        let deleted = repo.join(".wtp/worktrees/feature/gone");
        // Git only knows the main checkout now.
        let live = WorktreeSet::from_resolved([launch.clone()], Some("acme/web".to_string()));

        let gone = session("gone", "r", Some("feature"), deleted.to_str().unwrap());
        let outsider = session("out", "r", Some("main"), stranger.to_str().unwrap());

        assert!(!deleted.exists(), "premise: the worktree is really gone");
        assert!(
            !live.contains(&resolve_dir(&deleted)),
            "premise: git cannot report a worktree that no longer exists, so the \
             live-set arm says NO and the assertion below is about the other arm"
        );
        assert_ne!(
            group::repo_of(&repo),
            group::repo_of(&deleted),
            "premise: the two folders' LABELS disagree ({} vs {}), so comparing \
             labels here would be silently wrong",
            group::repo_of(&repo),
            group::repo_of(&deleted)
        );

        assert!(
            in_scope(Scope::Project, &gone, &launch, &live),
            "a removed worktree's sessions stay in their project"
        );
        assert!(
            !in_scope(Scope::CurrentFolder, &gone, &launch, &live),
            "premise: the exact-cwd scope still refuses it"
        );
        assert!(
            !in_scope(Scope::Project, &outsider, &launch, &live),
            "and widening to the repo root admits the repo, not the filesystem"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&stranger);
    }

    /// The two arms are INDEPENDENT, and this is the half the root rule cannot
    /// do: `git worktree add` accepts any path, so a live worktree may sit
    /// nowhere near the repo. Only git can relate it — which is why the live-set
    /// arm stays even though the root arm now carries the fail-soft case.
    #[test]
    fn project_scope_still_takes_a_live_worktree_parked_outside_the_repo_root() {
        let repo = unique_temp_dir("outside-root-repo");
        let elsewhere = unique_temp_dir("outside-root-elsewhere");
        let launch = resolve_dir(&repo);
        let live = WorktreeSet::from_resolved(
            [launch.clone(), resolve_dir(&elsewhere)],
            Some("acme/web".to_string()),
        );

        let far = session("far", "r", Some("feature"), elsewhere.to_str().unwrap());

        assert_ne!(
            project_root(&elsewhere),
            project_root(&launch),
            "premise: no path rule relates these two folders"
        );
        assert!(
            in_scope(Scope::Project, &far, &launch, &live),
            "git said it is a worktree of this project, so it is in"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    /// One key, three scopes, WIDENING at every step and then wrapping — so the
    /// user walks outward from the exact folder to the whole store and back
    /// without the key ever meaning "narrow" partway through.
    ///
    /// This is the `--all`/`-a` shape. The default shape is the flip pinned by
    /// [`the_all_scope_is_off_the_key_without_its_launch_flag`].
    #[test]
    fn scope_cycles_current_folder_then_project_then_all() {
        assert_eq!(Scope::CurrentFolder.toggled(true), Scope::Project);
        assert_eq!(Scope::Project.toggled(true), Scope::All);
        assert_eq!(Scope::All.toggled(true), Scope::CurrentFolder);
        assert_eq!(
            Scope::CurrentFolder
                .toggled(true)
                .toggled(true)
                .toggled(true),
            Scope::CurrentFolder,
            "the cycle is CLOSED: three presses land where they started, so no \
             scope can be entered and not left"
        );
    }

    /// The DEFAULT shape of the key: a two-state flip, with the whole store
    /// unreachable from inside the board.
    ///
    /// `Scope::All` is every session of every repo on the machine — the widest,
    /// least often wanted answer — and it used to sit MID-cycle, one stray press
    /// away. It is now the launch flag's alone.
    ///
    /// The `All` arm is asserted too, even though the flip cannot produce that
    /// state: a total function must answer for it, and the answer must be the
    /// one that LEAVES the widest scope. Returning `All` there would strand a
    /// board that reached it by any other route — a `-a` flag read from stale
    /// state, a future caller, a bug — in a scope with no key out.
    #[test]
    fn the_all_scope_is_off_the_key_without_its_launch_flag() {
        assert_eq!(Scope::CurrentFolder.toggled(false), Scope::Project);
        assert_eq!(
            Scope::Project.toggled(false),
            Scope::CurrentFolder,
            "the flip wraps HERE without `-a`, instead of reaching the store"
        );
        assert_eq!(
            Scope::CurrentFolder.toggled(false).toggled(false),
            Scope::CurrentFolder,
            "two presses close it, so the flip is a cycle of exactly two"
        );
        assert_eq!(
            Scope::All.toggled(false),
            Scope::CurrentFolder,
            "and an `All` reached some other way still has a way OUT"
        );
    }

    /// The WIRING half of the two tests above, and it is not redundant with
    /// them: the pure cycle can be exactly right while `toggle_scope` hands it a
    /// constant `true`, which would leave the whole store on the key for every
    /// launch — the precise bug this change exists to remove. So the key is
    /// pressed here, against a board, in both flag states.
    #[test]
    fn the_board_key_reaches_the_all_scope_only_when_the_launch_flag_set_it() {
        let mut app = App::new(Vec::new(), Scope::CurrentFolder, PathBuf::from("/tmp"));
        assert!(!app.all_scope_enabled, "premise: this board saw no `-a`");

        app.toggle_scope();
        assert_eq!(app.scope, Scope::Project);
        app.toggle_scope();
        assert_eq!(
            app.scope,
            Scope::CurrentFolder,
            "two presses come back around, never reaching the store"
        );

        app.all_scope_enabled = true;
        app.toggle_scope();
        assert_eq!(app.scope, Scope::Project);
        app.toggle_scope();
        assert_eq!(
            app.scope,
            Scope::All,
            "and only the launch flag puts the store back on the key"
        );
    }

    /// `recompute_scope` runs on a KEYSTROKE, so it may not resolve git — the
    /// off-UI-thread rule. It reads the set cached at launch instead, which is
    /// what this pins: a probe installed afterwards is neither called nor
    /// believed until a refresh path asks it.
    #[test]
    fn toggling_into_the_project_scope_never_re_resolves_the_worktree_set() {
        let here = unique_temp_dir("project-cached-here");
        let sibling = unique_temp_dir("project-cached-sibling");
        let launch = resolve_dir(&here);
        let sessions = vec![
            session("here", "r", Some("main"), here.to_str().unwrap()),
            session("sib", "r", Some("feature"), sibling.to_str().unwrap()),
        ];
        let mut app = App::new(sessions, Scope::CurrentFolder, launch);

        // A probe that WOULD widen the scope, counting how often it is asked.
        let calls = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let asked = std::rc::Rc::clone(&calls);
        let wide = WorktreeSet::from_resolved([resolve_dir(&here), resolve_dir(&sibling)], None);
        app.set_worktree_probe(move |_| {
            asked.set(asked.get() + 1);
            wide.clone()
        });

        app.toggle_scope();

        assert_eq!(app.scope, Scope::Project);
        assert_eq!(
            calls.get(),
            0,
            "a scope keystroke must never spawn git: the set is resolved at \
             launch and on reload, never here"
        );
        assert_eq!(
            visible_ids(&app),
            vec!["here"],
            "and the scope therefore answers from the CACHED set — the sibling \
             the new probe would admit is still out"
        );

        let _ = std::fs::remove_dir_all(&here);
        let _ = std::fs::remove_dir_all(&sibling);
    }

    /// The other half of that rule, and the reason the set is re-resolved in
    /// `apply_sessions` at all: a worktree created AFTER launch has to join the
    /// project scope on the next reload, WITHOUT a restart. A set captured only
    /// in `App::new` would go stale the moment the user ran `git worktree add`,
    /// and the reload is the earliest moment a new worktree can matter — its
    /// first session is exactly what triggers one.
    ///
    /// The zero-probe-calls-on-keystroke half is pinned by
    /// [`toggling_into_the_project_scope_never_re_resolves_the_worktree_set`];
    /// this test asserts the POSITIVE side, and asserts the pre-reload state too
    /// so it cannot pass without the reload having changed anything.
    #[test]
    fn reloading_the_sessions_re_resolves_the_worktree_set() {
        let here = unique_temp_dir("project-reload-here");
        let sibling = unique_temp_dir("project-reload-sibling");
        let launch = resolve_dir(&here);
        let sessions = vec![
            session("here", "r", Some("main"), here.to_str().unwrap()),
            session("sib", "r", Some("feature"), sibling.to_str().unwrap()),
        ];
        // Launch while git still knows nothing of the sibling: the two temp dirs
        // are unrelated repo ROOTS, so only git could ever relate them, and the
        // test-default probe resolves an EMPTY set. `Project` admits `here` alone.
        let mut app = App::new(sessions.clone(), Scope::Project, launch);
        assert_eq!(
            visible_ids(&app),
            vec!["here"],
            "premise: the sibling is OUT before the reload, so the assertion \
             below cannot pass vacuously"
        );

        // `git worktree add` happened: git now reports the sibling too.
        let calls = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let asked = std::rc::Rc::clone(&calls);
        let wide = WorktreeSet::from_resolved([resolve_dir(&here), resolve_dir(&sibling)], None);
        app.set_worktree_probe(move |_| {
            asked.set(asked.get() + 1);
            wide.clone()
        });

        app.apply_sessions(sessions);

        assert_eq!(
            calls.get(),
            1,
            "a reload asks git ONCE — enough to pick the new worktree up, and \
             not once per session"
        );
        // Sorted: which worktree's group sorts first is display ordering, not
        // scope membership, and this test is about membership.
        let mut shown = visible_ids(&app);
        shown.sort_unstable();
        assert_eq!(
            shown,
            vec!["here", "sib"],
            "the worktree added after launch is in scope now, with no restart"
        );

        let _ = std::fs::remove_dir_all(&here);
        let _ = std::fs::remove_dir_all(&sibling);
    }

    #[test]
    fn current_folder_scope_filters_the_list() {
        let here = unique_temp_dir("filter-here");
        let launch = resolve_dir(&here);
        let sessions = vec![
            session("in", "r1", Some("main"), here.to_str().unwrap()),
            session("out", "r2", Some("main"), "/tmp/somewhere-else"),
        ];
        let app = App::new(sessions, Scope::CurrentFolder, launch);
        assert_eq!(
            app.filtered.len(),
            1,
            "only the current-folder session shows"
        );
        assert_eq!(app.selected.as_deref(), Some("in"));
        let _ = std::fs::remove_dir_all(&here);
    }

    #[test]
    fn current_folder_scope_excludes_out_of_scope_query_match() {
        let here = unique_temp_dir("scope-query-here");
        let launch = resolve_dir(&here);
        let inside = here.to_str().unwrap();

        // Two in-scope sessions and one out-of-scope, ALL matching the query
        // ("label" is in every default label, "label for <id>"). In-scope
        // timestamps: in-new (200) newer than in-old (100), so the current-folder
        // display order is [in-new, in-old]; the out-of-scope "out" is dropped.
        let sessions = vec![
            session_ts("in-old", "r1", Some("main"), inside, 100),
            session_ts("out", "r2", Some("main"), "/tmp/somewhere-else", 300),
            session_ts("in-new", "r1", Some("main"), inside, 200),
        ];
        let mut app = App::new(sessions, Scope::CurrentFolder, launch);
        for c in "label".chars() {
            app.push_query_char(c);
        }

        let shown: Vec<&str> = app
            .filtered
            .iter()
            .map(|&i| app.sessions[i].session_id.as_str())
            .collect();
        assert_eq!(
            shown,
            vec!["in-new", "in-old"],
            "out-of-scope match is excluded; in-scope matches keep timestamp-desc order"
        );

        let _ = std::fs::remove_dir_all(&here);
    }

    // --- header counter population (the denominator and its hidden split) --

    /// The three sessions the population cases are decided on: one in the launch
    /// folder, one in a worktree of the same project, one in another project
    /// entirely. `/tmp/sbpop-proj` exists nowhere, so `resolve_dir` hands every
    /// path back raw on BOTH sides of the comparison and the case needs no
    /// fixture on disk.
    fn population_store() -> Vec<Session> {
        vec![
            session("sbpop-here", "sbpop-proj", Some("main"), "/tmp/sbpop-proj"),
            session(
                "sbpop-wt",
                "sbpop-proj",
                Some("feat"),
                "/tmp/sbpop-proj/.agents/worktrees/feat",
            ),
            session("sbpop-away", "other", Some("main"), "/tmp/sbpop-other"),
        ]
    }

    /// A store shaped like the board that exposed the unit bug: a two-member fork
    /// lineage and a lone session, ALL in the launch folder — three FILES, two
    /// CONVERSATIONS. Any counter that reads files says three somewhere.
    fn lineage_population_store() -> Vec<Session> {
        let forked = |id: &str| {
            let mut s = session(id, "sbpop-proj", Some("main"), "/tmp/sbpop-proj");
            s.root_uuid = Some("sbpop-root".to_string());
            s
        };
        vec![
            forked("sbpop-fork-a"),
            forked("sbpop-fork-b"),
            session("sbpop-lone", "sbpop-proj", Some("main"), "/tmp/sbpop-proj"),
        ]
    }

    /// The counted population is the launch PROJECT while the board is narrowed
    /// to one folder — deliberately wider than the rows, so the header can say
    /// what a `Ctrl-A` would reveal — and the whole store ONLY under `All`,
    /// where the board is not about a project at all.
    #[test]
    fn the_counted_population_is_the_project_in_every_scope_but_all() {
        let launch = PathBuf::from("/tmp/sbpop-proj");

        let folder = App::new(population_store(), Scope::CurrentFolder, launch.clone());
        assert_eq!(
            folder.filtered.len(),
            1,
            "premise: the folder scope draws its one exact-cwd match"
        );
        assert_eq!(
            folder.session_counts().total,
            2,
            "but it COUNTS the project: the folder's session plus the worktree's"
        );

        let project = App::new(population_store(), Scope::Project, launch.clone());
        assert_eq!(
            project.session_counts().total,
            folder.session_counts().total,
            "widening to the project must not move the denominator"
        );
        assert_eq!(
            project.session_counts().visible,
            2,
            "only the NUMERATOR catches up with the population it was counting"
        );

        let all = App::new(population_store(), Scope::All, launch);
        assert_eq!(
            all.session_counts().total,
            3,
            "the all scope counts the store, the other project's session included"
        );
    }

    /// The user-visible fix. With an empty query and nothing hidden, a project-
    /// scoped board draws exactly the population it counts, so the two sides of
    /// the `/` MATCH — whether the fork lineage is open (the default: three rows
    /// for the three files) or folded to its head (two rows). `115 / 146` was this
    /// assertion failing.
    #[test]
    fn the_project_scope_counter_reconciles_to_the_rows_on_screen() {
        for scope in [Scope::Project, Scope::All] {
            let mut app = App::new(
                lineage_population_store(),
                scope,
                PathBuf::from("/tmp/sbpop-proj"),
            );
            assert_eq!(
                app.filtered.len(),
                3,
                "premise ({scope:?}): the fork pair is open, so three files draw three rows"
            );
            let open = app.session_counts();
            assert_eq!(
                open.visible, open.total,
                "an unqueried, unhidden board counts what it draws ({scope:?}): {open:?}"
            );
            assert_eq!(
                open.total, 2,
                "and both numbers are CONVERSATIONS, not the three files ({scope:?})"
            );

            app.fold_every_lineage();
            assert_eq!(
                app.filtered.len(),
                2,
                "premise ({scope:?}): folded, the fork pair is one head beside the lone row"
            );
            assert_eq!(app.session_counts(), open, "folding moves neither number");
        }
    }

    /// Load-bearing: neither number may move when a lineage opens or closes. It
    /// is what stops the counter printing `112 / 111`, and it is not only a user
    /// action — `restore_selection` -> `reveal_hidden` re-opens a folded lineage on
    /// autorefresh, so a fold-sensitive number would drift on its own the moment
    /// a background job wrote a file.
    #[test]
    fn expanding_and_collapsing_a_lineage_moves_neither_number() {
        let mut app = App::new(
            lineage_population_store(),
            Scope::Project,
            PathBuf::from("/tmp/sbpop-proj"),
        );
        let open = app.session_counts();
        assert_eq!(open.visible, 2, "premise: two conversations");
        assert_eq!(app.filtered.len(), 3, "premise: the lineage starts open");

        app.set_selected(Some("sbpop-fork-a".to_string()));
        app.collapse_selected();
        assert_eq!(
            app.filtered.len(),
            2,
            "premise: collapsing really did take the third row off the board"
        );
        assert_eq!(
            app.session_counts(),
            open,
            "a folded lineage is still ONE conversation on both sides"
        );

        app.expand_selected();
        assert_eq!(app.filtered.len(), 3, "premise: it opened back");
        assert_eq!(app.session_counts(), open, "and the counter never moved");
    }

    /// A query narrows the BOARD, not the project: only the numerator moves.
    #[test]
    fn a_query_shrinks_only_the_numerator() {
        let mut app = App::new(
            lineage_population_store(),
            Scope::Project,
            PathBuf::from("/tmp/sbpop-proj"),
        );
        let before = app.session_counts();

        app.push_query_str("sbpop-lone");

        let after = app.session_counts();
        assert_eq!(after.visible, 1, "one conversation matches: {after:?}");
        assert_eq!(
            after.total, before.total,
            "the population is unchanged by a search"
        );
        assert_eq!(after.hidden, before.hidden);
    }

    /// A PARTIALLY hidden lineage still draws a row, so it stays counted on both
    /// sides and discloses nothing. A hide flips at most what one row stands for
    /// on screen (`hide_choice` -> `on_screen_lineage`), so a partly hidden
    /// family is common, and the counter must not assume otherwise.
    #[test]
    fn a_partially_hidden_lineage_still_counts_as_visible() {
        let state = unique_temp_dir("sbpop-partial-state");
        let mut app = App::new(
            lineage_population_store(),
            Scope::Project,
            PathBuf::from("/tmp/sbpop-proj"),
        );
        app.set_state_dir(state.clone());
        crate::hidden::seed_hidden(&state, &["sbpop-fork-b"]);
        app.apply_sessions(lineage_population_store());

        let counts = app.session_counts();
        assert_eq!(
            counts,
            SessionCounts {
                visible: 2,
                total: 2,
                hidden: 0
            },
            "one member hidden leaves the conversation on the board: {counts:?}"
        );

        crate::hidden::seed_hidden(&state, &["sbpop-fork-a"]);
        app.apply_sessions(lineage_population_store());

        let counts = app.session_counts();
        assert_eq!(
            counts,
            SessionCounts {
                visible: 1,
                total: 1,
                hidden: 1
            },
            "hiding the LAST member is what moves it into the segment: {counts:?}"
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A scope toggle rebuilds the population, and it is the ONLY keystroke
    /// allowed to: it is the one that already canonicalizes.
    #[test]
    fn toggling_the_scope_rebuilds_the_counted_population() {
        let mut app = App::new(
            population_store(),
            Scope::Project,
            PathBuf::from("/tmp/sbpop-proj"),
        );
        app.all_scope_enabled = true;
        assert_eq!(app.session_counts().total, 2, "premise: the project's two");

        app.toggle_scope();
        assert_eq!(app.scope, Scope::All);
        assert_eq!(
            app.session_counts().total,
            3,
            "the all scope widens the denominator to the whole store"
        );

        app.toggle_scope();
        assert_eq!(app.scope, Scope::CurrentFolder);
        assert_eq!(
            app.session_counts().total,
            2,
            "and wrapping back to the folder narrows it to the project again"
        );
    }

    /// The counted population of [`lineage_population_store`], as
    /// `recompute_scope` groups it: the fork pair is ONE entry, the lone session
    /// another. Written out literally so the pure cases below state the shape
    /// they depend on instead of borrowing it from a grouping pass.
    fn population_lineages() -> Vec<Vec<usize>> {
        vec![vec![0, 1], vec![2]]
    }

    /// The pure split, in the counter's unit: a lineage whose members are ALL
    /// hidden leaves `total` for `hidden`, and the two always add back up to the
    /// number of lineages in the population — the invariant that lets
    /// `N / M sessions · K hidden` reconcile.
    #[test]
    fn count_lineages_moves_a_fully_hidden_lineage_out_of_the_total() {
        let sessions = lineage_population_store();
        let population = population_lineages();
        let hidden_ids: HashSet<String> = ["sbpop-fork-a", "sbpop-fork-b"]
            .into_iter()
            .map(ToString::to_string)
            .collect();

        let counts = count_lineages(&sessions, &population, &[2], &hidden_ids, false);
        assert_eq!(counts.visible, 1, "one conversation is left drawing");
        assert_eq!(counts.total, 1, "the hidden one is not on the board");
        assert_eq!(counts.hidden, 1, "and is disclosed instead of vanishing");
        assert_eq!(
            counts.total + counts.hidden,
            population.len(),
            "the two numbers always reconcile to the population's LINEAGES — two \
             here, not the three files behind them"
        );
    }

    /// The strict test, stated on its own: one hidden member out of two leaves a
    /// row on the board, so the lineage is still counted and nothing is
    /// disclosed. A `any()` test here would drop a drawn row from `total`.
    #[test]
    fn count_lineages_keeps_a_partially_hidden_lineage_in_the_total() {
        let sessions = lineage_population_store();
        let population = population_lineages();
        let hidden_ids: HashSet<String> = ["sbpop-fork-b".to_string()].into_iter().collect();

        let counts = count_lineages(&sessions, &population, &[0, 2], &hidden_ids, false);
        assert_eq!(counts.total, 2, "the half-hidden conversation still draws");
        assert_eq!(counts.hidden, 0, "so there is nothing to disclose");
        assert_eq!(counts.visible, 2);
    }

    /// The numerator groups the DISPLAY list, so an expanded lineage's children
    /// do not each count as a conversation. `filtered.len()` — what the renderer
    /// used to print — says three here.
    #[test]
    fn count_lineages_counts_an_expanded_lineage_once() {
        let sessions = lineage_population_store();
        let population = population_lineages();
        let hidden_ids = HashSet::new();

        let folded = count_lineages(&sessions, &population, &[0, 2], &hidden_ids, false);
        let open = count_lineages(&sessions, &population, &[0, 1, 2], &hidden_ids, false);

        assert_eq!(folded.visible, 2);
        assert_eq!(
            open, folded,
            "re-emitting a lineage's members must not move the counter"
        );
    }

    /// With show-hidden on the rows are back on the board, so they are counted
    /// INSIDE `total` and reported as zero hidden — the view draws no segment for
    /// a zero, which is exactly what stops it counting visible rows twice.
    #[test]
    fn count_lineages_folds_revealed_lineages_back_into_the_total() {
        let sessions = lineage_population_store();
        let population = population_lineages();
        let hidden_ids: HashSet<String> = ["sbpop-fork-a", "sbpop-fork-b"]
            .into_iter()
            .map(ToString::to_string)
            .collect();

        let counts = count_lineages(&sessions, &population, &[0, 2], &hidden_ids, true);
        assert_eq!(counts.total, 2, "a revealed row is counted like any other");
        assert_eq!(counts.hidden, 0, "so there is nothing left to disclose");
    }

    /// The split is an INTERSECTION with the counted population, never a
    /// property of `hidden_ids` at large: a session hidden in ANOTHER project
    /// must not be subtracted from this project's count. `hidden_ids.len()`
    /// would say one here.
    #[test]
    fn count_lineages_ignores_a_hidden_id_outside_the_population() {
        let sessions = lineage_population_store();
        let population = population_lineages();
        let hidden_ids: HashSet<String> = ["sbpop-away".to_string()].into_iter().collect();

        let counts = count_lineages(&sessions, &population, &[0, 2], &hidden_ids, false);
        assert_eq!(counts.total, 2, "nothing in this population is hidden");
        assert_eq!(counts.hidden, 0, "and nothing about it is disclosed");
    }

    // --- pasted query text (the whole-string sibling of typing) ------------

    /// A PASTED query re-filters the board, exactly as typing the same text
    /// would.
    ///
    /// [`App::push_query_str`] exists to pay `set_query`'s pattern rebuild ONCE
    /// for a whole paste instead of once per char, so what it owes is not "the
    /// query string grew" but "the LIST narrowed to what the query matches" —
    /// the same debt `push_query_char` settles above. Both calls below are
    /// asserted, because appending re-filters too: a paste onto a non-empty
    /// query must narrow again, not leave the previous result standing.
    ///
    /// The spaces are what a multi-line paste ARRIVES as here:
    /// `update::flatten_for_query` has already turned `label\nalpha` into
    /// `label alpha`, which `search::gate_atoms` splits into substring atoms
    /// that must ALL match.
    #[test]
    fn pasting_query_text_refilters_the_board() {
        let mut app = app_all(vec![
            session_ts("alpha-one", "repo", Some("main"), "/tmp/a", 300),
            session_ts("alpha-two", "repo", Some("main"), "/tmp/b", 200),
            session_ts("bravo", "repo", Some("main"), "/tmp/c", 100),
        ]);
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-one", "alpha-two", "bravo"],
            "premise: an empty query shows every row, so the paste has something to cut"
        );

        // The flattened form of a pasted `label\nalpha`: every label carries
        // `label`, only the two `alpha` rows carry both atoms.
        app.push_query_str("label alpha");
        assert_eq!(app.query(), "label alpha");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-one", "alpha-two"],
            "both atoms gate the list: `bravo` matches `label` alone"
        );

        // A second paste APPENDS to the query — and re-filters the narrowed list
        // again rather than freezing it.
        app.push_query_str(" two");
        assert_eq!(app.query(), "label alpha two");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-two"],
            "the appended atom cuts `alpha-one`, which matches only the first two"
        );
    }

    /// ONE `undo()` reverses a WHOLE pasted query, however long it was.
    ///
    /// This is the property the `TextArea` migration was worth its blast radius
    /// for: [`TextArea::insert_str`] records a SINGLE history entry per call (its
    /// `History::push` merges nothing), so the `PASTE_MAX_CHARS`-character paste
    /// the board accepts costs one undo rather than thousands.
    ///
    /// What it really guards is [`App::push_query_str`]'s SHAPE. A future
    /// "simplification" that looped `insert_char` over the string would leave
    /// every text assertion in this file green — same query, same filtered list —
    /// while quietly costing one history entry per character. Nothing else here
    /// can tell those apart.
    ///
    /// Asserted per PASTE, in LIFO order, with the first undo landing exactly on
    /// the boundary between the two: one entry that stops short would leave a
    /// partial atom, and one that ran long would swallow the earlier paste too.
    ///
    /// The widget is driven DIRECTLY here, and only here, because undo is not a
    /// board feature — no key is bound to it. This pins the guarantee the state
    /// model provides, not a keypress; the filtered list is deliberately not
    /// asserted after an undo, since a raw `undo()` bypasses the query funnel.
    ///
    /// The board underneath is the word-delete fixture purely so the pastes run
    /// against real rows; which rows they are is incidental here.
    #[test]
    fn one_undo_reverses_a_whole_pasted_query() {
        let mut app = word_delete_board();
        app.push_query_str("alpha");
        app.push_query_str(" beta gamma delta");
        assert_eq!(app.query(), "alpha beta gamma delta");

        assert!(
            app.query_input.undo(),
            "a paste must leave exactly one thing to undo"
        );
        assert_eq!(
            app.query(),
            "alpha",
            "ONE undo must reverse the WHOLE 17-character paste, not one character \
             of it, and must stop at the previous paste rather than through it"
        );

        assert!(
            app.query_input.undo(),
            "the earlier paste is its own history entry"
        );
        assert_eq!(app.query(), "", "one entry per paste, whatever its length");
    }

    // --- word-delete (one ATOM per press) ----------------------------------

    /// Three rows whose labels differ in the atoms a word-delete uncovers:
    /// `alpha-beta` carries both `alpha` and `beta`, `alpha-solo` only `alpha`,
    /// `gamma` neither. Descending timestamps fix the display order, so the
    /// assertions below can name rows rather than count them.
    fn word_delete_board() -> App {
        app_all(vec![
            session_ts("alpha-beta", "repo", Some("main"), "/tmp/a", 300),
            session_ts("alpha-solo", "repo", Some("main"), "/tmp/b", 200),
            session_ts("gamma", "repo", Some("main"), "/tmp/c", 100),
        ])
    }

    /// One press drops exactly one ATOM — and re-filters, which is the half that
    /// makes it a feature rather than a string edit.
    ///
    /// Each case pairs the query text with the LIST it produces, because the two
    /// can disagree: editing `self.query_input` without going through the query
    /// funnel leaves every text assertion here — each of which reads the same
    /// widget back through `App::query` — passing while the board still shows
    /// the rows the deleted atom was excluding. The atom COUNT itself is
    /// pinned against the filter's own splitter in
    /// `search::truncating_at_the_boundary_drops_exactly_one_atom`, next to the
    /// private `gate_atoms` it must agree with.
    #[test]
    fn a_word_delete_drops_one_atom_and_refilters_the_board() {
        // A plain boundary: the last atom goes, the one before it stays, and the
        // row `beta` was excluding comes back.
        let mut app = word_delete_board();
        app.push_query_str("alpha beta");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta"],
            "premise: both atoms gate the list"
        );
        app.pop_query_word();
        assert_eq!(app.query(), "alpha ", "the boundary space itself survives");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo"],
            "dropping `beta` must widen the list, not just the string"
        );

        // A TRAILING-SPACE run belongs to the atom being deleted, so the press
        // reaches past it to `alpha` instead of nibbling the spaces.
        let mut app = word_delete_board();
        app.push_query_str("alpha   ");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo"],
            "premise: the trailing spaces are not atoms"
        );
        app.pop_query_word();
        assert_eq!(app.query(), "");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo", "gamma"],
            "an emptied query shows every row again"
        );

        // An ESCAPED space is inside one atom, so the whole phrase goes in one
        // press. A delete that split on it would leave `foo\` behind — an atom
        // the user never typed, matching nothing, with nothing on screen to
        // explain why.
        let mut app = word_delete_board();
        app.push_query_str(r"foo\ bar");
        assert!(
            visible_ids(&app).is_empty(),
            "premise: the literal phrase `foo bar` is in no label"
        );
        app.pop_query_word();
        assert_eq!(app.query(), "");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo", "gamma"],
            "one press must clear the whole escaped phrase"
        );
    }

    /// Two presses clear `alpha beta` completely — the reference behaviour the
    /// boundary's surviving space implies.
    ///
    /// The first press leaves `alpha ` and the second leaves ``, so the trailing
    /// space is never a dead keypress. Pinning the SEQUENCE is what catches a
    /// boundary that stops one byte late: `alpha ` -> `alpha ` repeats forever
    /// and every single-press assertion above still passes.
    #[test]
    fn two_word_deletes_clear_a_two_atom_query() {
        let mut app = word_delete_board();
        app.push_query_str("alpha beta");

        app.pop_query_word();
        assert_eq!(app.query(), "alpha ");

        app.pop_query_word();
        assert_eq!(app.query(), "", "the second press takes the space with it");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo", "gamma"],
            "a cleared query is an unfiltered board"
        );
    }

    /// ONE press takes ONE atom even when the surviving head is longer than
    /// `u16::MAX` characters.
    ///
    /// [`ratatui_textarea::CursorMove::Jump`] addresses a column as a `u16` and
    /// CLAMPS to it, so a head past 65_535 characters cannot be jumped to at all.
    /// Parking the caret
    /// there and deleting forward to the end of the line would take MANY atoms in
    /// a single press — precisely the defect this feature exists to prevent — and
    /// nothing else in this file can see it but its caret-restore sibling below,
    /// because every other query here is a handful of characters long.
    ///
    /// That length is reachable, not a synthetic limit: every paste adds to the
    /// query and `update::PASTE_MAX_CHARS` is 4096, so about sixteen maximal
    /// pastes in a row cross the ceiling.
    ///
    /// The assertion that catches an over-reach is the SURVIVOR. `alpha` sits
    /// past the ceiling and before the atom being deleted, so a press that runs
    /// long destroys it while a press that stops short of the boundary leaves it
    /// whole. Lengths are compared rather than whole strings so a failure prints
    /// two numbers instead of 70_000 characters.
    #[test]
    fn a_word_delete_takes_one_atom_past_the_u16_cursor_ceiling() {
        let pad = "x".repeat(70_000);
        let mut app = word_delete_board();
        app.push_query_str(&format!("{pad} alpha beta"));
        assert_eq!(
            app.query().chars().count(),
            70_011,
            "premise: the head this press must keep is longer than `u16::MAX`"
        );

        app.pop_query_word();

        assert_eq!(
            app.query().chars().count(),
            70_007,
            "one press must take `beta` ALONE, leaving the pad, `alpha`, and the \
             boundary space"
        );
        assert!(
            app.query().ends_with("x alpha "),
            "the atom before the deleted one must survive the press"
        );

        app.pop_query_word();

        assert_eq!(
            app.query().chars().count(),
            70_001,
            "and the next press takes `alpha` with the space it left behind — one \
             atom per press does not stop working past the ceiling"
        );
        assert!(
            app.query().ends_with("x "),
            "the pad is one atom and is not what either press was aimed at"
        );
    }

    /// A word delete with nothing to delete does NOTHING — it does not re-filter
    /// and it does not disturb the preview.
    ///
    /// `pop_query_word` returns before the query funnel when the boundary is the
    /// query's own length, and that early return is load-bearing: the funnel
    /// clears the parked match line and re-arms the pane's jump, so a keypress
    /// that changed no text would still yank the reader's viewport.
    #[test]
    fn a_word_delete_on_an_empty_query_changes_nothing() {
        let mut app = word_delete_board();
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        assert!(app.query().is_empty(), "premise: nothing to delete");
        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(7);

        app.pop_query_word();

        assert_eq!(app.query(), "", "the query text must not move");
        assert_eq!(
            app.preview_match_line,
            Some(7),
            "a no-op keypress must not forget where the pane was parked"
        );
        assert!(
            !app.take_preview_match_jump(),
            "and must not re-arm the jump the funnel would have armed"
        );
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo", "gamma"],
            "the board is unchanged"
        );
    }

    // --- the query's caret -------------------------------------------------

    /// A caret move is NOT a query change, so it never reaches the query funnel.
    ///
    /// The funnel clears the parked match line and, in name+content mode, re-arms
    /// the pane's jump onto a match — both would move the reader's preview on a
    /// key that edited nothing, and neither shows in the text or the list, which a
    /// re-filter over unchanged text leaves exactly as they were. A move past
    /// either end of the line does nothing, so the walk overshoots both.
    #[test]
    fn moving_the_query_caret_is_not_a_query_change() {
        let mut app = word_delete_board();
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        app.push_query_str("alpha");
        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(7);

        for _ in 0..7 {
            app.move_query_caret(false);
        }
        assert_eq!(app.query_caret(), 0, "the caret stops at the head");
        app.move_query_caret(true);
        assert_eq!(app.query_caret(), 1, "one character per step");
        for _ in 0..7 {
            app.move_query_caret(true);
        }
        assert_eq!(app.query_caret(), 5, "and stops at the tail");

        assert_eq!(app.query(), "alpha", "the text never moved");
        assert_eq!(
            app.preview_match_line,
            Some(7),
            "the pane stays parked where it was"
        );
        assert!(
            !app.take_preview_match_jump(),
            "and no jump onto a match is armed"
        );
        assert_eq!(visible_ids(&app), vec!["alpha-beta", "alpha-solo"]);
    }

    /// A word hop lands where the reply box's does — on the START of the next
    /// word going forward, never just past the end of the current one — and, like
    /// a character step, is not a query change: the parked match line stays and no
    /// jump is armed. A hop past either end does nothing, so the walk overshoots
    /// both.
    #[test]
    fn hopping_the_query_caret_by_word_lands_on_word_starts_and_is_not_a_query_change() {
        let mut app = word_delete_board();
        app.toggle_search_mode();
        assert_eq!(app.search_mode, SearchMode::NameAndContent);
        app.push_query_str("alpha beta");
        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(7);
        let filtered = app.filtered.clone();
        assert_eq!(
            app.query_caret(),
            10,
            "premise: typing leaves the caret last"
        );

        app.move_query_caret_by_word(false);
        assert_eq!(app.query_caret(), 6, "back to the start of `beta`");
        app.move_query_caret_by_word(false);
        assert_eq!(app.query_caret(), 0, "then to the start of `alpha`");
        app.move_query_caret_by_word(false);
        assert_eq!(app.query_caret(), 0, "and no further");
        app.move_query_caret_by_word(true);
        assert_eq!(
            app.query_caret(),
            6,
            "forward lands on the START of `beta`, not on `alpha`'s last character (4) \
             or just past it (5)"
        );
        app.move_query_caret_by_word(true);
        assert_eq!(app.query_caret(), 10, "the last hop reaches the tail");
        app.move_query_caret_by_word(true);
        assert_eq!(app.query_caret(), 10, "and stops there");

        assert_eq!(app.query(), "alpha beta", "the text never moved");
        assert_eq!(
            app.preview_match_line,
            Some(7),
            "the pane stays parked where it was"
        );
        assert!(
            !app.take_preview_match_jump(),
            "and no jump onto a match is armed"
        );
        assert_eq!(app.filtered, filtered, "the list is untouched");
    }

    /// A word delete cuts the atom BEFORE the caret, keeps everything after it,
    /// leaves the caret at the cut — and re-filters, since the text did change.
    ///
    /// `beta` sits FIRST here and the caret right after it, so the query's last
    /// atom (`alpha`) is the one a word delete pinned to the end of the line would
    /// take instead — leaving `beta ` and a list narrowed to `alpha-beta`.
    #[test]
    fn a_word_delete_cuts_the_atom_before_the_caret_and_keeps_the_tail() {
        let mut app = word_delete_board();
        app.push_query_str("beta alpha");
        for _ in 0.." alpha".len() {
            app.move_query_caret(false);
        }
        assert_eq!(app.query_caret(), 4, "premise: the caret sits after `beta`");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta"],
            "premise: both atoms gate the list"
        );

        app.pop_query_word();

        assert_eq!(app.query(), " alpha", "`beta` goes, the tail stays");
        assert_eq!(app.query_caret(), 0, "the caret stays where the cut closed");
        assert_eq!(
            visible_ids(&app),
            vec!["alpha-beta", "alpha-solo"],
            "dropping `beta` must widen the list, not just the string"
        );
    }

    /// With the caret at the head of the line there is nothing before it to cut,
    /// so a word delete is a no-op keypress — the same early return an empty query
    /// takes, and for the same reason: the funnel would still yank the preview.
    #[test]
    fn a_word_delete_with_the_caret_at_the_head_changes_nothing() {
        let mut app = word_delete_board();
        app.toggle_search_mode();
        app.push_query_str("alpha");
        for _ in 0.."alpha".len() {
            app.move_query_caret(false);
        }
        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(7);

        app.pop_query_word();

        assert_eq!(
            app.query(),
            "alpha",
            "the text after the caret is not a target"
        );
        assert_eq!(app.query_caret(), 0);
        assert_eq!(app.preview_match_line, Some(7), "the pane stays parked");
        assert!(!app.take_preview_match_jump(), "and no jump is armed");
    }

    /// The find bar edits by the SAME helpers as the board query, so a word delete
    /// at a mid-line caret cuts the same atom, keeps the same tail and leaves the
    /// caret at the same column. It marks (the compiled atoms) and never filters.
    #[test]
    fn the_find_bar_edits_exactly_as_the_board_query_does() {
        let mut board = word_delete_board();
        board.push_query_str("beta alpha");
        board.open_find();
        board.push_find_str("beta alpha");
        for _ in 0.." alpha".len() {
            board.move_query_caret(false);
            board.move_find_caret(false);
        }
        let find_caret = |app: &App| app.find.as_ref().map(|f| f.input.cursor().1);
        assert_eq!(find_caret(&board), Some(board.query_caret()));

        board.pop_query_word();
        board.pop_find_word();

        let find_text = board.find.as_ref().map(|f| f.input.lines()[0].clone());
        assert_eq!(find_text.as_deref(), Some(board.query()));
        assert_eq!(find_caret(&board), Some(board.query_caret()));

        board.pop_query_char();
        board.pop_find_char();
        board.push_query_char('x');
        board.push_find_char('x');
        board.move_query_caret_by_word(true);
        board.move_find_caret_by_word(true);
        let find_text = board.find.as_ref().map(|f| f.input.lines()[0].clone());
        assert_eq!(find_text.as_deref(), Some(board.query()));
        assert_eq!(find_caret(&board), Some(board.query_caret()));
    }

    /// A find edit compiles the marker and arms the jump in name-only mode too,
    /// while the board query, the list and the selection stay exactly as they were.
    #[test]
    fn a_find_edit_marks_and_arms_the_jump_without_touching_the_board() {
        let mut app = word_delete_board();
        assert_eq!(app.search_mode, SearchMode::NameOnly, "premise");
        let filtered = app.filtered.clone();
        let selected = app.selected.clone();
        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(7);

        app.push_find_char('z');
        assert!(!app.is_finding(), "an edit while closed does nothing");
        assert_eq!(app.preview_match_line, Some(7));

        app.open_find();
        app.push_find_str("zzz");

        let marker = &app.find.as_ref().expect("open").marker;
        assert_eq!(marker.query(), "zzz");
        assert_eq!(marker.len(), 0, "the marker holds no entries");
        assert_eq!(app.preview_match_line, None);
        assert!(app.take_preview_match_jump(), "the edit armed the jump");
        assert_eq!(app.query(), "");
        assert_eq!(app.filtered, filtered, "no re-filter");
        assert_eq!(app.selected, selected);

        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(3);
        app.move_find_caret(false);
        app.move_find_caret_by_word(false);
        assert_eq!(
            app.preview_match_line,
            Some(3),
            "a caret move edits nothing"
        );
        assert!(!app.take_preview_match_jump());
    }

    /// The bar's lifecycle follows its pane: a hidden preview comes back at `Even`
    /// on open, stepping to `ListOnly` or opening a draft card closes it, and a
    /// reply or fork box does not.
    #[test]
    fn the_find_bar_follows_its_pane() {
        use super::super::compose::ComposeState;

        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.set_pane_layout(PaneLayout::ListOnly);
        app.open_find();
        assert!(app.is_finding());
        assert_eq!(app.pane_layout(), PaneLayout::Even);

        app.push_find_str("x");
        app.open_find();
        assert_eq!(
            app.find.as_ref().map(|f| f.input.lines()[0].clone()),
            Some("x".to_string()),
            "opening an open bar keeps its text"
        );

        app.set_pane_layout(PaneLayout::ListOnly);
        assert!(!app.is_finding(), "no pane, no bar");

        app.open_find();
        app.open_compose(ComposeState::new_reply("a".to_string(), None), None);
        assert!(app.is_finding(), "a reply box previews the real transcript");
        app.close_compose();

        app.open_compose(
            ComposeState::new_reply("a".to_string(), None),
            Some(NewSessionDraft::default()),
        );
        assert!(!app.is_finding(), "a draft card replaces the transcript");

        app.open_find();
        assert!(!app.is_finding(), "and nothing opens a bar over it");
        app.close_compose();

        app.open_find();
        app.preview_match_line = Some(4);
        app.close_find();
        assert_eq!(
            app.preview_match_line, None,
            "close forgets the parked line"
        );
        app.close_find();
    }

    /// The find and the board query mark the same text differently only where the
    /// LIST's admission says so: the body of an open injected node is never marked
    /// by the board query (the content index never held it) and IS marked by the
    /// find. The same text, the same transcript, the other source: the recompute key
    /// has to carry the source, or one source's map is served to the other.
    #[test]
    fn the_mark_source_is_part_of_the_recompute_key() {
        const QUERY: &str = "review";
        let mut app = command_app(QUERY);
        app.push_query_str(QUERY);
        app.toggle_peer_fold(SKILL_BODY_KEY, COMMAND_WIDTH);
        let text = app.preview_text(COMMAND_WIDTH);
        let body_line = text
            .lines
            .iter()
            .position(|l| line_text(l).contains("Your task is to review"))
            .expect("the open body draws the query on screen");
        let command_line = text
            .lines
            .iter()
            .position(|l| line_text(l).contains("/review-branch"))
            .expect("the typed command's line");
        let marked = |app: &mut App| -> (bool, bool) {
            let matches = app
                .preview_matches(COMMAND_WIDTH)
                .expect("a selected session has a match map");
            (
                matches.contains_key(&body_line),
                matches.contains_key(&command_line),
            )
        };
        assert_eq!(
            marked(&mut app),
            (false, true),
            "premise: the board's marks"
        );

        app.open_find();
        app.push_find_str(QUERY);
        assert_eq!(
            marked(&mut app),
            (true, true),
            "the find admits nothing, so it marks the open body too"
        );

        app.close_find();
        assert_eq!(
            marked(&mut app),
            (false, true),
            "closing the bar serves the board's map again, not the find's"
        );
    }

    /// On text no admission filter touches, the find marks EXACTLY as the board
    /// query does: one walk, one matcher rule, whatever the atoms.
    #[test]
    fn the_find_marks_exactly_as_the_board_query_does() {
        let mut compared = 0;
        for text in [FIXTURE_WORD, "web hook", "payment retries", "Webhook"] {
            let mut app = app_all(vec![markable_fixture("s1")]);
            app.push_query_str(text);
            // A case-sensitive atom may not keep the row on the board; the
            // comparison needs the pane, so skip a text whose board has none.
            let Some(board) = app.preview_matches(60).cloned() else {
                continue;
            };
            app.open_find();
            app.push_find_str(text);
            let find = app.preview_matches(60).cloned();
            assert_eq!(find, Some(board.clone()), "text {text:?}");
            compared += usize::from(!board.is_empty());
        }
        assert!(compared >= 2, "the premise: some texts really mark lines");
    }

    /// A run of find edits changes neither the list, the selection, the board
    /// query nor the status line, in name-only mode with text no label holds.
    #[test]
    fn find_edits_never_refilter_or_touch_the_board() {
        let mut app = app_all(vec![
            markable_fixture("s1"),
            session("b", "r2", Some("main"), "/tmp/b"),
        ]);
        app.push_query_str("payment");
        let (filtered, selected) = (app.filtered.clone(), app.selected.clone());
        app.clear_status();
        // A probe only the board's own funnel (`apply_query_change`) would erase:
        // it re-compiles the board's matcher from the query widget.
        app.index.set_query("probe");

        app.open_find();
        for c in "no label says this".chars() {
            app.push_find_char(c);
        }
        app.pop_find_char();
        app.pop_find_word();
        app.push_find_str("zzz qqq");
        app.preview_text(60);

        assert_eq!(app.query(), "payment");
        assert_eq!(
            app.index.query(),
            "probe",
            "the board's matcher is untouched"
        );
        assert_eq!(app.filtered, filtered);
        assert_eq!(app.selected, selected);
        assert_eq!(app.status, None);
    }

    /// Every way into the jump while the bar is open: a selection change, the
    /// subagent view opening, and NOT the view closing, which restores the
    /// reader's place. A board-query re-apply that keeps the transcript is NOT one
    /// (`a_board_reapply_while_finding_keeps_the_stepped_place`).
    #[test]
    fn the_find_arms_the_jump_where_the_board_would_not() {
        let mut app = app_all(vec![delegation_session("s1"), delegation_session("s2")]);
        assert_eq!(app.search_mode, SearchMode::NameOnly, "premise");

        app.push_query_char('p');
        assert!(
            !app.take_preview_match_jump(),
            "premise: name-only is quiet"
        );

        app.open_find();
        app.move_selection(1);
        assert!(
            app.take_preview_match_jump(),
            "while finding, a new transcript arms the jump in name-only mode"
        );

        app.preview_match_line = Some(5);
        open_delegation_view(&mut app);
        assert_eq!(app.preview_match_line, None, "the parked line is dropped");
        assert!(
            app.take_preview_match_jump(),
            "a view opens on its newest match"
        );

        app.preview_match_line = Some(5);
        assert!(app.leave_subagent_view());
        assert_eq!(app.preview_match_line, None);
        assert!(
            !app.take_preview_match_jump(),
            "leaving restores the saved place, it does not jump"
        );

        app.close_find();
        open_delegation_view(&mut app);
        assert!(
            !app.take_preview_match_jump(),
            "with no bar, a view opening arms nothing"
        );
    }

    /// `Tab` re-applies the board query while the bar is open. The find, not the
    /// query, feeds the marks, so a toggle that keeps the previewed session must
    /// neither clear the parked match line nor re-arm the jump.
    #[test]
    fn a_board_reapply_while_finding_keeps_the_stepped_place() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.open_find();
        app.push_find_str(FIXTURE_WORD);
        app.preview_text(60);
        assert!(app.matched_preview_lines().len() >= 2, "premise: matches");
        let _ = app.take_preview_match_jump();
        app.preview_match_step(false);
        app.preview_match_step(false);
        let parked = app.preview_match_line;
        assert!(parked.is_some(), "premise: stepped onto a match");
        let _ = app.take_preview_match_jump();

        app.toggle_search_mode();

        assert_eq!(app.selected.as_deref(), Some("s1"), "premise: kept");
        assert_eq!(app.preview_match_line, parked, "the stepped place stays");
        assert!(!app.take_preview_match_jump(), "and no jump is re-armed");
    }

    /// The counterpart: when the toggle's re-filter moves the selection the pane
    /// shows another transcript, so the jump is armed and the parked line dropped.
    #[test]
    fn a_board_reapply_that_moves_the_selection_arms_the_jump_while_finding() {
        let mut app = app_all(vec![markable_fixture("s1"), markable_fixture("s2")]);
        app.sessions[1].label = "unrelated".to_string();
        app.sessions[1].content_index = "collapsed wrapper says frobnicate".to_string();
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        app.push_query_str("frobnicate");
        assert_eq!(app.selected.as_deref(), Some("s2"), "premise: content hit");
        app.open_find();
        app.push_find_str(FIXTURE_WORD);
        app.preview_text(60);
        let _ = app.take_preview_match_jump();
        app.preview_match_line = Some(7);

        app.toggle_search_mode();

        assert_ne!(app.selected.as_deref(), Some("s2"), "the selection moved");
        assert_eq!(app.preview_match_line, None, "the parked line is dropped");
        assert!(
            app.take_preview_match_jump(),
            "the new transcript is offered"
        );
    }

    /// The board query's "match is outside the previewed transcript" nudge judges
    /// the board query against the cached map, which holds the find's marks while
    /// the bar is open: it stays silent there.
    #[test]
    fn the_outside_the_preview_nudge_is_silent_while_finding() {
        let mut app = app_all(vec![markable_fixture("s1")]);
        app.sessions[0].content_index = "collapsed wrapper says frobnicate".to_string();
        app.apply_sessions(app.sessions.clone());
        app.toggle_search_mode();
        app.preview_text(60);

        app.open_find();
        app.push_query_str("frobnicate");
        assert!(
            app.selected.is_some(),
            "premise: the content hit keeps the row"
        );
        assert_eq!(app.status, None, "no nudge while the bar is open");

        app.close_find();
        app.pop_query_char();
        app.push_query_char('e');
        assert_eq!(
            app.status.as_deref(),
            Some(MATCH_OUTSIDE_PREVIEW),
            "premise: the same keys nudge once the bar is closed"
        );
    }

    /// The find marks the subagent view's own render; the board query never does,
    /// and closing the bar takes the find's marks off the view again.
    #[test]
    fn the_find_marks_the_subagent_view_and_the_board_query_does_not() {
        let mut app = app_all(vec![delegation_session("s1")]);
        open_delegation_view(&mut app);
        assert!(
            app.preview_text(DELEGATION_WIDTH)
                .lines
                .iter()
                .any(|line| line_text(line).contains("parser")),
            "premise: the view's own lines say the word"
        );
        assert!(!app.has_preview_matches(), "premise: nothing is searched");

        app.open_find();
        assert!(app.in_subagent_view(), "opening the bar keeps the view");
        app.push_find_str("parser");
        assert!(
            app.preview_matches(DELEGATION_WIDTH)
                .is_some_and(|matches| !matches.is_empty()),
            "the view's lines are marked"
        );
        assert!(app.has_preview_matches(), "and the steps follow the view");

        app.pop_find_word();
        app.push_find_str("nothing-says-this");
        let _ = app.preview_matches(DELEGATION_WIDTH);
        assert!(!app.has_preview_matches(), "a new text re-marks the view");

        app.close_find();
        app.push_query_str("parser");
        assert!(
            app.preview_matches(DELEGATION_WIDTH)
                .is_some_and(HashMap::is_empty),
            "the board query leaves the view unmarked"
        );
        assert!(!app.has_preview_matches());
    }

    /// A fork box previews the real transcript like a reply box, so it keeps the
    /// bar (the reply box and the draft card are pinned beside it).
    #[test]
    fn a_fork_box_keeps_the_find_bar() {
        use super::super::compose::ComposeState;

        let mut app = app_all(vec![session("a", "r1", Some("main"), "/tmp/a")]);
        app.open_find();
        app.open_compose(ComposeState::new_fork("a".to_string()), None);
        assert!(app.is_finding());
    }

    /// The caret a word delete leaves behind is EXACT past `u16::MAX` characters,
    /// and so is the cut.
    ///
    /// [`ratatui_textarea::CursorMove::Jump`] addresses a column as a `u16` and
    /// CLAMPS to it, so a caret put back by a jump would land at 65_535 — deep in
    /// the pad — and the next keystroke would go in there. The typed `z` is what
    /// makes the caret observable: it must land exactly at the cut, between the
    /// surviving `alpha` and the untouched tail. Lengths and suffixes are asserted
    /// rather than whole strings so a failure prints numbers instead of 70_000
    /// characters.
    #[test]
    fn a_word_delete_puts_the_caret_back_exactly_past_the_u16_ceiling() {
        let pad = "x".repeat(70_000);
        let mut app = word_delete_board();
        app.push_query_str(&format!("{pad} alpha beta gamma"));
        for _ in 0.." gamma".len() {
            app.move_query_caret(false);
        }
        assert_eq!(
            app.query_caret(),
            70_011,
            "premise: the caret sits after `beta`, past `u16::MAX`"
        );

        app.pop_query_word();

        assert_eq!(
            app.query().chars().count(),
            70_013,
            "one press takes `beta` ALONE"
        );
        assert_eq!(app.query_caret(), 70_007, "and leaves the caret at the cut");

        app.push_query_char('z');
        assert!(
            app.query().ends_with("x alpha z gamma"),
            "the next keystroke lands at the cut, not where a clamped jump parks"
        );
    }

    // --- the `Ctrl-X z` lineage toggle -------------------------------------

    /// The toggle's decision, over every shape of the two facts it reads: a folded
    /// head opens, a lineage with more than one member on screen folds, and a lone
    /// member or no lineage at all is left alone.
    #[test]
    fn lineage_toggle_opens_a_folded_head_folds_an_open_lineage_and_otherwise_does_nothing() {
        assert_eq!(lineage_toggle(true, 1), LineageToggle::Expand);
        assert_eq!(lineage_toggle(false, 2), LineageToggle::Collapse);
        assert_eq!(lineage_toggle(false, 3), LineageToggle::Collapse);
        assert_eq!(
            lineage_toggle(false, 1),
            LineageToggle::Nothing,
            "a lineage of one has nothing to fold"
        );
        assert_eq!(
            lineage_toggle(false, 0),
            LineageToggle::Nothing,
            "a rootless row, or no selection, has no lineage at all"
        );
    }

    // --- grouping for render ----------------------------------------------

    /// A plain session row: no lineage, so nothing hidden and no indent. Rows
    /// like this must stay exactly what they have always been.
    fn plain_row(index: usize) -> Row {
        Row::Session {
            index,
            hidden: 0,
            child: false,
        }
    }

    #[test]
    fn grouping_emits_one_head_per_repo_branch_group() {
        let sessions = vec![
            session("s0", "repo-a", Some("main"), "/tmp/s0"),
            session("s1", "repo-a", Some("main"), "/tmp/s1"),
            session("s2", "repo-a", Some("dev"), "/tmp/s2"),
            session("s3", "repo-b", Some("main"), "/tmp/s3"),
        ];
        let filtered = vec![0usize, 1, 2, 3];
        let rows = build_rows(&sessions, &filtered, Scope::All, &HashMap::new(), None);

        // Distinct groups: (repo-a,main), (repo-a,dev), (repo-b,main) -> 3 heads.
        let heads: Vec<&Row> = rows
            .iter()
            .filter(|r| matches!(r, Row::Group { .. }))
            .collect();
        assert_eq!(heads.len(), 3, "one head per repo->branch group: {rows:?}");

        // Every session row is preceded (somewhere above) by its own head, and a
        // head never repeats for the same group.
        assert_eq!(
            rows,
            vec![
                Row::Group {
                    repo: "repo-a".into(),
                    branch: "main".into()
                },
                plain_row(0),
                plain_row(1),
                Row::Group {
                    repo: "repo-a".into(),
                    branch: "dev".into()
                },
                plain_row(2),
                Row::Group {
                    repo: "repo-b".into(),
                    branch: "main".into()
                },
                plain_row(3),
            ]
        );
    }

    #[test]
    fn detached_branch_groups_under_detached_head() {
        let sessions = vec![session("s0", "repo-a", None, "/tmp/s0")];
        let rows = build_rows(&sessions, &[0], Scope::All, &HashMap::new(), None);
        assert_eq!(
            rows[0],
            Row::Group {
                repo: "repo-a".into(),
                branch: "(detached)".into()
            },
            "a session with no branch groups under the (detached) head"
        );
    }

    #[test]
    fn selected_row_points_at_the_session_row_not_a_head() {
        let sessions = vec![
            session("s0", "repo-a", Some("main"), "/tmp/s0"),
            session("s1", "repo-b", Some("main"), "/tmp/s1"),
        ];
        let mut app = app_all(sessions);
        app.move_selection(1); // select s1
        let rows = app.rows();
        let row = app.selected_row(&rows).expect("selected row");
        assert!(
            matches!(rows[row], Row::Session { index: 1, .. }),
            "selected_row must land on the session row, not a group head: {rows:?}"
        );
    }

    // --- scope-aware display ordering -------------------------------------

    #[test]
    fn all_scope_orders_groups_by_most_recent_then_ts_desc() {
        // group-a: max 300 (members 300, 100); group-b: max 400 (members 400,
        // 200); group-c: max 50. Most-recent-desc across groups: b, a, c.
        let sessions = vec![
            session_ts("a-old", "repo-a", Some("main"), "/tmp/a1", 100),
            session_ts("a-new", "repo-a", Some("main"), "/tmp/a2", 300),
            session_ts("b-old", "repo-b", Some("main"), "/tmp/b1", 200),
            session_ts("b-new", "repo-b", Some("main"), "/tmp/b2", 400),
            session_ts("c-only", "repo-c", Some("main"), "/tmp/c1", 50),
        ];
        let app = app_all(sessions);
        let rows = app.rows();

        // Groups ordered by most-recent desc (b, a, c), one head each, same-group
        // rows contiguous and timestamp-desc within the group.
        assert_eq!(
            rows,
            vec![
                Row::Group {
                    repo: "repo-b".into(),
                    branch: "main".into()
                },
                plain_row(3), // b-new (400)
                plain_row(2), // b-old (200)
                Row::Group {
                    repo: "repo-a".into(),
                    branch: "main".into()
                },
                plain_row(1), // a-new (300)
                plain_row(0), // a-old (100)
                Row::Group {
                    repo: "repo-c".into(),
                    branch: "main".into()
                },
                plain_row(4), // c-only (50)
            ],
            "groups most-recent-desc, rows ts-desc, one head per group: {rows:?}"
        );
    }

    #[test]
    fn current_folder_scope_is_flat_timestamp_desc() {
        let here = unique_temp_dir("flat-order");
        let launch = resolve_dir(&here);
        let cwd = here.to_str().unwrap();
        // Same cwd, DIFFERENT branches, different timestamps: order must be pure
        // timestamp-desc regardless of branch, with no group heads.
        let sessions = vec![
            session_ts("s-mid", "repo-a", Some("main"), cwd, 200),
            session_ts("s-new", "repo-a", Some("dev"), cwd, 300),
            session_ts("s-old", "repo-a", Some("feature"), cwd, 100),
        ];
        let app = App::new(sessions, Scope::CurrentFolder, launch);
        let rows = app.rows();

        assert!(
            rows.iter().all(|r| matches!(r, Row::Session { .. })),
            "current-folder scope must be a flat, head-less list: {rows:?}"
        );
        assert_eq!(
            rows,
            vec![plain_row(1), plain_row(0), plain_row(2)],
            "flat list ordered purely by timestamp desc: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&here);
    }

    /// A RESOLVED project spans several worktrees on several branches, so the
    /// project scope renders GROUPED (heads, groups newest-first) exactly as the
    /// all scope does — the flat, head-less list belongs to the one scope that
    /// cannot span more than one folder.
    ///
    /// The fixture is deliberately one where the two orders DISAGREE: by bare
    /// timestamp the rows would read m-new, d-mid, m-old, so `main`'s older
    /// session following its newer one is only explicable by grouping.
    #[test]
    fn project_scope_groups_like_the_all_scope() {
        let here = unique_temp_dir("project-rows");
        let launch = resolve_dir(&here);
        let cwd = here.to_str().unwrap();
        let sessions = vec![
            session_ts("m-new", WORKTREE_LABEL, Some("main"), cwd, 300),
            session_ts("d-mid", WORKTREE_LABEL, Some("dev"), cwd, 200),
            session_ts("m-old", WORKTREE_LABEL, Some("main"), cwd, 100),
        ];
        let app = app_project(sessions, launch, vec![resolve_dir(&here)]);

        assert_eq!(
            visible_ids(&app),
            vec!["m-new", "m-old", "d-mid"],
            "groups ordered by their most-recent session, rows ts-desc INSIDE a \
             group — not one flat timestamp-desc run"
        );
        assert_eq!(
            app.rows(),
            vec![
                Row::Group {
                    repo: PROJECT_LABEL.into(),
                    branch: "main".into()
                },
                plain_row(0), // m-new (300)
                plain_row(2), // m-old (100)
                Row::Group {
                    repo: PROJECT_LABEL.into(),
                    branch: "dev".into()
                },
                plain_row(1), // d-mid (200)
            ],
            "the project scope emits one group head per branch: {:?}",
            app.rows()
        );

        let _ = std::fs::remove_dir_all(&here);
    }

    /// The head-less path is `CurrentFolder`'s ALONE. Asserted directly on
    /// [`build_rows`] so it holds for the row builder itself, not merely for the
    /// one scope an `App` happened to be in.
    #[test]
    fn build_rows_emits_group_heads_in_project_scope() {
        let sessions = vec![
            session("s0", "repo-a", Some("main"), "/tmp/s0"),
            session("s1", "repo-b", Some("dev"), "/tmp/s1"),
        ];
        let rows = build_rows(&sessions, &[0, 1], Scope::Project, &HashMap::new(), None);

        assert_eq!(
            rows,
            vec![
                Row::Group {
                    repo: "repo-a".into(),
                    branch: "main".into()
                },
                plain_row(0),
                Row::Group {
                    repo: "repo-b".into(),
                    branch: "dev".into()
                },
                plain_row(1),
            ],
            "a scope that can span folders must keep its heads: {rows:?}"
        );
    }

    #[test]
    fn build_rows_suppresses_heads_in_current_folder_scope() {
        let sessions = vec![
            session("s0", "repo-a", Some("main"), "/tmp/s0"),
            session("s1", "repo-b", Some("dev"), "/tmp/s1"),
        ];
        let rows = build_rows(
            &sessions,
            &[0, 1],
            Scope::CurrentFolder,
            &HashMap::new(),
            None,
        );
        assert_eq!(
            rows,
            vec![plain_row(0), plain_row(1)],
            "the folder scope emits only session rows, no heads: {rows:?}"
        );
    }

    // --- one project, one head (project-scope rendering) -------------------

    /// The label `repo_of` gives the MAIN checkout of this repo, and the DIFFERENT
    /// one it gives that repo's worktrees: a plain checkout renders as `<base>`,
    /// a worktree as `<parent>/<base>`. Both are correct labels for the folder
    /// they describe, and both belong to ONE project — which is exactly why the
    /// project scope cannot head its groups by `session.repo`.
    const MAIN_LABEL: &str = "snapback";
    const WORKTREE_LABEL: &str = "ilfroloff/snapback";

    /// The label git resolves for the whole worktree set, i.e. the text the ONE
    /// project head must be drawn with.
    ///
    /// Deliberately matches NEITHER [`MAIN_LABEL`] nor [`WORKTREE_LABEL`], so a
    /// head bearing this text can only have come from the RESOLVED label. Reusing
    /// a session's own `repo` here — as these fixtures once did — would let a
    /// `project_head` that simply echoed some `session.repo` pass, which is
    /// precisely the reading these tests exist to rule out. The header test in
    /// `tui::view` pins its project name the same way, with the same string.
    const PROJECT_LABEL: &str = "acme/web";

    /// An app in [`Scope::Project`] whose worktree set RESOLVED to `roots`
    /// (already canonicalized), carrying `label`.
    ///
    /// Seeded through the probe plus one reload rather than by poking the field,
    /// so the fixture arrives by the very path a real launch/reload takes.
    ///
    /// `label` is a parameter because `None` is a REACHABLE state of a resolved
    /// set — `WorktreeSet::from_resolved` is public and takes it — not merely a
    /// hypothetical one.
    fn app_project_labeled(
        sessions: Vec<Session>,
        launch: PathBuf,
        roots: Vec<PathBuf>,
        label: Option<String>,
    ) -> App {
        let mut app = App::new(sessions.clone(), Scope::Project, launch);
        let set = WorktreeSet::from_resolved(roots, label);
        app.set_worktree_probe(move |_| set.clone());
        app.apply_sessions(sessions);
        app
    }

    /// The ordinary case: a set that resolved a project label too.
    fn app_project(sessions: Vec<Session>, launch: PathBuf, roots: Vec<PathBuf>) -> App {
        app_project_labeled(sessions, launch, roots, Some(PROJECT_LABEL.to_string()))
    }

    /// The group heads a board is currently drawing, in order.
    fn heads(app: &App) -> Vec<(String, String)> {
        app.rows()
            .into_iter()
            .filter_map(|r| match r {
                Row::Group { repo, branch } => Some((repo, branch)),
                Row::Session { .. } => None,
            })
            .collect()
    }

    /// The whole point of the scope: "aggregate sessions by the root project".
    /// Membership already unifies the main checkout with its worktrees, but they
    /// carry DIFFERENT `session.repo` labels, so heading groups by that field
    /// splits one project across two heads. Under a RESOLVED set the head comes
    /// from the project label instead, and one project draws as one head.
    #[test]
    fn project_scope_renders_every_worktree_under_one_project_head() {
        let main = unique_temp_dir("one-head-main");
        let worktree = unique_temp_dir("one-head-wt");
        let launch = resolve_dir(&main);
        let sessions = vec![
            session_ts(
                "s-main",
                MAIN_LABEL,
                Some("main"),
                main.to_str().unwrap(),
                300,
            ),
            session_ts(
                "s-wt",
                WORKTREE_LABEL,
                Some("main"),
                worktree.to_str().unwrap(),
                200,
            ),
        ];
        let app = app_project(
            sessions,
            launch,
            vec![resolve_dir(&main), resolve_dir(&worktree)],
        );

        assert_eq!(
            visible_ids(&app),
            vec!["s-main", "s-wt"],
            "premise: both worktrees' sessions are in scope, so the head count \
             below is about rendering and not about membership"
        );
        assert_eq!(
            heads(&app),
            vec![(PROJECT_LABEL.to_string(), "main".to_string())],
            "one project, ONE head, named from the RESOLVED project label — a \
             label no session in this fixture carries, so echoing any \
             `session.repo` cannot produce it: {:?}",
            app.rows()
        );

        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    /// Unifying the repo head must not flatten the level BELOW it: a project
    /// spans branches, and telling them apart is what the grouped list is for.
    ///
    /// The fixture also pins the ONE thing that can go wrong once heads stop
    /// tracking `session.repo` — the timestamps INTERLEAVE the two `main`
    /// sessions with the `feature` one under the old per-folder key (300, 250,
    /// 200 reads main, feature, main), so if the display ordering and the row
    /// builder disagreed about what a group is, `main` would be sorted apart and
    /// draw its head TWICE. Sharing [`group_key`] is what keeps it one run.
    #[test]
    fn project_scope_keeps_the_branch_groups_under_the_one_head() {
        let main = unique_temp_dir("branch-groups-main");
        let worktree = unique_temp_dir("branch-groups-wt");
        let launch = resolve_dir(&main);
        let sessions = vec![
            session_ts(
                "s-main",
                MAIN_LABEL,
                Some("main"),
                main.to_str().unwrap(),
                300,
            ),
            session_ts(
                "s-wt-feature",
                WORKTREE_LABEL,
                Some("feature"),
                worktree.to_str().unwrap(),
                250,
            ),
            session_ts(
                "s-wt-main",
                WORKTREE_LABEL,
                Some("main"),
                worktree.to_str().unwrap(),
                200,
            ),
        ];
        let app = app_project(
            sessions,
            launch,
            vec![resolve_dir(&main), resolve_dir(&worktree)],
        );

        assert_eq!(
            heads(&app),
            vec![
                (PROJECT_LABEL.to_string(), "main".to_string()),
                (PROJECT_LABEL.to_string(), "feature".to_string()),
            ],
            "two branches -> two branch groups, each head drawn ONCE and both \
             under the one RESOLVED project label, which no session here \
             carries: {:?}",
            app.rows()
        );
        assert_eq!(
            visible_ids(&app),
            vec!["s-main", "s-wt-main", "s-wt-feature"],
            "and the main-checkout session sits INSIDE the branch group it \
             shares with a worktree session, contiguous with it rather than \
             sorted away from it"
        );

        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    /// The blast radius, pinned: the head override belongs to the project scope
    /// ALONE. In the all scope the same fixture still heads each folder by its
    /// own `repo_of` label, because there "one project" is not a question the
    /// board can answer — it is showing every project at once.
    ///
    /// The app is walked from a RESOLVED project scope into the all scope rather
    /// than started in it, so the worktree set (and its label) is sitting in the
    /// cache the whole time. Starting fresh in the all scope would leave the set
    /// empty, and the guard would then hold for the wrong reason — there would be
    /// no label available to leak in the first place.
    #[test]
    fn all_scope_still_heads_each_worktree_by_its_own_repo_label() {
        let main = unique_temp_dir("all-heads-main");
        let worktree = unique_temp_dir("all-heads-wt");
        let sessions = vec![
            session_ts(
                "s-main",
                MAIN_LABEL,
                Some("main"),
                main.to_str().unwrap(),
                300,
            ),
            session_ts(
                "s-wt",
                WORKTREE_LABEL,
                Some("main"),
                worktree.to_str().unwrap(),
                200,
            ),
        ];
        let mut app = app_project(
            sessions,
            resolve_dir(&main),
            vec![resolve_dir(&main), resolve_dir(&worktree)],
        );
        // A `-a` board: the all scope is on the key only where the launch flag
        // put it, and this test's whole subject is that scope.
        app.all_scope_enabled = true;
        app.toggle_scope();
        assert_eq!(app.scope, Scope::All, "premise: `Project` -> `All`");
        assert!(
            !app.worktrees.is_empty(),
            "premise: the resolved set is still cached, so the label the all \
             scope must NOT use is genuinely available"
        );

        assert_eq!(
            heads(&app),
            vec![
                (MAIN_LABEL.to_string(), "main".to_string()),
                (WORKTREE_LABEL.to_string(), "main".to_string()),
            ],
            "the all scope is UNCHANGED — two labels, two heads: {:?}",
            app.rows()
        );

        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    /// The RE-DERIVED fail-soft rendering contract, and it is the opposite of
    /// what it used to be.
    ///
    /// It used to be "an unresolved project scope renders exactly like the
    /// current-folder scope", which followed from an unresolved scope matching
    /// exactly one folder. [`in_scope`]'s repo-root arm needs no git, so an
    /// unresolved project scope still spans every folder of the repo — and a
    /// scope that spans folders MUST keep its heads, or rows from different
    /// worktrees sit in one undifferentiated list.
    ///
    /// One head is the other half. A grouped list with no head override falls
    /// back to `session.repo`, which spells a checkout and its worktree
    /// differently, so the project would split in two exactly where nothing
    /// resolved it. The fixture gives its two sessions the two REAL labels of one
    /// project, so that split is what a `None` head would produce here.
    ///
    /// The fixture also keeps the flat and grouped ORDERS apart, so the id
    /// assertion cannot pass by coincidence: by bare timestamp the rows read a
    /// (300), b (250), c (100), while grouped the `main` group leads — its
    /// newest, 300, beats `dev`'s 250 — and takes BOTH its sessions first,
    /// giving a, c, b. Only the grouped arm can produce the order asserted here.
    #[test]
    fn an_unresolved_project_scope_still_draws_one_head_over_the_whole_repo() {
        let repo = unique_temp_dir("unresolved-render");
        let launch = resolve_dir(&repo);
        let repo_cwd = repo.to_str().unwrap();
        let worktree = repo.join(".wtp/worktrees/dev");
        let wt_cwd = worktree.to_str().unwrap();
        let sessions = vec![
            session_ts("a", MAIN_LABEL, Some("main"), repo_cwd, 300),
            session_ts("b", WORKTREE_LABEL, Some("dev"), wt_cwd, 250),
            session_ts("c", WORKTREE_LABEL, Some("main"), wt_cwd, 100),
        ];
        // The test-default probe resolves an EMPTY set, which is what "no git,
        // not a repo, non-zero exit" all arrive here as.
        let project = App::new(sessions.clone(), Scope::Project, launch.clone());
        let folder = App::new(sessions, Scope::CurrentFolder, launch.clone());

        assert!(project.worktrees.is_empty(), "premise: nothing resolved");
        assert_eq!(
            visible_ids(&folder),
            vec!["a"],
            "premise: the current-folder scope sees the launch dir alone, so the \
             widening below is a real difference"
        );
        assert_eq!(
            visible_ids(&project),
            vec!["a", "c", "b"],
            "the whole repo is in scope, in GROUPED order (a, c, b) — the flat \
             arm would have given a, b, c"
        );

        let repo_name = launch
            .file_name()
            .and_then(|n| n.to_str())
            .expect("the temp repo dir has a UTF-8 final component")
            .to_string();
        assert_eq!(
            heads(&project),
            vec![
                (repo_name.clone(), "main".to_string()),
                (repo_name, "dev".to_string()),
            ],
            "ONE project head over both branches — never the two per-folder \
             labels the sessions carry: {:?}",
            project.rows()
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A set with ROOTS but no LABEL still draws exactly one head.
    ///
    /// This used to be the case that could split the project in two: the render
    /// shape keyed on `roots.is_empty()` while [`App::project_head`] keyed on
    /// `label()`, so a set answering YES to one and NO to the other drew GROUPED
    /// with no project label to head by — one head PER FOLDER, the very split the
    /// override removes. [`App::project_head`] is now unconditional in the
    /// project scope, which closes it structurally; this pins the state anyway,
    /// because it is the one that used to be able to reintroduce the split.
    ///
    /// `parse_porcelain` cannot build that shape — it labels from the first root
    /// it inserts, so roots and label arrive together — but
    /// [`WorktreeSet::from_resolved`] takes the two independently and both it and
    /// the `worktrees` field are public, which is all it takes to reach.
    ///
    /// The one head then still needs a NAME, and it is the project ROOT's — the
    /// same [`project_root_name`] fallback the header uses (`tui::view`'s
    /// `project_name`), so head and header cannot disagree about what to call the
    /// project. This launch dir is a plain temp dir, so it IS its own root and
    /// the two spellings coincide; the branch-named case is
    /// [`the_one_head_is_named_after_the_repo_root_not_the_branch_launched_from`].
    #[test]
    fn a_resolved_set_with_no_label_still_draws_one_head_named_from_the_repo_root() {
        let main = unique_temp_dir("no-label-main");
        let worktree = unique_temp_dir("no-label-wt");
        let launch = resolve_dir(&main);
        let launch_name = launch
            .file_name()
            .and_then(|n| n.to_str())
            .expect("the temp launch dir has a UTF-8 final component")
            .to_string();
        let sessions = vec![
            session_ts(
                "s-main",
                MAIN_LABEL,
                Some("main"),
                main.to_str().unwrap(),
                300,
            ),
            session_ts(
                "s-wt",
                WORKTREE_LABEL,
                Some("main"),
                worktree.to_str().unwrap(),
                200,
            ),
        ];
        // Roots but NO label: membership resolved, the project simply unnamed.
        let app = app_project_labeled(
            sessions,
            launch,
            vec![resolve_dir(&main), resolve_dir(&worktree)],
            None,
        );

        assert!(
            !app.worktrees.is_empty(),
            "premise: membership DID resolve, so this renders grouped"
        );
        assert_eq!(
            app.worktrees.label(),
            None,
            "premise: and it resolved without a label"
        );
        assert_eq!(
            heads(&app),
            vec![(launch_name, "main".to_string())],
            "ONE head still — named from the repo ROOT, which this plain temp \
             dir IS, never split back into the per-folder labels: {:?}",
            app.rows()
        );

        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    /// The rest of [`App::project_label`]'s totality, which the fixture above
    /// cannot reach: the two launch dirs that have no ordinary NAME — one with no
    /// final component, one that is not UTF-8 at all. A resolved set must still
    /// produce a head for both, because `None` here does not mean "an unnamed
    /// head", it means the per-folder heads coming back.
    ///
    /// Both arms take the fallback the HEADER takes, down to the `to_string_lossy`
    /// repair; `tui::view`'s `head_and_header_name_a_non_utf8_launch_dir_the_same_way`
    /// pins the two answers against each other, while this one pins the head's
    /// exact text.
    ///
    /// The set is poked in directly (as the header's own tests do): this pins
    /// [`App::project_head`] alone, so a rendering fixture would only add noise
    /// between the launch dir and the answer.
    #[test]
    fn a_resolved_set_still_names_a_head_when_the_launch_dir_has_no_usable_name() {
        let head_for = |launch: PathBuf| {
            let mut app = App::new(Vec::new(), Scope::Project, launch);
            app.worktrees = WorktreeSet::from_resolved([PathBuf::from("/any/root")], None);
            app.project_head()
        };

        assert_eq!(
            head_for(PathBuf::from("/")),
            Some("/".to_string()),
            "no final component -> named by the whole path, the same fallback \
             the header takes"
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                head_for(PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xff"))),
                Some("\u{FFFD}".to_string()),
                "unspellable in UTF-8 -> the same lossy repair the header makes, \
                 still ONE head"
            );
        }
    }

    /// A worktree DIRECTORY is named after its BRANCH, so naming the one head
    /// after the launch dir would head a list drawn from the whole project with
    /// a branch name — the very misdescription that makes the resolved git label
    /// beat the fallbacks in the first place. The fallback names the repo ROOT
    /// instead, which is also what git would have said.
    ///
    /// Reachable whenever git resolved nothing, which is now a state that still
    /// renders a head: launching `-p` from a worktree with no `git` on `PATH` is
    /// exactly it.
    #[test]
    fn the_one_head_is_named_after_the_repo_root_not_the_branch_launched_from() {
        let launch = PathBuf::from(
            "/Volumes/Development/ilfroloff/snapback/.agents/worktrees/feature/quick-send",
        );
        let app = App::new(Vec::new(), Scope::Project, launch.clone());

        assert!(
            app.worktrees.is_empty(),
            "premise: nothing resolved, so the head takes the FALLBACK name"
        );
        assert_eq!(
            app.project_head(),
            Some("snapback".to_string()),
            "the project is `snapback`; `quick-send` is one of its branches"
        );
        assert_ne!(
            app.project_head().as_deref(),
            launch.file_name().and_then(|n| n.to_str()),
            "and it is emphatically not the launch dir's own name"
        );
    }

    // --- live-agent join + overlay state ----------------------------------

    fn reported_agent(kind: &str) -> ReportedAgent {
        ReportedAgent::fixture(kind, None, None)
    }

    /// The reported-agent join is a STRICT full-`session_id` match: a matching id
    /// resolves its record (kind and all), a non-matching one resolves nothing,
    /// and a PREFIX must never match.
    ///
    /// Still load-bearing after the resume gate stopped reading this map: it is
    /// the join the badge, the banner, and — most sharply — the Attach job `id`
    /// lookup all ride on, and a prefix match there would attach to the wrong
    /// agent.
    #[test]
    fn the_reported_agent_join_is_strictly_by_full_session_id() {
        let mut app = app_all(vec![
            session("live-id", "r1", Some("main"), "/tmp/a"),
            session("dead-id", "r2", Some("main"), "/tmp/b"),
        ]);
        let mut reported = HashMap::new();
        reported.insert("live-id".to_string(), reported_agent("background"));
        app.set_reported_agents(reported, None);

        assert_eq!(
            app.reported_agent("live-id").map(ReportedAgent::kind_label),
            Some("bg"),
            "kind carries through the join"
        );
        assert!(
            app.reported_agent("dead-id").is_none(),
            "a non-matching id resolves no record"
        );
        assert!(
            app.reported_agent("live").is_none(),
            "a PREFIX must not match: the join is the full session id or nothing"
        );
    }

    #[test]
    fn opening_and_cycling_the_choice_overlay_is_a_wrapping_state_machine() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        assert!(app.modal.is_none());

        app.open_live_choice("s".to_string());
        let modal = app.modal.clone().expect("overlay open");
        assert_eq!(modal.session_id.as_deref(), Some("s"));
        assert_eq!(modal.layout, ModalLayout::Row, "a button strip");
        assert_eq!(
            modal.selected_action(),
            Some(&ModalAction::Attach),
            "defaults to the Attach choice"
        );

        app.modal_next();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::Fork)
        );
        app.modal_next();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::Cancel)
        );
        app.modal_next();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::Attach),
            "the highlight wraps"
        );
        app.modal_prev();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::Cancel),
            "prev wraps the other way"
        );

        app.close_modal();
        assert!(app.modal.is_none(), "cancel returns to the board");
    }

    // --- hard-delete confirm copy -----------------------------------------

    /// The confirm must let the user PREDICT what `Delete lineage (N)` unlinks.
    /// `lineage_member_ids` sweeps the full store, so `N` counts soft-hidden
    /// members that are not on screen — deliberate, and therefore something to
    /// DISCLOSE rather than to change.
    ///
    /// Pinned as a pure function of `(members, hidden)` so the copy is testable
    /// without a store, a modal or a terminal, and so the three shapes that
    /// matter can be stated side by side: nothing hidden, some hidden, and
    /// everything but the pivot hidden.
    ///
    /// The COUNTS lead the added sentence and the sentence leads the message on
    /// purpose (see `delete_confirm_message`): the message is wrapped to the
    /// modal-width constant, so a narrower terminal clips each row's TAIL, and
    /// only a leading count is safe from being cut into a plausible wrong number.
    #[test]
    fn delete_confirm_message_discloses_hidden_lineage_members_and_stays_quiet_otherwise() {
        // No lineage at all, and a lineage with nothing hidden: the prompt alone.
        // Anything else would put a count in front of a single-session delete.
        assert_eq!(delete_confirm_message(1, 0), DELETE_CONFIRM_PROMPT);
        assert_eq!(
            delete_confirm_message(5, 0),
            DELETE_CONFIRM_PROMPT,
            "a fully visible lineage has nothing to disclose"
        );

        // Some hidden: the counts lead, and the prompt still arrives in full.
        let some = delete_confirm_message(5, 2);
        assert!(
            some.starts_with("5 in this lineage, 2 of them hidden"),
            "the counts must lead the message, where a clip reaches them last: {some:?}"
        );
        assert!(
            some.ends_with(DELETE_CONFIRM_PROMPT),
            "the irreversibility + blast-radius prompt is never displaced: {some:?}"
        );
        // The sentence is a BUDGET, not just copy: it is wrapped into the modal at
        // a fixed width and every wrapped row it adds costs the button strip a
        // terminal size (see `delete_confirm_message`, and the view test that pins
        // the resulting height). Pin the length here too, so a future edit that
        // "just adds a few words" fails next to the wording it changed rather than
        // only in the render test.
        assert_eq!(
            some.len() - DELETE_CONFIRM_PROMPT.len(),
            37,
            "the disclosure's own length is budgeted: {some:?}"
        );

        // Everything but the pivot hidden — the shape where the button's count is
        // most surprising, since only ONE of the three rows is on the board.
        let mostly = delete_confirm_message(3, 2);
        assert!(
            mostly.starts_with("3 in this lineage, 2 of them hidden"),
            "the near-invisible lineage discloses both counts: {mostly:?}"
        );
        // A hidden PIVOT (revealed via show-hidden) is counted too: every member
        // is judged the same way, never all-but-one.
        assert!(
            delete_confirm_message(3, 3).starts_with("3 in this lineage, 3 of them hidden"),
            "a wholly hidden lineage discloses all of it"
        );

        // A single session can never be told about a lineage, whatever the hidden
        // set says about it — there is no lineage button on that modal.
        assert_eq!(
            delete_confirm_message(1, 1),
            DELETE_CONFIRM_PROMPT,
            "a lone session gets no lineage sentence"
        );
    }

    /// The wiring half: the real `open_delete_confirm` counts the hidden members
    /// from the SAME id list the lineage button carries, and the disclosure does
    /// not change what is taken — `(N)` and the action's ids stay the full
    /// lineage, hidden members included.
    ///
    /// The count is an INTERSECTION of `hidden_ids` with the lineage, not a
    /// property of `hidden_ids` at large, so the fixture keeps a hidden session in
    /// a DIFFERENT lineage throughout: `hidden_ids.len()`, or any count that merely
    /// asks whether anything is hidden, would over-report against it.
    #[test]
    fn open_delete_confirm_discloses_hidden_members_without_narrowing_the_lineage() {
        let mut app = app_all(vec![
            session_fork("sbdisc-new", "/tmp/p", "root-1", 300), // newest → head
            session_fork("sbdisc-mid", "/tmp/p", "root-1", 200),
            session_fork("sbdisc-old", "/tmp/p", "root-1", 100),
            // A NON-member: same folder, different root uuid, so a different
            // lineage. Nothing it does may reach the confirm below.
            session_fork("sbdisc-other", "/tmp/p", "root-2", 400),
        ]);
        // Two members soft-hidden: the board shows one row, the button says three.
        app.hidden_ids.insert("sbdisc-mid".to_string());
        app.hidden_ids.insert("sbdisc-old".to_string());
        app.set_selected(Some("sbdisc-new".to_string()));

        app.open_delete_confirm();
        let modal = app.modal.clone().expect("the confirm is open");
        assert!(
            modal
                .message
                .starts_with("3 in this lineage, 2 of them hidden"),
            "the confirm discloses the off-screen members: {:?}",
            modal.message
        );
        assert_eq!(
            modal.choices[1].label, "Delete lineage (3)",
            "the button's count is unchanged — the disclosure tells, it does not narrow"
        );
        assert_eq!(
            modal.choices[1].action,
            ModalAction::DeleteLineage(vec![
                "sbdisc-new".to_string(),
                "sbdisc-mid".to_string(),
                "sbdisc-old".to_string(),
            ]),
            "hidden members are still deleted with the rest of the lineage"
        );

        // MIXED: one member hidden, one NON-member hidden. The disclosure must say
        // one — `hidden_ids.len()` would say two, and so would any count taken
        // before the lineage is intersected in.
        app.hidden_ids.clear();
        app.hidden_ids.insert("sbdisc-mid".to_string());
        app.hidden_ids.insert("sbdisc-other".to_string());
        app.open_delete_confirm();
        let mixed = app.modal.clone().expect("the confirm is open");
        assert!(
            mixed
                .message
                .starts_with("3 in this lineage, 1 of them hidden"),
            "only the hidden LINEAGE member is counted, not the hidden outsider: {:?}",
            mixed.message
        );

        // Reveal the members and leave ONLY the outsider hidden. `hidden_ids` is
        // still non-empty, but none of it is in the family the button takes, so the
        // confirm must say nothing extra: a disjoint hidden set discloses nothing.
        app.hidden_ids.clear();
        app.hidden_ids.insert("sbdisc-other".to_string());
        app.open_delete_confirm();
        let revealed = app.modal.clone().expect("the confirm is open");
        assert_eq!(
            revealed.message, DELETE_CONFIRM_PROMPT,
            "a hidden session outside the lineage is not a member `(N)` takes"
        );
    }

    /// Open the delete confirm on `id`'s row and hand back the modal it built,
    /// closed again so the next call starts from the board.
    fn delete_confirm_on(app: &mut App, id: &str) -> Modal {
        app.set_selected(Some(id.to_string()));
        app.open_delete_confirm();
        let modal = app.modal.clone().expect("the confirm is open");
        app.close_modal();
        modal
    }

    /// The actions a modal offers, in strip order.
    fn actions_of(modal: &Modal) -> Vec<ModalAction> {
        modal.choices.iter().map(|c| c.action.clone()).collect()
    }

    /// On a `↳` row the confirm is single-id — `[Delete this] [Cancel]`, the plain
    /// prompt, Cancel highlighted — even when its lineage has a hidden member; the
    /// head row of the SAME board still offers and discloses the whole lineage.
    #[test]
    fn open_delete_confirm_on_a_child_row_offers_only_this_row() {
        let ids = ["sbdelc-new", "sbdelc-mid", "sbdelc-old"];
        let mut app = app_all(vec![
            session_fork("sbdelc-new", "/tmp/p", "delc-root", 300),
            session_fork("sbdelc-mid", "/tmp/p", "delc-root", 200),
            session_fork("sbdelc-old", "/tmp/p", "delc-root", 100),
        ]);
        app.fold_every_lineage();
        app.hidden_ids.insert("sbdelc-old".to_string());
        app.toggle_show_hidden();
        app.set_selected(Some("sbdelc-new".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(
            visible_ids(&app),
            ids.to_vec(),
            "premise: the lineage is open, its hidden member shown"
        );

        for child in ["sbdelc-mid", "sbdelc-old"] {
            assert!(is_child_row(&app, child), "premise: {child} is a `↳` row");
            let modal = delete_confirm_on(&mut app, child);
            assert_eq!(
                actions_of(&modal),
                vec![ModalAction::Delete, ModalAction::Cancel],
                "{child}: a `↳` row offers no lineage"
            );
            assert_eq!(
                modal.selected_action(),
                Some(&ModalAction::Cancel),
                "{child}: still defaulted to Cancel"
            );
            assert_eq!(
                modal.message, DELETE_CONFIRM_PROMPT,
                "{child}: no lineage to disclose"
            );
            assert_eq!(modal.session_id.as_deref(), Some(child));
        }

        assert!(!is_child_row(&app, "sbdelc-new"), "premise: the head row");
        let head = delete_confirm_on(&mut app, "sbdelc-new");
        assert_eq!(
            actions_of(&head),
            vec![
                ModalAction::Delete,
                ModalAction::DeleteLineage(ids.iter().map(|id| (*id).to_string()).collect()),
                ModalAction::Cancel,
            ],
            "the head row of the same board offers the whole lineage"
        );
        assert_eq!(head.selected_action(), Some(&ModalAction::Cancel));
        assert!(
            head.message
                .starts_with("3 in this lineage, 1 of them hidden."),
            "the head row discloses the hidden member: {:?}",
            head.message
        );
    }

    /// Show-hidden mode decides which row heads the lineage, and so which row
    /// offers it: a hidden newest member heads (and offers) only while show-hidden
    /// is on, when the previous head becomes a `↳` row that does not.
    #[test]
    fn the_head_under_show_hidden_is_the_row_that_offers_the_lineage() {
        let lineage = ModalAction::DeleteLineage(
            ["sbdelh-new", "sbdelh-mid", "sbdelh-old"]
                .iter()
                .map(|id| (*id).to_string())
                .collect(),
        );
        let single = vec![ModalAction::Delete, ModalAction::Cancel];
        let mut app = app_all(vec![
            session_fork("sbdelh-new", "/tmp/p", "delh-root", 300),
            session_fork("sbdelh-mid", "/tmp/p", "delh-root", 200),
            session_fork("sbdelh-old", "/tmp/p", "delh-root", 100),
        ]);
        app.fold_every_lineage();
        app.hidden_ids.insert("sbdelh-new".to_string());
        app.recompute_filtered();
        app.set_selected(Some("sbdelh-mid".to_string()));
        app.toggle_selected_lineage();
        assert_eq!(
            visible_ids(&app),
            vec!["sbdelh-mid", "sbdelh-old"],
            "premise: open, without its hidden member"
        );

        assert_eq!(
            actions_of(&delete_confirm_on(&mut app, "sbdelh-mid")),
            vec![ModalAction::Delete, lineage.clone(), ModalAction::Cancel],
            "mid heads while new is hidden, so it offers the whole lineage"
        );
        assert_eq!(
            actions_of(&delete_confirm_on(&mut app, "sbdelh-old")),
            single,
            "old is a `↳` row"
        );

        app.toggle_show_hidden();
        assert_eq!(
            visible_ids(&app),
            vec!["sbdelh-new", "sbdelh-mid", "sbdelh-old"],
            "premise: show-hidden brings the hidden member back as the head"
        );
        assert_eq!(
            actions_of(&delete_confirm_on(&mut app, "sbdelh-new")),
            vec![ModalAction::Delete, lineage, ModalAction::Cancel],
            "the hidden member now heads, so its row offers the lineage"
        );
        assert_eq!(
            actions_of(&delete_confirm_on(&mut app, "sbdelh-mid")),
            single,
            "and the previous head is a `↳` row that does not"
        );
    }

    // --- new-session agent picker -----------------------------------------

    fn def_agent(name: &str) -> DefinedAgent {
        DefinedAgent {
            name: name.to_string(),
            description: None,
        }
    }

    #[test]
    fn pick_default_index_maps_last_agent_to_its_row_or_falls_back_to_default() {
        let agents = vec![def_agent("alpha"), def_agent("beta")];
        // No prior pick -> the default (no-agent) row 0.
        assert_eq!(pick_default_index(None, &agents), 0);
        // A prior pick maps to its row, offset by 1 for the leading default entry.
        assert_eq!(pick_default_index(Some("alpha"), &agents), 1);
        assert_eq!(pick_default_index(Some("beta"), &agents), 2);
        // A prior pick that no longer exists (its file was removed) -> default.
        assert_eq!(pick_default_index(Some("gone"), &agents), 0);
    }

    #[test]
    fn agent_picker_opens_cycles_and_maps_the_selected_agent() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        assert!(app.modal.is_none());

        app.open_agent_picker(vec![def_agent("alpha"), def_agent("beta")]);
        let modal = app.modal.clone().expect("picker open");
        assert_eq!(modal.layout, ModalLayout::List, "a vertical picker");
        // No prior pick -> choice 0 (default / no agent).
        assert_eq!(modal.selected, 0);
        assert_eq!(
            modal.selected_action(),
            Some(&ModalAction::New(None)),
            "choice 0 is the default (no-agent) entry"
        );

        // Down cycles default -> alpha -> beta -> (wrap) default.
        app.modal_next();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::New(Some("alpha".to_string())))
        );
        app.modal_next();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::New(Some("beta".to_string())))
        );
        app.modal_next();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::New(None)),
            "the highlight wraps back to the default entry"
        );
        // Up wraps the other way to the last agent.
        app.modal_prev();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::New(Some("beta".to_string())))
        );

        app.close_modal();
        assert!(app.modal.is_none(), "cancel returns to the board");
    }

    #[test]
    fn open_agent_picker_pre_highlights_the_last_picked_agent() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.set_last_new_agent(Some("beta".to_string()));
        app.open_agent_picker(vec![def_agent("alpha"), def_agent("beta")]);
        // The last pick pre-highlights its row so Ctrl-N then Enter repeats it.
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::New(Some("beta".to_string()))),
            "the picker opens on the last-picked agent"
        );
    }

    // --- compose model picker (Ctrl-L) ---------------------------------------

    /// The alias array the installed `claude 2.1.233` accepts, in wire order — the
    /// answer `model_aliases::installed_model_aliases` delivers on this machine, and
    /// byte-identical across the four versions `src/model_aliases.rs` pins.
    ///
    /// Spelled out here rather than reached for so these tests state a PROBE RESULT
    /// without reading a 290 MB binary. It deliberately differs from
    /// [`MODEL_ALIASES`] in both LENGTH and ORDER (nine against five, `sonnet` first
    /// rather than last) — a fixture that agreed with the seed could not tell the
    /// probe's answer from the seed's and would pass against a picker that ignored
    /// the probe entirely.
    const PROBED: [&str; 9] = [
        "sonnet",
        "opus",
        "haiku",
        "fable",
        "best",
        "sonnet[1m]",
        "opus[1m]",
        "fable[1m]",
        "opusplan",
    ];

    /// `PROBED` as the setter takes it.
    fn probed() -> Vec<String> {
        PROBED.iter().map(|a| (*a).to_string()).collect()
    }

    /// Open a `Ctrl-N` draft compose on `app` — the picker is a compose's, so every
    /// picker case here opens one first.
    fn open_draft(app: &mut App) {
        app.open_compose(
            super::super::compose::ComposeState::new_background(None),
            Some(NewSessionDraft::default()),
        );
    }

    /// Open a `Ctrl-R` reply compose on `app` for `session_id`.
    fn open_reply(app: &mut App, session_id: &str) {
        app.open_compose(
            super::super::compose::ComposeState::new_reply(session_id.to_string(), None),
            None,
        );
    }

    /// A board row backed by a committed PREVIEW fixture, so warming its preview
    /// really parses a transcript — the one way a session's model is on record.
    fn preview_fixture_session(id: &str, file: &str) -> Session {
        let mut row = session(id, "r", Some("main"), "/tmp/s");
        row.file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("preview")
            .join(file);
        row
    }

    /// The picker opens only OVER a compose — it writes into one, and there is no
    /// board-wide model for it to set — so with no compose open it opens nothing.
    #[test]
    fn the_model_picker_opens_only_over_a_compose() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.open_model_picker();
        assert!(
            app.modal.is_none(),
            "no compose, nowhere to write, no picker"
        );

        open_draft(&mut app);
        app.open_model_picker();
        assert!(app.modal.is_some(), "over a compose it opens");
    }

    /// The picker's cold-start rows: the compose's default row first, then the
    /// [`MODEL_ALIASES`] SEED — which is what a board draws in the frames before the
    /// runtime probe delivers, and forever if it never does.
    ///
    /// The seed carries no `default` of its own: the probe never emits one, so
    /// dropping it keeps the two lists the same SHAPE, and row 0 already asks for
    /// no model more strictly (no flag at all, rather than `--model default`).
    #[test]
    fn the_model_picker_opens_on_the_seed_before_the_probe_answers() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_draft(&mut app);
        app.open_model_picker();
        let modal = app.modal.clone().expect("the model picker is open");

        assert_eq!(modal.layout, ModalLayout::List, "a vertical picker");
        assert_eq!(
            modal.session_id, None,
            "a pick targets the compose, not a row"
        );
        assert_eq!(modal.message, MODEL_PICKER_DRAFT_MESSAGE);
        assert_eq!(
            modal.choices.len(),
            MODEL_ALIASES.len() + 1,
            "one row per seeded alias, plus the synthetic default row"
        );
        assert_eq!(modal.choices[0].label, MODEL_DEFAULT_LABEL);
        assert_eq!(modal.choices[0].action, ModalAction::SetModel(None));
        assert!(
            modal.choices[0].wrap_description,
            "the default row is the one that wraps its explanation"
        );

        // Asserted BEFORE the rows, so it is the seed's own shape that is pinned and
        // not merely a consequence of the row list below happening to omit it.
        assert!(
            !MODEL_ALIASES.contains(&"default"),
            "the seed must not carry a `default` the probe can never emit: \
             {MODEL_ALIASES:?}"
        );
        let labels: Vec<&str> = modal.choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                MODEL_DEFAULT_LABEL,
                "fable",
                "haiku",
                "opus",
                "opusplan",
                "sonnet"
            ]
        );
        for (row, alias) in modal.choices.iter().skip(1).zip(labels.iter().skip(1)) {
            assert_eq!(
                row.action,
                ModalAction::SetModel(Some(ModelPick::new(*alias))),
                "each alias row carries its own name, so confirm needs no lookup"
            );
        }
    }

    /// The point of the runtime read: once the probe delivers, the picker offers
    /// THAT set — verbatim, complete, and in the binary's own order.
    ///
    /// Asserted against a fixture that differs from the seed in length AND order, so
    /// a picker still reading the seed fails, and one that sorted or deduplicated
    /// the probe's answer fails too. `best` and the three `[1m]` variants are named
    /// individually because they are exactly the four the seed is missing.
    #[test]
    fn a_delivered_probe_replaces_the_seed_verbatim_and_in_upstream_order() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.set_model_aliases(probed());
        open_draft(&mut app);
        app.open_model_picker();
        let modal = app.modal.clone().expect("the model picker is open");

        let labels: Vec<&str> = modal.choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels[0], MODEL_DEFAULT_LABEL,
            "the default row still leads; it is not an alias and the probe never sends one"
        );
        assert_eq!(
            &labels[1..],
            PROBED.as_slice(),
            "the probe's answer must arrive unfiltered, unsorted and in wire order"
        );
        for missing in ["best", "sonnet[1m]", "opus[1m]", "fable[1m]"] {
            assert!(
                !MODEL_ALIASES.contains(&missing) && labels.contains(&missing),
                "{missing} is absent from the seed and must reach the picker through \
                 the probe: {labels:?}"
            );
        }
        for (row, alias) in modal.choices.iter().skip(1).zip(PROBED) {
            assert_eq!(
                row.action,
                ModalAction::SetModel(Some(ModelPick::new(alias))),
                "each probed row carries its own name, so confirm needs no lookup"
            );
        }
    }

    /// [`offered_model_aliases`] is the ONE decision, stated directly.
    ///
    /// EMPTY collapses two premises — the probe has not answered yet, and the probe
    /// answered with nothing — onto the same seed, so a failed probe degrades rather
    /// than emptying the picker. A non-empty answer is passed through untouched: no
    /// sort, no dedupe, no screening against the seed, and no dropping of entries
    /// snapback does not recognise. A curated filter there would rebuild the
    /// hand-synced list this replaced, and would hide exactly the new alias the
    /// probe went looking for.
    #[test]
    fn the_offered_aliases_are_the_probe_verbatim_or_the_seed_when_it_is_empty() {
        assert_eq!(
            offered_model_aliases(&[]),
            MODEL_ALIASES.to_vec(),
            "no live answer — not yet delivered, or delivered empty — keeps the seed"
        );

        assert_eq!(
            offered_model_aliases(&probed()),
            PROBED.to_vec(),
            "a live answer is offered whole and in its own order"
        );

        // Shapes a curated filter would have quietly removed: an alias snapback has
        // never heard of, a duplicate, and an order that is not sorted.
        let odd = ["zeta-9".to_string(), "opus".to_string(), "opus".to_string()];
        assert_eq!(
            offered_model_aliases(&odd),
            vec!["zeta-9", "opus", "opus"],
            "an unknown alias, a duplicate and an unsorted order all pass through — \
             what `--model` accepts is claude's to decide, never snapback's"
        );
    }

    /// A probed alias with no blurb renders BARE, and that is the correct outcome.
    ///
    /// [`model_alias_hint`] is cosmetic and knows one alias; the rows come from the
    /// probe. Pinned because the tempting "fix" — only offering aliases the hint
    /// table recognises — fails CLOSED and would hide every newly-shipped alias.
    #[test]
    fn an_alias_the_hint_table_never_heard_of_is_still_offered_bare() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.set_model_aliases(vec!["zeta-9".to_string(), "opusplan".to_string()]);
        open_draft(&mut app);
        app.open_model_picker();
        let modal = app.modal.clone().expect("the model picker is open");

        assert_eq!(model_alias_hint("zeta-9"), None, "nothing to say about it");
        let unknown = modal
            .choices
            .iter()
            .find(|c| c.label == "zeta-9")
            .expect("an unrecognised alias is still a row");
        assert_eq!(
            unknown.description, None,
            "it renders bare rather than being dropped"
        );
        assert_eq!(
            unknown.action,
            ModalAction::SetModel(Some(ModelPick::new("zeta-9"))),
            "and it is pickable — the value reaches --model raw"
        );
    }

    /// `opusplan` is the alias the picker exists to surface — it is absent from
    /// `claude --help`, so its behaviour is undiscoverable from the CLI — and it is
    /// the ONLY alias row that needs a blurb.
    #[test]
    fn only_opusplan_carries_a_hint_and_it_names_plan_mode() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_draft(&mut app);
        app.open_model_picker();
        let modal = app.modal.clone().expect("the model picker is open");

        let opusplan = modal
            .choices
            .iter()
            .find(|c| c.label == "opusplan")
            .expect("opusplan is offered");
        let hint = opusplan.description.as_deref().expect("opusplan explains");
        assert!(
            hint.contains("Opus") && hint.contains("plan"),
            "the hint must say Opus runs while planning: {hint:?}"
        );
        // Row 0 keeps its own blurb (what sending no --model means); no other alias
        // has one.
        for row in modal
            .choices
            .iter()
            .skip(1)
            .filter(|c| c.label != "opusplan")
        {
            assert_eq!(
                row.description, None,
                "{:?} needs no blurb; only opusplan is non-obvious",
                row.label
            );
        }
        assert_eq!(model_alias_hint("sonnet"), None);
    }

    /// The picker opens ON the compose's current pick, so `Ctrl-L` then `Enter` is
    /// a no-op rather than a silent reset — and a value that is no longer offered
    /// falls back to row 0 instead of panicking on an out-of-range index.
    #[test]
    fn the_model_picker_pre_highlights_the_composes_current_pick() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_draft(&mut app);

        // No pick -> the default row.
        app.open_model_picker();
        assert_eq!(
            app.modal.take().unwrap().selected_action(),
            Some(&ModalAction::SetModel(None))
        );

        app.set_compose_model(Some(ModelPick::new("opus")));
        app.open_model_picker();
        assert_eq!(
            app.modal.take().unwrap().selected_action(),
            Some(&ModalAction::SetModel(Some(ModelPick::new("opus")))),
            "the picker opens on the model this compose already picked"
        );

        // A full model id (valid for `--model`, not an offered alias) is not a row.
        app.set_compose_model(Some(ModelPick::new("claude-sonnet-5")));
        app.open_model_picker();
        assert_eq!(
            app.modal.take().unwrap().selected,
            0,
            "a pick with no row of its own falls back to the default row"
        );
    }

    /// The picker opens on the compose's pick WITH its effort: the pre-highlighted
    /// row carries the picked effort, so `Ctrl-L` then `Enter` re-confirms the same
    /// model AND effort rather than silently dropping the level. Every other row
    /// starts unset — an effort belongs to the model it was picked for.
    #[test]
    fn the_model_picker_opens_on_the_current_pick_and_its_effort() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_draft(&mut app);
        let opus_high = ModelPick {
            model: "opus".to_string(),
            effort: Some("high"),
        };
        app.set_compose_model(Some(opus_high.clone()));
        app.open_model_picker();
        let modal = app.modal.clone().expect("the model picker is open");

        assert_eq!(
            modal.selected_action(),
            Some(&ModalAction::SetModel(Some(opus_high.clone()))),
            "the highlighted row is the picked model at the picked effort"
        );
        for choice in &modal.choices {
            if let ModalAction::SetModel(Some(pick)) = &choice.action {
                if pick.model != "opus" {
                    assert_eq!(
                        pick.effort, None,
                        "{:?} starts unset; the picked effort is opus's alone",
                        pick.model
                    );
                }
            }
        }
    }

    /// [`cycle_effort`] is the whole `←`/`→` cycle, stated directly: UNSET, then
    /// every [`EFFORT_LEVELS`] entry in ascending order, wrapping both ways.
    #[test]
    fn the_effort_cycle_walks_unset_then_every_level_and_wraps_both_ways() {
        // Forward from unset visits every level in order and wraps back to unset.
        let mut walked = Vec::new();
        let mut at = None;
        for _ in 0..=EFFORT_LEVELS.len() {
            at = cycle_effort(at, true);
            walked.push(at);
        }
        assert_eq!(
            walked,
            vec![
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max"),
                None,
            ],
            "→ steps up through every level, then wraps to unset"
        );

        // Backward is the exact mirror: unset wraps to the TOP level first.
        assert_eq!(
            cycle_effort(None, false),
            Some("max"),
            "← from unset is max"
        );
        assert_eq!(
            cycle_effort(Some("low"), false),
            None,
            "← from low is unset"
        );
        assert_eq!(cycle_effort(Some("xhigh"), false), Some("high"));
        for level in EFFORT_LEVELS {
            assert_eq!(
                cycle_effort(cycle_effort(Some(level), true), false),
                Some(level),
                "→ then ← must return to {level}"
            );
        }

        // A level the list does not know reads as unset rather than panicking.
        assert_eq!(cycle_effort(Some("ultra"), true), Some("low"));
    }

    /// `←`/`→` change the HIGHLIGHTED model row's effort and nothing else: the
    /// default row has no pick to change, other rows keep their own effort, and the
    /// compose's pick is untouched until `Enter` confirms the row.
    #[test]
    fn adjusting_the_effort_touches_only_the_highlighted_model_row() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_draft(&mut app);
        app.open_model_picker();
        let before = app.modal.clone().expect("the model picker is open");
        assert_eq!(before.selected, 0, "no pick: the default row");

        // On the default row both keys are no-ops: the modal is unchanged after
        // EACH press (a pair could cancel out and hide a press that acted).
        for forward in [true, false] {
            app.adjust_modal_effort(forward);
            assert_eq!(
                app.modal.as_ref(),
                Some(&before),
                "the default row carries no pick, so there is no effort to change"
            );
        }

        // On a model row `→` steps its effort up, `←` back down, wrapping.
        app.modal_next();
        let row = app.modal.as_ref().unwrap().selected;
        let effort_of =
            |app: &App, index: usize| match &app.modal.as_ref().unwrap().choices[index].action {
                ModalAction::SetModel(Some(pick)) => pick.effort,
                other => panic!("row {index} is not a model row: {other:?}"),
            };
        app.adjust_modal_effort(true);
        assert_eq!(effort_of(&app, row), Some("low"));
        app.adjust_modal_effort(true);
        assert_eq!(effort_of(&app, row), Some("medium"));
        app.adjust_modal_effort(false);
        app.adjust_modal_effort(false);
        assert_eq!(effort_of(&app, row), None, "back to unset");
        app.adjust_modal_effort(false);
        assert_eq!(
            effort_of(&app, row),
            Some("max"),
            "← from unset wraps to max"
        );

        // Moving on neither carries the effort nor resets the row left behind.
        app.modal_next();
        let next = app.modal.as_ref().unwrap().selected;
        assert_eq!(
            effort_of(&app, next),
            None,
            "the next row keeps its own (unset)"
        );
        assert_eq!(effort_of(&app, row), Some("max"), "the row left keeps max");
        app.modal_prev();
        assert_eq!(
            app.modal.as_ref().unwrap().selected_action(),
            Some(&ModalAction::SetModel(Some(ModelPick {
                model: "fable".to_string(),
                effort: Some("max"),
            }))),
            "coming back finds the row as it was left"
        );

        assert_eq!(
            app.compose.as_ref().and_then(|c| c.model.clone()),
            None,
            "nothing reaches the compose until Enter confirms the row"
        );
    }

    /// The narrowing half of the `←`/`→` key: on every agent-picker row (the other
    /// `List` modal) adjusting is a no-op that leaves the modal byte-for-byte as it
    /// was, checked after EACH call so a pair cannot cancel out; with no modal open
    /// it opens nothing.
    #[test]
    fn adjusting_the_effort_is_inert_on_every_modal_but_the_model_picker() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.open_agent_picker(vec![
            DefinedAgent {
                name: "planner".to_string(),
                description: None,
            },
            DefinedAgent {
                name: "reviewer".to_string(),
                description: None,
            },
        ]);
        for _ in 0..3 {
            let before = app.modal.clone();
            for forward in [true, false] {
                app.adjust_modal_effort(forward);
                assert_eq!(app.modal, before, "an agent row has no effort to change");
            }
            app.modal_next();
        }

        app.close_modal();
        app.adjust_modal_effort(true);
        assert_eq!(
            app.modal, None,
            "no modal: nothing to adjust, nothing opened"
        );
    }

    /// [`resolve_compose_default`] is the whole "what does this compose run on with
    /// no pick" decision, stated directly — every case the reply and the draft can
    /// be in.
    #[test]
    fn the_compose_default_is_decided_by_target_session_model_override_and_settings() {
        use super::super::compose::ComposeTarget;
        let reply = ComposeTarget::Reply {
            session_id: "s".to_string(),
            stop_job: None,
        };
        let draft = ComposeTarget::NewBackgroundAgent { agent: None };

        // A reply: the session's own model, which claude restores...
        assert_eq!(
            resolve_compose_default(&reply, Some("Opus 5.5"), None, false, Some("opus[1m]")),
            ComposeDefault::SessionModel {
                label: "Opus 5.5".to_string(),
                effort: None,
            },
            "a reply restores the session's model; the settings model is not its answer"
        );
        // ...unless an environment override means claude will not restore it...
        assert_eq!(
            resolve_compose_default(&reply, Some("Opus 5.5"), None, true, Some("opus[1m]")),
            ComposeDefault::RestoreOverridden,
            "an ANTHROPIC_MODEL / ANTHROPIC_DEFAULT_*_MODEL override outranks the \
             transcript"
        );
        // ...or the transcript records no answering model to restore.
        assert_eq!(
            resolve_compose_default(&reply, None, None, false, Some("opus[1m]")),
            ComposeDefault::NoSessionModel,
            "no answering model on record: nothing for claude to restore"
        );
        assert_eq!(
            resolve_compose_default(&reply, None, None, true, None),
            ComposeDefault::RestoreOverridden,
            "the override is the stated reason whenever it is in effect"
        );

        // A draft: the settings' model for a new session, or none.
        assert_eq!(
            resolve_compose_default(&draft, Some("Opus 5.5"), None, true, Some("opus[1m]")),
            ComposeDefault::Settings("opus[1m]".to_string()),
            "a draft starts fresh: the session model and the restore play no part"
        );
        assert_eq!(
            resolve_compose_default(&draft, None, None, false, None),
            ComposeDefault::BuiltIn,
            "no settings value: claude's own default"
        );
    }

    /// A reply's or fork's default carries the session's effort ONLY when it is one
    /// of [`EFFORT_LEVELS`]: a strange, blank or differently-cased level is dropped
    /// here, so the label never names what the launch would not send. An override, a
    /// session with no model and a draft carry none whatever the transcript says.
    #[test]
    fn the_compose_default_carries_only_a_known_session_effort() {
        use super::super::compose::ComposeTarget;
        let reply = ComposeTarget::Reply {
            session_id: "s".to_string(),
            stop_job: None,
        };
        let fork = ComposeTarget::Fork {
            session_id: "s".to_string(),
        };
        let draft = ComposeTarget::NewBackgroundAgent { agent: None };
        for target in [&reply, &fork] {
            for level in EFFORT_LEVELS {
                let default =
                    resolve_compose_default(target, Some("Opus 5.5"), Some(level), false, None);
                assert_eq!(default.carried_effort(), Some(level), "{target:?}");
            }
            for strange in ["", "ultra", "XHIGH", " high", "--model"] {
                let default =
                    resolve_compose_default(target, Some("Opus 5.5"), Some(strange), false, None);
                assert_eq!(default.carried_effort(), None, "{strange:?}");
                assert_eq!(
                    default,
                    ComposeDefault::SessionModel {
                        label: "Opus 5.5".to_string(),
                        effort: None,
                    },
                    "a strange level leaves the model and drops only the effort"
                );
            }
            assert_eq!(
                resolve_compose_default(target, Some("Opus 5.5"), Some("high"), true, None)
                    .carried_effort(),
                None,
                "an environment override restores no model, and carries no effort"
            );
            assert_eq!(
                resolve_compose_default(target, None, Some("high"), false, None).carried_effort(),
                None,
                "no answering model on record: nothing carried"
            );
        }
        assert_eq!(
            resolve_compose_default(&draft, Some("Opus 5.5"), Some("high"), false, Some("opus"))
                .carried_effort(),
            None,
            "a new session has no last turn to repeat"
        );
    }

    /// The label wording on the picker's first row, and the description that says
    /// what is sent: `session's model (Opus 5.5 · xhigh)` with `--effort`, plain
    /// `session's model (Opus 5.5)` without.
    #[test]
    fn the_session_row_names_the_carried_effort_beside_the_model() {
        let with = ComposeDefault::SessionModel {
            label: "Opus 5.5".to_string(),
            effort: Some("xhigh"),
        };
        assert_eq!(
            with.picker_label(),
            "session's model (Opus 5.5 \u{b7} xhigh)"
        );
        assert!(with.picker_description().contains("--effort"));
        let without = ComposeDefault::SessionModel {
            label: "Opus 5.5".to_string(),
            effort: None,
        };
        assert_eq!(without.picker_label(), "session's model (Opus 5.5)");
        assert!(!without.picker_description().contains("--effort"));
        assert!(without.picker_description().contains("settings"));
        assert_eq!(
            session_model_text("Opus 5.5", Some("max")),
            "Opus 5.5 \u{b7} max"
        );
        assert_eq!(session_model_text("Opus 5.5", None), "Opus 5.5");
    }

    /// Through `App`: the effort the label names comes off the cached preview, so a
    /// transcript whose last turn ran at `xhigh` reads `Opus 5.5 · xhigh`, one whose
    /// last turn recorded none reads plain `Opus 5.5` (the earlier `xhigh` is not
    /// carried), and before any render there is nothing on record.
    #[test]
    fn the_pickers_first_row_names_the_effort_off_the_cached_preview() {
        for (file, want) in [
            ("sess-effort-present-1.jsonl", Some("xhigh")),
            ("sess-effort-cleared-1.jsonl", None),
        ] {
            let mut app = app_all(vec![preview_fixture_session("sbp-effort", file)]);
            open_reply(&mut app, "sbp-effort");
            assert_eq!(
                app.compose_default(),
                Some(ComposeDefault::NoSessionModel),
                "{file}: nothing on record before the preview renders"
            );
            let _ = app.preview_text(80);
            let default = app.compose_default().expect("a compose is open");
            assert_eq!(default.carried_effort(), want, "{file}");
            let wanted_label = match want {
                Some(level) => format!("session's model (Opus 5.5 \u{b7} {level})"),
                None => "session's model (Opus 5.5)".to_string(),
            };
            assert_eq!(default.picker_label(), wanted_label, "{file}");
        }
    }

    /// The default row's LABEL per case, stated directly: it names the model a
    /// reply keeps or a draft's settings value, and is plain `default` otherwise.
    #[test]
    fn the_default_rows_label_names_the_model_or_says_default() {
        assert_eq!(
            ComposeDefault::SessionModel {
                label: "Opus 5.5".to_string(),
                effort: None,
            }
            .picker_label(),
            "session's model (Opus 5.5)"
        );
        assert_eq!(
            ComposeDefault::Settings("opus[1m]".to_string()).picker_label(),
            "default (opus[1m]) (settings)"
        );
        for plain in [
            ComposeDefault::RestoreOverridden,
            ComposeDefault::NoSessionModel,
            ComposeDefault::BuiltIn,
        ] {
            assert_eq!(plain.picker_label(), "default", "{plain:?}");
        }
        // Every description says no flag is sent, and the reply's names the effort
        // caveat: claude restores a session's model, never its effort.
        for default in [
            ComposeDefault::SessionModel {
                label: "Opus 5.5".to_string(),
                effort: None,
            },
            ComposeDefault::RestoreOverridden,
            ComposeDefault::NoSessionModel,
            ComposeDefault::Settings("opus[1m]".to_string()),
            ComposeDefault::BuiltIn,
        ] {
            assert!(
                default.picker_description().starts_with("no --model"),
                "{default:?}: {}",
                default.picker_description()
            );
        }
        assert!(ComposeDefault::SessionModel {
            label: String::new(),
            effort: None,
        }
        .picker_description()
        .contains("effort"));
    }

    /// The picker's first row, through `App`, for each state the board can be in —
    /// the wiring from the compose target, the cached preview and the settings read
    /// to the row a user sees. The reply's session model comes off the preview the
    /// board already rendered, so before any render it is not on record.
    #[test]
    fn the_pickers_first_row_follows_the_compose_the_preview_and_the_settings() {
        let mut app = app_all(vec![preview_fixture_session(
            "sbp-switch",
            "sess-model-switch-1.jsonl",
        )]);
        let row_zero = |app: &mut App| -> ModalChoice {
            app.open_model_picker();
            let row = app.modal.take().expect("the model picker is open").choices[0].clone();
            assert_eq!(
                row.action,
                ModalAction::SetModel(None),
                "row 0 sends no model"
            );
            row
        };

        // A reply before any render: nothing on record yet, so `default`.
        open_reply(&mut app, "sbp-switch");
        assert_eq!(row_zero(&mut app).label, "default");
        // Once the preview is rendered (as the frame that shows the compose does),
        // the NEWEST answering model is the reply's default.
        let _ = app.preview_text(80);
        assert_eq!(row_zero(&mut app).label, "session's model (Sonnet 5)");
        // An override means claude will not restore it.
        app.set_restore_overridden(true);
        assert_eq!(row_zero(&mut app).label, "default");
        app.set_restore_overridden(false);

        // A draft: the settings model, scoped by its tag, or plain `default`.
        app.close_compose();
        open_draft(&mut app);
        assert_eq!(row_zero(&mut app).label, "default");
        app.set_settings_model(Some("opus[1m]".to_string()));
        assert_eq!(row_zero(&mut app).label, "default (opus[1m]) (settings)");
        app.set_settings_model(Some("  ".to_string()));
        assert_eq!(
            row_zero(&mut app).label,
            "default",
            "a blank settings value is no value: never a bare `default () (settings)`"
        );
    }

    /// The picker's prompt says whose model it picks: THIS reply only, or the new
    /// session this draft starts.
    #[test]
    fn the_pickers_prompt_names_the_compose_it_picks_for() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_reply(&mut app, "s");
        app.open_model_picker();
        assert_eq!(
            app.modal.take().expect("open").message,
            MODEL_PICKER_REPLY_MESSAGE
        );
        app.close_compose();
        open_draft(&mut app);
        app.open_model_picker();
        assert_eq!(
            app.modal.take().expect("open").message,
            MODEL_PICKER_DRAFT_MESSAGE
        );
        for message in [MODEL_PICKER_REPLY_MESSAGE, MODEL_PICKER_DRAFT_MESSAGE] {
            assert!(
                message.chars().count() <= 60,
                "{message:?} must fit the modal's 60-column inner width on one line"
            );
        }
    }

    /// The pick is written into the OPEN compose alone, through its one setter —
    /// never into board state — and `None` genuinely returns it to the default.
    /// With no compose open the setter has nowhere to write, and writes nowhere.
    #[test]
    fn the_compose_pick_is_set_and_cleared_through_its_setter() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.set_compose_model(Some(ModelPick::new("haiku")));
        assert!(
            app.compose.is_none(),
            "no compose: the setter opens nothing"
        );

        open_draft(&mut app);
        let pick = |app: &App| app.compose.as_ref().and_then(|c| c.model.clone());
        assert_eq!(pick(&app), None, "a fresh compose sends no --model at all");

        let haiku_low = ModelPick {
            model: "haiku".to_string(),
            effort: Some("low"),
        };
        app.set_compose_model(Some(haiku_low.clone()));
        assert_eq!(
            pick(&app),
            Some(haiku_low),
            "the effort is stored WITH its model"
        );

        app.set_compose_model(None);
        assert_eq!(
            pick(&app),
            None,
            "None returns the compose to its default, effort and all"
        );
    }

    /// A BLANK pick is no pick at all — it would emit no flag, so the compose must
    /// not hold one its label would then name. The last case is the line this must
    /// not cross: an unknown value is NOT blank, so it is stored verbatim and stays
    /// claude's to reject.
    #[test]
    fn a_blank_compose_pick_is_no_pick_at_all() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        open_draft(&mut app);
        let pick = |app: &App| app.compose.as_ref().and_then(|c| c.model.clone());

        for blank in ["", "  \t "] {
            app.set_compose_model(Some(ModelPick::new(blank)));
            assert_eq!(pick(&app), None, "{blank:?} asks for no value");
        }
        // An effort cannot keep a blank model alive.
        app.set_compose_model(Some(ModelPick {
            model: " ".to_string(),
            effort: Some("max"),
        }));
        assert_eq!(pick(&app), None, "a blank model drops its effort with it");

        app.set_compose_model(Some(ModelPick::new("no-such-model")));
        assert_eq!(
            pick(&app),
            Some(ModelPick::new("no-such-model")),
            "this is not validation: an unknown value passes through untouched"
        );
    }

    /// An IN-FLIGHT draft card counts as an active overlay even though the editor
    /// has already closed and no keyboard owner is left.
    ///
    /// It owns the PANE: while the card is drawn the transcript is not, so the
    /// cached link, fold AND delegation-line regions describe text no longer on
    /// screen and a click resolved against them would open a link, toggle a fold
    /// or switch to a subagent in a session the user cannot see, while a drag
    /// would select the placeholder card. That window is exactly the one the
    /// editor no longer covers.
    #[test]
    fn an_in_flight_draft_card_still_gates_the_mouse() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.open_compose(
            super::super::compose::ComposeState::new_background(None),
            Some(NewSessionDraft::default()),
        );
        let launch_id = app.dispatch_draft();
        assert!(!app.is_composing(), "the editor is gone once dispatched");
        assert!(
            app.launching_draft(launch_id).is_some(),
            "the card must be stamped with the id it was dispatched under, or the \
             completion has nothing to match"
        );
        assert!(
            app.preview_pointer_blocked(),
            "the card still owns the pane, so the mouse must stay gated"
        );

        app.close_compose();
        assert!(
            !app.preview_pointer_blocked(),
            "the board is back once the card closes"
        );
    }

    /// The in-flight replies are keyed by session. `mark_sending` adds one BESIDE a
    /// reply already in flight elsewhere and replaces, never twins, a session's own;
    /// `clear_sending` removes that session's entry alone; `sending_to` answers for
    /// exactly the session asked about.
    #[test]
    fn in_flight_replies_are_tracked_one_per_session() {
        let mut app = app_all(vec![
            session("a", "r", Some("main"), "/tmp/a"),
            session("b", "r", Some("main"), "/tmp/b"),
        ]);
        let reply = |id: &str, message: &str| Sending {
            session_id: id.to_string(),
            message: message.to_string(),
            baseline_msg_count: 0,
        };
        let message_to =
            |app: &App, id: &str| app.sending_to(id).map(|sending| sending.message.clone());

        assert_eq!(message_to(&app, "a"), None, "nothing in flight");

        app.mark_sending(reply("a", "to a"));
        app.mark_sending(reply("b", "to b"));
        assert_eq!(message_to(&app, "a").as_deref(), Some("to a"));
        assert_eq!(
            message_to(&app, "b").as_deref(),
            Some("to b"),
            "a second session's reply is tracked beside the first"
        );

        app.mark_sending(reply("a", "to a, again"));
        assert_eq!(
            app.sending.len(),
            2,
            "a session's own second entry replaces its first, never twins it"
        );
        assert_eq!(message_to(&app, "a").as_deref(), Some("to a, again"));

        app.clear_sending("a");
        assert_eq!(message_to(&app, "a"), None, "a's reply finished");
        assert_eq!(
            message_to(&app, "b").as_deref(),
            Some("to b"),
            "clearing one session leaves every other reply in flight"
        );

        app.clear_sending("gone");
        assert_eq!(
            app.sending.len(),
            1,
            "a completion with no entry of its own changes nothing"
        );
    }

    /// The in-flight moves are keyed by session, like the replies: one entry per
    /// session (a second mark never twins it, so one clear always clears it), a
    /// clear removes only its own, and a stale clear changes nothing.
    #[test]
    fn in_flight_moves_are_tracked_and_cleared_per_session() {
        let mut app = App::new(
            vec![session("a", "r", Some("main"), "/tmp/a")],
            Scope::All,
            PathBuf::from("/tmp"),
        );
        assert!(!app.moving_on("a"), "nothing in flight");
        app.mark_moving("a");
        app.mark_moving("b");
        app.mark_moving("a");
        assert!(app.moving_on("a") && app.moving_on("b"));
        assert_eq!(app.moving.len(), 2, "never a twin entry");
        app.clear_moving("a");
        assert!(!app.moving_on("a"), "a single clear clears it");
        assert!(app.moving_on("b"), "another session's move stays in flight");
        app.clear_moving("gone");
        assert_eq!(app.moving.len(), 1, "a stale completion changes nothing");
    }

    #[test]
    fn move_choice_label_names_main_relative_and_absolute_targets() {
        let main = Path::new("/r/proj");
        let rel = Path::new("/r/proj/.agents/worktrees/a");
        let elsewhere = Path::new("/elsewhere/b");
        assert_eq!(move_choice_label(main, Some(main), "proj"), "proj (main)");
        assert_eq!(
            move_choice_label(rel, Some(main), "proj"),
            ".agents/worktrees/a"
        );
        assert_eq!(
            move_choice_label(elsewhere, Some(main), "proj"),
            "/elsewhere/b"
        );
        assert_eq!(
            move_choice_label(rel, None, "proj"),
            rel.display().to_string()
        );
    }

    /// Task 10.2: `App::new` starts with nothing undelivered, and one take hands
    /// back every completion queued through ANY handle, oldest first, leaving the
    /// queue empty.
    ///
    /// The completions are queued the way a send thread queues them: through a
    /// handle, over a real channel whose receiver was dropped. A handle that
    /// copied the queue instead of sharing it would leave the board's take empty.
    #[test]
    fn take_undelivered_drains_every_handle_in_order_and_leaves_the_queue_empty() {
        let app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        assert!(
            app.take_undelivered().is_empty(),
            "a new board has nothing undelivered"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx); // the board that dispatched these has gone
        let (one, other) = (app.undelivered_handle(), app.undelivered_handle());
        for (handle, id) in [(&one, "first"), (&other, "second"), (&one, "third")] {
            handle.deliver(
                &tx,
                AppEvent::SendFinished {
                    session_id: id.to_string(),
                    status: "sent".to_string(),
                    success: true,
                },
            );
        }

        let ids: Vec<String> = app
            .take_undelivered()
            .into_iter()
            .map(|event| match event {
                AppEvent::SendFinished { session_id, .. } => session_id,
                other => panic!("only completions were queued, got {other:?}"),
            })
            .collect();
        assert_eq!(
            ids,
            ["first", "second", "third"],
            "the take drains every handle's completions, oldest first"
        );
        assert!(
            app.take_undelivered().is_empty(),
            "the take leaves the queue empty"
        );
    }

    #[test]
    fn agent_picker_counts_as_an_active_overlay() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.open_agent_picker(vec![def_agent("alpha")]);
        assert!(
            app.preview_pointer_blocked(),
            "an open picker is an active overlay"
        );
    }

    /// The gate's decision table, one row per surface that can be up over the
    /// preview. An open QUICK REPLY is the one keyboard owner that does NOT block the
    /// pointer — it previews the real transcript and nothing the mouse does there
    /// touches the reply — while every surface that hides the transcript (the draft
    /// card, editor or in-flight) or takes the keyboard for a decision still does.
    #[test]
    fn only_a_surface_that_hides_or_decides_blocks_the_preview_pointer() {
        let board = || app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        assert!(!board().preview_pointer_blocked(), "the bare board is open");

        let mut reply = board();
        reply.open_compose(
            super::super::compose::ComposeState::new_reply("s".to_string(), None),
            None,
        );
        assert!(reply.is_composing(), "premise: the reply editor is up");
        assert!(
            !reply.preview_pointer_blocked(),
            "a quick reply must leave the transcript's pointer actions alone"
        );

        let mut over_reply = board();
        over_reply.open_compose(
            super::super::compose::ComposeState::new_reply("s".to_string(), None),
            None,
        );
        over_reply.open_agent_picker(vec![def_agent("alpha")]);
        assert!(
            over_reply.preview_pointer_blocked(),
            "a modal over the reply takes the pointer back"
        );

        let mut draft = board();
        draft.open_compose(
            super::super::compose::ComposeState::new_background(None),
            Some(NewSessionDraft::default()),
        );
        assert!(
            draft.preview_pointer_blocked(),
            "a new-session draft's card hides the transcript"
        );

        let mut stop = board();
        stop.open_stop_confirm("s".to_string(), "job".to_string(), None);
        assert!(stop.preview_pointer_blocked(), "the stop confirm decides");

        let mut chord = board();
        chord.pending_chord = true;
        assert!(chord.preview_pointer_blocked(), "a pending chord decides");
    }

    // --- status dwell --------------------------------------------------------

    /// Task 3.9: a transient status lives for exactly `STATUS_DWELL_TICKS` ticks,
    /// then auto-clears. It must NOT vanish before the final tick.
    #[test]
    fn transient_status_dwells_and_expires() {
        let mut app = app_all(vec![]);
        app.set_status_transient("sent");
        assert_eq!(app.status.as_deref(), Some("sent"));
        assert_eq!(app.status_ttl, Some(STATUS_DWELL_TICKS));

        // One tick short of expiry: still visible.
        for _ in 1..STATUS_DWELL_TICKS {
            app.tick_status();
            assert_eq!(
                app.status.as_deref(),
                Some("sent"),
                "transient status survives until the dwell expires"
            );
        }

        // The final tick clears it.
        app.tick_status();
        assert!(
            app.status.is_none(),
            "transient status must clear after STATUS_DWELL_TICKS ticks"
        );
        assert!(app.status_ttl.is_none());
    }

    /// Task 3.9: a sticky status (failure / refusal) ignores `tick_status` and
    /// stays until an actionable keypress clears it.
    #[test]
    fn sticky_status_survives_the_dwell() {
        let mut app = app_all(vec![]);
        app.set_status("send failed: boom");
        assert_eq!(app.status_ttl, None);

        for i in 0..STATUS_DWELL_TICKS {
            app.tick_status();
            assert_eq!(
                app.status.as_deref(),
                Some("send failed: boom"),
                "sticky status must survive tick {i}"
            );
        }
        assert_eq!(app.status_ttl, None);
    }

    /// Task 3.9: overwriting a transient status with a sticky one restores the
    /// sticky lifetime — the dwell timer must not outlive the new message.
    #[test]
    fn set_status_restores_stickiness_after_transient() {
        let mut app = app_all(vec![]);
        app.set_status_transient("sent");
        app.set_status("send failed: boom");
        assert_eq!(app.status_ttl, None);

        for i in 0..STATUS_DWELL_TICKS {
            app.tick_status();
            assert_eq!(
                app.status.as_deref(),
                Some("send failed: boom"),
                "restored sticky status must survive tick {i}"
            );
        }
    }

    // --- the compose pick list's catalog cache --------------------------------

    /// A one-command catalog, the shape `claude_catalog` delivers.
    fn catalog(command: &str) -> Listing {
        Listing {
            commands: vec![crate::store::skills::ListingEntry {
                name: command.to_string(),
                description: Some(format!("{command} does a thing")),
                kind: None,
            }],
            agents: Vec::new(),
        }
    }

    /// A fetch that got NO answer releases its folder and stores nothing, so the
    /// next compose on that folder can ask again. Kept, the mark would block that
    /// retry for the rest of the run; stored, the failure would stand in for the
    /// list until restart.
    #[test]
    fn a_catalog_fetch_with_no_answer_clears_its_mark_and_caches_nothing() {
        let mut app = app_all(vec![]);
        let failed = PathBuf::from("/tmp/catalog-failed");
        let other = PathBuf::from("/tmp/catalog-other");
        app.catalogs_in_flight.insert(failed.clone());
        app.catalogs_in_flight.insert(other.clone());

        app.finish_catalog_fetch(failed.clone(), None);

        assert!(
            !app.catalogs_in_flight.contains(&failed),
            "a failed fetch must release its folder, or no compose there asks again"
        );
        assert!(
            app.catalogs_in_flight.contains(&other),
            "only the folder the answer is for is released"
        );
        assert!(
            app.catalogs.is_empty(),
            "no answer is not a verdict and is never cached: {:?}",
            app.catalogs
        );
        assert_eq!(
            app.status, None,
            "a fetch's outcome never reaches the status line"
        );
    }

    /// A fetch WITH an answer releases its folder and becomes that folder's list,
    /// under the `cwd` it ran in and no other.
    #[test]
    fn a_catalog_fetch_with_an_answer_is_cached_for_its_folder() {
        let mut app = app_all(vec![]);
        let cwd = PathBuf::from("/tmp/catalog-answered");
        app.catalogs_in_flight.insert(cwd.clone());

        app.finish_catalog_fetch(cwd.clone(), Some(catalog("sbping")));

        assert!(!app.catalogs_in_flight.contains(&cwd));
        assert_eq!(app.catalogs.get(&cwd), Some(&catalog("sbping")));
        assert_eq!(app.catalogs.len(), 1, "cached under its own folder alone");
        assert_eq!(
            app.status, None,
            "a fetch's outcome never reaches the status line"
        );
    }

    /// Ending a board session forgets every fetch in flight but KEEPS the answers
    /// already cached: those are verdicts, and `App` outlives the session.
    #[test]
    fn forgetting_fetches_in_flight_keeps_the_cached_lists() {
        let mut app = app_all(vec![]);
        let cached = PathBuf::from("/tmp/catalog-cached");
        app.finish_catalog_fetch(cached.clone(), Some(catalog("sbping")));
        app.catalogs_in_flight
            .insert(PathBuf::from("/tmp/catalog-a"));
        app.catalogs_in_flight
            .insert(PathBuf::from("/tmp/catalog-b"));

        app.forget_catalog_fetches_in_flight();

        assert!(app.catalogs_in_flight.is_empty());
        assert_eq!(app.catalogs.get(&cached), Some(&catalog("sbping")));
    }

    /// A board over `A` (older) with a jump armed to the fork `F`, cursor on `A`.
    fn jump_board() -> App {
        let mut app = app_all(vec![session_ts("A", "r", Some("main"), "/tmp/a", 100)]);
        app.set_selected(Some("A".to_string()));
        app.set_fork_jump("A".to_string(), "F".to_string());
        app
    }

    /// The reload that brings the fork in, beside `A` and an unrelated `B`.
    fn reload_with_fork(app: &mut App) {
        app.apply_sessions(vec![
            session_ts("A", "r", Some("main"), "/tmp/a", 100),
            session_ts("B", "r", Some("main"), "/tmp/b", 50),
            session_ts("F", "r", Some("main"), "/tmp/a", 300),
        ]);
    }

    /// Still on `A` when `F` first shows up: the cursor follows to `F`, and the pair
    /// is spent.
    #[test]
    fn the_cursor_follows_a_fork_it_is_still_waiting_on() {
        let mut app = jump_board();
        app.apply_sessions(vec![session_ts("A", "r", Some("main"), "/tmp/a", 100)]);
        assert_eq!(app.selected.as_deref(), Some("A"));
        assert!(
            app.fork_jump.is_some(),
            "F is not in the store yet: the pair waits"
        );

        reload_with_fork(&mut app);
        assert_eq!(app.selected.as_deref(), Some("F"));
        assert!(app.fork_jump.is_none());
    }

    /// Moved to another row before `F` appeared: the user's place wins, and the pair
    /// is forgotten so a later reload cannot yank the cursor.
    #[test]
    fn the_cursor_stays_where_the_user_moved_it() {
        let mut app = jump_board();
        app.apply_sessions(vec![
            session_ts("A", "r", Some("main"), "/tmp/a", 100),
            session_ts("B", "r", Some("main"), "/tmp/b", 50),
        ]);
        app.set_selected(Some("B".to_string()));
        reload_with_fork(&mut app);
        assert_eq!(app.selected.as_deref(), Some("B"));
        assert!(app.fork_jump.is_none());
        app.set_selected(Some("A".to_string()));
        reload_with_fork(&mut app);
        assert_eq!(
            app.selected.as_deref(),
            Some("A"),
            "forgotten, not deferred"
        );
    }

    /// A fork that is not a visible row (here hidden) leaves the cursor on `A`, not
    /// on whichever neighbour sits where `F` would have been.
    #[test]
    fn a_filtered_out_fork_leaves_the_cursor_on_the_original() {
        let state = unique_temp_dir("jump-hidden-fork-state");
        let mut app = jump_board();
        app.set_state_dir(state.clone());
        crate::hidden::seed_hidden(&state, &["F"]);
        // `B` is newer than `A`, so it heads the list: a jump that fell back to a
        // position would land there.
        app.apply_sessions(vec![
            session_ts("A", "r", Some("main"), "/tmp/a", 100),
            session_ts("B", "r", Some("main"), "/tmp/b", 200),
            session_ts("F", "r", Some("main"), "/tmp/a", 300),
        ]);
        assert_eq!(app.selected.as_deref(), Some("A"));
        assert!(
            app.fork_jump.is_none(),
            "forgotten whether or not it jumped"
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A failed fork voids its pair; another fork's pair is untouched.
    #[test]
    fn a_failed_fork_forgets_only_its_own_pair() {
        let mut app = jump_board();
        app.forget_fork_jump("other");
        assert!(app.fork_jump.is_some());
        app.forget_fork_jump("F");
        assert!(app.fork_jump.is_none());
        reload_with_fork(&mut app);
        assert_eq!(app.selected.as_deref(), Some("A"));
    }

    /// `F` as the fork box's `Enter` writes it: `A`'s root (the copied prefix) and a
    /// `fork: ` name, so `A` keeps the head and `F` arrives FOLDED beneath it.
    fn named_fork_of_a(label: &str) -> Session {
        let mut fork = session_fork("F", "/tmp/a", "root-a", 300);
        fork.custom_title = Some("fork: try it".to_string());
        fork.label = label.to_string();
        fork
    }

    /// `A`, the origin of [`named_fork_of_a`], older than its fork.
    fn origin_a(label: &str) -> Session {
        let mut origin = session_fork("A", "/tmp/a", "root-a", 100);
        origin.label = label.to_string();
        origin
    }

    /// The fork lands under the origin it was made from, in a lineage the user
    /// had FOLDED: the jump opens that lineage and selects the fork, and the
    /// lineage sits where the fork sorts.
    #[test]
    fn the_jump_expands_a_folded_fork_and_selects_it() {
        let mut app = app_all(vec![origin_a("shared")]);
        app.fold_every_lineage();
        app.set_selected(Some("A".to_string()));
        app.set_fork_jump("A".to_string(), "F".to_string());

        app.apply_sessions(vec![
            origin_a("shared"),
            session_fork("B", "/tmp/b", "root-b", 200),
            named_fork_of_a("shared"),
        ]);

        assert_eq!(app.selected.as_deref(), Some("F"));
        assert_eq!(visible_ids(&app), vec!["A", "F", "B"]);
        assert!(app.fork_jump.is_none());
    }

    /// The default: the lineage is open, so the fork is already drawn beneath its
    /// origin when it lands, and the jump selects it with no fold to undo.
    #[test]
    fn the_jump_selects_a_fork_already_open_under_its_origin() {
        let mut app = app_all(vec![origin_a("shared")]);
        app.set_selected(Some("A".to_string()));
        app.set_fork_jump("A".to_string(), "F".to_string());

        app.apply_sessions(vec![
            origin_a("shared"),
            session_fork("B", "/tmp/b", "root-b", 200),
            named_fork_of_a("shared"),
        ]);

        assert_eq!(app.selected.as_deref(), Some("F"));
        assert_eq!(visible_ids(&app), vec!["A", "F", "B"]);
        assert!(
            app.folded_lineages.is_empty(),
            "nothing was folded or opened"
        );
        assert!(app.fork_jump.is_none());
    }

    /// A fork the QUERY filters out is not folded, so nothing can reveal it: the
    /// cursor stays on the origin — not on `B`, the row heading the list — and the
    /// origin's lineage, which the user folded, is not left open behind their
    /// back. (`reveal_hidden` opens it to look for the fork and must put the fold
    /// back when the fork is still missing.)
    #[test]
    fn a_fork_filtered_out_by_the_query_leaves_the_cursor_and_the_fold_alone() {
        let neighbour = || {
            let mut b = session_fork("B", "/tmp/b", "root-b", 200);
            b.label = "alpha neighbour".to_string();
            b
        };
        let mut app = app_all(vec![origin_a("alpha origin"), neighbour()]);
        app.fold_every_lineage();
        let folded_before = app.folded_lineages.clone();
        assert!(!folded_before.is_empty(), "premise: the lineage is folded");
        app.push_query_str("alpha");
        app.set_selected(Some("A".to_string()));
        app.set_fork_jump("A".to_string(), "F".to_string());

        app.apply_sessions(vec![
            origin_a("alpha origin"),
            neighbour(),
            named_fork_of_a("beta fork"),
        ]);

        assert_eq!(app.selected.as_deref(), Some("A"));
        assert_eq!(visible_ids(&app), vec!["B", "A"]);
        assert_eq!(
            app.folded_lineages, folded_before,
            "the user's fold stands: no lineage was opened behind their back"
        );
        assert!(app.fork_jump.is_none());
    }

    /// The fork box's picker says whose model it picks, and its default is the
    /// session's own like a reply's.
    #[test]
    fn the_fork_boxs_picker_names_the_fork_and_defaults_like_a_reply() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        app.open_compose(
            super::super::compose::ComposeState::new_fork("s".to_string()),
            None,
        );
        app.open_model_picker();
        assert_eq!(
            app.modal.take().expect("open").message,
            MODEL_PICKER_FORK_MESSAGE
        );
        assert!(MODEL_PICKER_FORK_MESSAGE.chars().count() <= 60);
        assert_eq!(
            app.compose_default(),
            Some(ComposeDefault::NoSessionModel),
            "a fork restores the session's model like a reply: none on record here"
        );
    }

    /// Opens one keyboard owner on the jump's origin `A`.
    type OpenOwner = fn(&mut App);

    /// The ways to open `owner` on `A`, each named so a failure says which one
    /// leaked. The exhaustive `match` is what makes a new [`KeyboardOwner`] fail to
    /// compile here until it has an opener; [`KeyboardOwner::PRECEDENCE`], which the
    /// owner tests iterate, is generated from the same variant list.
    fn openers(owner: KeyboardOwner) -> Vec<(&'static str, OpenOwner)> {
        use super::super::compose::ComposeState;
        match owner {
            KeyboardOwner::Modal => vec![
                ("Attach/Fork/Cancel choice", |app| {
                    app.open_live_choice("A".to_string());
                }),
                ("model picker over a fork box", |app| {
                    app.open_compose(ComposeState::new_fork("A".to_string()), None);
                    app.open_model_picker();
                }),
            ],
            KeyboardOwner::KeyMap => vec![("key-map modal", |app| app.toggle_key_map())],
            KeyboardOwner::Chord => vec![("Ctrl-X chord", |app| app.pending_chord = true)],
            KeyboardOwner::StopConfirm => vec![("stop confirm", |app| {
                app.open_stop_confirm("A".to_string(), "job-a".to_string(), None);
            })],
            KeyboardOwner::InterruptConfirm => vec![("interrupt confirm", |app| {
                app.open_interrupt_confirm(
                    "A".to_string(),
                    InterruptRoute::Job {
                        job_id: "job-a".to_string(),
                    },
                );
            })],
            KeyboardOwner::Compose => vec![
                ("reply box", |app| {
                    app.open_compose(ComposeState::new_reply("A".to_string(), None), None);
                }),
                ("fork box", |app| {
                    app.open_compose(ComposeState::new_fork("A".to_string()), None);
                }),
            ],
        }
    }

    /// Closes `owner`; exhaustive for the same reason as [`openers`].
    fn close(app: &mut App, owner: KeyboardOwner) {
        match owner {
            KeyboardOwner::Modal => app.close_modal(),
            KeyboardOwner::KeyMap => {
                if app.show_key_map {
                    app.toggle_key_map();
                }
            }
            KeyboardOwner::Chord => app.pending_chord = false,
            KeyboardOwner::StopConfirm => app.stop_confirm_cancel(),
            KeyboardOwner::InterruptConfirm => app.interrupt_confirm_cancel(),
            KeyboardOwner::Compose => app.close_compose(),
        }
    }

    /// Every opener of every owner, paired with the owner it opens.
    fn every_opener() -> Vec<(KeyboardOwner, &'static str, OpenOwner)> {
        KeyboardOwner::PRECEDENCE
            .iter()
            .flat_map(|&owner| {
                openers(owner)
                    .into_iter()
                    .map(move |(name, open)| (owner, name, open))
            })
            .collect()
    }

    /// Each opener makes its own variant the owner `update::dispatch` routes the
    /// next key to, and the bare board has none.
    #[test]
    fn keyboard_owner_names_each_owner_it_is_opened_as() {
        let bare = jump_board();
        assert_eq!(bare.keyboard_owner(), None, "the bare board owns nothing");
        assert!(!bare.keyboard_owned());
        for (owner, name, open) in every_opener() {
            let mut app = jump_board();
            open(&mut app);
            assert_eq!(app.keyboard_owner(), Some(owner), "{name}");
            assert!(app.keyboard_owned(), "{name}");
        }
    }

    /// The fork lands while something owns the keyboard on the origin: the cursor
    /// stays on `A` and the pair is SPENT, so closing the owner and reloading again
    /// cannot fire a stale jump.
    #[test]
    fn the_jump_is_dropped_while_anything_owns_the_keyboard() {
        let mut jumped = Vec::new();
        for (_, name, open) in every_opener() {
            let mut app = jump_board();
            open(&mut app);
            reload_with_fork(&mut app);
            if app.selected.as_deref() != Some("A") {
                jumped.push(name);
            }
            assert!(app.fork_jump.is_none(), "{name}: the pair is spent");

            for &owner in KeyboardOwner::PRECEDENCE {
                close(&mut app, owner);
            }
            assert_eq!(app.keyboard_owner(), None, "{name}: premise, all closed");
            reload_with_fork(&mut app);
            assert!(
                app.selected.as_deref() == Some("A") || jumped.contains(&name),
                "{name}: dropped, not held for the owner to close"
            );
        }
        assert!(
            jumped.is_empty(),
            "the cursor jumped under these owners: {jumped:?}"
        );
    }

    /// The key-map modal owns the keyboard, so it gates the mouse like every
    /// modal, and closing resets its scroll.
    #[test]
    fn key_map_modal_gates_the_mouse_and_resets_scroll_on_close() {
        let mut app = app_all(vec![session("s", "r", Some("main"), "/tmp/s")]);
        assert!(!app.show_key_map, "off by default");

        app.toggle_key_map();
        assert!(app.show_key_map);
        assert!(app.preview_pointer_blocked(), "the modal gates the pointer");

        app.scroll_key_map(5);
        app.scroll_key_map(-2);
        assert_eq!(app.key_map_scroll, 3);
        app.scroll_key_map(-100);
        assert_eq!(app.key_map_scroll, 0, "saturates at the top");
        app.scroll_key_map(4);

        app.toggle_key_map();
        assert!(!app.show_key_map);
        assert_eq!(app.key_map_scroll, 0, "closing forgets the scroll");
        assert!(!app.preview_pointer_blocked());
    }
}
