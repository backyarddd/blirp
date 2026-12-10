//! Terminal state that vt100 does not replay in an attach snapshot (§6).
//!
//! vt100 keeps the screen, scrollback, cursor, cursor-key and keypad modes,
//! bracketed paste and mouse tracking. A client attaching mid-session must
//! also inherit everything else the program switched on, or its keys and
//! reports change under it: the kitty keyboard flags Claude Code and Codex
//! push (Shift+Enter, Ctrl+letter), focus reporting and win32-input-mode that
//! ConPTY requests once at startup, cursor style, scroll region, origin and
//! wraparound modes, and character sets. [`Modes`] follows these through the
//! same output vt100 sees, with the semantics xterm.js gives them, and
//! [`Modes::replay`] turns them back into escape sequences, like VS Code's
//! serialize addon does for its reconnects.

use blirp_core::model::SessionStatus;

/// Maximum raw bytes copied from an OSC payload before UTF-8 decoding.
const MAX_OSC_RAW_BYTES: usize = 2048;
/// Maximum byte length of cleaned OSC notification text (UTF-8 char boundary).
const MAX_OSC_TEXT_BYTES: usize = 512;
/// Maximum in-flight multi-chunk OSC 99 notification IDs.
const MAX_OSC99_PENDING: usize = 16;
/// Maximum byte length of an OSC 99 notification ID.
const MAX_OSC99_ID_BYTES: usize = 64;

/// Agent session status reported via OSC 7501.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscStatus {
    Working,
    Idle,
    Blocked,
    Done,
    Error,
}

impl OscStatus {
    pub fn to_session_status(self) -> SessionStatus {
        match self {
            Self::Working => SessionStatus::Working,
            Self::Idle | Self::Done => SessionStatus::Idle,
            Self::Blocked => SessionStatus::Waiting,
            Self::Error => SessionStatus::Failed,
        }
    }
}

/// Terminal notification reported via OSC 9, 99, or 777.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OscNotification {
    pub title: Option<String>,
    pub body: String,
}

/// What [`Modes::advance`] saw that the caller must act on before vt100
/// processes the same byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Event {
    None,
    /// The byte ends a switch to the alternate screen (`?1049h`, `?47h`)
    /// while the normal screen is shown.
    EnterAlternate,
    /// The byte ends `CSI 3 J` (erase saved lines).
    ClearScrollback,
    /// The byte ends a kitty keyboard query (`CSI ? u`); the answer is
    /// [`Modes::kitty_reply`].
    KittyQuery,
    /// The byte ends an OSC 7501 status update.
    OscStatus(OscStatus),
    /// The byte ends an OSC 9 / 99 / 777 notification.
    OscNotify(OscNotification),
    /// The byte ends RIS (`ESC c`).
    Reset,
}

/// Which screen a per-screen setting (kitty flags) belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Screen {
    Normal,
    Alternate,
}

/// Kitty keyboard protocol state: the active flags plus, per screen, the
/// saved flags and the push/pop stack (as xterm.js keeps them).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Kitty {
    flags: u16,
    normal_flags: u16,
    alternate_flags: u16,
    normal_stack: Vec<u16>,
    alternate_stack: Vec<u16>,
}

/// xterm.js drops the oldest entry beyond this many pushes.
const KITTY_STACK_MAX: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    rows: u16,
    alternate: bool,
    application_keypad: bool,
    focus_reporting: bool,
    win32_input: bool,
    color_scheme_updates: bool,
    sgr_pixel_mouse: bool,
    wraparound: bool,
    reverse_wraparound: bool,
    insert: bool,
    newline: bool,
    origin: bool,
    /// DECSCUSR parameter; `None` is the terminal's configured style.
    cursor_style: Option<u16>,
    /// Scroll region (0-based, inclusive) per screen; `None` is the whole screen.
    normal_region: Option<(u16, u16)>,
    alternate_region: Option<(u16, u16)>,
    /// Designated character sets G0-G3 (final byte, `B` is US ASCII) and
    /// which of them is invoked into GL.
    charsets: [u8; 4],
    gl: u8,
    kitty: Kitty,
}

impl State {
    fn new(rows: u16) -> Self {
        Self {
            rows,
            alternate: false,
            application_keypad: false,
            focus_reporting: false,
            win32_input: false,
            color_scheme_updates: false,
            sgr_pixel_mouse: false,
            wraparound: true,
            reverse_wraparound: false,
            insert: false,
            newline: false,
            origin: false,
            cursor_style: None,
            normal_region: None,
            alternate_region: None,
            charsets: [b'B'; 4],
            gl: 0,
            kitty: Kitty::default(),
        }
    }

    fn region_mut(&mut self) -> &mut Option<(u16, u16)> {
        if self.alternate {
            &mut self.alternate_region
        } else {
            &mut self.normal_region
        }
    }

    /// DECSTR: what xterm.js's soft reset clears among the tracked state.
    fn soft_reset(&mut self) {
        self.application_keypad = false;
        self.insert = false;
        self.origin = false;
        self.wraparound = true;
        *self.region_mut() = None;
        self.charsets = [b'B'; 4];
        self.gl = 0;
    }

