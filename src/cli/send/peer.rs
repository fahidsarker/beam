//! The list to choose a peer from, if there is no `--to`.

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::Place;
use crate::cli::ago;
use crate::cli::screen::{Keys, Screen, Selection, Span, Style, clean, cut, fit};
use crate::db::Peer;

/// Where on a peer something can be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Places {
    /// Only to the peer itself.
    Device,
    /// Only into a shared folder.
    Folders,
    Both,
}

/// Lets the user choose the peer that `what` is sent to, and one of these places on it. Returns
/// nothing if they left without choosing one, or if `stop` ended.
pub async fn pick(
    peers: Vec<Peer>,
    what: String,
    places: Places,
    mut stop: impl Future<Output = Result<()>> + Unpin,
) -> Result<Option<(Peer, Place)>> {
    let mut picker = Picker::new(peers, what, places);
    let screen = Screen::open()?;
    // Dropped before the screen, so that nothing else takes what is typed afterwards.
    let (_keys, mut events) = Keys::read();
    loop {
        let (width, height) = screen.size()?;
        screen.show(&picker.draw(width, height))?;
        tokio::select! {
            Some(event) = events.recv() => {
                if let Event::Key(key) = event?
                    && key.kind != KeyEventKind::Release
                {
                    match picker.press(key) {
                        Step::Stay => {}
                        Step::Leave => return Ok(None),
                        Step::Choose(place) => {
                            let peer = picker.peers.swap_remove(picker.selection.selected);
                            return Ok(Some((peer, place)));
                        }
                    }
                }
            }
            result = &mut stop => return result.map(|()| None),
        }
    }
}

/// Doesn't know about the terminal, so that it can be tested.
struct Picker {
    /// Never empty.
    peers: Vec<Peer>,
    what: String,
    places: Places,
    selection: Selection,
}

/// What to do after a key was pressed.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Stay,
    Leave,
    /// Send to the selected peer.
    Choose(Place),
}

impl Places {
    /// The keys, for the last line.
    fn help(self) -> &'static str {
        match self {
            Self::Device => "Enter: send   Up/Down: move   Esc: leave",
            Self::Folders => "Enter: open its shared folders   Up/Down: move   Esc: leave",
            Self::Both => "Enter: send   l: open its shared folders   Up/Down: move   Esc: leave",
        }
    }
}

impl Picker {
    fn new(peers: Vec<Peer>, what: String, places: Places) -> Self {
        Self {
            peers,
            what,
            places,
            selection: Selection::default(),
        }
    }

