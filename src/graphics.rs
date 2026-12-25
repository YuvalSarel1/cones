//! Images a pane's client draws with the kitty graphics protocol.
//!
//! Only virtual placements (`U=1`) can live in a pane: the client prints U+10EEEE cells that
//! name an image by their foreground color, and the emulator moves, clips and scrolls those
//! like any other text. The image data beside them never reaches vt100, so it is taken out of
//! the output here, kept, and written to the terminal around cones when its cells are drawn.
//! Placements at the cursor would land outside the pane, and data named by file path would have
//! the terminal read a file for the client; both are dropped.
use std::{
    collections::HashMap,
    io::{self, Write},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

/// The cell text of a virtual placement, before its row and column marks.
pub(crate) const PLACEHOLDER: char = '\u{10eeee}';
pub(crate) const QUERY: &[u8] = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\";
/// Claude Code draws images only for a terminal it recognizes, and never in a background
/// session, unless this is set.
pub(crate) const CLAUDE_FORCE: &str = "CLAUDE_CODE_FORCE_TERMINAL_IMAGES";

/// One escape may not grow past this while its end is missing.
const COMMAND_CAP: usize = 1024 * 1024;
const IMAGE_CAP: usize = 4 * 1024 * 1024;
const STORE_CAP: usize = 16 * 1024 * 1024;
/// How much one host message carries, well inside the terminal protocol's frame limit.
const BATCH: usize = 2 * 1024 * 1024;

static SUPPORTED: AtomicBool = AtomicBool::new(false);
static REVISION: AtomicU64 = AtomicU64::new(1);

/// Whether the terminal around this process draws virtual placements.
pub(crate) fn supported() -> bool {
    SUPPORTED.load(Ordering::Relaxed)
}

/// Terminals that take the protocol without virtual placements answer the query too, so the
/// terminal must also be one known to draw them. tmux keeps the query to itself.
pub(crate) fn known_terminal() -> bool {
    let is = |name: &str, values: &[&str]| {
        std::env::var(name).is_ok_and(|value| values.contains(&value.as_str()))
    };
    std::env::var_os("TMUX").is_none_or(|v| v.is_empty())
        && (is("TERM_PROGRAM", &["ghostty"]) || is("TERM", &["xterm-ghostty", "xterm-kitty"]))
}

pub(crate) fn probed(replies: &[u8]) {
    let ok = b"\x1b_Gi=31;OK";
    SUPPORTED.store(
        known_terminal() && replies.windows(ok.len()).any(|w| w == ok),
        Ordering::Relaxed,
    );
}

struct Image {
    id: u32,
    data: Vec<u8>,
    placement: Vec<u8>,
    /// Unique in this process, so a reused id with other pixels is sent again.
    revision: u64,
}

/// The images of one client, oldest revision first.
#[derive(Default)]
pub(crate) struct Graphics {
    /// An escape whose end has not been read yet.
    held: Vec<u8>,
    /// An image whose chunks are still arriving; `None` for its id when it is being dropped.
    open: Option<(Option<u32>, Vec<u8>)>,
    images: Vec<Image>,
}

impl Graphics {
    /// Take graphics commands out of `read` and return the rest for the emulator.
    pub(crate) fn filter(&mut self, read: &[u8]) -> Vec<u8> {
        let mut input = std::mem::take(&mut self.held);
        input.extend_from_slice(read);
        let mut out = Vec::with_capacity(input.len());
        let mut rest = &input[..];
        while let Some(at) = rest.iter().position(|&b| b == 0x1b) {
            out.extend_from_slice(&rest[..at]);
            rest = &rest[at..];
            if let Some(body) = rest.strip_prefix(b"\x1b_G") {
                if let Some(end) = body.windows(2).position(|w| w == b"\x1b\\") {
                    self.command(&body[..end]);
                    rest = &body[end + 2..];
                    continue;
                }
                if rest.len() <= COMMAND_CAP {
                    self.held = rest.to_vec();
                    return out;
                }
            } else if b"\x1b_G".starts_with(rest) {
                self.held = rest.to_vec();
                return out;
            }
            // Any other escape, or one too long to hold, which the emulator skips to its end.
            out.push(0x1b);
            rest = &rest[1..];
        }
        out.extend_from_slice(rest);
        out
    }

    fn command(&mut self, body: &[u8]) {
        let split = body.iter().position(|&b| b == b';').unwrap_or(body.len());
        let (control, payload) = body.split_at(split);
        let Ok(control) = std::str::from_utf8(control) else {
            return;
        };
        let clean = |bytes: &[u8]| bytes.iter().all(|b| b.is_ascii_graphic());
        if !clean(control.as_bytes()) || !clean(payload) {
            return;
        }
        let keys: HashMap<&str, &str> = control
            .split(',')
            .filter_map(|k| k.split_once('='))
            .collect();
        let key = |name: &str| keys.get(name).copied();
        let more = key("m") == Some("1");
        // Quiet, or the terminal's answer would arrive as the owner's keystrokes.
        let quiet = control
            .split(',')
            .filter(|k| !k.starts_with("q="))
            .chain(["q=2"])
            .collect::<Vec<_>>()
            .join(",");
        let mut raw = format!("\x1b_G{quiet}").into_bytes();
        raw.extend_from_slice(payload);
        raw.extend_from_slice(b"\x1b\\");

        // A chunk after the first carries no action and no id.
        if key("a").is_none() && key("i").is_none() {
            if let Some((id, data)) = &mut self.open {
                if data.len() + raw.len() > IMAGE_CAP {
                    *id = None;
                    data.clear();
                }
                if id.is_some() {
                    data.extend(raw);
                }
                if !more {
                    self.finish();
                }
            }
            return;
        }
        self.open = None;
        let id = key("i")
            .and_then(|i| i.parse::<u32>().ok())
            .filter(|&i| i != 0);
        let is_virtual = key("U") == Some("1");
        match key("a").unwrap_or("t") {
            action @ ("t" | "T") => {
                let direct = key("t").is_none_or(|t| t == "d");
                let id = id.filter(|_| direct && (action == "t" || is_virtual));
                self.open = Some((id, raw));
                if !more {
                    self.finish();
                }
            }
            "p" if is_virtual => {
                if let Some(at) = self.images.iter().position(|i| Some(i.id) == id)
                    && self.images[at].placement != raw
                {
                    let mut image = self.images.remove(at);
                    image.placement = raw;
                    self.keep(image);
                }
            }
            "d" => match key("d").unwrap_or("a") {
                "a" | "A" => self.images.clear(),
                "i" | "I" => self.images.retain(|i| Some(i.id) != id),
                _ => {}
            },
            _ => {}
        }
    }

    fn finish(&mut self) {
        let Some((Some(id), data)) = self.open.take() else {
            return;
        };
        // An attach sends every image again; the same pixels need no second trip.
        if self.images.iter().any(|i| i.id == id && i.data == data) {
            return;
        }
        self.images.retain(|i| i.id != id);
        self.keep(Image {
            id,
            data,
            placement: Vec::new(),
            revision: 0,
        });
    }

    fn keep(&mut self, mut image: Image) {
        image.revision = REVISION.fetch_add(1, Ordering::Relaxed);
        self.images.push(image);
        let mut total: usize = self.images.iter().map(|i| i.data.len()).sum();
        while total > STORE_CAP {
            total -= self.images.remove(0).data.len();
        }
    }

    /// Commands for images newer than `sent`, up to one batch, moving `sent` past them.
    pub(crate) fn since(&self, sent: &mut u64) -> String {
        let mut out = Vec::new();
        let from = *sent;
        for image in self.images.iter().filter(|i| i.revision > from) {
            if !out.is_empty() && out.len() + image.data.len() > BATCH {
                break;
            }
            out.extend_from_slice(&image.data);
            out.extend_from_slice(&image.placement);
            *sent = image.revision;
        }
        String::from_utf8(out).unwrap_or_default()
    }

    /// Commands for the images `screen` shows that the terminal does not hold yet. `loaded`
    /// maps each id to the revision it has, across every pane drawn so far.
    pub(crate) fn missing(
        &self,
        screen: &vt100::Screen,
        loaded: &mut HashMap<u32, u64>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if self.images.is_empty() {
            return out;
        }
        let (rows, cols) = screen.size();
        let mut shown = std::collections::HashSet::new();
        for (row, col) in (0..rows).flat_map(|r| (0..cols).map(move |c| (r, c))) {
            if let Some(cell) = screen.cell(row, col)
                && cell.contents().starts_with(PLACEHOLDER)
            {
                shown.insert(match cell.fgcolor() {
                    vt100::Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
                    vt100::Color::Idx(i) => u32::from(i),
                    vt100::Color::Default => 0,
                });
            }
        }
        for image in &self.images {
            // The color holds the low 24 bits; a higher byte is a third mark on the cell.
            if shown.contains(&(image.id & 0xff_ffff))
                && loaded.insert(image.id, image.revision) != Some(image.revision)
            {
                out.extend_from_slice(&image.data);
                out.extend_from_slice(&image.placement);
            }
        }
        out
    }
}

pub(crate) fn write(out: &mut impl Write, commands: &mut Vec<u8>) -> io::Result<()> {
    if !commands.is_empty() {
        out.write_all(commands)?;
        out.flush()?;
        commands.clear();
    }
    Ok(())
}
