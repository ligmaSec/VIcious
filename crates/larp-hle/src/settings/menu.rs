//! The settings menu over the game: toggled with F10, driven by a pad's
//! d-pad or left stick, A and B and the shoulders, or by the keyboard's
//! arrows or W, A, S and D, Enter or Space, Escape, Tab and the page keys
//! (`crate::modules::gameinput` gives the buttons held at each of its
//! polls). While it is open, and
//! until everything is let go after it closes, the title is given no pad
//! or keyboard input. Drawn by `larp_gpu::overlay`, every page at the
//! one size. Its last page ends the run: it quits the game cleanly, as
//! closing its window does (which a window manager's close cannot reach
//! when the game runs inside gamescope), or restarts it: as it is, with
//! what the menu changed since the start put back, or in the launcher's
//! safe mode; it lists what each restart changes.

use std::time::{Duration, Instant};

use larp_game::settings::{Page, Target, When};
use larp_gpu::overlay::{self, Badge, Band, Panel, Row, Span, Tone};

use crate::modules::gameinput::{bindings, menuhook};

use super::{Opt, Pick, QUEUED, State, file, save, state};

/// The menu's actions, as bits of what is held.
pub const UP: u32 = 1;
pub const DOWN: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;
pub const CONFIRM: u32 = 0x10;
pub const BACK: u32 = 0x20;
pub const PREV_PAGE: u32 = 0x40;
pub const NEXT_PAGE: u32 = 0x80;
pub const TOGGLE: u32 = 0x100;

const DIRECTIONS: u32 = UP | DOWN | LEFT | RIGHT;
/// A direction held repeats after this, then this often.
const REPEAT_AFTER: Duration = Duration::from_millis(350);
const REPEAT_EVERY: Duration = Duration::from_millis(90);

const COLUMNS: u16 = 76;
/// Options shown at once; the list scrolls past them.
const VISIBLE: usize = 14;
const LABEL_AT: u16 = 2;
const VALUE_AT: u16 = 34;
const WHEN_AT: u16 = 60;
/// Rows of the selected option's description.
const ABOUT_ROWS: usize = 3;
/// Rows of when its change takes effect.
const EFFECT_ROWS: usize = 2;

#[derive(Default)]
pub(super) struct Menu {
    open: bool,
    page: usize,
    /// Per page: the option the cursor is on and the first one shown.
    cursor: [usize; PAGE_COUNT],
    top: [usize; PAGE_COUNT],
    /// On the bindings page: the row and the control waiting for a key.
    bind_cursor: usize,
    bind_capture: Option<usize>,
    bind_last: Vec<u8>,
    /// The reset row asked for a second Enter.
    bind_reset_armed: bool,
    /// On the last page: the row, and whether it asked for a second Enter.
    exit_cursor: usize,
    exit_armed: bool,
    /// While a value is being chosen: its index in the option's picks
    /// (0 the default).
    edit: Option<usize>,
    /// What was held at the last poll.
    held: u32,
    /// The direction repeating and when it repeats next.
    repeat: Option<(u32, Instant)>,
    /// Closed, and the title gets nothing until all is let go.
    swallow: bool,
    /// A line for the next panel (a refused change).
    note: Option<String>,
}

const PAGE_COUNT: usize = 7;
/// The menu's pages: the settings file's, then the page that restarts or
/// quits the game (`None`).
const PAGES: [Option<Page>; PAGE_COUNT] = [
    Some(Page::Picture),
    Some(Page::Controls),
    Some(Page::Bindings),
    Some(Page::Dlc),
    Some(Page::Untested),
    Some(Page::Hud),
    None,
];
const PAGE_NAMES: [&str; PAGE_COUNT] =
    ["Picture", "Controls", "Keys", "DLC", "Untested", "HUD", "Restart/Quit"];
const TAB_START_COLUMN: u16 = 16;
/// A page's rows, whatever it shows: the title, a line about the page, the
/// list and the lines about the row the cursor is on, with their rules, and
/// the keys. The settings pages fill them all.
const PANEL_ROWS: usize = 3 + VISIBLE + 1 + ABOUT_ROWS + EFFECT_ROWS + 1 + 2;

/// The last page's rows: the three restarts, then the quit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// Restart as the game stands: what the menu changed stays.
    Keep,
    /// Restart as this run started: what the menu changed since is put
    /// back.
    AsStarted,
    /// Restart in the launcher's safe mode.
    Safe,
    Quit,
}

const EXITS: [Exit; 4] = [Exit::Keep, Exit::AsStarted, Exit::Safe, Exit::Quit];

impl Exit {
    fn label(self) -> &'static str {
        match self {
            Exit::Keep => "Restart",
            Exit::AsStarted => "Restart as started",
            Exit::Safe => "Restart in safe mode",
            Exit::Quit => "Quit game",
        }
    }

    fn about(self) -> &'static str {
        match self {
            Exit::Keep => {
                "Ends the game as closing its window does and starts it again with the same launch \
                 options. What this menu changed stays, and a change that waits for the next start \
                 takes effect."
            }
            Exit::AsStarted => {
                "Puts settings.ini and bindings.ini back as they were when this run started, then \
                 restarts with the same launch options: every change made in this menu since then \
                 is discarded."
            }
            Exit::Safe => {
                "Restarts with the launcher's defaults: options.ini (but for the game's and \
                 Proton's paths and the licences), option variables of the environment and \
                 settings.ini are not used. No file is changed."
            }
            Exit::Quit => {
                "Ends the game the way closing its window does: the title is suspended as the \
                 console suspends it, then the game closes. Use this inside gamescope, where \
                 closing the window ends gamescope instead of the game."
            }
        }
    }
}

/// One line of the restart page's list: an option and the values it goes
/// from and to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    /// The menu page's name, or `Launcher`.
    group: &'static str,
    label: String,
    from: String,
    to: String,
    /// Not in effect in this run: it waits for the next start.
    waits: bool,
    /// Saved to `settings.ini`, but neither active immediately nor awaiting a restart
    /// (for example an unavailable hook or a setting waiting for the map to reopen).
    saved_only: bool,
}

/// The colours of a value gained and of one lost.
const GAINED: Tone = Tone::Rgb([112, 224, 136]);
const LOST: Tone = Tone::Rgb([242, 112, 112]);
/// Lines of the restart page's list shown at once.
const LIST_ROWS: usize = VISIBLE - EXITS.len() - 2;
// The list keeps a line for "and N more".
const _: () = assert!(LIST_ROWS >= 4);
/// Where a list line's page, option and values start.
const GROUP_AT: u16 = 4;
const OPTION_AT: u16 = 14;
const CHANGE_AT: u16 = 40;

/// The options of page `page`, by index into the state's: not one of
/// another maker's cards alone (`super::shown`).
fn on_page(s: &State, page: usize) -> Vec<usize> {
    let slots = if PAGES[page] == Some(Page::Hud) {
        s.opts.iter().find(|o| o.def.target == Target::HudCycleCount)
            .and_then(|o| o.wanted.map(|i| o.def.choices[i].value as u8)).unwrap_or(8)
    } else {
        0
    };
    (0..s.opts.len())
        .filter(|&i| Some(s.opts[i].def.page) == PAGES[page] && super::shown(s.opts[i].def))
        .filter(|&i| !matches!(s.opts[i].def.target, Target::HudSlot(n) if n >= slots))
        .collect()
}

/// The picks the menu offers for option `o`, in its order: the default,
/// then each choice this card is offered (`super::choice_shown`).
fn picks(o: &Opt) -> Vec<Pick> {
    // All slots have the same menu order. Their individual default occupies
    // its normal position in the list instead of appearing a second time.
    if let Target::HudSlot(slot) = o.def.target {
        return (0..o.def.choices.len()).map(|i| (i != slot as usize).then_some(i)).collect();
    }
    if o.def.target == Target::HudCycleCount {
        return (0..o.def.choices.len()).map(Some).chain([None]).collect();
    }
    std::iter::once(None)
        .chain((0..o.def.choices.len()).filter(|&i| super::choice_shown(o.def, i)).map(Some))
        .collect()
}

/// The pick at place `e` of the editor of option `o`: its picks, after its
/// custom value where it has one (`None` there: the custom value stays).
fn pick_at(o: &Opt, e: usize) -> Option<Pick> {
    let e = if o.custom_wanted.is_some() { e.checked_sub(1)? } else { e };
    picks(o).get(e).copied()
}

/// The menu's share of a poll of the input: `held`, the actions held now,
/// whether anything at all is pressed, and the physical keys/mouse buttons
/// currently down (for key rebinding capture). True if the title is to get no
/// input from this poll.
pub fn input(held: u32, anything: bool, raw: &[u8]) -> bool {
    let mut guard = state();
    let Some(s) = guard.as_mut() else {
        return false;
    };
    let pressed = held & !s.menu.held;
    s.menu.held = held;
    if pressed & TOGGLE != 0 {
        if s.menu.open {
            close(s);
        } else {
            s.menu.open = true;
            // Opened before the title's first settings apply: other makers'
            // features are set aside first where the card is known.
            super::gate(s);
            if s.launch.bindings.is_none()
                && let Some(text) = bindings::file_text()
            {
                let keys = bindings::menu_controls().into_iter().map(|c| (c.label, c.keys)).collect();
                s.launch.bindings = Some((text, keys));
            }
            super::MENU_OPEN.store(true, std::sync::atomic::Ordering::Relaxed);
            super::MENU_SUPPRESSED.store(true, std::sync::atomic::Ordering::Relaxed);
            s.menu.swallow = false;
            show(s);
        }
        return true;
    }
    if !s.menu.open {
        if s.menu.swallow && anything {
            return true;
        }
        s.menu.swallow = false;
        super::MENU_SUPPRESSED.store(false, std::sync::atomic::Ordering::Relaxed);
        return false;
    }
    if PAGES[s.menu.page] == Some(Page::Bindings) {
        if let Some(at) = s.menu.bind_capture {
            if pressed & BACK != 0 {
                s.menu.bind_capture = None;
                s.menu.note = Some("Binding cancelled.".to_owned());
                show(s);
            } else if let Some(&vk) = raw
                .iter()
                .find(|&&vk| vk != 0x1B && vk != 0x79 && !s.menu.bind_last.contains(&vk))
            {
                let controls = bindings::menu_controls();
                let label = controls.get(at).map_or("control", |c| c.label);
                s.menu.bind_capture = None;
                s.menu.note = Some(match controls.get(at).map(|c| c.name) {
                    Some(name) => match bindings::set_key(name, vk) {
                        Ok(()) => format!("{label} bound."),
                        Err(e) => format!("{label} not bound: {e}"),
                    },
                    None => "No control to bind.".to_owned(),
                });
                show(s);
            }
            s.menu.bind_last = raw.to_vec();
            return true;
        }
        s.menu.bind_last = raw.to_vec();
    }
    let now = Instant::now();
    let mut act = pressed;
    match s.menu.repeat {
        _ if pressed & DIRECTIONS != 0 => {
            let d = pressed & DIRECTIONS;
            s.menu.repeat = Some((d & d.wrapping_neg(), now + REPEAT_AFTER));
        }
        Some((d, _)) if held & d == 0 => s.menu.repeat = None,
        Some((d, at)) if now >= at => {
            act |= d;
            s.menu.repeat = Some((d, now + REPEAT_EVERY));
        }
        _ => {}
    }
    if act != 0 {
        let was_capture = s.menu.bind_capture;
        act_on(s, act);
        if s.menu.open && was_capture.is_none() && s.menu.bind_capture.is_some() {
            // The Enter/A that started capture must not immediately bind.
            s.menu.bind_last = raw.to_vec();
        }
        if s.menu.open {
            show(s);
        }
    }
    true
}

fn close(s: &mut State) {
    s.menu.open = false;
    super::MENU_OPEN.store(false, std::sync::atomic::Ordering::Relaxed);
    crate::modules::gameinput::mouse::clear_wheel();
    s.menu.edit = None;
    s.menu.repeat = None;
    s.menu.note = None;
    s.menu.bind_capture = None;
    s.menu.bind_last.clear();
    s.menu.bind_reset_armed = false;
    s.menu.exit_armed = false;
    s.menu.swallow = true;
    overlay::hide();
}