    fn kitty_stack_mut(&mut self) -> &mut Vec<u16> {
        if self.alternate {
            &mut self.kitty.alternate_stack
        } else {
            &mut self.kitty.normal_stack
        }
    }

    fn set_alternate(&mut self, on: bool) {
        if on == self.alternate {
            return;
        }
        if on {
            self.kitty.normal_flags = self.kitty.flags;
            self.kitty.flags = self.kitty.alternate_flags;
        } else {
            self.kitty.alternate_flags = self.kitty.flags;
            self.kitty.flags = self.kitty.normal_flags;
        }
        self.alternate = on;
    }

    fn private_mode(&mut self, mode: u16, on: bool, event: &mut Event) {
        match mode {
            6 => self.origin = on,
            7 => self.wraparound = on,
            45 => self.reverse_wraparound = on,
            66 => self.application_keypad = on,
            1004 => self.focus_reporting = on,
            // Any other mouse encoding replaces SGR-pixels (vt100 keeps those).
            1005 | 1006 | 1015 if on => self.sgr_pixel_mouse = false,
            1016 => self.sgr_pixel_mouse = on,
            // vt100 switches screens on these two only (not `?1047`): the
            // per-screen state must follow the screen vt100 shows.
            47 | 1049 => {
                if on && !self.alternate {
                    *event = Event::EnterAlternate;
                }
                self.set_alternate(on);
            }
            2031 => self.color_scheme_updates = on,
            9001 => self.win32_input = on,
            _ => {}
        }
    }
}

#[derive(Debug, Default)]
struct PendingOsc99 {
    title: Vec<u8>,
    body: Vec<u8>,
}

#[derive(Debug, Default)]
struct Osc99Assembler {
    pending: Vec<(String, PendingOsc99)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Osc99Part {
    Title,
    Body,
    Ignore,
}

impl Osc99Assembler {
    fn clear(&mut self) {
        self.pending.clear();
    }

    fn dispatch(&mut self, params: &[&[u8]]) -> Option<OscNotification> {
        if params.len() < 2 {
            return None;
        }
        let meta_raw = &params[1][..params[1].len().min(MAX_OSC_RAW_BYTES)];
        let meta = std::str::from_utf8(meta_raw).ok()?;

        let mut id = String::new();
        let mut done = true;
        let mut part = Osc99Part::Title;
        let mut base64 = false;

        for item in meta.split(':') {
            if item.is_empty() {
                continue;
            }
            let Some((k, v)) = item.split_once('=') else {
                continue;
            };
            match k {
                "i" => {
                    id.clear();
                    for c in v.chars() {
                        if id.len() + c.len_utf8() > MAX_OSC99_ID_BYTES {
                            break;
                        }
                        id.push(c);
                    }
                }
                "d" => match v {
                    "0" => done = false,
                    "1" => done = true,
                    _ => return None,
                },
                "p" => match v {
                    "title" => part = Osc99Part::Title,
                    "body" => part = Osc99Part::Body,
                    _ => part = Osc99Part::Ignore,
                },
                "e" => match v {
                    "0" => base64 = false,
                    "1" => base64 = true,
                    _ => return None,
                },
                _ => {}
            }
        }

        if part == Osc99Part::Ignore {
            return None;
        }

        let raw_payload = if params.len() >= 3 {
            join_raw_capped(&params[2..], b';', MAX_OSC_RAW_BYTES)
        } else {
            Vec::new()
        };
        let payload = if base64 {
            decode_base64(&raw_payload)?
        } else {
            raw_payload
        };

        if !done {
            let entry = if let Some((_, existing)) = self.pending.iter_mut().find(|(k, _)| k == &id)
            {
                existing
            } else {
                if self.pending.len() >= MAX_OSC99_PENDING {
                    self.pending.remove(0);
                }
                self.pending.push((id, PendingOsc99::default()));
                let last = self.pending.len() - 1;
                &mut self.pending[last].1
            };
            match part {
                Osc99Part::Title => push_capped(&mut entry.title, &payload),
                Osc99Part::Body => push_capped(&mut entry.body, &payload),
                Osc99Part::Ignore => {}
            }
            return None;
        }

        let mut entry = if let Some(pos) = self.pending.iter().position(|(k, _)| k == &id) {
            self.pending.remove(pos).1
        } else {
            PendingOsc99::default()
        };
        match part {
            Osc99Part::Title => push_capped(&mut entry.title, &payload),
            Osc99Part::Body => push_capped(&mut entry.body, &payload),
            Osc99Part::Ignore => {}
        }

        let title = clean_osc_text(&entry.title);
        let body = clean_osc_text(&entry.body);
        if title.is_empty() && body.is_empty() {
            return None;
        }
        Some(OscNotification {
            title: (!title.is_empty()).then_some(title),
            body,
        })
    }
}

fn push_capped(dst: &mut Vec<u8>, src: &[u8]) {
    let remain = MAX_OSC_RAW_BYTES.saturating_sub(dst.len());
    let take = src.len().min(remain);
    dst.extend_from_slice(&src[..take]);
}

fn join_raw_capped(parts: &[&[u8]], sep: u8, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if out.len() >= max_bytes {
            break;
        }
        if i > 0 {
            out.push(sep);
            if out.len() >= max_bytes {
                break;
            }
        }
        let remain = max_bytes - out.len();
        let take = part.len().min(remain);
        out.extend_from_slice(&part[..take]);
    }
    out
}

