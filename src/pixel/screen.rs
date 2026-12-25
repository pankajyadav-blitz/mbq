use super::canvas::Canvas;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
const DEFAULT_CELL_SIZE: (usize, usize) = (10, 20);
const HIDE_CURSOR: &str = "\x1b[?25l";
// Ends a half-written image, then goes back to the start of the animation and clears it.
const RESTORE: &[u8] = b"\x1b\\\x1b[?2026l\x1b[0m\x1b8\x1b[J\x1b[?25h";
// Cell size, synchronized output, then device attributes, which every terminal answers.
const QUERIES: &str = "\x1b[16t\x1b[?2026$p\x1b[c";

static IS_HELD: AtomicBool = AtomicBool::new(false);
static IS_MODE_CHANGED: AtomicBool = AtomicBool::new(false);
static ARE_INTERRUPTS_DEFERRED: AtomicBool = AtomicBool::new(false);
static TERMINAL_FD: AtomicI32 = AtomicI32::new(-1);
static ORIGINAL_MODE: OnceLock<libc::termios> = OnceLock::new();
static PREVIOUS_ON_INTERRUPT: AtomicUsize = AtomicUsize::new(libc::SIG_DFL);
static PREVIOUS_ON_TERMINATE: AtomicUsize = AtomicUsize::new(libc::SIG_DFL);

type SignalHandler = extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void);

pub struct Screen {
    terminal: File,
    pub cell_size: (usize, usize),
    pub has_sixel: bool,
    pub has_true_colour: bool,
    has_synchronized_output: bool,
}

// For full-screen programs that place images themselves: the size of a cell in
// pixels, or `None` when the terminal can't show images. Ask before raw mode.
pub fn image_cell_size() -> Option<(usize, usize)> {
    static CELL_SIZE: OnceLock<Option<(usize, usize)>> = OnceLock::new();
    *CELL_SIZE.get_or_init(|| {
        let mut terminal = File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let fd = terminal.as_raw_fd();
        if !is_in_foreground(fd) {
            return None;
        }
        let original = terminal_mode(fd)?;
        let mut quiet = original;
        quiet.c_lflag &= !(libc::ECHO | libc::ICANON);
        quiet.c_cc[libc::VMIN] = 0;
        quiet.c_cc[libc::VTIME] = 0;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) };
        let replies = ask_terminal(&mut terminal).unwrap_or_default();
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
        let cell_size = reported_cell_size(&replies).or_else(|| window_cell_size(fd));
        cell_size.filter(|_| has_sixel(&replies))
    })
}

fn terminal_mode(fd: i32) -> Option<libc::termios> {
    unsafe {
        let mut mode = MaybeUninit::<libc::termios>::zeroed().assume_init();
        (libc::tcgetattr(fd, &mut mode) == 0).then_some(mode)
    }
}

fn is_set(variable: &str) -> bool {
    std::env::var(variable).is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
}

fn is_in_foreground(fd: i32) -> bool {
    unsafe { libc::tcgetpgrp(fd) == libc::getpgrp() }
}

pub fn are_animations_allowed(opt_out_variable: &str) -> bool {
    let term = std::env::var("TERM").unwrap_or_default();
    io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && is_in_foreground(libc::STDERR_FILENO)
        && !matches!(term.as_str(), "" | "dumb")
        && !is_set("NO_COLOR")
        && !is_set("CI")
        && !is_set(opt_out_variable)
}

// While deferred, Ctrl-C only puts the terminal back; the caller decides how to stop.
pub fn defer_interrupts(deferred: bool) {
    ARE_INTERRUPTS_DEFERRED.store(deferred, Ordering::SeqCst);
}

fn release_terminal() {
    let fd = TERMINAL_FD.load(Ordering::SeqCst);
    if IS_HELD.swap(false, Ordering::SeqCst) {
        unsafe { libc::write(fd, RESTORE.as_ptr().cast(), RESTORE.len()) };
    }
    // Cleared only afterwards: a signal in between must restore the mode itself.
    if IS_MODE_CHANGED.load(Ordering::SeqCst)
        && let Some(mode) = ORIGINAL_MODE.get()
    {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, mode) };
        IS_MODE_CHANGED.store(false, Ordering::SeqCst);
    }
}

