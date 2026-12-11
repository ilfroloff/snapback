# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.17.0](https://github.com/ilfroloff/snapback/compare/v0.16.0...v0.17.0) - 2026-12-11

### Added

- open a clicked file link in the IDE snapback runs inside
- list the rows a query covers most first in the pick list
- open every fork lineage by default on the board
- show what a needs-input agent is waiting for
- list every Ctrl key on the help row and drop the last ones to fit
- find text in the previewed transcript with Ctrl-F
- move fork to Ctrl-X f and the lineage fold to Ctrl-X z

### Fixed

- mark a session whose turn died on an API error
- refuse deleting a session whose agent reads working beside idle
- *(tui)* keep the move picker's main row right in submodules and show label ends
- keep a preview drag inside the table cell it started in

## [0.16.0](https://github.com/ilfroloff/snapback/compare/v0.15.0...v0.16.0) - 2026-11-18

### Added

- carry a session's last recorded effort into replies and fork runs
- rank agents with files by match tier in a top-level @ list
- match word starts in / command and @ agent names too
- label each / pick-list row as a skill, command or built-in

### Other

- re-record the demo for v0.15.0 with a failed subagent and the step
- pitch subagents and fork/move on the website and README

## [0.15.0](https://github.com/ilfroloff/snapback/compare/v0.14.0...v0.15.0) - 2026-11-05

### Added

- step between running subagents with the up and down arrows
- trim the busy help bar and add a modal full key-map table
- match word starts in the @ pick list

### Fixed

- stop the subagent view's arrows acting on a view that is not drawn
- size the compose box limit by what one claude argument can be
- keep forks of a compacted session under the session they came from
- show which subagents failed in the preview
- show a subagent that died on an API error as failed
- stop treating a session as open when its claude process is gone

### Other

- re-record the demo GIF with a working agent's subagents

## [0.14.0](https://github.com/ilfroloff/snapback/compare/v0.13.0...v0.14.0) - 2026-10-16

### Added

- read an age of a day or more in whole days
- head the preview with the selected session's state
- show a session's subagents in the preview and follow them live
- match the compose pick list by parts and highlight the hits

### Fixed

- *(tui)* copy preview selections as written and stop wrap crashes
- keep hides made in parallel snapback windows

### Other

- *(tui/view)* draw every list overlay through one scrolling box
- re-record the demo GIF with the pick list, fork box and move

## [0.13.0](https://github.com/ilfroloff/snapback/compare/v0.12.0...v0.13.0) - 2026-10-09

### Added

- fork a session from a compose box without leaving the board
- make hide, delete and move lineage-aware by board position
- move a session to another worktree without leaving the board
- *(tui)* match the @ pick list against the full file path
- *(website)* add Astro landing page and GitHub Pages deploy workflow

### Fixed

- *(tui)* keep the pinned turn marker in the preview during a quick reply

### Other

- add a Coveralls coverage badge to the README
- report line coverage to Coveralls on every push to main
- align the crate and npm taglines with the repositioned pitch
- add SEO metadata and social sharing cards
- align the README with the repositioned pitch
- reposition the landing page around the hidden-session pitch
- keep the website and key docs current as features change
- split the README into a quick-look page and a user guide
- describe snapback as a live board for sessions and agents
- add a re-recordable synthetic demo GIF
- *(readme)* add centered project logo

## [0.12.0](https://github.com/ilfroloff/snapback/compare/v0.11.0...v0.12.0) - 2026-10-02

### Added

- match the compose pick list anywhere in a name or description
- pick / commands and @ mentions from a list in both compose boxes
- keep transcript mouse actions and scroll keys live during a quick reply
- let the arrow keys move the cursor in the search query

### Fixed

- clear the search query on Esc before quitting the board

### Other

- *(search)* expose the filter's membership question for any string

## [0.11.0](https://github.com/ilfroloff/snapback/compare/v0.10.0...v0.11.0) - 2026-09-30

### Added

- keep selecting while a held drag scrolls past the preview edge
- select a word in the preview with a double-click
- select and copy preview text with a mouse drag
- step the pane layout with Shift-arrows instead of a preview toggle
- make preview links stand out from the text around them
- pick the model for each reply or draft and see who answered
- pin the turn you are reading above the preview transcript
- *(store/preview)* dim an opened fold node's body so it recedes

### Fixed

- stop treating injected context as something you typed
- open only the web link a preview click actually lands on

## [0.10.0](https://github.com/ilfroloff/snapback/compare/v0.9.0...v0.10.0) - 2026-09-26

### Added

- fold a subagent's hand-back into one line a click opens
- let Ctrl-K end a live session with a SIGTERM to its process
- *(tui)* copy the selected session's full ID with Ctrl-X y

### Fixed