fn clean_osc_text(raw: &[u8]) -> String {
    let capped = &raw[..raw.len().min(MAX_OSC_RAW_BYTES)];
    let decoded = String::from_utf8_lossy(capped);
    let trimmed = decoded.trim();
    let mut cleaned = String::with_capacity(trimmed.len().min(MAX_OSC_TEXT_BYTES));
    for c in trimmed.chars() {
        let mapped = match c {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control()
                || matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                ) =>
            {
                continue;
            }
            c => c,
        };
        if cleaned.len() + mapped.len_utf8() > MAX_OSC_TEXT_BYTES {
            break;
        }
        cleaned.push(mapped);
    }
    cleaned.trim().to_string()
}

fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let capped = &input[..input.len().min(MAX_OSC_RAW_BYTES)];
    let mut out = Vec::with_capacity((capped.len() / 4) * 3);
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut saw_pad = false;

    for &b in capped {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if b == b'=' {
            saw_pad = true;
            continue;
        }
        if saw_pad {
            return None;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buf[count] = val;
        count += 1;
        if count == 4 {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            out.push((buf[1] << 4) | (buf[2] >> 2));
            out.push((buf[2] << 6) | buf[3]);
            count = 0;
        }
    }

    match count {
        0 => Some(out),
        1 => None,
        2 => {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            Some(out)
        }
        3 => {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            out.push((buf[1] << 4) | (buf[2] >> 2));
            Some(out)
        }
        _ => None,
    }
}

fn parse_osc_status_token(token: &str) -> Option<OscStatus> {
    match token.trim().to_ascii_lowercase().as_str() {
        "working" => Some(OscStatus::Working),
        "idle" => Some(OscStatus::Idle),
        "blocked" => Some(OscStatus::Blocked),
        "done" => Some(OscStatus::Done),
        "error" => Some(OscStatus::Error),
        _ => None,
    }
}

fn parse_osc_7501(params: &[&[u8]]) -> Option<OscStatus> {
    if params.len() < 2 {
        return None;
    }
    for part in &params[1..] {
        let capped = &part[..part.len().min(MAX_OSC_RAW_BYTES)];
        if let Ok(s) = std::str::from_utf8(capped) {
            let trimmed = s.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim().eq_ignore_ascii_case("status")
            {
                return parse_osc_status_token(v);
            }
        }
    }
    let first = &params[1][..params[1].len().min(MAX_OSC_RAW_BYTES)];
    let s = std::str::from_utf8(first).ok()?;
    parse_osc_status_token(s)
}

fn parse_osc_9(params: &[&[u8]]) -> Option<OscNotification> {
    if params.len() < 2 {
        return None;
    }
    let p1 = params[1].trim_ascii();
    // Ignore all ConEmu / Windows Terminal numeric `9;<digits>` commands
    // (e.g. `9;4` progress, `9;9;C:\path` cwd, `9;12`).
    if !p1.is_empty() && p1.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let raw = join_raw_capped(&params[1..], b';', MAX_OSC_RAW_BYTES);
    let body = clean_osc_text(&raw);
    if body.is_empty() {
        return None;
    }
    Some(OscNotification { title: None, body })
}

fn parse_osc_777(params: &[&[u8]]) -> Option<OscNotification> {
    if params.len() < 3 || !params[1].eq_ignore_ascii_case(b"notify") {
        return None;
    }
    let title = clean_osc_text(params[2]);
    let body = if params.len() >= 4 {
        let raw = join_raw_capped(&params[3..], b';', MAX_OSC_RAW_BYTES);
        clean_osc_text(&raw)
    } else {
        String::new()
    };
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(OscNotification {
        title: (!title.is_empty()).then_some(title),
        body,
    })
}

struct Performer<'a> {
    state: &'a mut State,
    osc99: &'a mut Osc99Assembler,
    event: Event,
    /// Set by every callback that leaves the parser in its ground state.
    ground: &'a mut bool,
}

fn first(params: &vte::Params, default: u16) -> u16 {
    match params.iter().next().and_then(|p| p.first()) {
        Some(&0) | None => default,
        Some(&n) => n,
    }
}