// Runs inside a signal: only async-signal-safe calls here.
extern "C" fn on_signal(
    signal: libc::c_int,
    info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    release_terminal();
    let previous = match signal {
        libc::SIGINT => PREVIOUS_ON_INTERRUPT.load(Ordering::SeqCst),
        _ => PREVIOUS_ON_TERMINATE.load(Ordering::SeqCst),
    };
    match previous {
        libc::SIG_IGN => {}
        libc::SIG_DFL => {
            if signal == libc::SIGINT && ARE_INTERRUPTS_DEFERRED.load(Ordering::SeqCst) {
                return;
            }
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
        }
        handler => unsafe {
            let handler: SignalHandler = std::mem::transmute(handler);
            handler(signal, info, context);
        },
    }
}

fn install_signal_handlers() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        for (signal, previous) in [
            (libc::SIGINT, &PREVIOUS_ON_INTERRUPT),
            (libc::SIGTERM, &PREVIOUS_ON_TERMINATE),
        ] {
            unsafe {
                let mut existing = MaybeUninit::<libc::sigaction>::zeroed().assume_init();
                libc::sigaction(signal, std::ptr::null(), &mut existing);
                previous.store(existing.sa_sigaction, Ordering::SeqCst);
                let mut action = MaybeUninit::<libc::sigaction>::zeroed().assume_init();
                action.sa_sigaction = on_signal as SignalHandler as usize;
                action.sa_flags = libc::SA_RESTART | libc::SA_SIGINFO;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    });
}

impl Screen {
    pub fn open() -> Option<Screen> {
        let mut terminal = File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let fd = terminal.as_raw_fd();
        if !is_in_foreground(fd) {
            return None;
        }
        let mut mode = terminal_mode(fd)?;
        let original = *ORIGINAL_MODE.get_or_init(|| mode);
        TERMINAL_FD.store(fd, Ordering::SeqCst);
        install_signal_handlers();
        // Ctrl-Z would leave the shell with a hidden cursor, so it is off while drawing.
        mode.c_lflag &= !(libc::ECHO | libc::ICANON);
        mode.c_cc[libc::VSUSP] = 0;
        mode.c_cc[libc::VMIN] = 0;
        mode.c_cc[libc::VTIME] = 0;
        IS_MODE_CHANGED.store(true, Ordering::SeqCst);
        IS_HELD.store(true, Ordering::SeqCst);
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &mode) };
        let replies = ask_terminal(&mut terminal).unwrap_or_default();
        // Line mode again, so keys typed meanwhile stay queued for the shell.
        mode.c_lflag |= libc::ICANON;
        mode.c_cc[libc::VMIN] = original.c_cc[libc::VMIN];
        mode.c_cc[libc::VTIME] = original.c_cc[libc::VTIME];
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &mode) };

        let cell_size = reported_cell_size(&replies).or_else(|| window_cell_size(fd));
        let colours = std::env::var("COLORTERM").unwrap_or_default();
        let is_windows_terminal = std::env::var_os("WT_SESSION").is_some();
        let has_sixel = has_sixel(&replies);
        let mut screen = Screen {
            terminal,
            has_sixel: has_sixel && cell_size.is_some(),
            cell_size: cell_size.unwrap_or(DEFAULT_CELL_SIZE),
            has_true_colour: has_sixel
                || is_windows_terminal
                || matches!(colours.as_str(), "truecolor" | "24bit"),
            has_synchronized_output: replies.contains("?2026;1$y") || replies.contains("?2026;2$y"),
        };
        screen.write(&format!("\r{HIDE_CURSOR}\x1b7")).ok()?;
        Some(screen)
    }

    pub fn is_held(&self) -> bool {
        IS_HELD.load(Ordering::SeqCst)
    }

    pub fn size(&self) -> (usize, usize) {
        window_size(self.terminal.as_raw_fd())
            .map_or((80, 24), |w| (usize::from(w.ws_col), usize::from(w.ws_row)))
    }

    pub fn canvas(&self, columns: usize, rows: usize) -> Canvas {
        let (cell_width, cell_height) = if self.has_sixel {
            self.cell_size
        } else {
            DEFAULT_CELL_SIZE
        };
        // Whole sixel bands only, so the image never spills into the next row.
        let height = (rows * cell_height / 6 * 6).max(6);
        Canvas::new(columns * cell_width, height, cell_height as f32 / 20.0)
    }

    pub fn write(&mut self, text: &str) -> io::Result<()> {
        if !self.is_held() {
            return Ok(());
        }
        if self.has_synchronized_output {
            let frame = format!("\x1b[?2026h{text}\x1b[?2026l");
            return self.terminal.write_all(frame.as_bytes());
        }
        self.terminal.write_all(text.as_bytes())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        release_terminal();
    }
}

