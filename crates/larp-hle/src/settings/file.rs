//! The settings file: an ini of `key = value` lines under `[section]`
//! headers, with `;` or `#` comments. Kept as its lines, so that a value
//! changed from the menu replaces its one line and every comment stays.

use larp_game::settings::{Page, SETTINGS, Setting, When};

#[derive(Clone)]
pub(super) struct File {
    lines: Vec<String>,
}

/// One `key = value` line: its number (from 1), the key and the value,
/// trimmed, without an inline comment.
pub(super) struct Entry<'a> {
    pub(super) line: usize,
    pub(super) key: &'a str,
    pub(super) value: &'a str,
}

/// A line's key and value, if it is a `key = value` line.
fn entry(line: &str) -> Option<(&str, &str)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with([';', '#', '[']) {
        return None;
    }
    let (key, value) = t.split_once('=')?;
    let value = value.split([';', '#']).next().unwrap_or("");
    Some((key.trim(), value.trim()))
}

/// The section a page's options are in.
pub(super) fn section(page: Page) -> &'static str {
    match page {
        Page::Picture => "picture",
        Page::Controls => "controls",
        Page::Bindings => "bindings",
        Page::Dlc => "dlc",
        Page::Untested => "untested",
        Page::Hud => "hud",
    }
}

impl File {
    pub(super) fn parse(text: &str) -> File {
        File {
            lines: text.lines().map(str::to_owned).collect(),
        }
    }

    /// Lines that are not entries, comments, blank or a section header.
    pub(super) fn strays(&self) -> impl Iterator<Item = usize> + '_ {
        self.lines.iter().enumerate().filter_map(|(i, l)| {
            let t = l.trim();
            let plain = t.is_empty()
                || t.starts_with([';', '#'])
                || (t.starts_with('[') && t.ends_with(']'));
            (!plain && entry(l).is_none()).then_some(i + 1)
        })
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.lines.iter().enumerate().filter_map(|(i, l)| {
            entry(l).map(|(key, value)| Entry {
                line: i + 1,
                key,
                value,
            })
        })
    }

    /// `key = value` in place of the key's last line; a key the file does
    /// not have goes at the end of its section, a section it does not have
    /// at the end of the file.
    pub(super) fn set(&mut self, key: &str, value: &str, page: Page) {
        let line = format!("{key} = {value}");
        if let Some(i) = self
            .lines
            .iter()
            .rposition(|l| entry(l).is_some_and(|(k, _)| k == key))
        {
            self.lines[i] = line;
            return;
        }
        let header = format!("[{}]", section(page));
        match self.lines.iter().position(|l| l.trim() == header) {
            Some(start) => {
                // After the section's last entry, or its header.
                let end = self.lines[start + 1..]
                    .iter()
                    .position(|l| l.trim().starts_with('['))
                    .map_or(self.lines.len(), |n| start + 1 + n);
                let after = (start + 1..end)
                    .rev()
                    .find(|&i| entry(&self.lines[i]).is_some())
                    .unwrap_or(start);
                self.lines.insert(after + 1, line);
            }
            None => {
                self.lines.push(String::new());
                self.lines.push(header);
                self.lines.push(line);
            }
        }
    }

    pub(super) fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        text.push('\n');
        text
    }
}

/// The values an option takes, for its comment and for a warning.
pub(super) fn values(setting: &Setting) -> String {
    if setting.target == larp_game::settings::Target::HudCycleCount {
        return "1 to 8 (default 8)".into();
    }
    let numbers: Vec<Option<i64>> = setting
        .choices
        .iter()
        .map(|c| c.text.parse::<i64>().ok().filter(|&n| n as f64 == c.value))
        .collect();
    let consecutive = numbers.len() > 4
        && numbers.iter().all(Option::is_some)
        && numbers
            .windows(2)
            .all(|w| w[1].unwrap() == w[0].unwrap() + 1);
    if consecutive {
        return format!(
            "default, {} to {}",
            setting.choices[0].text,
            setting.choices[setting.choices.len() - 1].text
        );
    }
    let mut out = String::from("default");
    for c in setting.choices {
        out.push_str(", ");
        out.push_str(c.text);
    }
    match setting.target {
        larp_game::settings::Target::OutputSize { .. } => {
            out.push_str(", or an even WxH (640..=4096 x 360..=2160, 4:3..=32:9, <= 3840x2160 pixels)");
        }
        larp_game::settings::Target::FovScale => {
            out.push_str(", or any number 0.5 to 2.0");
        }
        larp_game::settings::Target::MapUnzoom => {
            out.push_str(", or any factor 1 to 6 (optional x)");
        }
        _ => {}
    }
    out
}