impl vte::Perform for Performer<'_> {
    fn print(&mut self, _c: char) {
        *self.ground = true;
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        // When terminated by ESC (ST), vte is in Escape state awaiting `\` (or
        // the start of another sequence), NOT in ground state.
        *self.ground = bell_terminated;
        let Some(&cmd) = params.first() else {
            return;
        };
        match cmd {
            b"7501" => {
                if let Some(status) = parse_osc_7501(params) {
                    self.event = Event::OscStatus(status);
                }
            }
            b"9" => {
                if let Some(notif) = parse_osc_9(params) {
                    self.event = Event::OscNotify(notif);
                }
            }
            b"777" => {
                if let Some(notif) = parse_osc_777(params) {
                    self.event = Event::OscNotify(notif);
                }
            }
            b"99" => {
                if let Some(notif) = self.osc99.dispatch(params) {
                    self.event = Event::OscNotify(notif);
                }
            }
            _ => {}
        }
    }

    fn unhook(&mut self) {
        *self.ground = true;
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x0e => self.state.gl = 1, // SO
            0x0f => self.state.gl = 0, // SI
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        *self.ground = true;
        let s = &mut *self.state;
        match (intermediates, byte) {
            ([], b'c') => {
                *s = State::new(s.rows); // RIS
                self.osc99.clear();
                self.event = Event::Reset;
            }
            ([], b'=') => s.application_keypad = true,
            ([], b'>') => s.application_keypad = false,
            ([], b'n') => s.gl = 2, // LS2
            ([], b'o') => s.gl = 3, // LS3
            // SCS: `(` `)` `*` `+` designate G0-G3 (consecutive bytes).
            ([g @ b'('..=b'+'], set) => s.charsets[usize::from(g - b'(')] = set,
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        *self.ground = true;
        if ignore {
            return;
        }
        let s = &mut *self.state;
        match (intermediates, action) {
            ([b'?'], 'h' | 'l') => {
                for p in params.iter() {
                    if let Some(&mode) = p.first() {
                        s.private_mode(mode, action == 'h', &mut self.event);
                    }
                }
            }
            ([], 'h' | 'l') => {
                for p in params.iter() {
                    match p.first() {
                        Some(4) => s.insert = action == 'h',
                        Some(20) => s.newline = action == 'h',
                        _ => {}
                    }
                }
            }
            ([], 'J') if first(params, 0) == 3 => self.event = Event::ClearScrollback,
            ([], 'r') => {
                let rows = s.rows.max(1);
                let top = first(params, 1);
                let bottom = match params.iter().nth(1).and_then(|p| p.first()) {
                    Some(&b) if b != 0 && b <= rows => b,
                    _ => rows,
                };
                // xterm ignores a region that is not at least two lines.
                if top < bottom {
                    *s.region_mut() = if top == 1 && bottom == rows {
                        None
                    } else {
                        Some((top - 1, bottom - 1))
                    };
                }
            }
            ([b' '], 'q') => {
                s.cursor_style = match first(params, 0) {
                    0 => None,
                    n => Some(n),
                };
            }
            ([b'!'], 'p') => s.soft_reset(),
            ([b'?'], 'u') => self.event = Event::KittyQuery,
            ([b'='], 'u') => {
                let flags = first(params, 0);
                let mode = params
                    .iter()
                    .nth(1)
                    .and_then(|p| p.first())
                    .copied()
                    .unwrap_or(1);
                match mode {
                    1 => s.kitty.flags = flags,
                    2 => s.kitty.flags |= flags,
                    3 => s.kitty.flags &= !flags,
                    _ => {}
                }
            }
            ([b'>'], 'u') => {
                let flags = first(params, 0);
                let current = s.kitty.flags;
                let stack = s.kitty_stack_mut();
                if stack.len() >= KITTY_STACK_MAX {
                    stack.remove(0);
                }
                stack.push(current);
                s.kitty.flags = flags;
            }
            ([b'<'], 'u') => {
                let n = first(params, 1).max(1);
                let mut flags = s.kitty.flags;
                let stack = s.kitty_stack_mut();
                for _ in 0..n {
                    match stack.pop() {
                        Some(f) => flags = f,
                        None => break,
                    }
                }
                if stack.is_empty() {
                    flags = 0;
                }
                s.kitty.flags = flags;
            }
            _ => {}
        }
    }
}

pub(super) struct Modes {
    parser: vte::Parser,
    state: State,
    osc99: Osc99Assembler,
    /// No sequence is in progress (conservatively: after a cancelled one
    /// this stays false until the next printed character).
    ground: bool,
}

impl Modes {
    pub(super) fn new(rows: u16) -> Self {
        Self {
            parser: vte::Parser::new(),
            state: State::new(rows),
            osc99: Osc99Assembler::default(),
            ground: true,
        }
    }

    /// Follow one byte of program output.
    pub(super) fn advance(&mut self, byte: u8) -> Event {
        if byte == 0x1b {
            self.ground = false;
        }
        let mut p = Performer {
            state: &mut self.state,
            osc99: &mut self.osc99,
            event: Event::None,
            ground: &mut self.ground,
        };
        self.parser.advance(&mut p, &[byte]);
        p.event
    }

    /// Follow the leading run of `bytes` that cannot raise an [`Event`] in
    /// one call: outside a sequence, up to the next ESC (the only way into
    /// one; C1 bytes are UTF-8 here). Returns its length, 0 when the caller
    /// must go byte by byte.
    pub(super) fn advance_quiet(&mut self, bytes: &[u8]) -> usize {
        if !self.ground {
            return 0;
        }
        let n = bytes.iter().position(|&b| b == 0x1b).unwrap_or(bytes.len());
        if n > 0 {
            let mut p = Performer {
                state: &mut self.state,
                osc99: &mut self.osc99,
                event: Event::None,
                ground: &mut self.ground,
            };
            self.parser.advance(&mut p, &bytes[..n]);
            debug_assert_eq!(p.event, Event::None);
        }
        n
    }

    /// Like xterm.js, a resize resets the scroll regions.
    pub(super) fn resize(&mut self, rows: u16) {
        self.state.rows = rows;
        self.state.normal_region = None;
        self.state.alternate_region = None;
    }

