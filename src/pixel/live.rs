use super::canvas::Canvas;
use super::encode::{SixelEncoder, encode_blocks};
use super::screen::{Screen, are_animations_allowed};
use std::fmt::Write;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub struct Clock {
    pub seconds: f32,
    pub step: f32,
}

pub trait Scene: Send + 'static {
    // Picture size in cells for a terminal this wide; `None` when it can't fit.
    fn size(&self, terminal_columns: usize) -> Option<(usize, usize)>;
    fn draw(&mut self, canvas: &mut Canvas, clock: &Clock);
    fn captions(&self, columns: usize) -> Vec<String>;
    fn headline(&self) -> String;
}

#[derive(Default)]
struct Requests {
    is_finished: bool,
    outro: Duration,
    notes: Vec<String>,
}

type Shared = Arc<(Mutex<Requests>, Condvar)>;

fn lock(shared: &Shared) -> MutexGuard<'_, Requests> {
    shared.0.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Live {
    shared: Shared,
    painter: Option<JoinHandle<()>>,
}

impl Live {
    // Nothing is drawn when the work ends within `delay`.
    pub fn start(scene: impl Scene, delay: Duration, opt_out_variable: &str) -> Live {
        let shared = Shared::default();
        let painter = are_animations_allowed(opt_out_variable).then(|| {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || paint_until_finished(scene, delay, &shared))
        });
        Live { shared, painter }
    }

    pub fn is_running(&self) -> bool {
        self.painter.is_some()
    }

    // Prints a line above the picture.
    pub fn note(&self, text: &str) {
        if self.is_running() {
            lock(&self.shared).notes.push(text.to_string());
            self.shared.1.notify_all();
        } else {
            eprintln!("{text}");
        }
    }

    pub fn finish(mut self, outro: Duration) {
        self.stop(outro);
    }

    fn stop(&mut self, outro: Duration) {
        if let Some(painter) = self.painter.take() {
            {
                let mut requests = lock(&self.shared);
                requests.is_finished = true;
                requests.outro = outro;
            }
            self.shared.1.notify_all();
            let _ = painter.join();
            for note in std::mem::take(&mut lock(&self.shared).notes) {
                eprintln!("{note}");
            }
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop(Duration::ZERO);
    }
}

fn wait_for_finish(shared: &Shared, limit: Duration) -> bool {
    let (requests, _) = shared
        .1
        .wait_timeout_while(lock(shared), limit, |r| !r.is_finished)
        .unwrap_or_else(|e| e.into_inner());
    requests.is_finished
}

fn paint_until_finished(mut scene: impl Scene, delay: Duration, shared: &Shared) {
    if wait_for_finish(shared, delay) {
        return;
    }
    let Some(mut screen) = Screen::open() else {
        return;
    };
    let mut encoder = SixelEncoder::default();
    let mut region = Region::default();
    let started_at = Instant::now();
    let mut last_frame_at = started_at;
    let mut finish_at = None;
    loop {
        let frame_started_at = Instant::now();
        let clock = Clock {
            seconds: (frame_started_at - started_at).as_secs_f32(),
            step: (frame_started_at - last_frame_at).as_secs_f32().min(0.1),
        };
        last_frame_at = frame_started_at;
        let notes = std::mem::take(&mut lock(shared).notes);
        let frame = region.frame(&mut scene, &screen, &mut encoder, &clock, &notes);
        if screen.write(&frame).is_err() || !screen.is_held() {
            return;
        }
        let frame_time = frame_started_at.elapsed();
        // On a slow link, spend at least as long idle as drawing.
        let pause = FRAME_INTERVAL
            .saturating_sub(frame_time)
            .max(frame_time.min(FRAME_INTERVAL * 8) / 2);
        if finish_at.is_none() && wait_for_finish(shared, pause) {
            finish_at = Some(Instant::now() + lock(shared).outro);
        } else if finish_at.is_some() {
            std::thread::sleep(pause);
        }
        if finish_at.is_some_and(|at| Instant::now() >= at) {
            return;
        }
    }
}