fn act_on(s: &mut State, act: u32) {
    let page = s.menu.page;
    if PAGES[page].is_none() {
        act_on_exit(s, act);
        return;
    }
    if PAGES[page] == Some(Page::Bindings) {
        let list = bindings::menu_controls();
        if list.is_empty() {
            return;
        }
        let reset = list.len();
        let at = s.menu.bind_cursor.min(reset);
        s.menu.note = None;
        if act & UP != 0 {
            s.menu.bind_cursor = (at + reset) % (reset + 1);
            s.menu.bind_reset_armed = false;
        } else if act & DOWN != 0 {
            s.menu.bind_cursor = (at + 1) % (reset + 1);
            s.menu.bind_reset_armed = false;
        } else if act & (LEFT | PREV_PAGE) != 0 {
            s.menu.page = (page + PAGES.len() - 1) % PAGES.len();
            s.menu.bind_reset_armed = false;
        } else if act & (RIGHT | NEXT_PAGE) != 0 {
            s.menu.page = (page + 1) % PAGES.len();
            s.menu.bind_reset_armed = false;
        } else if act & CONFIRM != 0 {
            if at == reset {
                if s.menu.bind_reset_armed {
                    s.menu.bind_reset_armed = false;
                    s.menu.note = Some(match bindings::reset_to_defaults() {
                        Ok(()) => "Bindings reset to their defaults.".to_owned(),
                        Err(e) => format!("Bindings not reset: {e}"),
                    });
                } else {
                    s.menu.bind_reset_armed = true;
                    s.menu.note = Some(
                        "Press Enter again to reset all bindings to their defaults.".to_owned(),
                    );
                }
            } else {
                s.menu.bind_reset_armed = false;
                s.menu.bind_capture = Some(at);
                s.menu.note = Some(format!("Press a key or mouse button for {}.", list[at].label));
            }
        } else if act & BACK != 0 {
            close(s);
            return;
        }
        sync_scroll_for_active_page(&mut s.menu);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let Some(&o) = list.get(at) else { return };
    s.menu.note = None;
    if let Some(e) = s.menu.edit {
        let has_custom = s.opts[o].custom_wanted.is_some();
        let n = picks(&s.opts[o]).len() + usize::from(has_custom);
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            // Slot 0 of an option with a custom value keeps it untouched; the
            // others replace it with `default` or a listed preset.
            if let Some(to) = pick_at(&s.opts[o], e) {
                change(s, o, to);
            }
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }
    if act & UP != 0 {
        s.menu.cursor[page] = (at + list.len() - 1) % list.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[page] = (at + 1) % list.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (page + PAGES.len() - 1) % PAGES.len();
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (page + 1) % PAGES.len();
    } else if act & CONFIRM != 0 {
        match s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
            Some(var) => {
                s.menu.note = Some(format!(
                    "Fixed by {var} in the environment: not changed here."
                ))
            }
            None => {
                let start = if s.opts[o].custom_wanted.is_some() {
                    0
                } else {
                    let picks = picks(&s.opts[o]);
                    // A value above what this run's generator makes starts
                    // at the most it offers (`super::capped`).
                    let capped = s.opts[o].wanted.is_some_and(|i| super::capped(s.opts[o].def, s.opts[o].def.choices[i].value).is_some());
                    picks.iter().position(|&p| p == s.opts[o].wanted).unwrap_or(if capped { picks.len() - 1 } else { 0 })
                };
                s.menu.edit = Some(start);
            }
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    sync_scroll_for_active_page(&mut s.menu);
}

/// The last page: Up and Down choose a restart or the quit, Enter asks for
/// a second Enter, which starts it.
fn act_on_exit(s: &mut State, act: u32) {
    let page = s.menu.page;
    let at = s.menu.exit_cursor.min(EXITS.len() - 1);
    s.menu.note = None;
    if act & UP != 0 {
        s.menu.exit_cursor = (at + EXITS.len() - 1) % EXITS.len();
        s.menu.exit_armed = false;
    } else if act & DOWN != 0 {
        s.menu.exit_cursor = (at + 1) % EXITS.len();
        s.menu.exit_armed = false;
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (page + PAGES.len() - 1) % PAGES.len();
        s.menu.exit_armed = false;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (page + 1) % PAGES.len();
        s.menu.exit_armed = false;
    } else if act & CONFIRM != 0 {
        if s.menu.exit_armed {
            leave(s, EXITS[at]);
            return;
        }
        s.menu.exit_armed = true;
        s.menu.note = Some(match EXITS[at] {
            Exit::Quit => "Press Enter again to quit the game.".to_owned(),
            kind => format!("Press Enter again: {}.", kind.label().to_lowercase()),
        });
    } else if act & BACK != 0 {
        if s.menu.exit_armed {
            s.menu.exit_armed = false;
        } else {
            close(s);
            return;
        }
    }
    sync_scroll_for_active_page(&mut s.menu);
}

/// What the menu changed since this run started, in the menu's order: an
/// option of the settings file by the file's value then and now, a control
/// by its keys.
fn changed(s: &State) -> Vec<Change> {
    let mut out = Vec::new();
    for (page, tab) in PAGES.iter().enumerate() {
        match tab {
            Some(Page::Bindings) => {
                let Some((_, then)) = &s.launch.bindings else { continue };
                let now = bindings::menu_controls();
                for (label, was) in then {
                    if let Some(control) = now.iter().find(|c| c.label == *label)
                        && control.keys != *was
                    {
                        out.push(Change {
                            group: PAGE_NAMES[page],
                            label: (*label).to_owned(),
                            from: was.clone(),
                            to: control.keys.clone(),
                            waits: false,
                            saved_only: false,
                        });
                    }
                }
            }
            Some(_) => {
                for o in on_page(s, page) {
                    let opt = &s.opts[o];
                    let Some((pick, custom)) = s.launch.wanted.get(o) else { continue };
                    let custom_now = opt.custom_wanted.as_ref().map(|c| c.0.as_str());
                    if *pick == opt.wanted && custom.as_deref() == custom_now {
                        continue;
                    }
                    let saved_only = matches!(
                        effective_timing(s, opt, opt.wanted),
                        Timing::MapUnavailable | Timing::MapReopen
                    );
                    out.push(Change {
                        group: PAGE_NAMES[page],
                        label: opt.def.label.to_owned(),
                        from: custom.clone().unwrap_or_else(|| opt.text(*pick)),
                        to: opt.wanted_text(),
                        waits: !saved_only && opt.differs_from_running(),
                        saved_only,
                    });
                }
            }
            None => {}
        }
    }
    out
}

/// What safe mode changes, in launcher order then menu order. Bindings stay in use.
fn custom(s: &State) -> Vec<Change> {
    let mut out: Vec<Change> = s
        .launch
        .launcher
        .iter()
        .map(|(name, value)| Change {
            group: "Launcher",
            label: name.clone(),
            from: value.clone(),
            to: "default".to_owned(),
            waits: false,
            saved_only: false,
        })
        .collect();
    for (page, tab) in PAGES.iter().enumerate() {
        if tab.is_none_or(|p| p == Page::Bindings) {
            continue;
        }
        for o in on_page(s, page) {
            let opt = &s.opts[o];
            let safe = super::safe_pick(opt.def);
            if opt.wanted == safe && opt.custom_wanted.is_none() {
                continue;
            }
            out.push(Change {
                group: PAGE_NAMES[page],
                label: opt.def.label.to_owned(),
                from: opt.wanted_text(),
                to: opt.text(safe),
                waits: false,
                saved_only: false,
            });
        }
    }
    out
}

/// What a restart does to the options: a heading, the lines under it, and
/// whether their values are gained (else lost).
fn restart_list(s: &State, kind: Exit) -> (String, Vec<Change>, bool) {
    let back = |lines: Vec<Change>| -> Vec<Change> {
        lines.into_iter().map(|c| Change { from: c.to, to: c.from, ..c }).collect()
    };
    match kind {
        Exit::Keep if s.launch.safe => {
            let lines = back(custom(s));
            let heading = if lines.is_empty() {
                "Leaves safe mode. Nothing is set beyond the defaults.".to_owned()
            } else {
                format!("Leaves safe mode. {} back in use:", lines.len())
            };
            (heading, lines, true)
        }
        Exit::Keep => {
            let lines = changed(s);
            let waiting = lines.iter().filter(|c| c.waits).count();
            let saved_only = lines.iter().filter(|c| c.saved_only).count();
            let heading = match (lines.len(), waiting, saved_only) {
                (0, _, _) => "Nothing was changed in this menu since the game started.".to_owned(),
                (n, 0, 0) => format!("{n} changed since the game started, in effect already:"),
                (n, 0, _) => format!("{n} changed since the game started, saved to settings.ini:"),
                (n, w, 0) if n == w => format!("{n} changed since the game started, taking effect with this restart:"),
                (n, w, _) => format!("{n} changed since the game started, {w} taking effect with this restart:"),
            };
            (heading, lines, true)
        }
        Exit::AsStarted => {
            let lines = back(changed(s));
            let heading = if lines.is_empty() {
                "Nothing was changed in this menu since the game started.".to_owned()
            } else {
                format!("{} changed since the game started, discarded:", lines.len())
            };
            (heading, lines, false)
        }
        Exit::Safe => {
            let lines = custom(s);
            let heading = if lines.is_empty() {
                "Nothing is set beyond the defaults.".to_owned()
            } else {
                format!("{} not used in safe mode:", lines.len())
            };
            (heading, lines, false)
        }
        Exit::Quit => ("No setting is changed.".to_owned(), Vec::new(), true),
    }
}

/// Puts the settings file and the bindings file back as this run found
/// them.
fn put_back(s: &State) -> Result<(), String> {
    if file::File::parse(&s.launch.text).text() != s.file.text() {
        save(&s.path, &s.launch.text).map_err(|e| format!("{}: {e}", s.path.display()))?;
    }
    if let Some((text, _)) = &s.launch.bindings
        && bindings::file_text().as_deref() != Some(text.as_str())
    {
        bindings::restore(text)?;
    }
    Ok(())
}

/// Starts `kind`. The quit ends the title the way closing its window does
/// (`lifecycle::end_title`: the title is suspended as the console suspends
/// it, then the process ends). For a restart the log gets what it changes,
/// the files are put back for one as the run started, and the title ends
/// the same way, to be started again.
fn leave(s: &mut State, kind: Exit) {
    if kind == Exit::Quit {
        println!("settings       menu: quit game");
        close(s);
        crate::modules::lifecycle::end_title("quit from the menu", Box::new(|| {}));
        return;
    }
    let (heading, lines, _) = restart_list(s, kind);
    println!("settings       menu: {} ({heading})", kind.label().to_lowercase());
    for c in &lines {
        println!("settings       menu:   {} / {}: {} -> {}", c.group, c.label, c.from, c.to);
    }
    // A run in safe mode restarted as it started stays in safe mode.
    let safe = match kind {
        Exit::Keep | Exit::Quit => false,
        Exit::AsStarted => s.launch.safe,
        Exit::Safe => true,
    };
    let result = crate::modules::lifecycle::restart(safe, || match kind {
        Exit::AsStarted => put_back(s),
        Exit::Keep | Exit::Safe | Exit::Quit => Ok(()),
    });
    match result {
        Ok(()) => close(s),
        Err(e) => {
            println!("settings       menu: not restarted ({e})");
            s.menu.exit_armed = false;
            s.menu.note = Some(format!("Not restarted: {e}"));
        }
    }
}

fn sync_scroll_for_active_page(menu: &mut Menu) {
    let page = menu.page;
    let at = match PAGES[page] {
        Some(Page::Bindings) => menu.bind_cursor,
        Some(_) => menu.cursor[page],
        None => 0,
    };
    keep_row_in_view(menu, page, at);
}

fn keep_row_in_view(menu: &mut Menu, page: usize, at: usize) {
    let top = &mut menu.top[page];
    if at < *top {
        *top = at;
    } else if at >= *top + VISIBLE {
        *top = at + 1 - VISIBLE;
    }
}

#[derive(Clone, Copy)]
enum Timing {
    When(When),
    MapReopen,
    MapUnavailable,
}

fn effective_timing(s: &State, opt: &Opt, pick: Pick) -> Timing {
    if opt.def.target == Target::MapUnzoom {
        if !menuhook::map_min_zoom_hooked() {
            return Timing::MapUnavailable;
        }
        if s.launch.safe {
            return Timing::When(When::Start("safe mode keeps the stock map zoom-out limit"));
        }
        if !menuhook::map_lifecycle_hooked() {
            return Timing::MapReopen;
        }
    }
    let when = opt.when_for(s.live, pick);
    if when == When::Reset
        && !s.compare_restart
        && larp_game::settings::needs_compare_restart_hook(opt.def.target)
    {
        return Timing::When(When::Start("no hook of the settings manager's restart check"));
    }
    Timing::When(when)
}

fn timing_badge(timing: Timing) -> Badge {
    match timing {
        Timing::When(w) => when_badge(w),
        Timing::MapReopen => BADGE_REOPEN,
        Timing::MapUnavailable => BADGE_UNAVAIL,
    }
}

fn timing_effect(timing: Timing) -> (String, Tone) {
    match timing {
        Timing::When(w) => (
            file::when(w),
            match w {
                When::Now => Tone::Now,
                When::Reset => Tone::Later,
                When::Start(_) => Tone::Fixed,
            },
        ),
        Timing::MapReopen => (
            "Takes effect next time the pause map opens (live refresh unavailable).".to_owned(),
            Tone::Later,
        ),
        Timing::MapUnavailable => (
            "Saved to settings.ini; inactive on this build.".to_owned(),
            Tone::Fixed,
        ),
    }
}

/// The file's value of option `o` becomes `to`: written to the file at
/// once, and given to the title at once or at the next start.
fn change(s: &mut State, o: usize, to: Pick) {
    let opt = &mut s.opts[o];
    if opt.wanted == to && opt.custom_wanted.is_none() {
        return;
    }
    let (was, def) = (opt.wanted_text(), opt.def);
    // The two DLC entries are file-only even if their declared timing is
    // ever changed to a live one: the title reads durable licences once,
    // at content start, and a live change would only confuse the run.
    let start_only = matches!(def.target, Target::DlcUltimateEdition | Target::DlcViceCityPack);
    // These choices only take effect from the saved file. If the write
    // fails, leave the old choice in the menu so the player can retry.
    let map_unavail = def.target == Target::MapUnzoom && !menuhook::map_min_zoom_hooked();
    let safe_map = s.launch.safe && def.target == Target::MapUnzoom;
    let file_only = start_only || map_unavail || safe_map || def.target == Target::ReflectionStability;
    let before = file_only.then(|| (opt.wanted, opt.custom_wanted.clone(), s.file.clone()));
    opt.wanted = to;
    opt.custom_wanted = None;
    let text = to.map_or("default", |i| def.choices[i].text);
    s.file.set(def.key, text, def.page);
    let saved = match save(&s.path, &s.file.text()) {
        Ok(()) => format!("written to {}", s.path.display()),
        Err(e) => {
            let saved = format!("not written to {} ({e})", s.path.display());
            if let Some((wanted, custom_wanted, file)) = before {
                s.opts[o].wanted = wanted;
                s.opts[o].custom_wanted = custom_wanted;
                s.file = file;
                println!(
                    "settings       menu: {} {was} -> {} not saved, {saved}; it stays {was}",
                    def.key,
                    s.opts[o].text(to)
                );
                s.menu.note = Some(format!("Not saved ({e}); {} stays {was}.", def.label));
                return;
            }
            saved
        }
    };
    let timing = if start_only {
        Timing::When(When::Start("the title asks for durable licences once, when its content starts"))
    } else {
        effective_timing(s, &s.opts[o], to)
    };
    let opt = &mut s.opts[o];
    let when = match timing {
        Timing::When(w @ (When::Now | When::Reset)) if !def.target.in_block() => {
            opt.running = to;
            opt.custom_running = None;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            if w == When::Now { "at once, by the layer" } else { "at the title's frame reset, which the layer asks for" }
                .to_owned()
        }
        Timing::MapReopen => {
            opt.running = to;
            opt.custom_running = None;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            "on next pause-map open (live refresh unavailable)".to_owned()
        }
        Timing::MapUnavailable => "saved (map zoom-out hook unavailable for this build)".to_owned(),
        Timing::When(w @ (When::Now | When::Reset)) => {
            opt.queued = Some(to);
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
            if w == When::Now { "at once" } else { "at once, by the title's frame reset" }.to_owned()
        }
        Timing::When(When::Start(why)) => format!("at the next start ({why})"),
    };
    println!(
        "settings       menu: {} {} -> {}, {when}; {saved}",
        def.key,
        was,
        opt.text(to)
    );
    // The title's own upscaler needs its TAA: one the run turned off by
    // default for DLSS or FSR comes back on at once.
    if def.target == Target::Upscaler && s.live && super::taa_back_on(&mut s.opts) {
        println!("settings       menu: taa back to the title's, at once: the title's own upscaler needs it");
    }
    s.menu.note =
        start_only.then(|| "Saved for next start; restart before loading a save with DLCs enabled.".to_owned());
}

/// Where the editor of option `o` is at place `e`: `3/4`, of as many
/// places as it cycles through ([`act_on`]: its picks, after its custom
/// value where it has one).
fn edit_step(o: &Opt, e: usize) -> String {
    format!("{}/{}", e + 1, picks(o).len() + usize::from(o.custom_wanted.is_some()))
}

/// The value of option `o` on its row: the file's, and where it is for the
/// next start only and this run keeps another (`super::restart_bound`),
/// `next start` after it, the value clipped to leave it room up to the
/// timing column.
fn value_text(o: &Opt) -> String {
    let next = o.differs_from_running()
        && super::restart_bound(o.def.target, o.wanted.map(|i| o.def.choices[i].value)).is_some();
    if next {
        const NEXT: &str = " (next start)";
        format!("{}{NEXT}", clip(&o.wanted_text(), usize::from(WHEN_AT - VALUE_AT) - NEXT.len()))
    } else {
        clip(&o.wanted_text(), 24)
    }
}

/// The rows under an option's description: `effect`, when its value
/// takes effect, on up to [`EFFECT_ROWS`] rows, then `state`, how it
/// stands, ending on the last row. A state longer than one row also takes
/// the rows the effect leaves free, and is cut short (`...`) only past
/// them: the overlay clips a row at the panel's edge. Each row's text, and
/// whether it is the state's.
fn effect_and_state(effect: &str, state: &str) -> Vec<(String, bool)> {
    let width = (COLUMNS - 2) as usize;
    let mut effect: Vec<String> = wrap(effect, width).into_iter().filter(|l| !l.is_empty()).collect();
    effect.truncate(EFFECT_ROWS);
    let room = EFFECT_ROWS + 1 - effect.len();
    let mut state = wrap(state, width);
    if state.len() > room {
        state.truncate(room);
        let last = state.last_mut().expect("one line at least");
        while last.len() + 3 > width {
            last.pop();
        }
        last.push_str("...");
    }
    let blank = EFFECT_ROWS + 1 - effect.len() - state.len();
    effect
        .into_iter()
        .map(|l| (l, false))
        .chain(std::iter::repeat_n((String::new(), false), blank))
        .chain(state.into_iter().map(|l| (l, true)))
        .collect()
}

/// Words of `text` in lines of at most `width` characters.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().expect("one line at least");
        if !line.is_empty() && line.len() + 1 + word.len() > width {
            lines.push(word.to_owned());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    lines
}

fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
    Span {
        column,
        text: text.into(),
        tone,
    }
}

fn row(band: Band, spans: Vec<Span>) -> Row {
    Row { band, spans }
}

fn rule() -> Row {
    row(Band::Rule, Vec::new())
}

// Event Horizon pill badges for timing / env status on F10 rows.
const BADGE_LIVE: Badge = Badge {
    text: "LIVE",
    fg: [74, 222, 128],
    bg: [12, 32, 20],
    border: [34, 96, 56],
};
const BADGE_RESET: Badge = Badge {
    text: "RESET",
    fg: [216, 180, 254],
    bg: [26, 16, 38],
    border: [86, 48, 128],
};
const BADGE_RESTART: Badge = Badge {
    text: "RESTART",
    fg: [251, 191, 36],
    bg: [36, 26, 10],
    border: [108, 76, 20],
};
const BADGE_ENV: Badge = Badge {
    text: "ENV",
    fg: [252, 165, 165],
    bg: [38, 14, 20],
    border: [118, 36, 48],
};
const BADGE_REOPEN: Badge = Badge {
    text: "REOPEN",
    fg: [216, 180, 254],
    bg: [26, 16, 38],
    border: [86, 48, 128],
};
const BADGE_UNAVAIL: Badge = Badge {
    text: "UNAVAIL",
    fg: [161, 161, 170],
    bg: [28, 28, 32],
    border: [72, 72, 82],
};

fn when_badge(when: When) -> Badge {
    match when {
        When::Now => BADGE_LIVE,
        When::Reset => BADGE_RESET,
        When::Start(_) => BADGE_RESTART,
    }
}

/// Scroll-bar segment state for row `slot` out of `visible` rows over `total` items.
fn scroll_for(slot: usize, top: usize, visible: usize, total: usize) -> Option<bool> {
    if total <= visible {
        return None;
    }
    let thumb_len = ((visible * visible) / total).clamp(2, visible);
    let max_top = total.saturating_sub(visible).max(1);
    let max_start = visible.saturating_sub(thumb_len);
    let start = (top * max_start + max_top / 2) / max_top;
    Some(slot >= start && slot < start + thumb_len)
}

fn footer_row(hints: &str) -> Row {
    let mut spans = vec![span(1, hints, Tone::Dim)];
    if let Some(build) = larp_gpu::build_name() {
        let short = build.strip_suffix("-dirty").map_or(build, |b| b);
        let shown = if build.ends_with("-dirty") { format!("{short}*") } else { short.to_owned() };
        let tag = format!("build {shown}");
        let col = COLUMNS.saturating_sub(tag.chars().count() as u16 + 1);
        if usize::from(col) > hints.chars().count() + 1 {
            spans.push(span(col, "build ", Tone::Dim));
            spans.push(span(
                col + 6,
                shown,
                if build.ends_with("-dirty") { Tone::Fixed } else { Tone::Value },
            ));
        }
    }
    row(Band::Footer, spans)
}

fn title_row(page: usize) -> Row {
    let mut title = vec![
        span(2, "mythical", Tone::Heading),
        span(10, "-", Tone::Rgb([239, 68, 68])),
        span(11, "larp", Tone::Heading),
    ];
    let mut column = TAB_START_COLUMN;
    for (i, name) in PAGE_NAMES.iter().enumerate() {
        let tone = if i == page { Tone::Heading } else { Tone::Dim };
        let text = if i == page {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        let width = text.len() as u16;
        title.push(span(column, text, tone));
        column += width;
    }
    row(Band::Title, title)
}

fn show_bindings(s: &State) {
    let page = s.menu.page;
    let list = bindings::menu_controls();
    let reset = list.len();
    let rows_len = reset + 1;
    let at = s.menu.bind_cursor.min(rows_len - 1);
    let top = s.menu.top[page];
    let mut rows = Vec::new();
    rows.push(title_row(page));
    rows.push(row(
        Band::Plain,
        vec![
            span(
                1,
                "Select a control, then press its new key or mouse button.",
                Tone::Dim,
            ),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, rows_len), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for slot in 0..VISIBLE {
        let scroll_thumb = scroll_for(slot, top, VISIBLE, rows_len);
        let Some(index) = (top + slot < rows_len).then_some(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = index == at;
        if let Some(control) = list.get(index) {
            let label_tone = if selected { Tone::Heading } else { Tone::Text };
            rows.push(row(
                Band::MenuRow {
                    selected,
                    modified: false,
                    scroll_thumb,
                    badge: None,
                },
                vec![
                    span(LABEL_AT, control.label, label_tone),
                    span(VALUE_AT, control.keys.clone(), Tone::Value),
                    span(WHEN_AT, "Enter", Tone::Dim),
                ],
            ));
        } else {
            let label_tone = if selected { Tone::Heading } else { Tone::Text };
            rows.push(row(
                Band::MenuRow {
                    selected,
                    modified: false,
                    scroll_thumb,
                    badge: None,
                },
                vec![
                    span(LABEL_AT, "Reset all to defaults", label_tone),
                    span(
                        VALUE_AT,
                        if s.menu.bind_reset_armed {
                            "Enter again"
                        } else {
                            "Enter"
                        },
                        Tone::Fixed,
                    ),
                ],
            ));
        }
    }
    rows.push(rule());
    let note = match s.menu.bind_capture {
        Some(i) => list
            .get(i)
            .map(|control| format!("Press a key or mouse button for {} (B/Esc cancels).", control.label))
            .unwrap_or_else(|| "Press a key or mouse button.".to_owned()),
        None => s.menu.note.clone().unwrap_or_else(|| {
            "Changes save to bindings.ini and apply at once; key-cap icons refresh on reload.".to_owned()
        }),
    };
    let note_lines = wrap(&note, (COLUMNS - 2) as usize);
    let last_i = note_lines.len().saturating_sub(1);
    for (i, line) in note_lines.into_iter().take(2).enumerate() {
        rows.push(row(
            Band::Inspector {
                top: i == 0,
                bottom: i == last_i.min(1),
            },
            vec![span(1, line, Tone::Later)],
        ));
    }
    let hints = if s.menu.bind_capture.is_some() {
        "Press key/mouse  B/Esc cancel  F10 hide"
    } else if at == reset {
        "Up/Down move  Left/Right page  A/Enter reset  F10 hide"
    } else {
        "Up/Down move  Left/Right page  A/Enter rebind  F10 hide"
    };
    rows.push(footer_row(hints));
    overlay::show(settled(Panel {
        columns: COLUMNS,
        rows,
    }));
}

/// `panel` with as many rows as every page has ([`PANEL_ROWS`]), so the
/// menu keeps its size from page to page: empty rows go in above its last
/// row, the keys, and the rule over it (put in if it has none).
fn settled(mut panel: Panel) -> Panel {
    let Some(keys) = panel.rows.pop() else { return panel };
    if panel.rows.last().is_some_and(|r| r.band == Band::Rule) {
        panel.rows.pop();
    }
    while panel.rows.len() + 2 < PANEL_ROWS {
        panel.rows.push(row(Band::Plain, Vec::new()));
    }
    panel.rows.push(rule());
    panel.rows.push(keys);
    panel
}

/// `text` in at most `width` characters, its end cut.
fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(width.saturating_sub(2)).collect();
    out.push_str("..");
    out
}

/// `from -> to` in at most `width` characters: the value it goes from is
/// cut first, so the one it goes to stays whole where it can.
fn change_text(from: &str, to: &str, width: usize) -> String {
    let room = width.saturating_sub(to.chars().count() + 4).max(6);
    clip(&format!("{} -> {to}", clip(from, room)), width)
}

/// The last page: the restarts and the quit, then what the one the cursor
/// is on changes.
fn exit_panel(s: &State) -> Panel {
    let page = s.menu.page;
    let at = s.menu.exit_cursor.min(EXITS.len() - 1);
    let mut rows = Vec::new();
    rows.push(title_row(page));
    rows.push(row(
        Band::Plain,
        vec![
            span(1, "Restart or quit the game; a restart lists what it changes.", Tone::Dim),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, EXITS.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for (i, kind) in EXITS.iter().enumerate() {
        let selected = i == at;
        let (_, lines, gained) = restart_list(s, *kind);
        let count = match (kind, lines.len()) {
            (_, 0) => String::new(),
            (Exit::Keep, n) if s.launch.safe => format!("{n} back in use"),
            (Exit::Keep, n) => format!("{n} changed"),
            (Exit::AsStarted, n) => format!("{n} discarded"),
            (Exit::Safe, n) => format!("{n} not used"),
            (Exit::Quit, _) => String::new(),
        };
        rows.push(row(
            if selected { Band::Selected } else { Band::Plain },
            vec![
                span(LABEL_AT, kind.label(), if selected { Tone::Heading } else { Tone::Text }),
                span(
                    VALUE_AT,
                    if selected && s.menu.exit_armed { "Enter again" } else { "Enter" },
                    Tone::Value,
                ),
                span(WHEN_AT, count, if gained { GAINED } else { LOST }),
            ],
        ));
    }
    rows.push(row(Band::Plain, Vec::new()));
    let (heading, lines, gained) = restart_list(s, EXITS[at]);
    rows.push(row(Band::Plain, vec![span(LABEL_AT, heading, Tone::Text)]));
    let tone = if gained { GAINED } else { LOST };
    // The last line says how many more there are when not all fit.
    let shown = if lines.len() > LIST_ROWS { LIST_ROWS - 1 } else { lines.len() };
    for slot in 0..LIST_ROWS {
        let spans = match lines.get(slot).filter(|_| slot < shown) {
            Some(c) => vec![
                span(LABEL_AT, if gained { "+" } else { "-" }, tone),
                span(GROUP_AT, c.group, Tone::Dim),
                span(OPTION_AT, clip(&c.label, usize::from(CHANGE_AT - OPTION_AT - 1)), tone),
                span(CHANGE_AT, change_text(&c.from, &c.to, usize::from(COLUMNS - CHANGE_AT - 1)), tone),
            ],
            None if slot == shown && lines.len() > shown => vec![span(
                GROUP_AT,
                format!("and {} more; the log lists them all at the restart", lines.len() - shown),
                Tone::Dim,
            )],
            None => Vec::new(),
        };
        rows.push(row(Band::Plain, spans));
    }
    rows.push(rule());
    let mut about = wrap(EXITS[at].about(), (COLUMNS - 2) as usize);
    about.resize(ABOUT_ROWS, String::new());
    for (i, line) in about.into_iter().take(ABOUT_ROWS).enumerate() {
        rows.push(row(Band::Inspector { top: i == 0, bottom: false }, vec![span(1, line, Tone::Text)]));
    }
    let (effect, effect_tone) = if EXITS[at] == Exit::Quit {
        ("", Tone::Dim)
    } else if !crate::modules::lifecycle::launcher_restarts() {
        (
            "Started without the launcher: the game starts itself again with its own arguments, \
             and safe mode, which is the launcher's, is not there.",
            Tone::Fixed,
        )
    } else if s.launch.safe {
        (
            "This run is in safe mode: settings.ini and the launcher's options beyond its \
             defaults are not in use.",
            Tone::Fixed,
        )
    } else {
        ("The launcher starts the game again once it has closed.", Tone::Later)
    };
    let mut effect = wrap(effect, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(Band::Inspector { top: false, bottom: false }, vec![span(1, line, effect_tone)]));
    }
    let note = s.menu.note.clone().unwrap_or_default();
    rows.push(row(Band::Inspector { top: false, bottom: true }, vec![span(1, note, Tone::Later)]));
    rows.push(rule());
    let hints = if s.menu.exit_armed {
        "A/Enter confirm  B/Esc cancel  Up/Down move  F10 hide"
    } else {
        "Up/Down move  A/Enter choose  Left/Right page  F10 hide"
    };
    rows.push(footer_row(hints));
    Panel {
        columns: COLUMNS,
        rows,
    }
}

/// The panel for the menu as it stands, shown from the next present.
fn show(s: &State) {
    let page = s.menu.page;
    let Some(this_page) = PAGES[page] else {
        overlay::show(exit_panel(s));
        return;
    };
    if this_page == Page::Bindings {
        show_bindings(s);
        return;
    }
    overlay::show(settings_panel(s, page, this_page));
}

fn settings_panel(s: &State, page: usize, this_page: Page) -> Panel {
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let top = s.menu.top[page];
    let mut rows = Vec::new();
    rows.push(title_row(page));
    let about_page = match this_page {
        Page::Picture => "Read in the title's code.",
        Page::Controls => "Native mouse, wheel, auto-centre, and live button prompts.",
        Page::Bindings => "Select a control, then press its new key or mouse button.",
        Page::Dlc => "Offline add-on allowlist; restart before loading a DLC save.",
        Page::Hud => "F9 cycles your views. Hold F9 and use arrows to move the HUD.",
        Page::Untested => "Read by the title; their effect on this host is not known.",
    };
    let (about_page, about_tone) = if s.launch.safe {
        ("Safe mode: the file's values are not in use in this run.", Tone::Fixed)
    } else {
        (about_page, Tone::Dim)
    };
    rows.push(row(
        Band::Plain,
        vec![
            span(1, about_page, about_tone),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for slot in 0..VISIBLE {
        let scroll_thumb = scroll_for(slot, top, VISIBLE, list.len());
        let Some(&o) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let opt = &s.opts[o];
        let selected = top + slot == at;
        let modified = opt.env.is_some() || opt.wanted.is_some() || opt.custom_wanted.is_some();
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, opt.def.label, label_tone)];
        let badge = match (&opt.env, s.menu.edit.filter(|_| selected)) {
            (Some((text, v)), _) => {
                let text = match super::capped(opt.def, *v) {
                    Some(here) => format!("{text} ({here})"),
                    None => text.clone(),
                };
                spans.push(span(VALUE_AT, clip(&text, 24), Tone::Fixed));
                Some(BADGE_ENV)
            }
            (None, Some(e)) => {
                let edited = pick_at(opt, e);
                let edit_text = match edited {
                    None => opt.wanted_text(),
                    Some(p) => opt.text(p),
                };
                let val_clipped = clip(&edit_text, 22);
                let val_len = val_clipped.chars().count() as u16;
                spans.push(span(VALUE_AT, "<", Tone::Rgb([239, 68, 68])));
                spans.push(span(VALUE_AT + 2, val_clipped, Tone::Heading));
                spans.push(span(VALUE_AT + 3 + val_len, ">", Tone::Rgb([239, 68, 68])));
                let step = format!(" {}", edit_step(opt, e));
                let step_at = VALUE_AT + 4 + val_len;
                if step_at + step.len() as u16 <= WHEN_AT + 2 {
                    spans.push(span(step_at, step, Tone::Dim));
                }
                Some(timing_badge(effective_timing(s, opt, edited.unwrap_or(opt.wanted))))
            }
            (None, None) => {
                let val_tone = if modified { Tone::Value } else { Tone::Dim };
                spans.push(span(VALUE_AT, value_text(opt), val_tone));
                Some(timing_badge(effective_timing(s, opt, opt.wanted)))
            }
        };
        rows.push(row(
            Band::MenuRow {
                selected,
                modified,
                scroll_thumb,
                badge,
            },
            spans,
        ));
    }
    rows.push(rule());
    let selected = list.get(at).map(|&o| &s.opts[o]);
    let mut about = selected.map_or_else(Vec::new, |o| wrap(o.def.about, (COLUMNS - 2) as usize));
    about.resize(ABOUT_ROWS, String::new());
    for (i, line) in about.into_iter().take(ABOUT_ROWS).enumerate() {
        rows.push(row(Band::Inspector { top: i == 0, bottom: false }, vec![span(1, line, Tone::Text)]));
    }
    let (effect, effect_tone, state_line) = match selected {
        Some(o) => match (&o.env, o.def.env) {
            (Some((text, v)), Some(var)) => (
                match super::capped(o.def, *v) {
                    Some(here) => format!("Fixed by {var}={text} in the environment ({here}); the file's value is not used."),
                    None => format!("Fixed by {var}={text} in the environment; the file's value is not used."),
                },
                Tone::Fixed,
                super::opt_status(&s.opts, o),
            ),
            _ => {
                let current = effective_timing(s, o, o.wanted);
                // When the value being chosen takes effect, as its badge
                // says ([`timing_badge`]); the file's while nothing is.
                let edited = s.menu.edit.and_then(|e| pick_at(o, e)).unwrap_or(o.wanted);
                let shown = effective_timing(s, o, edited);
                let (effect, tone) = timing_effect(shown);
                // In safe mode not even a value that takes effect at once
                // was given to the title. A frame generator for the next
                // start only says what this run keeps meanwhile. When the
                // map zoom-out hook is unavailable, keep showing that status
                // rather than shadowing it with safe mode's `This run`.
                let held = s.launch.safe || matches!(current, Timing::When(When::Start(_)));
                let wanted = o.wanted.map(|i| o.def.choices[i].value);
                let running = if matches!(current, Timing::MapUnavailable) {
                    super::opt_status(&s.opts, o)
                } else if o.differs_from_running() && held {
                    match super::restart_bound(o.def.target, wanted) {
                        Some(_) if !s.launch.safe => super::next_start_status(o.def.target, wanted),
                        _ => format!("This run: {}.", o.running_text()),
                    }
                } else {
                    super::opt_status(&s.opts, o)
                };
                (effect, tone, running)
            }
        },
        None => (String::new(), Tone::Dim, String::new()),
    };
    let no_hooks = s.manager.is_none() && selected.is_some_and(|o| o.def.target.in_block());
    let (line, line_tone) = if no_hooks {
        ("No hooks for this build: the title's settings are not changed.".to_owned(), Tone::Fixed)
    } else {
        (s.menu.note.clone().unwrap_or(state_line), Tone::Value)
    };
    let lines = effect_and_state(&effect, &line);
    let last = lines.len() - 1;
    for (i, (text, of_state)) in lines.into_iter().enumerate() {
        let tone = if of_state { line_tone } else { effect_tone };
        rows.push(row(Band::Inspector { top: false, bottom: i == last }, vec![span(1, text, tone)]));
    }
    rows.push(rule());
    let hints = if s.menu.edit.is_some() {
        "Left/Right choose  A/Enter apply  B/Esc cancel"
    } else {
        "Up/Down move  Left/Right page  A/Enter edit  F10 hide"
    };
    rows.push(footer_row(hints));
    Panel {
        columns: COLUMNS,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::super::gate;
    use super::*;

    #[test]
    fn title_tabs_fit_within_panel_columns() {
        for page in 0..PAGES.len() {
            let row = title_row(page);
            for span in &row.spans {
                let end = span.column + span.text.len() as u16;
                assert!(
                    end <= COLUMNS,
                    "tab {:?} on page {page} overflows COLUMNS ({end} > {COLUMNS})",
                    span.text
                );
            }
        }
    }

    #[test]
    fn a_dlc_entry_the_file_did_not_take_stays_as_it_was() {
        let opts = larp_game::settings::SETTINGS
            .iter()
            .map(|def| super::super::Opt {
                def,
                wanted: None,
                custom_wanted: None,
                running: None,
                custom_running: None,
                queued: None,
                title: None,
                env: None,
            })
            .collect();
        // A file where the folder should be: the save cannot succeed.
        let blocker = std::env::temp_dir().join(format!("larp-dlc-save-test-{}", std::process::id()));
        std::fs::write(&blocker, b"").unwrap();
        let mut s = State {
            path: blocker.join("settings.ini"),
            file: super::super::file::File::parse(""),
            opts,
            menu: Menu::default(),
            manager: None,
            live: false,
            compare_restart: false,
            applied: false,
            launch: Default::default(),
            gated: false,
        };
        let o = s.opts.iter().position(|o| o.def.key == "ultimate_edition").unwrap();
        change(&mut s, o, Some(1));
        assert_eq!(s.opts[o].wanted, None);
        assert!(!s.file.text().contains("ultimate_edition"));
        let note = s.menu.note.clone();
        let _ = std::fs::remove_file(&blocker);
        assert!(note.as_deref().is_some_and(|n| n.starts_with("Not saved")), "{note:?}");
    }

    #[test]
    fn dlc_entries_fit_their_rows() {
        for def in larp_game::settings::SETTINGS.iter().filter(|d| d.page == Page::Dlc) {
            let lines = wrap(def.about, usize::from(COLUMNS - 2));
            assert!(lines.len() <= ABOUT_ROWS, "{}: about takes {} lines", def.key, lines.len());
            let opt = super::super::Opt {
                def,
                wanted: None,
                custom_wanted: None,
                running: None,
                custom_running: None,
                queued: None,
                title: None,
                env: None,
            };
            let editing = format!("< {} >", opt.text(None));
            assert!(VALUE_AT as usize + editing.len() < WHEN_AT as usize, "{}: {editing:?} runs into the timing", def.key);
        }
    }

    #[test]
    fn input_method_has_three_picks_that_fit() {
        let def = larp_game::settings::SETTINGS
            .iter()
            .find(|d| d.key == "input_method")
            .expect("input_method setting");
        let lines = wrap(def.about, usize::from(COLUMNS - 2));
        assert!(lines.len() <= ABOUT_ROWS, "input_method about takes {} lines", lines.len());
        let opt = super::super::Opt {
            def,
            wanted: None,
            custom_wanted: None,
            running: None,
            custom_running: None,
            queued: None,
            title: None,
            env: None,
        };
        let picks: Vec<String> = picks(&opt).into_iter().map(|p| opt.text(p)).collect();
        assert_eq!(picks, ["auto", "controller", "mouse and keyboard"]);
        for text in &picks {
            let editing = format!("< {text} >");
            assert!(VALUE_AT as usize + editing.len() < WHEN_AT as usize, "{editing:?} runs into the timing");
        }
        // `settings.ini` takes the default by its name too.
        assert_eq!(super::super::parse(def, "auto"), Some(None));
        assert_eq!(super::super::parse(def, "default"), Some(None));
        assert_eq!(super::super::parse(def, "Mouse and Keyboard"), Some(Some(1)));
    }

    #[test]
    fn upscaler_mode_native_sets_one_to_one_scale_and_fits_the_menu() {
        let def = larp_game::settings::SETTINGS
            .iter()
            .find(|d| d.key == "upscaler_mode")
            .expect("upscaler_mode setting");
        let lines = wrap(def.about, usize::from(COLUMNS - 2));
        assert!(lines.len() <= ABOUT_ROWS, "upscaler_mode about takes {} lines", lines.len());

        let native_idx = super::super::parse(def, "native").flatten().expect("native choice");
        assert_eq!(def.choices[native_idx].text, "native");
        assert!((def.choices[native_idx].value - 1.0).abs() < 1e-9);
        assert_eq!(super::super::parse(def, "1"), Some(Some(native_idx)));
        assert_eq!(super::super::parse(def, "1.0"), Some(Some(native_idx)));

        let editing = format!("< {} >", def.choices[native_idx].text);
        assert!(VALUE_AT as usize + editing.len() < WHEN_AT as usize);
        for default_text in ["default (quality)", "default (performance)", "default (auto)"] {
            assert_eq!(clip(default_text, 22), default_text);
            let editing = format!("< {default_text} >");
            assert!(
                VALUE_AT as usize + editing.len() < WHEN_AT as usize,
                "{editing:?} runs into the timing"
            );
        }
        // Verify rendered edit spans in `settings_panel` do not truncate 4K or sub-4K defaults.
        let mut s = fresh("upscaler-mode-edit-render");
        let idx = option(&s, "upscaler_mode");
        let page = 0; // Page::Picture
        let list = on_page(&s, page);
        let pos = list.iter().position(|&o| o == idx).unwrap();
        s.menu.page = page;
        s.menu.cursor[page] = pos;
        s.menu.top[page] = pos;
        s.menu.edit = Some(0); // default pick
        let prev_req = super::super::REQUESTED_OUTPUT.swap((3840u64 << 32) | 2160u64, std::sync::atomic::Ordering::Relaxed);
        let panel_4k = settings_panel(&s, page, Page::Picture);
        super::super::REQUESTED_OUTPUT.store((2560u64 << 32) | 1440u64, std::sync::atomic::Ordering::Relaxed);
        let panel_1440p = settings_panel(&s, page, Page::Picture);
        super::super::REQUESTED_OUTPUT.store(prev_req, std::sync::atomic::Ordering::Relaxed);
        assert!(
            panel_4k.rows[3].spans.iter().any(|sp| sp.text == "default (performance)"),
            "4K edit span truncated: {:?}",
            panel_4k.rows[3].spans
        );
        assert!(
            panel_1440p.rows[3].spans.iter().any(|sp| sp.text == "default (quality)"),
            "1440p edit span truncated: {:?}",
            panel_1440p.rows[3].spans
        );
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn rt_reflection_resolution_fits_the_menu() {
        let def = larp_game::settings::SETTINGS
            .iter()
            .find(|d| d.key == "rt_reflection_resolution")
            .expect("rt_reflection_resolution setting");
        let lines = wrap(def.about, usize::from(COLUMNS - 2));
        assert!(
            lines.len() <= ABOUT_ROWS,
            "rt_reflection_resolution about takes {} lines",
            lines.len()
        );
        for text in ["default (title)", "title", "full", "half"] {
            let editing = format!("< {text} >");
            assert!(
                VALUE_AT as usize + editing.len() < WHEN_AT as usize,
                "{editing:?} runs into the timing"
            );
        }
    }

    /// A state with every option at default, as a run with an empty file
    /// starts.
    fn fresh(name: &str) -> State {
        let opts: Vec<super::super::Opt> = larp_game::settings::SETTINGS
            .iter()
            .map(|def| super::super::Opt {
                def,
                wanted: None,
                custom_wanted: None,
                running: None,
                custom_running: None,
                queued: None,
                title: None,
                env: None,
            })
            .collect();
        State {
            path: std::env::temp_dir().join(format!("larp-menu-{name}-{}.ini", std::process::id())),
            file: file::File::parse(""),
            launch: super::super::Launch {
                wanted: opts.iter().map(|_| (None, None)).collect(),
                ..Default::default()
            },
            opts,
            menu: Menu { open: true, page: PAGE_COUNT - 1, ..Default::default() },
            manager: None,
            live: false,
            compare_restart: false,
            applied: false,
            gated: false,
        }
    }

    fn option(s: &State, key: &str) -> usize {
        s.opts.iter().position(|o| o.def.key == key).unwrap()
    }

    /// Plays the menu on a card of PCI vendor `host`, every maker's features
    /// shown or not.
    fn on_card(host: u32, all: bool) {
        super::super::TEST_CARD.set(Some((Some(host), all)));
    }

    const NVIDIA: u32 = 0x10DE;
    const AMD: u32 = 0x1002;
    const INTEL: u32 = 0x8086;

    fn texts(s: &State, key: &str) -> Vec<String> {
        let o = &s.opts[option(s, key)];
        picks(o).into_iter().map(|p| o.text(p)).collect()
    }

    fn picture_keys(s: &State) -> Vec<&'static str> {
        let page = PAGES.iter().position(|p| *p == Some(Page::Picture)).unwrap();
        on_page(s, page).into_iter().map(|o| s.opts[o].def.key).collect()
    }

    #[test]
    fn another_makers_features_are_not_in_the_menu_unless_all_are_shown() {
        let s = fresh("vendor-menu");
        for (host, all, reflex, upscalers, generators) in [
            (NVIDIA, false, true, vec!["default (DLSS where the card has it, else FSR)", "off", "dlss", "fsr", "xess"],
             vec!["default (DLSS where the card has it, else FSR)", "dlss", "fsr", "anr", "xess"]),
            (AMD, false, false, vec!["default (FSR)", "off", "fsr", "xess"], vec!["default (FSR)", "fsr", "anr", "xess"]),
            (INTEL, false, false, vec!["default (FSR)", "off", "fsr", "xess"], vec!["default (FSR)", "fsr", "anr", "xess"]),
            (AMD, true, true, vec!["default (DLSS where the card has it, else FSR)", "off", "dlss", "fsr", "xess"],
             vec!["default (DLSS where the card has it, else FSR)", "dlss", "fsr", "anr", "xess"]),
            (INTEL, true, true, vec!["default (DLSS where the card has it, else FSR)", "off", "dlss", "fsr", "xess"],
             vec!["default (DLSS where the card has it, else FSR)", "dlss", "fsr", "anr", "xess"]),
        ] {
            on_card(host, all);
            let at = format!("{host:#06x} all={all}");
            assert_eq!(picture_keys(&s).contains(&"reflex"), reflex, "{at}");
            assert!(picture_keys(&s).contains(&"frame_generation"), "{at}");
            assert_eq!(texts(&s, "upscaler"), upscalers, "{at}");
            assert_eq!(texts(&s, "frame_generator"), generators, "{at}");
        }
    }

    #[test]
    fn hud_editor_applies_live_and_f9_keeps_the_startup_choice() {
        use larp_gpu::overlay::perf;
        let _guard = crate::settings::HUD_TEST_LOCK.lock().unwrap();
        let mut s = fresh("hud");
        let page = PAGES.iter().position(|p| *p == Some(Page::Hud)).unwrap();
        s.menu.page = page;
        let list = on_page(&s, page);
        assert_eq!(list.len(), 13);
        assert_eq!(texts(&s, "hud_mode"), ["off", "compact", "standard", "full"]);
        assert_eq!(texts(&s, "hud_layout"), ["split", "slim", "pacing", "threads", "ribbon", "combined"]);
        for (key, wanted) in [
            ("hud_mode", "full"),
            ("hud_layout", "pacing"),
            ("hud_scale", "125%"),
            ("hud_transparency", "15%"),
        ] {
            let o = option(&s, key);
            let def = s.opts[o].def;
            assert!(wrap(def.about, usize::from(COLUMNS - 2)).len() <= ABOUT_ROWS);
            s.menu.cursor[page] = list.iter().position(|&i| i == o).unwrap();
            let index = texts(&s, key).iter().position(|t| t == wanted).unwrap();
            act_on(&mut s, CONFIRM);
            for _ in 0..index {
                act_on(&mut s, RIGHT);
            }
            act_on(&mut s, CONFIRM);
            assert_eq!(s.opts[o].running_text(), wanted);
        }
        assert_eq!(perf::mode(), perf::Mode::Full);
        assert_eq!(perf::scale_percent(), 125);
        assert_eq!(perf::view(), 5);
        for id in [6, 7, 8, 0] {
            perf::cycle();
            assert_eq!(perf::view(), id);
        }
        let text = std::fs::read_to_string(&s.path).unwrap();
        assert!(text.contains("hud_mode = full"));
        assert!(text.contains("hud_layout = pacing"));
        assert!(text.contains("hud_scale = 125%"));
        assert!(text.contains("hud_transparency = 15%"));
        perf::reset_scale();
        perf::layout(0);
        perf::transparency(10);
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn hud_slots_follow_the_count_and_remember_hidden_choices() {
        use larp_gpu::overlay::perf;
        let _guard = crate::settings::HUD_TEST_LOCK.lock().unwrap();
        let mut s = fresh("hud-slots");
        let page = PAGES.iter().position(|p| *p == Some(Page::Hud)).unwrap();
        s.menu.page = page;
        let slots = ["compact", "standard", "split", "slim", "pacing", "threads", "ribbon", "combined"];
        for i in 1..=8 {
            let key = format!("hud_slot_{i}");
            assert_eq!(texts(&s, &key), slots);
            let opt = &s.opts[option(&s, &key)];
            assert_eq!(opt.running_text(), slots[i - 1]);
            for (j, text) in slots.iter().enumerate() {
                assert_eq!(super::super::parse(opt.def, text), pick_at(opt, j));
            }
        }
        assert_eq!(texts(&s, "hud_cycle_count"), ["1", "2", "3", "4", "5", "6", "7", "8"]);
        let edit = |s: &mut State, key: &str, value: &str| {
            let o = option(s, key);
            let list = on_page(s, page);
            s.menu.cursor[page] = list.iter().position(|&i| i == o).unwrap();
            let wanted = super::super::parse(s.opts[o].def, value).unwrap();
            act_on(s, CONFIRM);
            for _ in 0..8 {
                if pick_at(&s.opts[o], s.menu.edit.unwrap()) == Some(wanted) { break; }
                act_on(s, RIGHT);
            }
            act_on(s, CONFIRM);
            assert_eq!(s.opts[o].running_text(), value);
        };
        perf::select(0);
        edit(&mut s, "hud_cycle_count", "2");
        assert_eq!(on_page(&s, page).len(), 7);
        edit(&mut s, "hud_slot_1", "combined");
        edit(&mut s, "hud_slot_2", "threads");
        for id in [8, 6, 0] {
            perf::cycle();
            assert_eq!(perf::view(), id);
        }
        edit(&mut s, "hud_cycle_count", "1");
        assert_eq!(on_page(&s, page).len(), 6);
        // Safe mode preserves the configured count but leaves it inactive.
        let count = option(&s, "hud_cycle_count");
        let running = s.opts[count].running.take();
        assert_eq!(on_page(&s, page).len(), 6);
        s.opts[count].running = running;
        assert_eq!(file::values(s.opts[count].def), "1 to 8 (default 8)");
        for id in [8, 0] {
            perf::cycle();
            assert_eq!(perf::view(), id);
        }
        let text = std::fs::read_to_string(&s.path).unwrap();
        for entry in ["hud_cycle_count = 1", "hud_slot_1 = combined", "hud_slot_2 = threads"] {
            assert!(text.contains(entry));
        }
        edit(&mut s, "hud_cycle_count", "8");
        assert_eq!(on_page(&s, page).len(), 13);
        assert_eq!(s.opts[option(&s, "hud_slot_2")].running_text(), "threads");
        edit(&mut s, "hud_slot_1", "compact");
        edit(&mut s, "hud_slot_2", "standard");
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn the_editor_cycles_only_through_what_the_card_is_offered() {
        on_card(AMD, false);
        let mut s = fresh("vendor-cycle");
        let page = PAGES.iter().position(|p| *p == Some(Page::Picture)).unwrap();
        s.menu.page = page;
        let list = on_page(&s, page);
        let o = option(&s, "upscaler");
        s.menu.cursor[page] = list.iter().position(|&i| i == o).unwrap();
        act_on(&mut s, CONFIRM);
        assert_eq!(s.menu.edit, Some(0));
        assert_eq!(edit_step(&s.opts[o], 0), "1/4", "of the picks it cycles, not of every choice");
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(s.opts[o].text(pick_at(&s.opts[o], s.menu.edit.unwrap()).unwrap()));
            act_on(&mut s, RIGHT);
        }
        assert_eq!(seen, ["default (FSR)", "off", "fsr", "xess"]);
        assert_eq!(s.menu.edit, Some(0), "four picks, then round again");
        // Left from the default goes to XeSS, the last; Enter takes it.
        act_on(&mut s, LEFT);
        act_on(&mut s, CONFIRM);
        assert_eq!(s.opts[o].wanted_text(), "xess");
        let _ = std::fs::remove_file(&s.path);
    }

    /// A state whose file set DLSS upscaling and generation, Reflex boost and
    /// FSR's own choice, as a run read it.
    fn with_vendor_values(name: &str) -> State {
        let mut s = fresh(name);
        s.gated = false;
        for (key, text) in [("upscaler", "dlss"), ("frame_generator", "dlss"), ("reflex", "boost"), ("upscaler_mode", "quality")] {
            let o = option(&s, key);
            let i = s.opts[o].def.choices.iter().position(|c| c.text == text).unwrap();
            s.opts[o].wanted = Some(i);
            s.opts[o].running = Some(i);
            s.launch.wanted[o] = (Some(i), None);
        }
        s
    }

    #[test]
    fn a_saved_value_of_another_makers_feature_falls_back_to_the_default() {
        on_card(AMD, false);
        let mut s = with_vendor_values("vendor-gate-amd");
        gate(&mut s);
        for key in ["upscaler", "frame_generator", "reflex"] {
            let o = &s.opts[option(&s, key)];
            assert_eq!((o.wanted, o.running), (None, None), "{key}");
            assert_eq!(s.launch.wanted[option(&s, key)], (None, None), "{key}: no change of the menu's");
        }
        let mode = &s.opts[option(&s, "upscaler_mode")];
        assert_eq!(mode.wanted_text(), "quality", "any card's option stays");
        assert!(changed(&s).is_empty(), "the restart page lists nothing");
        // Once: a later value is the menu's own.
        assert!(s.gated);

        // On NVIDIA's card, or with every maker's shown, nothing is set aside.
        for (host, all) in [(NVIDIA, false), (AMD, true), (INTEL, true)] {
            on_card(host, all);
            let mut s = with_vendor_values("vendor-gate-kept");
            gate(&mut s);
            assert!(s.gated);
            for (key, text) in [("upscaler", "dlss"), ("frame_generator", "dlss"), ("reflex", "boost")] {
                assert_eq!(s.opts[option(&s, key)].wanted_text(), text, "{host:#06x} all={all} {key}");
            }
        }

        // Before the card is known nothing is decided.
        super::super::TEST_CARD.set(Some((None, false)));
        let mut s = with_vendor_values("vendor-gate-unknown");
        gate(&mut s);
        assert!(!s.gated);
        assert_eq!(s.opts[option(&s, "upscaler")].wanted_text(), "dlss");
    }

    #[test]
    fn an_environment_value_of_another_makers_feature_is_not_used() {
        on_card(INTEL, false);
        let mut s = fresh("vendor-gate-env");
        let o = option(&s, "upscaler");
        s.opts[o].env = Some(("dlss".to_owned(), 1.0));
        let fsr = option(&s, "frame_generator");
        s.opts[fsr].env = Some(("fsr".to_owned(), 2.0));
        gate(&mut s);
        assert!(s.opts[o].env.is_none());
        assert_eq!(s.opts[fsr].env.as_ref().map(|e| e.0.as_str()), Some("fsr"));
    }

    #[test]
    fn an_environment_value_set_aside_leaves_the_default_not_the_files_value() {
        on_card(AMD, false);
        let mut s = fresh("vendor-gate-env-over-file");
        // The file says ANR, the environment DLSS frame generation.
        let o = option(&s, "frame_generator");
        let anr = s.opts[o].def.choices.iter().position(|c| c.text == "anr").unwrap();
        s.opts[o].wanted = Some(anr);
        s.opts[o].running = Some(anr);
        s.launch.wanted[o] = (Some(anr), None);
        s.opts[o].env = Some(("dlss".to_owned(), 1.0));
        gate(&mut s);
        let opt = &s.opts[o];
        assert!(opt.env.is_none());
        assert_eq!(opt.written(), None, "the default, not ANR");
        assert_eq!(opt.wanted_text(), opt.running_text(), "the menu shows what runs");
        assert!(changed(&s).is_empty(), "the restart page lists nothing");
        let _ = std::fs::remove_file(&s.path);
    }

    /// Puts the layer's stand-ins (`TEST_XESS_RUN`, `TEST_MOST`) back to
    /// none when dropped, so a test that sets them leaves nothing behind
    /// for the next one on its thread, even when it fails.
    struct StandIns;

    impl Drop for StandIns {
        fn drop(&mut self) {
            super::super::TEST_XESS_RUN.set(None);
            super::super::TEST_MOST.set(None);
        }
    }

    /// Option `key`'s choice `text` as the file's value and this run's.
    fn set(s: &mut State, key: &str, text: &str) -> usize {
        let o = option(s, key);
        let i = s.opts[o].def.choices.iter().position(|c| c.text == text).unwrap();
        s.opts[o].wanted = Some(i);
        s.opts[o].running = Some(i);
        s.launch.wanted[o] = (Some(i), None);
        o
    }

    fn choice(s: &State, o: usize, text: &str) -> Pick {
        Some(s.opts[o].def.choices.iter().position(|c| c.text == text).unwrap())
    }

    #[test]
    fn a_generator_switch_to_or_from_xess_is_saved_for_the_next_start() {
        let _stand_ins = StandIns;
        on_card(AMD, false);
        // A run that started with FSR: XeSS is saved, FSR goes on.
        super::super::TEST_XESS_RUN.set(Some(Some(false)));
        let mut s = fresh("next-start-plain");
        s.live = true;
        let o = set(&mut s, "frame_generator", "fsr");
        let xess = choice(&s, o, "xess");
        assert_eq!(s.opts[o].when_for(s.live, xess), When::Start("XeSS presents through a swap chain of its own, made at the start"));
        change(&mut s, o, xess);
        assert_eq!(s.opts[o].wanted_text(), "xess");
        assert_eq!(s.opts[o].running_text(), "fsr", "this run keeps FSR");
        assert!(s.file.text().contains("frame_generator = xess"), "{}", s.file.text());
        assert_eq!(value_text(&s.opts[o]), "xess (next start)");
        assert!(changed(&s)[0].waits, "the restart page lists it");
        // Another generator of the host's is taken at once.
        let anr = choice(&s, o, "anr");
        change(&mut s, o, anr);
        assert_eq!(s.opts[o].running_text(), "anr");
        assert_eq!(value_text(&s.opts[o]), "anr");
        let _ = std::fs::remove_file(&s.path);

        // A run that started with XeSS: the others are saved, XeSS goes on.
        super::super::TEST_XESS_RUN.set(Some(Some(true)));
        let mut s = fresh("next-start-xess");
        s.live = true;
        let o = set(&mut s, "frame_generator", "xess");
        for text in ["fsr", "anr"] {
            let pick = choice(&s, o, text);
            change(&mut s, o, pick);
            assert_eq!(s.opts[o].running_text(), "xess", "{text}");
            assert_eq!(value_text(&s.opts[o]), format!("{text} (next start)"));
        }
        change(&mut s, o, None);
        assert_eq!(s.opts[o].running_text(), "xess");
        assert_eq!(value_text(&s.opts[o]), "default (FSR) (next start)");
        // Back to XeSS: nothing waits.
        let xess = choice(&s, o, "xess");
        change(&mut s, o, xess);
        assert!(!s.opts[o].differs_from_running());
        assert_eq!(value_text(&s.opts[o]), "xess");
        assert!(changed(&s).is_empty());
        let _ = std::fs::remove_file(&s.path);

        // Before the swap chain is made every generator is taken at once.
        super::super::TEST_XESS_RUN.set(Some(None));
        let s = fresh("next-start-none");
        let o = option(&s, "frame_generator");
        assert_eq!(s.opts[o].when_for(true, choice(&s, o, "xess")), When::Now);
    }

    #[test]
    fn frame_generation_offers_no_more_than_the_running_generator_makes() {
        let _stand_ins = StandIns;
        on_card(AMD, false);
        let mut s = fresh("most-generated");
        // Before the generator is known: every count.
        super::super::TEST_MOST.set(Some(None));
        assert_eq!(texts(&s, "frame_generation"), ["default (off)", "off", "2x", "3x", "4x"]);
        // XeSS off Intel's cards, or FSR: one generated frame.
        super::super::TEST_MOST.set(Some(Some(1)));
        assert_eq!(texts(&s, "frame_generation"), ["default (off)", "off", "2x"]);
        super::super::TEST_MOST.set(Some(Some(2)));
        assert_eq!(texts(&s, "frame_generation"), ["default (off)", "off", "2x", "3x"]);
        // A saved 4x is kept, shown with what it gives here.
        super::super::TEST_MOST.set(Some(Some(1)));
        let o = set(&mut s, "frame_generation", "4x");
        gate(&mut s);
        assert_eq!(s.opts[o].wanted_text(), "4x (2x here)");
        assert_eq!(s.opts[o].def.choices[s.opts[o].wanted.unwrap()].text, "4x", "the file's value stays");
        // The editor starts at the most there is, and cycles through no more.
        let page = PAGES.iter().position(|p| *p == Some(Page::Picture)).unwrap();
        s.menu.page = page;
        s.menu.cursor[page] = on_page(&s, page).iter().position(|&i| i == o).unwrap();
        act_on(&mut s, CONFIRM);
        assert_eq!(s.opts[o].text(pick_at(&s.opts[o], s.menu.edit.unwrap()).unwrap()), "2x");
        assert_eq!(edit_step(&s.opts[o], s.menu.edit.unwrap()), "3/3");
        act_on(&mut s, RIGHT);
        assert_eq!(s.menu.edit, Some(0), "three picks, then round again");
        act_on(&mut s, BACK);
        // The environment's value is shown capped the same way.
        assert_eq!(super::super::capped(s.opts[o].def, 3.0).as_deref(), Some("2x here"));
        assert_eq!(super::super::capped(s.opts[o].def, 1.0), None);
        // Other options are not capped.
        let generator = &s.opts[option(&s, "frame_generator")];
        assert_eq!(super::super::capped(generator.def, 4.0), None);
    }

    #[test]
    fn the_frame_generation_descriptions_fit_their_rows() {
        for key in ["frame_generation", "frame_generator"] {
            let def = larp_game::settings::SETTINGS.iter().find(|d| d.key == key).unwrap();
            let lines = wrap(def.about, usize::from(COLUMNS - 2));
            assert!(lines.len() <= ABOUT_ROWS, "{key}: about takes {} lines", lines.len());
        }
    }

    #[test]
    fn reflection_stability_saves_for_restart_and_can_be_reverted() {
        let mut s = fresh("reflection-stability");
        s.live = true;
        let o = option(&s, "reflection_stability");
        let page = PAGES.iter().position(|p| *p == Some(Page::Picture)).unwrap();
        s.menu.page = page;
        s.menu.cursor[page] = on_page(&s, page).iter().position(|&i| i == o).unwrap();
        assert_eq!(texts(&s, "reflection_stability"), ["default (on)", "off", "on"]);
        assert!(wrap(s.opts[o].def.about, usize::from(COLUMNS - 2)).len() <= ABOUT_ROWS);
        act_on(&mut s, CONFIRM);
        act_on(&mut s, RIGHT);
        act_on(&mut s, CONFIRM);
        assert_eq!(value_text(&s.opts[o]), "off");
        assert_eq!(when_badge(s.opts[o].when(s.live)).text, "RESTART");
        assert_eq!(s.opts[o].written(), None);
        let changes = changed(&s);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].group, "Picture");
        assert!(changes[0].waits);
        let saved = std::fs::read_to_string(&s.path).unwrap();
        assert!(saved.contains("reflection_stability = off"));
        change(&mut s, o, None);
        assert!(changed(&s).is_empty());
        assert!(std::fs::read_to_string(&s.path).unwrap().contains("reflection_stability = default"));
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn unsaved_reflection_stability_does_not_claim_a_pending_restart() {
        let mut s = fresh("reflection-stability-missing-parent");
        s.path = s.path.join("settings.ini");
        let o = option(&s, "reflection_stability");
        let off = choice(&s, o, "off");
        let before = s.file.text();
        change(&mut s, o, off);
        assert_eq!(s.opts[o].wanted, None);
        assert_eq!(s.file.text(), before);
        assert!(changed(&s).is_empty());
        assert!(s.menu.note.as_deref().is_some_and(|n| n.contains("Not saved")));
    }

    #[test]
    fn fsr3_tuning_is_on_the_picture_page_and_fits_its_rows() {
        let def = larp_game::settings::SETTINGS.iter().find(|d| d.key == "fsr3_tuning").expect("fsr3_tuning setting");
        let lines = wrap(def.about, usize::from(COLUMNS - 2));
        assert!(lines.len() <= ABOUT_ROWS, "fsr3_tuning about takes {} lines", lines.len());
        // On every card's Picture page, after the upscaler's sharpening.
        let s = fresh("fsr3-tuning");
        for host in [NVIDIA, AMD, INTEL] {
            on_card(host, false);
            let keys = picture_keys(&s);
            let at = keys.iter().position(|k| *k == "fsr3_tuning").expect("in the menu");
            assert_eq!(keys[at - 1], "upscaler_sharpening", "{host:#x}");
        }
        assert_eq!(texts(&s, "fsr3_tuning"), ["default (off)", "off", "stability", "motion"]);
        for text in texts(&s, "fsr3_tuning") {
            let editing = format!("< {text} >");
            assert!(VALUE_AT as usize + editing.len() < WHEN_AT as usize, "{editing:?} runs into the timing");
        }
        // Live: no frame reset and no restart.
        let o = &s.opts[option(&s, "fsr3_tuning")];
        assert_eq!(o.def.when, When::Now);
        assert!(!o.def.target.in_block());
        // `settings.ini` takes each by its name.
        assert_eq!(super::super::parse(def, "default"), Some(None));
        assert_eq!(super::super::parse(def, "Stability"), Some(Some(1)));
        assert_eq!(super::super::parse(def, "motion"), Some(Some(2)));
        assert_eq!(super::super::parse(def, "custom"), None);
        // Its status lines fit the rows under the option.
        let width = usize::from(COLUMNS - 2);
        for status in [
            "Not in effect: FSR 4.1.2 runs, and only FSR 3.1 takes it.",
            "Sent when FSR 3.1 makes the title's context.",
            "FSR 3.1.2 takes the velocity factor of it only.",
        ] {
            assert!(status.len() <= width, "{status:?}");
        }
    }

    #[test]
    fn a_long_status_wraps_into_the_rows_the_effect_leaves_free() {
        let width = (COLUMNS - 2) as usize;
        // Short: the effect on top, the status on the last row.
        let rows = effect_and_state("Takes effect at once.", "XeSS: taken at the title's next present.");
        assert_eq!(rows.len(), EFFECT_ROWS + 1);
        assert_eq!(rows[0], ("Takes effect at once.".to_owned(), false));
        assert_eq!(rows[EFFECT_ROWS], ("XeSS: taken at the title's next present.".to_owned(), true));
        // A status of two rows' length: whole, on the rows the effect leaves.
        let long = "Not there: XeSS: no libxess_fg.dll in C:\\games\\bin\\xess: copy it from Intel's SDK. Nothing generates.";
        assert!(long.len() > width);
        let rows = effect_and_state("Takes effect at once.", long);
        let state: Vec<_> = rows.iter().filter(|r| r.1).map(|r| r.0.as_str()).collect();
        assert_eq!(state.join(" "), long);
        assert!(rows.iter().all(|r| r.0.len() <= width), "{rows:?}");
        // Longer than every free row: cut short, never past the edge.
        let rows = effect_and_state("Takes effect at once.", &long.repeat(3));
        assert_eq!(rows.len(), EFFECT_ROWS + 1);
        assert!(rows.iter().all(|r| r.0.len() <= width), "{rows:?}");
        assert!(rows[EFFECT_ROWS].0.ends_with("..."));
        // No effect: the status may take every row.
        assert_eq!(effect_and_state("", "x"), [(String::new(), false), (String::new(), false), ("x".to_owned(), true)]);
    }

    #[test]
    fn the_last_page_needs_a_second_enter_and_moving_disarms() {
        let mut s = fresh("exit-arm");
        assert!(PAGES[s.menu.page].is_none());
        assert_eq!(EXITS.last(), Some(&Exit::Quit));
        act_on(&mut s, CONFIRM);
        assert!(s.menu.exit_armed && s.menu.open);
        act_on(&mut s, BACK);
        assert!(!s.menu.exit_armed && s.menu.open);
        act_on(&mut s, CONFIRM);
        act_on(&mut s, DOWN);
        assert_eq!(s.menu.exit_cursor, 1);
        assert!(!s.menu.exit_armed);
        // Up from the first row is the quit, which asks as the restarts do.
        act_on(&mut s, UP);
        act_on(&mut s, UP);
        assert_eq!(EXITS[s.menu.exit_cursor], Exit::Quit);
        act_on(&mut s, CONFIRM);
        assert!(s.menu.exit_armed && s.menu.open);
        assert_eq!(s.menu.note.as_deref(), Some("Press Enter again to quit the game."));
        act_on(&mut s, RIGHT);
        assert_eq!(s.menu.page, 0);
        assert!(!s.menu.exit_armed);
        // Closing the menu disarms as well.
        s.menu.page = PAGE_COUNT - 1;
        act_on(&mut s, CONFIRM);
        close(&mut s);
        assert!(!s.menu.exit_armed);
    }

    #[test]
    fn a_restart_lists_what_the_menu_changed_in_the_menus_order() {
        let mut s = fresh("restart-changed");
        assert!(changed(&s).is_empty());
        assert!(restart_list(&s, Exit::Keep).1.is_empty());
        // Changed later in the run, but earlier in the menu.
        let (dlc, picture) = (option(&s, "ultimate_edition"), option(&s, "resolution"));
        s.opts[dlc].wanted = Some(1);
        s.opts[picture].wanted = Some(0);
        // In effect already, as a change that takes effect at once is.
        s.opts[picture].running = Some(0);
        let lines = changed(&s);
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0].group, lines[0].label.as_str()), ("Picture", s.opts[picture].def.label));
        assert_eq!((lines[1].group, lines[1].label.as_str()), ("DLC", s.opts[dlc].def.label));
        assert_eq!(lines[0].from, s.opts[picture].text(None));
        assert_eq!(lines[0].to, s.opts[picture].def.choices[0].text);
        assert!(!lines[0].waits && lines[1].waits);
        // Kept: gained, from the start's value to the new one.
        let (heading, kept, gained) = restart_list(&s, Exit::Keep);
        assert!(gained && kept == lines, "{heading}");
        assert!(heading.starts_with("2 changed") && heading.contains("1 taking effect"), "{heading}");
        // As started: lost, from the new value back to the start's.
        let (_, discarded, gained) = restart_list(&s, Exit::AsStarted);
        assert!(!gained);
        assert_eq!(discarded[0].from, lines[0].to);
        assert_eq!(discarded[0].to, lines[0].from);
        // A value the file had at the start and still has is no change.
        s.launch.wanted[dlc] = (Some(1), None);
        assert_eq!(changed(&s).len(), 1);
    }

    #[test]
    fn safe_mode_lists_the_launchers_options_then_the_files() {
        let mut s = fresh("restart-safe");
        let reflection = option(&s, "reflection_stability");
        let zoom = option(&s, "map_unzoom");
        let preview = restart_list(&s, Exit::Safe).1;
        assert_eq!(preview.len(), 2);
        assert_eq!(preview[0].label, s.opts[zoom].def.label);
        assert_eq!((preview[0].from.as_str(), preview[0].to.as_str()), ("default (2x)", "1x"));
        assert_eq!(preview[1].label, s.opts[reflection].def.label);
        assert_eq!((preview[1].from.as_str(), preview[1].to.as_str()), ("default (on)", "off"));
        s.launch.safe = true;
        let back = restart_list(&s, Exit::Keep).1;
        assert_eq!((back[0].from.as_str(), back[0].to.as_str()), ("1x", "default (2x)"));
        assert_eq!((back[1].from.as_str(), back[1].to.as_str()), ("off", "default (on)"));
        let stock = choice(&s, zoom, "1x");
        s.opts[zoom].running = stock;
        let wide = choice(&s, zoom, "4x");
        change(&mut s, zoom, wide);
        assert_eq!(s.opts[zoom].running, stock);
        assert_eq!(s.opts[zoom].wanted, wide);
        std::fs::remove_file(&s.path).unwrap();
        s.launch.safe = false;
        s.opts[zoom].wanted = stock;
        s.opts[reflection].wanted = choice(&s, reflection, "off");
        assert!(restart_list(&s, Exit::Safe).1.is_empty());
        s.launch.launcher = super::super::launcher_options("gamescope=1\tVKD3D_CONFIG=dxr11\tbroken\t");
        let untested = s.opts.iter().position(|o| o.def.page == Page::Untested).unwrap();
        let picture = option(&s, "resolution");
        s.opts[untested].wanted = Some(0);
        s.opts[picture].wanted = Some(0);
        let (heading, lines, gained) = restart_list(&s, Exit::Safe);
        assert!(!gained && heading.starts_with("4 not used"), "{heading}");
        let order: Vec<_> = lines.iter().map(|c| (c.group, c.label.as_str())).collect();
        assert_eq!(
            order,
            [
                ("Launcher", "gamescope"),
                ("Launcher", "VKD3D_CONFIG"),
                ("Picture", s.opts[picture].def.label),
                ("Untested", s.opts[untested].def.label),
            ]
        );
        assert_eq!((lines[0].from.as_str(), lines[0].to.as_str()), ("1", "default"));
        assert_eq!(lines[2].to, s.opts[picture].text(None));
        // From a run in safe mode a plain restart brings them back.
        s.launch.safe = true;
        let (heading, back, gained) = restart_list(&s, Exit::Keep);
        assert!(gained && heading.starts_with("Leaves safe mode"), "{heading}");
        assert_eq!((back[0].from.as_str(), back[0].to.as_str()), ("default", "1"));
    }

    #[test]
    fn a_restart_as_started_puts_the_settings_file_back() {
        let mut s = fresh("restart-put-back");
        s.launch.text = "; kept comment\n[picture]\nresolution = default\n".to_owned();
        s.file = file::File::parse(&s.launch.text);
        s.file.set("resolution", "auto", Page::Picture);
        save(&s.path, &s.file.text()).unwrap();
        put_back(&s).unwrap();
        let text = std::fs::read_to_string(&s.path).unwrap();
        let _ = std::fs::remove_file(&s.path);
        assert_eq!(text, s.launch.text);
    }

    /// A panel as text: a row to a line, each span at its column.
    fn drawn(panel: &Panel) -> String {
        let mut out = String::new();
        for row in &panel.rows {
            let mut line = String::new();
            for span in &row.spans {
                let at = usize::from(span.column);
                assert!(line.chars().count() <= at, "{:?} runs into {:?}", line, span.text);
                while line.chars().count() < at {
                    line.push(' ');
                }
                line.push_str(&span.text);
            }
            assert!(line.chars().count() <= usize::from(panel.columns), "{line:?} is wider than the panel");
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn the_restart_page_keeps_every_line_in_its_columns() {
        let mut s = fresh("restart-panel");
        // The size of every page, with the same rules.
        let rules = |panel: &Panel| panel.rows.iter().filter(|r| r.band == Band::Rule).count();
        let (rows, ruled) = (exit_panel(&s).rows.len(), rules(&exit_panel(&s)));
        assert_eq!((rows, ruled), (PANEL_ROWS, 3));
        // A page with fewer rows, as the bindings page has, is brought to it.
        let short = settled(Panel {
            columns: COLUMNS,
            rows: vec![title_row(2), rule(), row(Band::Plain, Vec::new()), row(Band::Plain, vec![span(1, "keys", Tone::Dim)])],
        });
        assert_eq!((short.rows.len(), rules(&short)), (PANEL_ROWS, 2));
        assert_eq!(short.rows[PANEL_ROWS - 1].spans[0].text, "keys");
        assert_eq!(short.rows[PANEL_ROWS - 2].band, Band::Rule);
        assert_eq!(settled(exit_panel(&s)).rows.len(), PANEL_ROWS);
        // More lines than fit, with values and names longer than their columns.
        s.launch.launcher = (0..12)
            .map(|i| (format!("A_LAUNCHER_OPTION_WITH_A_LONG_NAME_{i}"), "a value that is far too long for its column".to_owned()))
            .collect();
        for i in 0..s.opts.len() {
            s.opts[i].wanted = Some(0);
        }
        for cursor in 0..EXITS.len() {
            for armed in [false, true] {
                for safe in [false, true] {
                    s.menu.exit_cursor = cursor;
                    s.menu.exit_armed = armed;
                    s.launch.safe = safe;
                    let panel = exit_panel(&s);
                    assert_eq!(panel.rows.len(), rows);
                    let text = drawn(&panel);
                    if std::env::var_os("LARP_SHOW_PANELS").is_some() {
                        println!("{text}");
                    }
                    assert_eq!(text.contains("Enter again"), armed);
                }
            }
        }
        s.menu.exit_cursor = 2;
        s.launch.safe = false;
        let text = drawn(&exit_panel(&s));
        assert!(text.contains("more; the log lists them all"), "{text}");
        assert!(text.contains("- Launcher"), "{text}");
    }

    #[test]
    fn the_restart_pages_texts_fit_their_rows() {
        for kind in EXITS {
            let lines = wrap(kind.about(), usize::from(COLUMNS - 2));
            assert!(lines.len() <= ABOUT_ROWS, "{kind:?}: about takes {} lines", lines.len());
            assert!(usize::from(LABEL_AT) + kind.label().len() < usize::from(VALUE_AT));
        }
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("a value too long for its column", 10), "a value ..");
        assert_eq!(change_text("title", "auto", 35), "title -> auto");
        assert_eq!(change_text("default (DLSS where the card has it)", "off", 35), "default (DLSS where the ca.. -> off");
        assert_eq!(change_text("a long value", "another value as long as the column", 35).chars().count(), 35);
        // The longest label of an option still leaves its page's name clear.
        let named = PAGE_NAMES.iter().zip(PAGES).filter(|(_, page)| page.is_some());
        assert!(named.chain([(&"Launcher", None)]).all(|(n, _)| n.len() < usize::from(OPTION_AT - GROUP_AT)));
    }

    #[test]
    fn switching_from_bindings_does_not_corrupt_destination_scroll() {
        let mut menu = Menu {
            page: 2, // Bindings
            bind_cursor: 20,
            cursor: [0; PAGE_COUNT],
            top: [0, 0, 7, 0, 0, 0, 0],
            ..Default::default()
        };
        menu.page = 4; // Untested
        sync_scroll_for_active_page(&mut menu);
        assert_eq!(menu.top[4], 0);
        menu.page = 2; // Back to Bindings
        sync_scroll_for_active_page(&mut menu);
        assert_eq!(menu.top[2], 7);
    }

    #[test]
    fn confirming_custom_value_without_moving_keeps_it() {
        use larp_game::settings::{SETTINGS, size};
        let res_def = SETTINGS.iter().find(|d| d.key == "resolution").unwrap();
        let mut s = State {
            path: std::env::temp_dir().join("larp-menu-test-settings.ini"),
            file: file::File::parse("[picture]\nresolution = 2560x1600\n"),
            opts: vec![super::super::Opt {
                def: res_def,
                wanted: None,
                custom_wanted: Some(("2560x1600".to_owned(), size(2560, 1600))),
                running: None,
                custom_running: Some(("2560x1600".to_owned(), size(2560, 1600))),
                queued: None,
                title: None,
                env: None,
            }],
            menu: Menu {
                open: true,
                page: 0,
                ..Default::default()
            },
            manager: None,
            live: false,
            compare_restart: false,
            applied: false,
            launch: Default::default(),
            gated: false,
        };
        // Open edit picker on the custom value (slot 0) and confirm immediately.
        act_on(&mut s, CONFIRM);
        assert_eq!(s.menu.edit, Some(0));
        act_on(&mut s, CONFIRM);
        assert_eq!(s.menu.edit, None);
        assert_eq!(s.opts[0].wanted_text(), "2560x1600");
        assert!(s.opts[0].custom_wanted.is_some());

        // Open edit picker, move right to slot 1 (`default`), and confirm to replace.
        act_on(&mut s, CONFIRM);
        act_on(&mut s, RIGHT);
        assert_eq!(s.menu.edit, Some(1));
        act_on(&mut s, CONFIRM);
        assert_eq!(s.menu.edit, None);
        assert_eq!(s.opts[0].wanted, None);
        assert!(s.opts[0].custom_wanted.is_none());
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn map_unzoom_menu_timing_and_status_reflect_hook_state() {
        let _guard = menuhook::MAP_ZOOM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_floor = menuhook::map_min_zoom_hooked();
        let prev_life = menuhook::map_lifecycle_hooked();
        let prev_factor = menuhook::current_unzoom();

        let mut s = fresh("map-unzoom-hook-state");
        let opt_idx = option(&s, "map_unzoom");
        let opt_page = s.opts[opt_idx].def.page;
        let page = PAGES.iter().position(|p| *p == Some(opt_page)).unwrap();
        let row_pos = on_page(&s, page).iter().position(|&o| o == opt_idx).unwrap();
        s.menu.page = page;
        s.menu.cursor[page] = row_pos;
        sync_scroll_for_active_page(&mut s.menu);

        let selected_badge = |panel: &Panel| -> Option<Badge> {
            panel.rows.iter().find_map(|r| match r.band {
                Band::MenuRow { selected: true, badge, .. } => badge,
                _ => None,
            })
        };

        // 1. Floor hook unavailable: never claims LIVE, even in safe mode with differing saved value.
        menuhook::set_map_min_zoom_hooked(false);
        menuhook::set_map_lifecycle_hooked(false);
        menuhook::ask_map_unzoom(2.0);
        let panel = settings_panel(&s, page, opt_page);
        assert_eq!(selected_badge(&panel), Some(BADGE_UNAVAIL));
        let text = drawn(&panel);
        assert!(text.contains("Saved to settings.ini; inactive on this build."), "{text}");
        assert!(text.contains("Map zoom-out hook unavailable for this build; stock limit kept."), "{text}");
        assert!(!text.contains("Takes effect at once."), "{text}");

        let four = super::super::parse(s.opts[opt_idx].def, "4x").unwrap();
        let one = super::super::parse(s.opts[opt_idx].def, "1x").unwrap();
        change(&mut s, opt_idx, four);
        assert_eq!(s.opts[opt_idx].wanted, four);
        assert_eq!(s.opts[opt_idx].running, None);
        assert_eq!(menuhook::current_unzoom(), 2.0);
        let (heading, lines, _) = restart_list(&s, Exit::Keep);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].saved_only && !lines[0].waits);
        assert!(heading.contains("saved to settings.ini"), "{heading}");
        assert!(!heading.contains("taking effect with this restart"), "{heading}");

        s.launch.safe = true;
        s.opts[opt_idx].running = one;
        let panel = settings_panel(&s, page, opt_page);
        assert_eq!(selected_badge(&panel), Some(BADGE_UNAVAIL));
        let text = drawn(&panel);
        assert!(text.contains("Map zoom-out hook unavailable for this build; stock limit kept."), "{text}");
        assert!(!text.contains("This run: 1x."), "{text}");

        // 2. Floor hook installed, lifecycle refresh unavailable: REOPEN badge + applies for next open.
        s.launch.safe = false;
        s.opts[opt_idx].wanted = None;
        s.opts[opt_idx].running = None;
        menuhook::set_map_min_zoom_hooked(true);
        menuhook::set_map_lifecycle_hooked(false);
        menuhook::ask_map_unzoom(2.0);
        let panel = settings_panel(&s, page, opt_page);
        assert_eq!(selected_badge(&panel), Some(BADGE_REOPEN));
        let text = drawn(&panel);
        assert!(text.contains("Takes effect next time the pause map opens (live refresh unavailable)."), "{text}");
        assert!(text.contains("reopen map on change"), "{text}");
        assert!(!text.contains("Takes effect at once."), "{text}");
        change(&mut s, opt_idx, four);
        assert_eq!(s.opts[opt_idx].running, four);
        assert_eq!(menuhook::current_unzoom(), 4.0);
        let (heading, lines, _) = restart_list(&s, Exit::Keep);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].saved_only && !lines[0].waits);
        assert!(heading.contains("saved to settings.ini"), "{heading}");
        assert!(!heading.contains("in effect already"), "{heading}");

        // 3. Both floor and lifecycle hooks installed: LIVE badge + immediate effect.
        menuhook::set_map_lifecycle_hooked(true);
        let panel = settings_panel(&s, page, opt_page);
        assert_eq!(selected_badge(&panel), Some(BADGE_LIVE));
        let text = drawn(&panel);
        assert!(text.contains("Takes effect at once."), "{text}");
        assert!(text.contains("The exterior pause map can zoom out 4x further than stock."), "{text}");
        let (heading, lines, _) = restart_list(&s, Exit::Keep);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].saved_only && !lines[0].waits);
        assert!(heading.contains("in effect already"), "{heading}");

        // 4. Both hooks installed in safe mode: RESTART badge + keeps stock 1x for this run.
        s.launch.safe = true;
        s.opts[opt_idx].running = one;
        menuhook::ask_map_unzoom(1.0);
        let panel = settings_panel(&s, page, opt_page);
        assert_eq!(selected_badge(&panel), Some(BADGE_RESTART));
        let text = drawn(&panel);
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("safe mode keeps the stock map zoom-out limit"), "{text}");
        assert!(text.contains("This run: 1x."), "{text}");

        menuhook::set_map_min_zoom_hooked(prev_floor);
        menuhook::set_map_lifecycle_hooked(prev_life);
        menuhook::ask_map_unzoom(prev_factor);
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn extra_reset_fields_require_compare_restart_hook_for_live_reset() {
        let mut s = fresh("compare-restart");
        s.live = true;
        s.compare_restart = false;
        let bvh = option(&s, "bvh_quality");
        let amb = option(&s, "ambient_lighting_quality");
        // Without compare_restart hooked, extra reset-callback-only fields degrade to Start,
        // while fields natively checked by the title stay Reset.
        assert!(matches!(
            effective_timing(&s, &s.opts[bvh], Some(4)),
            Timing::When(When::Start("no hook of the settings manager's restart check"))
        ));
        assert!(matches!(effective_timing(&s, &s.opts[amb], Some(3)), Timing::When(When::Reset)));

        s.compare_restart = true;
        assert!(matches!(effective_timing(&s, &s.opts[bvh], Some(4)), Timing::When(When::Reset)));
        let _ = std::fs::remove_file(&s.path);
    }

    #[test]
    fn clamped_shadow_settings_accept_legacy_two_and_three_as_one() {
        for key in ["directional_screen_space_shadow_quality", "world_height_shadow_quality"] {
            let def = larp_game::settings::SETTINGS
                .iter()
                .find(|d| d.key == key)
                .unwrap_or_else(|| panic!("missing {key}"));
            let max_idx = super::super::parse(def, "1").flatten().expect("choice 1");
            assert_eq!(def.choices[max_idx].text, "1");
            assert_eq!(super::super::parse(def, "2"), Some(Some(max_idx)), "{key} legacy 2");
            assert_eq!(super::super::parse(def, "2.0"), Some(Some(max_idx)), "{key} legacy 2.0");
            assert_eq!(super::super::parse(def, "3"), Some(Some(max_idx)), "{key} legacy 3");
            assert_eq!(super::super::parse(def, "3.0"), Some(Some(max_idx)), "{key} legacy 3.0");
            assert_eq!(super::super::parse(def, "0.5").flatten().map(|i| def.choices[i].text), Some("0.5"));
            assert_eq!(super::super::parse(def, "4"), None, "{key} out of range 4");
        }
        // Other settings must not alias 2 or 3 to 1.
        let phys = larp_game::settings::SETTINGS
            .iter()
            .find(|d| d.key == "physics_quality")
            .unwrap();
        assert_eq!(super::super::parse(phys, "2"), None);
        assert_eq!(super::super::parse(phys, "3"), None);
    }
}