    /// The answer to a kitty keyboard query, as xterm.js gives it.
    pub(super) fn kitty_reply(&self) -> Vec<u8> {
        format!("\x1b[?{}u", self.state.kitty.flags).into_bytes()
    }

    /// Kitty keyboard flags and stack of `screen`, to replay while that
    /// screen is active on a terminal that starts with none.
    pub(super) fn kitty(&self, screen: Screen) -> Vec<u8> {
        let k = &self.state.kitty;
        let (flags, stack) = match (screen, self.state.alternate) {
            (Screen::Normal, false) => (k.flags, &k.normal_stack),
            (Screen::Normal, true) => (k.normal_flags, &k.normal_stack),
            (Screen::Alternate, true) => (k.flags, &k.alternate_stack),
            (Screen::Alternate, false) => (k.alternate_flags, &k.alternate_stack),
        };
        let mut out = Vec::new();
        // Each push saves the current flags, so set the bottom entry first
        // and push the rest; the last push sets the active flags.
        match stack.split_first() {
            None if flags == 0 => {}
            None => out.extend(format!("\x1b[={flags};1u").as_bytes()),
            Some((bottom, rest)) => {
                if *bottom != 0 {
                    out.extend(format!("\x1b[={bottom};1u").as_bytes());
                }
                for f in rest.iter().chain([&flags]) {
                    out.extend(format!("\x1b[>{f}u").as_bytes());
                }
            }
        }
        out
    }