/// When a change takes effect, as the file's comments and the menu say it.
pub(super) fn when(when: When) -> String {
    match when {
        When::Now => "Takes effect at once.".into(),
        When::Reset => "Takes effect at once: the title makes its renderer's resources again.".into(),
        When::Start(why) => format!("Takes effect at the next start ({why})."),
    }
}

/// The file as it is written when there is none: every option at its
/// default, which leaves the title's own values.
pub(super) fn default_text() -> String {
    let mut out = String::from(
        "; The compatibility layer's settings for this title: the title's graphics settings, which the
; console build has no menu for, and the layer's own options.
;
; `default` leaves the title's own value (the layer's, for one of the layer's options): with every key at
; default this file changes nothing. The menu over the game (F10) shows the same options and writes
; each change here at once, keeping these comments. An environment variable that sets the same thing
; (each option's comment names it) wins over this file. Unknown keys and values not listed are
; reported in the log and ignored.
",
    );
    for page in [Page::Picture, Page::Controls, Page::Dlc, Page::Untested, Page::Hud] {
        out.push('\n');
        match page {
            Page::Picture => out.push_str("; Settings whose effect was read in the title's code.\n"),
            Page::Controls => out.push_str("; Controls: native mouse, wheel, auto-centre, and live button prompts.\n"),
            Page::Bindings => continue,
            Page::Hud => out.push_str("; F9 performance overlay.\n"),
            Page::Dlc => out.push_str(
                "; DLC: offline allowlist for the two named Xbox Store add-ons (also `licenses` in options.ini).\n",
            ),
            Page::Untested => out.push_str(
                "; Untested: settings the title reads whose effect on this host is not known. Quality levels:\n\
                 ; low, medium, high, ultra.\n",
            ),
        }
        out.push_str(&format!("[{}]\n", section(page)));
        for s in SETTINGS.iter().filter(|s| s.page == page) {
            out.push('\n');
            out.push_str(&format!("; {}. {}\n", s.label, s.about));
            let mut tail = format!("Values: {}. {}", values(s), when(s.when));
            if let Some(var) = s.env {
                tail.push_str(&format!(" {var} wins over it."));
            }
            out.push_str(&format!("; {tail}\n"));
            out.push_str(&format!("{} = default\n", s.key));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_preferences_round_trip_in_an_existing_settings_file() {
        let old = "[picture]\nresolution = auto\n; user comment\n";
        let mut file = File::parse(old);
        let choices = [
            ("hud_mode", "full"),
            ("hud_layout", "pacing"),
            ("hud_scale", "112.5%"),
            ("hud_transparency", "15%"),
        ];
        file.set("hud_layout", "slim", Page::Hud);
        for (key, value) in choices {
            file.set(key, value, Page::Hud);
            assert!(default_text().contains(&format!("{key} = default")));
        }
        let text = file.text();
        assert!(text.starts_with(old));
        assert_eq!(text.matches("[hud]").count(), 1);
        let file = File::parse(&text);
        for (key, value) in choices {
            let def = SETTINGS.iter().find(|s| s.key == key).unwrap();
            assert!(super::super::parse(def, value).unwrap().is_some());
            let mut matching = file.entries().filter(|e| e.key == key);
            assert_eq!(matching.next().unwrap().value, value);
            assert!(matching.next().is_none());
        }
    }

    #[test]
    fn default_text_includes_controls_section_and_keys() {
        let text = default_text();
        assert!(text.contains("[controls]"));
        for key in [
            "input_method",
            "mouse_sensitivity",
            "mouse_invert_y",
            "mouse_aim_assist",
            "wheel_sensitivity",
            "vehicle_auto_centre",
            "prompts",
        ] {
            assert!(
                text.contains(&format!("{key} = default")),
                "missing default key {key}"
            );
        }
    }
}