    fn press(&mut self, key: KeyEvent) -> Step {
        let key = match key.code {
            KeyCode::Char(letter) if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Ctrl+L is not l, which opens the shared folders.
                return if letter == 'c' {
                    Step::Leave
                } else {
                    Step::Stay
                };
            }
            KeyCode::Esc | KeyCode::Char('q') => return Step::Leave,
            KeyCode::Enter if self.places != Places::Folders => return Step::Choose(Place::Device),
            KeyCode::Char('l') if self.places == Places::Device => return Step::Stay,
            KeyCode::Enter | KeyCode::Char('l') => return Step::Choose(Place::Choose),
            KeyCode::Char('j') => KeyCode::Down,
            KeyCode::Char('k') => KeyCode::Up,
            key => key,
        };
        self.selection.press(key, self.peers.len());
        Step::Stay
    }

    /// The lines on a screen of this size.
    fn draw(&mut self, width: usize, height: usize) -> Vec<Vec<Span>> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        // The first and the last line are for the title and the keys, if there is space.
        let (has_title, has_help) = (height > 1, height > 2);
        let rows = height - usize::from(has_title) - usize::from(has_help);
        let mut lines = Vec::new();
        if has_title {
            // Long names are cut, and not the words around them.
            let what = cut(&clean(&self.what), width.saturating_sub("Send  to".len()));
            let title = cut(&format!("Send {what} to"), width);
            lines.push(vec![Span::new(title, Style::Bold)]);
        }
        let names = self.peers.iter().map(|peer| peer.name.len()).max();
        let names = names.unwrap_or(0);
        for number in self.selection.shown(self.peers.len(), rows) {
            let Peer {
                name, last_seen, ..
            } = &self.peers[number];
            let line = format!("{name:<names$}  last seen: {}", ago(*last_seen));
            let style = if number == self.selection.selected {
                Style::Selected
            } else {
                Style::Plain
            };
            // The whole line, so that it is easy to see.
            lines.push(vec![Span::new(fit(&line, width), style)]);
        }
        if has_help {
            lines.resize(height - 1, Vec::new());
            lines.push(vec![Span::new(cut(self.places.help(), width), Style::Dim)]);
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;
    use crate::cli::browse::tests::keys;
    use crate::util::now_ms;

    fn picker(count: usize, what: &str) -> Picker {
        let peers = (0..count).map(|number| Peer {
            id: number as i64,
            key: [0; 32],
            name: format!("mac-{number}"),
            encryption: true,
            clipboard: false,
            max_item_size: 0,
            auto_addresses: true,
            clock_offset_ms: 0,
            last_seen: (number > 0).then(|| now_ms() - 60_000 * number as i64),
            addresses: Vec::new(),
        });
        Picker::new(peers.collect(), what.into(), Places::Both)
    }

    /// Presses all of these keys, and returns what the last one does.
    fn press(picker: &mut Picker, text: &str) -> Step {
        let steps = keys(text).into_iter().map(|key| picker.press(key));
        steps.last().unwrap()
    }

    /// The lines on a screen of this size, with a mark on the selected one.
    fn screen(picker: &mut Picker, width: usize, height: usize) -> Vec<String> {
        let lines = picker.draw(width, height).into_iter().map(|line| {
            let spans = line.into_iter().map(|span| match span.style {
                Style::Selected => format!(">{}", span.text),
                _ => span.text,
            });
            spans.collect::<String>().trim_end().to_owned()
        });
        lines.collect()
    }

    #[test]
    fn a_peer_is_chosen_from_the_list() {
        let mut picker = picker(3, "trip.mp4");
        let expected = [
            "Send trip.mp4 to",
            ">mac-0  last seen: never",
            "mac-1  last seen: 1 minute ago",
            "mac-2  last seen: 2 minutes ago",
            "",
            "Enter: send   l: open its shared folders   Up/Down: move   Esc: leave",
        ];
        assert_eq!(screen(&mut picker, 80, 6), expected);
        assert_eq!(press(&mut picker, "j"), Step::Stay);
        assert_eq!(picker.selection.selected, 1);
        for (keys, number) in [("jjj", 2), ("k", 1)] {
            press(&mut picker, keys);
            assert_eq!(press(&mut picker, "\n"), Step::Choose(Place::Device));
            assert_eq!(picker.selection.selected, number);
        }
        for (key, number) in [
            (KeyCode::Up, 0),
            (KeyCode::Down, 1),
            (KeyCode::End, 2),
            (KeyCode::Home, 0),
        ] {
            assert_eq!(picker.press(key.into()), Step::Stay);
            assert_eq!(picker.selection.selected, number);
        }
        for leaving in ["q", "\x1b", "^c"] {
            assert_eq!(press(&mut picker, leaving), Step::Leave);
        }
        for other in ["c", "x", "^l", "^q"] {
            assert_eq!(press(&mut picker, other), Step::Stay);
        }
    }

    #[test]
    fn enter_sends_to_the_peer_and_l_opens_its_folders() {
        let (device, folders) = (Step::Choose(Place::Device), Step::Choose(Place::Choose));
        for (places, enter, l) in [
            (Places::Both, &device, &folders),
            // With --force.
            (Places::Folders, &folders, &folders),
            // Text and the clipboard.
            (Places::Device, &device, &Step::Stay),
        ] {
            let mut picker = picker(2, "x");
            picker.places = places;
            assert_eq!(&press(&mut picker, "\n"), enter, "{places:?}");
            assert_eq!(&press(&mut picker, "l"), l, "{places:?}");
            let help = screen(&mut picker, 80, 4).pop().unwrap();
            assert_eq!(help.contains("Enter: send"), *enter == device, "{help}");
            assert_eq!(help.contains("l: open"), enter != l && *l == folders);
            assert_eq!(help.contains("shared folders"), *l == folders, "{help}");
        }
    }

    #[test]
    fn more_peers_than_lines_can_be_reached() {
        let mut picker = picker(9, "x");
        let shown = |picker: &mut Picker| {
            let lines = screen(picker, 80, 5);
            assert_eq!(
                (&lines[0][..], &lines[4][..]),
                ("Send x to", Places::Both.help())
            );
            let names = lines[1..4].iter();
            let names = names.map(|line| line.split(' ').next().unwrap().to_owned());
            names.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(shown(&mut picker), ">mac-0 mac-1 mac-2");
        press(&mut picker, "jjj");
        assert_eq!(shown(&mut picker), "mac-1 mac-2 >mac-3");
        picker.press(KeyCode::PageDown.into());
        assert_eq!(shown(&mut picker), "mac-3 mac-4 >mac-5");
        picker.press(KeyCode::PageUp.into());
        assert_eq!(shown(&mut picker), ">mac-3 mac-4 mac-5");
        picker.press(KeyCode::End.into());
        assert_eq!(shown(&mut picker), "mac-6 mac-7 >mac-8");
        // Without space for all of it, the selected one is what stays.
        assert!(screen(&mut picker, 60, 1)[0].starts_with(">mac-8 "));
        assert_eq!(screen(&mut picker, 60, 2)[0], "Send x to");
    }

    #[test]
    fn nothing_can_upset_a_screen_of_any_size() {
        let wide = "漢字かな交じり文".repeat(20);
        let family = "👨‍👩‍👧❤\u{fe0f}e\u{301}".repeat(9);
        for what in ["x", "a\x1b[2Jb\u{202e}c\u{9b}d\r\n", &wide, &family] {
            let mut picker = picker(5, what);
            press(&mut picker, "jj");
            for width in 0..70 {
                for height in 0..9 {
                    let lines = picker.draw(width, height);
                    let shown = format!("{width}x{height} {lines:?}");
                    assert_eq!(lines.len(), if width == 0 { 0 } else { height }, "{shown}");
                    for text in lines.iter().flatten().map(|span| &span.text) {
                        assert!(text.width() <= width, "{shown}");
                        let is_bad = |c: char| c.is_control() || c == '\u{202e}';
                        assert!(!text.contains(is_bad), "{shown}");
                    }
                }
            }
            // The words around a long name stay.
            let title = &picker.draw(30, 5)[0][0].text;
            assert!(title.starts_with("Send ") && title.ends_with(" to"));
        }
    }
}
