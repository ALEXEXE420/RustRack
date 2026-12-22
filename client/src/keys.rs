//! Tastatur für Konsole und Bildschirm. Getippte Zeichen kommen vom Betriebssystem als Text (so gehen AltGr, Akzente und
//! Eingabemethoden), alles andere als Taste.

use gpui_kit::*;
use std::ops::Range;
use std::rc::Rc;

type OnText = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// Nimmt getippten Text entgegen.
pub struct TextSink {
    pub cursor: Bounds<Pixels>,
    pub on_text: OnText,
}

impl InputHandler for TextSink {
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut App) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }
    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        None
    }
    fn text_for_range(&mut self, _: Range<usize>, _: &mut Option<Range<usize>>, _: &mut Window, _: &mut App) -> Option<String> {
        None
    }
    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, window: &mut Window, cx: &mut App) {
        (self.on_text)(text, window, cx);
    }
    fn replace_and_mark_text_in_range(&mut self, _: Option<Range<usize>>, _: &str, _: Option<Range<usize>>, _: &mut Window, _: &mut App) {}
    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}
    fn bounds_for_range(&mut self, _: Range<usize>, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        Some(self.cursor)
    }
    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut App) -> Option<usize> {
        None
    }
}

/// Tasten, die sonst die Oberfläche selbst nutzt, gehen in diesen Bereichen an den Server.
pub const CONTEXT: &str = "RemoteKeys";

pub fn init(cx: &mut App) {
    cx.bind_keys(
        ["tab", "shift-tab", "ctrl-c", "ctrl-v", "ctrl-x", "ctrl-a", "escape", "enter"].map(|k| KeyBinding::new(k, NoAction, Some(CONTEXT))),
    );
}

/// Bytes für eine Taste, die kein getipptes Zeichen ist; `None` = das Betriebssystem liefert Text.
pub fn terminal_bytes(key: &str, m: &Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let code = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
    let csi = |end: char| match code {
        1 if app_cursor => format!("\x1bO{end}"),
        1 => format!("\x1b[{end}"),
        _ => format!("\x1b[1;{code}{end}"),
    };
    let tilde = |n: u8| if code == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{code}~") };
    let f = |end: char| if code == 1 { format!("\x1bO{end}") } else { format!("\x1b[1;{code}{end}") };
    let alt = |s: &str| if m.alt { format!("\x1b{s}") } else { s.into() };
    let s = match key {
        "enter" => alt("\r"),
        "tab" if m.shift => "\x1b[Z".into(),
        "tab" => "\t".into(),
        "escape" => "\x1b".into(),
        "backspace" => alt(if m.control { "\x08" } else { "\x7f" }),
        "up" => csi('A'),
        "down" => csi('B'),
        "right" => csi('C'),
        "left" => csi('D'),
        "home" => csi('H'),
        "end" => csi('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => f('P'),
        "f2" => f('Q'),
        "f3" => f('R'),
        "f4" => f('S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "space" if m.control => "\0".into(),
        k if m.control => {
            let mut c = k.chars();
            match (c.next(), c.next()) {
                (Some(c @ ('a'..='z' | '[' | '\\' | ']' | '^' | '_' | '@')), None) => alt(&char::from(c.to_ascii_uppercase() as u8 & 0x1f).to_string()),
                _ => return None,
            }
        }
        k if m.alt && k.chars().count() == 1 => format!("\x1b{}", if m.shift { k.to_uppercase() } else { k.into() }),
        _ => return None,
    };
    Some(s.into_bytes())
}

/// X11-Tastencode eines Zeichens
pub fn char_keysym(c: char) -> u32 {
    match c as u32 {
        10 | 13 => 0xff0d,
        9 => 0xff09,
        u @ (0x20..=0x7e | 0xa0..=0xff) => u,
        u => 0x0100_0000 | u,
    }
}

/// X11-Tastencode einer Sondertaste
pub fn named_keysym(key: &str) -> Option<u32> {
    Some(match key {
        "enter" => 0xff0d,
        "tab" => 0xff09,
        "escape" => 0xff1b,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "insert" => 0xff63,
        "home" => 0xff50,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "space" => 0x20,
        k => match k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
            Some(n @ 1..=12) => 0xffbd + n,
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{char_keysym, named_keysym, terminal_bytes};
    use gpui_kit::Modifiers;

    #[test]
    fn keys_become_the_bytes_a_shell_expects() {
        let none = Modifiers::default();
        let ctrl = Modifiers { control: true, ..none };
        let b = |k: &str, m: &Modifiers, app| terminal_bytes(k, m, app).map(|b| String::from_utf8(b).unwrap());
        assert_eq!(b("c", &ctrl, false).as_deref(), Some("\x03"));
        assert_eq!(b("up", &none, false).as_deref(), Some("\x1b[A"));
        assert_eq!(b("up", &none, true).as_deref(), Some("\x1bOA"));
        assert_eq!(b("right", &ctrl, true).as_deref(), Some("\x1b[1;5C"));
        assert_eq!(b("tab", &Modifiers { shift: true, ..none }, false).as_deref(), Some("\x1b[Z"));
        assert_eq!(b("a", &none, false), None, "Text kommt vom Betriebssystem");
        assert_eq!((char_keysym('ä'), char_keysym('€'), named_keysym("f12")), (0xe4, 0x0100_20ac, Some(0xffc9)));
    }
}