#[derive(Default)]
struct Region {
    height: usize,
    terminal_size: (usize, usize),
}

impl Region {
    fn frame(
        &mut self,
        scene: &mut impl Scene,
        screen: &Screen,
        encoder: &mut SixelEncoder,
        clock: &Clock,
        notes: &[String],
    ) -> String {
        let terminal_size = screen.size();
        let picture_size = scene
            .size(terminal_size.0)
            .filter(|&(columns, _)| columns < terminal_size.0);
        let captions = picture_size.map_or(Vec::new(), |(columns, _)| scene.captions(columns));
        let picture_size =
            picture_size.filter(|&(_, rows)| rows + captions.len() + 2 <= terminal_size.1);

        let mut frame = String::from("\x1b8");
        if !notes.is_empty() || terminal_size != self.terminal_size {
            frame.push_str("\x1b[J");
            for note in notes {
                let _ = write!(frame, "{}\r\n", note.replace('\n', "\r\n"));
            }
            frame.push_str("\x1b7");
            self.height = 0;
            self.terminal_size = terminal_size;
        }
        let Some((columns, rows)) = picture_size else {
            let turn = (clock.seconds * 12.0) as usize % SPINNER.len();
            let headline = clip(&scene.headline(), terminal_size.0.saturating_sub(4));
            let _ = write!(
                frame,
                "\x1b[J\x1b[38;5;208m{}\x1b[0m {headline}\x1b8",
                SPINNER[turn]
            );
            return frame;
        };
        let height = rows + captions.len();
        if height != self.height {
            // Scroll to make room first, so drawing never moves the saved position.
            let _ = write!(frame, "\x1b[J{}\x1b[{height}A\r\x1b7", "\n".repeat(height));
            self.height = height;
        }

        let mut canvas = screen.canvas(columns, rows);
        scene.draw(&mut canvas, clock);
        if screen.has_sixel {
            let _ = write!(frame, "{}\x1b8", encoder.encode(&canvas));
        } else {
            for line in encode_blocks(&canvas, columns, rows, screen.has_true_colour) {
                let _ = write!(frame, "{line}\r\n");
            }
            frame.push_str("\x1b8");
        }
        let _ = write!(frame, "\x1b[{rows}B");
        for (index, caption) in captions.iter().enumerate() {
            let line_break = if index > 0 { "\r\n" } else { "\r" };
            let _ = write!(frame, "{line_break}{caption}\x1b[0m\x1b[K");
        }
        frame.push_str("\x1b8");
        frame
    }
}

pub fn clip(text: &str, columns: usize) -> String {
    if text.chars().count() <= columns {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(columns.saturating_sub(1)).collect();
    if columns > 0 {
        clipped.push('…');
    }
    clipped
}

pub fn painted(text: &str, colour_index: u8) -> String {
    format!("\x1b[38;5;{colour_index}m{text}\x1b[0m")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_keeps_the_width() {
        assert_eq!(clip("seller", 10), "seller");
        assert_eq!(clip("seller-chat-buddy", 8), "seller-…");
        assert_eq!(clip("seller", 0), "");
    }

    struct Blank;

    impl Scene for Blank {
        fn size(&self, _: usize) -> Option<(usize, usize)> {
            Some((20, 4))
        }
        fn draw(&mut self, _: &mut Canvas, _: &Clock) {}
        fn captions(&self, _: usize) -> Vec<String> {
            vec!["caption".into()]
        }
        fn headline(&self) -> String {
            "working".into()
        }
    }

    #[test]
    fn piped_output_never_starts_a_painter() {
        let live = Live::start(Blank, Duration::ZERO, "SMITH_NO_FUN");
        assert!(!live.is_running());
        live.finish(Duration::from_secs(5));
    }
}