- let Ctrl-R reply to other sessions while a reply is in flight
- *(tui/update)* keep the preview's first content column clickable
- keep a quick reply tracked until it actually finishes
- mark a session whose background task failed until you write in it
- stop the board from hiding two silent agent downgrades

### Other

- *(tui/update)* drop a seam assertion that could no longer fail
- complete the overlay_active gated-action enumeration
- cover a banner row carrying both the age and a failed task
- align the delete-guard rationale and CLI reference with evidence

## [0.9.0](https://github.com/ilfroloff/snapback/compare/v0.8.2...v0.9.0) - 2026-09-23

### Added

- delete a whole search term per press, not one character
- add Ctrl-T/Ctrl-E as preview top/bottom shortcuts

### Fixed

- *(tui)* delete one search term per press on a very long query
- keep a long search query and its caret on screen
- stop a typed search term from quitting the board

### Other

- record the search row's render ceiling and the Alt-key trade-off
- close the key-doc sync rule's own gap in its surface list

## [0.8.2](https://github.com/ilfroloff/snapback/compare/v0.8.1...v0.8.2) - 2026-09-18

### Fixed

- keep a mouse wheel from moving the list out from under a draft
- *(store/preview)* separate wrapped table rows with a rule
- *(store/preview)* stop the preview from cutting GFM table cells

### Other

- stop tracking IDE-local project settings

## [0.8.1](https://github.com/ilfroloff/snapback/compare/v0.8.0...v0.8.1) - 2026-08-29

### Fixed

- stop the preview from cutting a long transcript short

### Other

- *(tui)* widen the preview scroll offset past a 16-bit ceiling
- cut the per-keystroke cost of marking search hits in the preview

## [0.8.0](https://github.com/ilfroloff/snapback/compare/v0.7.0...v0.8.0) - 2026-08-19

### Added

- mark and scroll to search hits inside the previewed transcript

### Fixed

- stop a two-word content query from matching half the board
- make the row-label highlight agree with the search filter
- *(store/parse)* let content search reach a session's recent work

## [0.7.0](https://github.com/ilfroloff/snapback/compare/v0.6.1...v0.7.0) - 2026-08-11

### Added

- reload only the transcripts that changed, with a forced rescan key
- add a project scope spanning the launch repo's worktrees

### Fixed

- bound the background threads and restore non-UTF-8 discovery
- stop the watcher and the agents poll from burning idle CPU
- count the project's conversations, not every session file

### Other

- correct the agent guide against the code it describes

## [0.6.1](https://github.com/ilfroloff/snapback/compare/v0.6.0...v0.6.1) - 2026-08-03

### Fixed

- stop release-plz scoring internal renames as downstream breaks
- unify status-line ownership and bound transient confirmations
- gate a hard delete on a writer, not on claude knowing the session

### Other

- adopt a shared wtp worktree layout
- *(cargo)* allow uninstalling the locally installed binaries

## [0.6.0](https://github.com/ilfroloff/snapback/compare/v0.5.0...v0.6.0) - 2026-07-28

### Added

- reply to, stop, and start agents without leaving the board

## [0.5.0](https://github.com/ilfroloff/snapback/compare/v0.4.0...v0.5.0) - 2026-07-24

### Added

- mark an interrupted background agent with a steady badge

### Other

- publish to npm via trusted publishing (OIDC), dropping the token

## [0.4.0](https://github.com/ilfroloff/snapback/compare/v0.3.0...v0.4.0) - 2026-07-23

### Added

- hide and delete sessions from the board
- install snapback with npx or bunx, without a Rust toolchain

## [0.3.0](https://github.com/ilfroloff/snapback/compare/v0.2.1...v0.3.0) - 2026-07-21

### Added

- make "needs input" read clearly on the board list row
- show the agent that produced each turn in the preview

### Other

- drop the deprecated agent-guide changelog section

## [0.2.1](https://github.com/ilfroloff/snapback/compare/v0.2.0...v0.2.1) - 2026-07-20

### Other

- answer per-keystroke search with membership, not nucleo ranking

## [0.2.0](https://github.com/ilfroloff/snapback/compare/v0.1.0...v0.2.0) - 2026-07-16

### Added

- fold background-fork lineages behind one expandable row
- make a live session's state legible at a glance

### Other

- *(agents)* make the shell-out's exit-status decision testable

## [0.1.0](https://github.com/ilfroloff/snapback/releases/tag/v0.1.0) - 2026-07-16

### Added

- *(tui/view)* distinguish dev builds in the header version label
- pick an agent when starting a new session
- add snapback TUI for browsing and resuming Claude Code sessions

### Fixed

- *(tui)* restore the terminal to a known-good state on child return

### Other

- require an explicit release token and narrow the built-in one
- run only on pull requests for any branch
- restructure the README to lead with the user problem
- automate versioning and releases with release-plz
- gate formatting, lint, and tests on a pinned toolchain
- add cargo aliases for local run, install, and release
- Initial commit
