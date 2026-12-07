//! The settings menu over the game: toggled with F10, driven by a pad's
//! d-pad or left stick, A and B and the shoulders, or by the keyboard's
//! arrows, Enter, Escape, Tab and the page keys (`crate::modules::gameinput`
//! gives the buttons held at each of its polls). While it is open, and
//! until everything is let go after it closes, the title is given no pad
//! or keyboard input. Drawn by `larp_gpu::overlay`. Its last page quits
//! the game cleanly, as closing its window does (which a window manager's
//! close cannot reach when the game runs inside gamescope).

use std::time::{Duration, Instant};

use larp_game::settings::{Page, Target, When};
use larp_gpu::overlay::{self, Band, Panel, Row, Span, Tone};

use crate::modules::gameinput::bindings;

use super::{Pick, QUEUED, State, file, save, state};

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
    /// The quit row asked for a second Enter.
    quit_armed: bool,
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

const PAGE_COUNT: usize = 6;
/// The menu's pages: the settings file's, then the quit page (`None`).
const PAGES: [Option<Page>; PAGE_COUNT] = [
    Some(Page::Picture),
    Some(Page::Controls),
    Some(Page::Bindings),
    Some(Page::Dlc),
    Some(Page::Untested),
    None,
];
const PAGE_NAMES: [&str; PAGE_COUNT] = ["Picture", "Controls", "Keys", "DLC", "Untested", "Quit"];
const TAB_START_COLUMN: u16 = 12;

/// The options of page `page`, by index into the state's.
fn on_page(s: &State, page: usize) -> Vec<usize> {
    (0..s.opts.len())
        .filter(|&i| Some(s.opts[i].def.page) == PAGES[page])
        .collect()
}

/// Where `pick` stands in an option's picks: the default first.
fn index(pick: Pick) -> usize {
    pick.map_or(0, |i| i + 1)
}

fn pick(index: usize) -> Pick {
    index.checked_sub(1)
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
    s.menu.quit_armed = false;
    s.menu.swallow = true;
    overlay::hide();
}