    /// Everything else, for a terminal that already shows the content with
    /// the cursor at `cursor` (0-based row, column; absolute).
    pub(super) fn replay(&self, cursor: (u16, u16)) -> Vec<u8> {
        let s = &self.state;
        let mut out: Vec<u8> = Vec::new();
        out.extend(if s.application_keypad {
            &b"\x1b="[..]
        } else {
            b"\x1b>"
        });
        for (on, mode) in [
            (s.focus_reporting, 1004),
            (s.win32_input, 9001),
            (s.color_scheme_updates, 2031),
            (s.sgr_pixel_mouse, 1016),
            (s.reverse_wraparound, 45),
        ] {
            if on {
                out.extend(format!("\x1b[?{mode}h").as_bytes());
            }
        }
        if !s.wraparound {
            out.extend(b"\x1b[?7l");
        }
        if s.insert {
            out.extend(b"\x1b[4h");
        }
        if s.newline {
            out.extend(b"\x1b[20h");
        }
        if let Some(n) = s.cursor_style {
            out.extend(format!("\x1b[{n} q").as_bytes());
        }
        for (i, g) in [b'(', b')', b'*', b'+'].iter().enumerate() {
            if s.charsets[i] != b'B' {
                out.extend([0x1b, *g, s.charsets[i]]);
            }
        }
        match s.gl {
            1 => out.push(0x0e),
            2 => out.extend(b"\x1bn"),
            3 => out.extend(b"\x1bo"),
            _ => {}
        }
        let region = if s.alternate {
            s.alternate_region
        } else {
            s.normal_region
        };
        let region = region.filter(|&(_, bottom)| bottom < s.rows);
        if region.is_some() || s.origin {
            // DECSTBM and DECOM home the cursor: put it back, relative to
            // the region when origin mode is on.
            let top = region.map_or(0, |(top, _)| top);
            if let Some((top, bottom)) = region {
                out.extend(format!("\x1b[{};{}r", top + 1, bottom + 1).as_bytes());
            }
            let (row, col) = cursor;
            let row = if s.origin {
                out.extend(b"\x1b[?6h");
                row.saturating_sub(top)
            } else {
                row
            };
            out.extend(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Emulator, SCROLLBACK, snapshot};
    use super::*;

    /// A fresh client that applied `p`'s snapshot.
    fn reattach(p: &mut Emulator) -> Emulator {
        let snap = snapshot(p);
        let mut c = Emulator::new(snap.rows, snap.cols, SCROLLBACK);
        c.feed(snap.data.as_bytes());
        c
    }

    fn assert_same(p: &mut Emulator) {
        let c = reattach(p);
        assert_eq!(c.modes.state, p.modes.state);
        let (cs, ps) = (c.parser.screen(), p.parser.screen());
        // Keypad mode is compared through `state` (vt100 misses `?66h`).
        assert_eq!(cs.application_cursor(), ps.application_cursor());
        assert_eq!(cs.bracketed_paste(), ps.bracketed_paste());
        assert_eq!(cs.mouse_protocol_mode(), ps.mouse_protocol_mode());
        assert_eq!(cs.mouse_protocol_encoding(), ps.mouse_protocol_encoding());
        assert_eq!(cs.alternate_screen(), ps.alternate_screen());
        assert_eq!(cs.contents(), ps.contents());
        assert_eq!(cs.cursor_position(), ps.cursor_position());
        assert_eq!(cs.hide_cursor(), ps.hide_cursor());
    }

    // ConPTY asks for focus reports and win32-input-mode once, before any
    // client attached; every later client must still get them.
    #[test]
    fn conpty_startup_modes_survive_a_reattach() {
        let mut p = Emulator::new(24, 80, SCROLLBACK);
        p.feed(b"\x1b[6n\x1b[c\x1b[?1004h\x1b[?9001h\x1b[1;1HPS C:\\> ");
        let snap = String::from_utf8(snapshot(&mut p).data.into_bytes()).unwrap();
        assert!(
            snap.contains("\x1b[?1004h") && snap.contains("\x1b[?9001h"),
            "{snap:?}"
        );
        assert_same(&mut p);
    }

    #[test]
    fn kitty_keyboard_flags_survive_a_reattach() {
        let mut p = Emulator::new(24, 80, SCROLLBACK);
        // Claude Code / Codex: query, then push "disambiguate escape codes".
        p.feed(b"\x1b[?u\x1b[c\x1b[>1u> ");
        assert_eq!(p.modes.state.kitty.flags, 1);
        let c = reattach(&mut p);
        assert_eq!(c.modes.state.kitty.flags, 1);
        assert_same(&mut p);
        // Nested pushes, a set and a pop.
        p.feed(b"\x1b[>5u\x1b[=8;2u\x1b[>31u\x1b[<u");
        assert_eq!(p.modes.state.kitty.flags, 13);
        assert_eq!(p.modes.state.kitty.normal_stack, [0, 1]);
        assert_same(&mut p);
        p.feed(b"\x1b[<9u");
        assert_eq!(p.modes.state.kitty.flags, 0);
        assert_same(&mut p);
    }

    // Each screen keeps its own kitty flags; the snapshot sets the normal
    // screen's before switching.
    #[test]
    fn kitty_flags_per_screen_survive_a_reattach() {
        let mut p = Emulator::new(24, 80, SCROLLBACK);
        p.feed(b"\x1b[>1u$ vim\r\n\x1b[?1049h\x1b[>3u\x1b[>11utext");
        assert_same(&mut p);
        let mut c = reattach(&mut p);
        c.feed(b"\x1b[?1049l");
        p.feed(b"\x1b[?1049l");
        assert_eq!(c.modes.state, p.modes.state);
        assert_eq!(p.modes.state.kitty.flags, 1);
    }

    #[test]
    fn kitty_queries_are_answered_in_order() {
        let mut p = Emulator::new(24, 80, 0);
        p.feed(b"\x1b[?u\x1b[c");
        assert_eq!(p.parser.callbacks().replies, b"\x1b[?0u\x1b[?1;2c");
        p.parser.callbacks_mut().replies.clear();
        p.feed(b"\x1b[>1u\x1b[?");
        p.feed(b"u");
        assert_eq!(p.parser.callbacks().replies, b"\x1b[?1u");
    }

    #[test]
    fn terminal_modes_survive_a_reattach() {
        let mut p = Emulator::new(10, 40, SCROLLBACK);
        p.feed(
            b"\x1b[?1h\x1b[?66h\x1b[?2004h\x1b[?1002h\x1b[?1016h\x1b[?2031h\x1b[?45h\
              \x1b[4h\x1b[5 q\x1b(0\x1b)A\x0e\x1b[?25lhello",
        );
        assert_same(&mut p);
        let snap = snapshot(&mut p).data;
        for want in [
            "\x1b=",
            "\x1b[?1016h",
            "\x1b[5 q",
            "\x1b(0",
            "\x1b)A",
            "\x0e",
            "\x1b[4h",
        ] {
            assert!(snap.contains(want), "{want:?} missing from {snap:?}");
        }
        // Wraparound off, then a soft reset puts it and more back.
        p.feed(b"\x1b[?7l");
        assert_same(&mut p);
        p.feed(b"\x1b[!p");
        assert!(p.modes.state.wraparound && !p.modes.state.insert);
        assert_same(&mut p);
    }

    // Scroll region and origin mode: the cursor ends where it was, relative
    // to the region when origin mode is on.
    #[test]
    fn scroll_region_and_origin_survive_a_reattach() {
        let mut p = Emulator::new(10, 40, SCROLLBACK);
        p.feed(b"status line\x1b[2;9r\x1b[5;7Hx");
        assert_eq!(p.modes.state.normal_region, Some((1, 8)));
        assert_same(&mut p);
        p.feed(b"\x1b[?6h\x1b[3;4Hy");
        assert_same(&mut p);
        // Scrolling inside the region keeps the status line in both.
        let mut c = reattach(&mut p);
        let scroll = b"\x1b[8;1H\r\n\r\n\r\nz";
        p.feed(scroll);
        c.feed(scroll);
        assert_eq!(c.parser.screen().contents(), p.parser.screen().contents());
        // A resize resets the region, as in xterm.js.
        p.resize(12, 40);
        assert_eq!(p.modes.state.normal_region, None);
    }

    // The normal screen behind a full-screen program comes back when it
    // exits, with its cursor.
    #[test]
    fn normal_screen_behind_the_alternate_one_survives_a_reattach() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        for i in 0..6 {
            p.feed(format!("line {i}\r\n").as_bytes());
        }
        p.feed(b"$ vim");
        let normal = p.parser.screen().contents();
        let cursor = p.parser.screen().cursor_position();
        p.feed(b"\x1b[?1049h\x1b[H\x1b[2Jediting");
        assert!(p.normal.is_some());
        assert_same(&mut p);
        let mut c = reattach(&mut p);
        c.feed(b"\x1b[?1049l");
        assert_eq!(c.parser.screen().contents(), normal);
        assert_eq!(c.parser.screen().cursor_position(), cursor);
        p.feed(b"\x1b[?1049l");
        assert!(p.normal.is_none());
    }

    // Sequences split across PTY reads are still followed.
    #[test]
    fn split_sequences_are_followed() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        p.feed(b"\x1b[?10");
        p.feed(b"04h\x1b[>");
        p.feed(b"1u");
        assert!(p.modes.state.focus_reporting);
        assert_eq!(p.modes.state.kitty.flags, 1);
        for i in 0..10 {
            p.feed(format!("old {i}\r\n").as_bytes());
        }
        p.feed(b"\x1b[3");
        p.feed(b"J");
        p.parser.screen_mut().set_scrollback(usize::MAX);
        assert_eq!(p.parser.screen().scrollback(), 0);
    }