fn window_size(fd: i32) -> Option<libc::winsize> {
    unsafe {
        let mut window = MaybeUninit::<libc::winsize>::zeroed().assume_init();
        let succeeded = libc::ioctl(fd, libc::TIOCGWINSZ, &mut window) == 0;
        (succeeded && window.ws_col > 0 && window.ws_row > 0).then_some(window)
    }
}

fn window_cell_size(fd: i32) -> Option<(usize, usize)> {
    let window = window_size(fd)?;
    plausible_cell_size(
        usize::from(window.ws_xpixel / window.ws_col),
        usize::from(window.ws_ypixel / window.ws_row),
    )
}

fn plausible_cell_size(width: usize, height: usize) -> Option<(usize, usize)> {
    ((4..=64).contains(&width) && (8..=128).contains(&height)).then_some((width, height))
}

fn ask_terminal(terminal: &mut File) -> io::Result<String> {
    terminal.write_all(QUERIES.as_bytes())?;
    let mut replies = Vec::new();
    let asked_at = Instant::now();
    while asked_at.elapsed() < REPLY_TIMEOUT && !has_final_reply(&replies) {
        let mut waiting = libc::pollfd {
            fd: terminal.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut waiting, 1, 20) } > 0 {
            let mut chunk = [0u8; 256];
            let read_count = terminal.read(&mut chunk)?;
            replies.extend_from_slice(&chunk[..read_count]);
        }
    }
    Ok(String::from_utf8_lossy(&replies).into_owned())
}

fn device_attributes(replies: &str) -> Option<&str> {
    let start = replies.rfind("\x1b[?")? + 3;
    replies[start..].strip_suffix('c').or_else(|| {
        let end = replies[start..].find('c')?;
        Some(&replies[start..start + end])
    })
}

fn has_final_reply(replies: &[u8]) -> bool {
    device_attributes(&String::from_utf8_lossy(replies)).is_some()
}

fn has_sixel(replies: &str) -> bool {
    device_attributes(replies).is_some_and(|a| a.split(';').skip(1).any(|code| code == "4"))
}

fn reported_cell_size(replies: &str) -> Option<(usize, usize)> {
    let start = replies.find("\x1b[6;")? + 4;
    let end = start + replies[start..].find('t')?;
    let (height, width) = replies[start..end].split_once(';')?;
    plausible_cell_size(width.parse().ok()?, height.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOWS_TERMINAL: &str = "\x1b[6;20;10t\x1b[?2026;2$y\x1b[?61;4;6;7;14;21;22c";

    #[test]
    fn windows_terminal_replies_mean_sixel() {
        assert!(has_final_reply(WINDOWS_TERMINAL.as_bytes()));
        assert!(has_sixel(WINDOWS_TERMINAL));
        assert_eq!(reported_cell_size(WINDOWS_TERMINAL), Some((10, 20)));
    }

    #[test]
    fn terminals_without_sixel_are_not_mistaken_for_it() {
        assert!(!has_sixel("\x1b[?64;1;2;6;9;15;22c"));
        assert!(
            !has_sixel("\x1b[?4c"),
            "the first code is the terminal class"
        );
        assert!(!has_sixel(""));
    }

    #[test]
    fn half_a_reply_keeps_waiting() {
        assert!(!has_final_reply(b"\x1b[6;20;10t\x1b[?2026;2$y"));
        assert!(!has_final_reply(b"\x1b[?61;4"));
    }

    #[test]
    fn nonsense_cell_sizes_are_ignored() {
        assert_eq!(reported_cell_size("\x1b[6;0;0t"), None);
        assert_eq!(reported_cell_size("\x1b[6;x;yt"), None);
        assert_eq!(reported_cell_size("\x1b[6;20"), None);
    }
}