fn act_on(s: &mut State, act: u32) {
    let page = s.menu.page;
    if PAGES[page].is_none() {
        act_on_quit(s, act);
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
        let n = s.opts[o].def.choices.len() + 1 + usize::from(has_custom);
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            if has_custom {
                // Slot 0 keeps the current custom value untouched; slots >= 1
                // explicitly replace it with `default` or a listed preset.
                if let Some(idx) = e.checked_sub(1) {
                    change(s, o, pick(idx));
                }
            } else {
                change(s, o, pick(e));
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
                    index(s.opts[o].wanted)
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

/// The quit page: Enter asks for a second Enter, which ends the game the
/// way closing its window does (`lifecycle::end_title`: the title is
/// suspended as the console suspends it, then the process ends).
fn act_on_quit(s: &mut State, act: u32) {
    let page = s.menu.page;
    s.menu.note = None;
    if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (page + PAGES.len() - 1) % PAGES.len();
        s.menu.quit_armed = false;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (page + 1) % PAGES.len();
        s.menu.quit_armed = false;
    } else if act & CONFIRM != 0 {
        if s.menu.quit_armed {
            println!("settings       menu: quit game");
            close(s);
            crate::modules::lifecycle::end_title("quit from the menu", Box::new(|| {}));
            return;
        }
        s.menu.quit_armed = true;
        s.menu.note = Some("Press Enter again to quit the game.".to_owned());
    } else if act & BACK != 0 {
        if s.menu.quit_armed {
            s.menu.quit_armed = false;
        } else {
            close(s);
            return;
        }
    }
    sync_scroll_for_active_page(&mut s.menu);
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
    // A DLC entry does nothing in this run, so one the file did not take
    // did not change at all: keep the old value to let the next try write.
    let before = start_only.then(|| (opt.wanted, opt.custom_wanted.clone(), s.file.clone()));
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
    let opt = &mut s.opts[o];
    let when = match (start_only, opt.when(s.live)) {
        (true, _) => When::Start("the title asks for durable licences once, when its content starts"),
        (false, when) => when,
    };
    let when = match when {
        w @ (When::Now | When::Reset) if !def.target.in_block() => {
            opt.running = to;
            opt.custom_running = None;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            if w == When::Now { "at once, by the layer" } else { "at the title's frame reset, which the layer asks for" }
                .to_owned()
        }
        w @ (When::Now | When::Reset) => {
            opt.queued = Some(to);
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
            if w == When::Now { "at once" } else { "at once, by the title's frame reset" }.to_owned()
        }
        When::Start(why) => format!("at the next start ({why})"),
    };
    println!(
        "settings       menu: {} {} -> {}, {when}; {saved}",
        def.key,
        was,
        opt.text(to)
    );
    s.menu.note =
        start_only.then(|| "Saved for next start; restart before loading a save with DLCs enabled.".to_owned());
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

fn when_text(when: When) -> (&'static str, Tone) {
    match when {
        When::Now => ("now", Tone::Now),
        When::Reset => ("now, resets", Tone::Now),
        When::Start(_) => ("next start", Tone::Later),
    }
}

fn title_row(page: usize) -> Row {
    let mut title = vec![span(1, "Settings", Tone::Heading)];
    let mut column = TAB_START_COLUMN;
    for (i, name) in PAGE_NAMES.iter().enumerate() {
        let tone = if i == page { Tone::Value } else { Tone::Dim };
        let text = if i == page {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        let width = text.len() as u16 + 1;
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
        let Some(index) = (top + slot < rows_len).then_some(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = index == at;
        if let Some(control) = list.get(index) {
            let label_tone = if selected { Tone::Heading } else { Tone::Text };
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, control.label, label_tone),
                    span(VALUE_AT, control.keys.clone(), Tone::Value),
                    span(WHEN_AT, "Enter", Tone::Dim),
                ],
            ));
        } else {
            let label_tone = if selected { Tone::Heading } else { Tone::Text };
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, "Reset all to defaults", label_tone),
                    span(
                        VALUE_AT,
                        if s.menu.bind_reset_armed {
                            "Enter again"
                        } else {
                            "Enter"
                        },
                        Tone::Value,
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
    rows.push(row(Band::Plain, vec![span(1, note, Tone::Later)]));
    let hints = if s.menu.bind_capture.is_some() {
        "Press a key or mouse button   B/Esc cancel   F10 hide"
    } else if at == reset {
        "Up/Down move   Left/Right page   A/Enter reset   B/Esc close   F10 hide"
    } else {
        "Up/Down move   Left/Right page   A/Enter rebind   B/Esc close   F10 hide"
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

fn show_quit(s: &State) {
    let page = s.menu.page;
    let mut rows = Vec::new();
    rows.push(title_row(page));
    rows.push(row(
        Band::Plain,
        vec![span(1, "End the game the way closing its window does.", Tone::Dim)],
    ));
    rows.push(rule());
    rows.push(row(
        Band::Selected,
        vec![
            span(LABEL_AT, "Quit game", Tone::Heading),
            span(VALUE_AT, if s.menu.quit_armed { "Enter again" } else { "Enter" }, Tone::Value),
        ],
    ));
    for _ in 1..VISIBLE {
        rows.push(row(Band::Plain, Vec::new()));
    }
    rows.push(rule());
    let about = "The title is suspended as the console suspends it before it is ended, then the game closes. \
                 Use this inside gamescope, where closing the window ends gamescope instead of the game.";
    let mut lines = wrap(about, (COLUMNS - 2) as usize);
    lines.resize(ABOUT_ROWS, String::new());
    for line in lines.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }
    let note = s.menu.note.clone().unwrap_or_default();
    rows.push(row(Band::Plain, vec![span(1, note, Tone::Later)]));
    rows.push(rule());
    let hints = if s.menu.quit_armed {
        "A/Enter quit   B/Esc cancel   Left/Right page   F10 hide"
    } else {
        "A/Enter quit   Left/Right page   B/Esc close   F10 hide"
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

/// The panel for the menu as it stands, shown from the next present.
fn show(s: &State) {
    let page = s.menu.page;
    let Some(this_page) = PAGES[page] else {
        show_quit(s);
        return;
    };
    if this_page == Page::Bindings {
        show_bindings(s);
        return;
    }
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
        Page::Untested => "Read by the title; their effect on this host is not known.",
    };
    rows.push(row(
        Band::Plain,
        vec![
            span(1, about_page, Tone::Dim),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for slot in 0..VISIBLE {
        let Some(&o) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let opt = &s.opts[o];
        let selected = top + slot == at;
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, opt.def.label, label_tone)];
        match (&opt.env, s.menu.edit.filter(|_| selected)) {
            (Some((text, _)), _) => {
                spans.push(span(VALUE_AT, text.clone(), Tone::Fixed));
                spans.push(span(WHEN_AT, "environment", Tone::Fixed));
            }
            (None, Some(e)) => {
                let edit_text = if opt.custom_wanted.is_some() {
                    match e.checked_sub(1) {
                        None => opt.wanted_text(),
                        Some(idx) => opt.text(pick(idx)),
                    }
                } else {
                    opt.text(pick(e))
                };
                spans.push(span(
                    VALUE_AT,
                    format!("< {edit_text} >"),
                    Tone::Value,
                ));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
            (None, None) => {
                spans.push(span(VALUE_AT, opt.wanted_text(), Tone::Value));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }
    rows.push(rule());
    let selected = list.get(at).map(|&o| &s.opts[o]);
    let mut about = selected.map_or_else(Vec::new, |o| wrap(o.def.about, (COLUMNS - 2) as usize));
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }
    let (effect, effect_tone, state_line) = match selected {
        Some(o) => match (&o.env, o.def.env) {
            (Some((text, _)), Some(var)) => (
                format!("Fixed by {var}={text} in the environment; the file's value is not used."),
                Tone::Fixed,
                // How it stands all the same: what is fixed is in use.
                super::ours_status(o.def.target),
            ),
            _ => {
                let when = o.when(s.live);
                let tone = if matches!(when, When::Now | When::Reset) {
                    Tone::Now
                } else {
                    Tone::Later
                };
                let running = if o.differs_from_running() && !matches!(when, When::Now | When::Reset) {
                    format!("This run: {}.", o.running_text())
                } else {
                    super::ours_status(o.def.target)
                };
                (file::when(when), tone, running)
            }
        },
        None => (String::new(), Tone::Dim, String::new()),
    };
    let mut effect = wrap(&effect, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, effect_tone)]));
    }
    let line = s.menu.note.clone().unwrap_or(state_line);
    rows.push(row(Band::Plain, vec![span(1, line, Tone::Later)]));
    if s.manager.is_none() && selected.is_some_and(|o| o.def.target.in_block()) {
        let last = rows.len() - 1;
        rows[last] = row(
            Band::Plain,
            vec![span(
                1,
                "No hooks for this build: the title's settings are not changed.",
                Tone::Fixed,
            )],
        );
    }
    rows.push(rule());
    let hints = if s.menu.edit.is_some() {
        "Left/Right choose   A/Enter set   B/Esc cancel"
    } else {
        "Up/Down move   Left/Right page   A/Enter change   B/Esc close   F10 hide"
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

#[cfg(test)]
mod tests {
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
            applied: false,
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
    fn quit_page_needs_a_second_enter_and_back_disarms() {
        let mut s = State {
            path: std::env::temp_dir().join("larp-menu-quit-test-settings.ini"),
            file: file::File::parse(""),
            opts: Vec::new(),
            menu: Menu { open: true, page: PAGE_COUNT - 1, ..Default::default() },
            manager: None,
            live: false,
            applied: false,
        };
        act_on(&mut s, CONFIRM);
        assert!(s.menu.quit_armed && s.menu.open);
        act_on(&mut s, BACK);
        assert!(!s.menu.quit_armed && s.menu.open);
        act_on(&mut s, CONFIRM);
        act_on(&mut s, RIGHT);
        assert_eq!(s.menu.page, 0);
        assert!(!s.menu.quit_armed);
    }

    #[test]
    fn switching_from_bindings_does_not_corrupt_destination_scroll() {
        let mut menu = Menu {
            page: 2, // Bindings
            bind_cursor: 20,
            cursor: [0; PAGE_COUNT],
            top: [0, 0, 7, 0, 0, 0],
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
            applied: false,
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
}