    // The saved normal screen follows a resize made while the program
    // shows the alternate screen.
    #[test]
    fn normal_screen_follows_a_resize_behind_the_alternate_one() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        p.feed(b"$ htop\x1b[?1049hbusy");
        p.resize(6, 30);
        let mut c = reattach(&mut p);
        assert_eq!(c.parser.screen().size(), (6, 30));
        c.feed(b"\x1b[?1049l");
        p.feed(b"\x1b[?1049l");
        assert_eq!(c.parser.screen().contents(), p.parser.screen().contents());
        assert_eq!(c.parser.screen().contents().trim(), "$ htop");
    }

    // vt100 does not switch screens on `?1047`, so neither do the modes.
    #[test]
    fn mode_1047_is_not_a_screen_switch() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        p.feed(b"\x1b[>1u\x1b[?1047h\x1b[>5u");
        assert!(!p.modes.state.alternate && !p.parser.screen().alternate_screen());
        assert_eq!(p.modes.state.kitty.normal_stack, [0, 1]);
        assert_same(&mut p);
    }

    // Plain runs go through in one call; state set by C0 in them and
    // sequences right after them, and UTF-8 split across reads, still work.
    #[test]
    fn plain_runs_and_sequences_around_them() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        p.feed("h\u{e9}llo \x0e".as_bytes());
        assert_eq!(p.modes.state.gl, 1);
        p.feed(b"x\x0f\x1b[?1004hmore\xc3");
        p.feed(b"\xa9\x1b[>2u");
        assert_eq!(p.modes.state.gl, 0);
        assert!(p.modes.state.focus_reporting);
        assert_eq!(p.modes.state.kitty.flags, 2);
        assert!(p.parser.screen().contents().contains("more\u{e9}"));
    }

    // RIS resets everything tracked.
    #[test]
    fn full_reset_clears_the_modes() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        p.feed(b"\x1b[?1004h\x1b[>1u\x1b[3 q\x1b[2;3r\x1bc");
        assert_eq!(p.modes.state, State::new(4));
    }

    #[test]
    fn osc_7501_bare_and_key_value_parsing() {
        let mut p = Emulator::new(4, 20, 0);
        for (seq, want) in [
            (&b"\x1b]7501;working\x07"[..], OscStatus::Working),
            (b"\x1b]7501;idle\x1b\\", OscStatus::Idle),
            (b"\x1b]7501;blocked\x07", OscStatus::Blocked),
            (b"\x1b]7501;done\x1b\\", OscStatus::Done),
            (b"\x1b]7501;error\x07", OscStatus::Error),
            (b"\x1b]7501;status=working\x07", OscStatus::Working),
            (b"\x1b]7501;foo=1;status=BLOCKED\x1b\\", OscStatus::Blocked),
        ] {
            p.feed(seq);
            assert_eq!(p.osc_status, Some(want), "{seq:?}");
        }
        let seq_before = p.osc_seq;
        // Unknown / malformed values are ignored without changing state.
        p.feed(b"\x1b]7501;unknown\x07\x1b]7501;status=bogus\x07\x1b]7501;\x07\x1b]7501\x07");
        assert_eq!(p.osc_status, Some(OscStatus::Blocked));
        assert_eq!(p.osc_seq, seq_before);
        // RIS clears OSC status ownership.
        p.feed(b"\x1bc");
        assert_eq!(p.osc_status, None);
        assert_eq!(p.osc_seq, seq_before + 1);
    }

    #[test]
    fn osc_9_ignores_conemu_numeric_commands_and_accepts_text() {
        let mut p = Emulator::new(4, 20, 0);
        p.feed(b"\x1b]9;4;1;50\x07\x1b]9;9;C:\\foo\\bar\x1b\\\x1b]9;12\x07\x1b]9;0\x07\x1b]9;\x07");
        assert_eq!(p.last_notification, None);
        assert_eq!(p.notify_seq, 0);

        p.feed(b"\x1b]9;Build finished; 0 errors\x07");
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: None,
                body: "Build finished; 0 errors".to_string(),
            })
        );
        assert_eq!(p.notify_seq, 1);
    }

    #[test]
    fn osc_777_notify_parsing() {
        let mut p = Emulator::new(4, 20, 0);
        // Non-notify subcommands are ignored.
        p.feed(b"\x1b]777;other;Title;Body\x07");
        assert_eq!(p.last_notification, None);

        p.feed(b"\x1b]777;notify;Agent;Needs approval; click here\x1b\\");
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: Some("Agent".to_string()),
                body: "Needs approval; click here".to_string(),
            })
        );
    }

    #[test]
    fn osc_99_multi_chunk_base64_and_pending_cap() {
        let mut p = Emulator::new(4, 20, 0);
        // Multi-chunk with i=job1, d=0 for title + first body half, d=1 with base64 body half.
        p.feed(b"\x1b]99;i=job1:d=0:p=title;Task\x1b\\");
        assert_eq!(p.last_notification, None);
        p.feed(b"\x1b]99;i=job1:d=0:p=body;Hello \x1b\\");
        assert_eq!(p.last_notification, None);
        // "world!" in base64 is "d29ybGQh".
        p.feed(b"\x1b]99;i=job1:d=1:p=body:e=1;d29ybGQh\x1b\\");
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: Some("Task".to_string()),
                body: "Hello world!".to_string(),
            })
        );

        // Pending IDs are capped at 16 (oldest evicted).
        for n in 0..20 {
            p.feed(format!("\x1b]99;i=id{n}:d=0:p=body;msg{n}\x07").as_bytes());
        }
        assert_eq!(p.modes.osc99.pending.len(), MAX_OSC99_PENDING);
        // id0 was evicted, so finalizing it with empty body produces nothing.
        let before = p.notify_seq;
        p.feed(b"\x1b]99;i=id0:d=1:p=body;\x07");
        assert_eq!(p.notify_seq, before);
        // id19 is still present and completes cleanly.
        p.feed(b"\x1b]99;i=id19:d=1:p=body;!\x07");
        assert_eq!(p.notify_seq, before + 1);
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: None,
                body: "msg19!".to_string(),
            })
        );

        // Malformed base64 is ignored without panic.
        let before = p.notify_seq;
        p.feed(b"\x1b]99;e=1;!!!not-base64!!!\x07");
        assert_eq!(p.notify_seq, before);
    }

    #[test]
    fn osc_text_truncates_on_utf8_char_boundary_and_caps_raw_bytes() {
        let mut p = Emulator::new(4, 20, 0);
        // 4-byte emoji repeated 1000 times (4000 bytes > 2 KiB raw cap and > 512 byte text cap).
        let mut seq = Vec::from(&b"\x1b]9;"[..]);
        for _ in 0..1000 {
            seq.extend_from_slice("\u{1f680}".as_bytes());
        }
        seq.push(0x07);
        p.feed(&seq);
        let notif = p.last_notification.expect("notification recorded");
        assert!(notif.body.len() <= MAX_OSC_TEXT_BYTES);
        assert_eq!(notif.body.len(), 512); // 128 * 4-byte chars
        assert!(notif.body.chars().all(|c| c == '\u{1f680}'));
    }

    #[test]
    fn osc_chunked_feeds_and_split_utf8() {
        let mut p = Emulator::new(4, 20, 0);
        // Feed 1 byte at a time, including a 2-byte UTF-8 char (U+00E9 = C3 A9).
        let bytes = b"\x1b]9;caf\xc3\xa9 ready\x1b\\\x1b]7501;working\x07";
        for &b in bytes {
            p.feed(&[b]);
        }
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: None,
                body: "caf\u{e9} ready".to_string(),
            })
        );
        assert_eq!(p.osc_status, Some(OscStatus::Working));
    }

    // Regression: ESC-terminated OSC immediately followed by another OSC or CSI
    // must keep `ground = false` across the ESC so `advance_quiet` never swallows
    // the next sequence or trips `debug_assert_eq!(p.event, Event::None)`.
    #[test]
    fn esc_terminated_osc_followed_immediately_by_osc_or_csi() {
        let mut p = Emulator::new(4, 20, 0);
        // ESC-terminated OSC immediately followed by another OSC (no `\` ST).
        p.feed(b"\x1b]7501;working\x1b]7501;done\x07");
        assert_eq!(p.osc_status, Some(OscStatus::Done));
        assert_eq!(p.osc_seq, 2);

        // ESC-terminated OSC immediately followed by a CSI mode toggle.
        p.feed(b"\x1b]7501;blocked\x1b[?1004h");
        assert_eq!(p.osc_status, Some(OscStatus::Blocked));
        assert!(p.modes.state.focus_reporting);

        // Standard ST-terminated OSC followed immediately by another OSC.
        p.feed(b"\x1b]7501;idle\x1b\\\x1b]9;hi\x1b\\");
        assert_eq!(p.osc_status, Some(OscStatus::Idle));
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: None,
                body: "hi".to_string(),
            })
        );
    }

    #[test]
    fn osc_text_strips_bidi_and_invisible_format_chars() {
        let mut p = Emulator::new(4, 20, 0);
        // Only invisible / bidi chars must be dropped as an empty notification.
        p.feed("\x1b]9;\u{FEFF}\u{202E}\u{200B}\u{2066}\x07".as_bytes());
        assert_eq!(p.last_notification, None);
        assert_eq!(p.notify_seq, 0);

        p.feed("\x1b]9;\u{FEFF} safe \u{202E}text\u{200F}\u{2069} \x07".as_bytes());
        assert_eq!(
            p.last_notification,
            Some(OscNotification {
                title: None,
                body: "safe text".to_string(),
            })
        );
        assert_eq!(p.notify_seq, 1);
    }
}
