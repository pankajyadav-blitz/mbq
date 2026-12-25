//! The row of rods shown while Metabase or BigQuery is working. Terminal only:
//! piped output, `--plain` and the workbench never see it.

use crate::pixel::canvas::{Canvas, Rgb, blend, hex};
use crate::pixel::{Clock, Live, Scene, clip, painted};
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SHOW_AFTER: Duration = Duration::from_millis(300);
const PICTURE_ROWS: usize = 3;
const WIDEST_PICTURE: usize = 72;
const NARROWEST_PICTURE: usize = 30;
const SWEEP_SECONDS: f32 = 3.4;
const ROD_COUNT: usize = 20;
const NEAR_LIMIT: f32 = 0.9;
const MARGIN: f32 = 14.0;

const PANEL: Rgb = hex(0x17191f);
const DIM: Rgb = hex(0x2a2e39);
const USED: Rgb = hex(0xb8692c);
const BLUE: Rgb = hex(0x5ac8ff);
const RED: Rgb = hex(0xff4d5e);

#[derive(Clone, Default)]
pub struct Quota {
    pub used_percent: f32,
    pub this_query_percent: f32,
}

#[derive(Default)]
struct Work {
    title: String,
    quota: Option<Quota>,
    progress: Option<(usize, usize)>,
}

type SharedWork = Arc<Mutex<Work>>;

struct Showing {
    live: Live,
    work: SharedWork,
    holders: usize,
}

static SHOWING: Mutex<Option<Showing>> = Mutex::new(None);
static IS_OFF: AtomicBool = AtomicBool::new(false);

fn showing() -> MutexGuard<'static, Option<Showing>> {
    SHOWING.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn turn_off() {
    IS_OFF.store(true, Ordering::SeqCst);
}

// The picture stays up until the last overlapping piece of work is dropped.
pub struct Scanning {
    is_holding: bool,
}

pub fn start(title: &str, quota: Option<Quota>) -> Scanning {
    let mut current = showing();
    if let Some(showing) = current.as_mut() {
        showing.holders += 1;
        return Scanning { is_holding: true };
    }
    if IS_OFF.load(Ordering::SeqCst) {
        return Scanning { is_holding: false };
    }
    let work = SharedWork::new(Mutex::new(Work {
        title: title.to_string(),
        quota,
        progress: None,
    }));
    let live = Live::start(ScanScene::new(Arc::clone(&work)), SHOW_AFTER, "MBQ_NO_FUN");
    let is_holding = live.is_running();
    if is_holding {
        *current = Some(Showing {
            live,
            work,
            holders: 1,
        });
    }
    Scanning { is_holding }
}

impl Scanning {
    // False when nothing is on screen, so the caller prints its own progress.
    pub fn show_progress(&self, title: &str, done: usize, total: usize) -> bool {
        if let Some(showing) = showing().as_ref().filter(|_| self.is_holding) {
            let mut work = lock(&showing.work);
            work.title = title.to_string();
            work.progress = Some((done, total));
        }
        self.is_holding
    }
}

impl Drop for Scanning {
    fn drop(&mut self) {
        if !self.is_holding {
            return;
        }
        let finished = {
            let mut current = showing();
            if let Some(showing) = current.as_mut() {
                showing.holders -= 1;
            }
            current.take_if(|s| s.holders == 0)
        };
        if let Some(finished) = finished {
            finished.live.finish(Duration::ZERO);
        }
    }
}

pub fn note(text: &str) {
    match showing().as_ref() {
        Some(showing) => showing.live.note(text),
        None => eprintln!("{text}"),
    }
}

fn lock(work: &SharedWork) -> MutexGuard<'_, Work> {
    work.lock().unwrap_or_else(|e| e.into_inner())
}

struct ScanScene {
    work: SharedWork,
    started_at: Instant,
}

impl ScanScene {
    fn new(work: SharedWork) -> ScanScene {
        ScanScene {
            work,
            started_at: Instant::now(),
        }
    }
}

// What the rods count, as shares of the whole row.
#[derive(Debug, PartialEq)]
enum Meter {
    Waiting,
    Progress(f32),
    DailyLimit { used: f32, this_query: f32 },
}

impl Meter {
    fn of(work: &Work) -> Meter {
        match (&work.quota, work.progress) {
            (_, Some((done, total))) => Meter::Progress(done as f32 / total.max(1) as f32),
            (Some(quota), None) => Meter::DailyLimit {
                used: quota.used_percent / 100.0,
                this_query: quota.this_query_percent / 100.0,
            },
            (None, None) => Meter::Waiting,
        }
    }
}

fn elapsed_text(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        _ => format!("{}m {:02}s", seconds / 60, seconds % 60),
    }
}

impl Scene for ScanScene {
    fn size(&self, terminal_columns: usize) -> Option<(usize, usize)> {
        let columns = terminal_columns.saturating_sub(2).min(WIDEST_PICTURE);
        (columns >= NARROWEST_PICTURE).then_some((columns, PICTURE_ROWS))
    }

    fn draw(&mut self, canvas: &mut Canvas, clock: &Clock) {
        let meter = Meter::of(&lock(&self.work));
        draw_rods(canvas, &meter, clock.seconds);
    }

    fn captions(&self, columns: usize) -> Vec<String> {
        let work = lock(&self.work);
        let elapsed = elapsed_text(self.started_at.elapsed().as_secs());
        let right = match (&work.quota, work.progress) {
            (_, Some((done, total))) => format!("{done}/{total}"),
            (Some(quota), None) => {
                format!(
                    "{:.0}% of today",
                    quota.used_percent + quota.this_query_percent
                )
            }
            (None, None) => String::new(),
        };
        let title = clip(
            &work.title,
            columns.saturating_sub(elapsed.len() + right.len() + 5),
        );
        let used = title.chars().count() + elapsed.len() + right.len() + 3;
        let gap = " ".repeat(columns.saturating_sub(used + 1));
        let elapsed = painted(&elapsed, 245);
        vec![format!(
            "  \x1b[1m{title}\x1b[0m {elapsed}{gap}{}",
            painted(&right, 221)
        )]
    }

    fn headline(&self) -> String {
        let elapsed = elapsed_text(self.started_at.elapsed().as_secs());
        format!("{} {elapsed}", lock(&self.work).title)
    }
}

fn draw_rods(canvas: &mut Canvas, meter: &Meter, seconds: f32) {
    let (width, height) = canvas.logical_size();
    let pitch = (width - MARGIN * 2.0) / ROD_COUNT as f32;
    canvas.sky(PANEL, PANEL);
    for rod in 0..ROD_COUNT {
        let x = MARGIN + pitch * (rod as f32 + 0.5);
        let bounds = [x - pitch * 0.32, 12.0, x + pitch * 0.32, height - 12.0];
        let colour = meter.rod_colour(rod, seconds);
        canvas.block(bounds, 5.0, colour, colour, 1.0);
    }
}

impl Meter {
    fn rod_colour(&self, rod: usize, seconds: f32) -> Rgb {
        let (used, lit, lit_colour) = match *self {
            Meter::Waiting => {
                let sweep = (0.5 - 0.5 * (seconds * TAU / SWEEP_SECONDS).cos()) * ROD_COUNT as f32;
                return blend(DIM, BLUE, 1.0 - (rod as f32 + 0.5 - sweep).abs() / 2.6);
            }
            Meter::Progress(share) => (0.0, share, BLUE),
            Meter::DailyLimit { used, this_query } if used + this_query > NEAR_LIMIT => {
                (used, this_query, RED)
            }
            Meter::DailyLimit { used, this_query } => (used, this_query, BLUE),
        };
        // At least one rod stays lit, so small and over-limit queries still move.
        let rods = |share: f32| share.max(0.0) * ROD_COUNT as f32;
        let first_lit = (rods(used) as usize).min(ROD_COUNT - 1);
        let lit_end = (rods(used + lit).ceil() as usize).max(first_lit + 1);
        if rod < first_lit {
            USED
        } else if rod < lit_end {
            let pulse = 0.72 + 0.28 * (seconds * 4.0 - rod as f32 * 0.7).sin();
            blend(DIM, lit_colour, pulse)
        } else {
            DIM
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(work: Work) -> ScanScene {
        ScanScene::new(Arc::new(Mutex::new(work)))
    }

    #[test]
    fn every_kind_of_work_draws_at_every_width() {
        let works = || {
            [
                Work::default(),
                Work {
                    quota: Some(Quota {
                        used_percent: 97.0,
                        this_query_percent: 40.0,
                    }),
                    ..Work::default()
                },
                Work {
                    progress: Some((0, 0)),
                    ..Work::default()
                },
            ]
        };
        for terminal_columns in [32, 60, 200] {
            for work in works() {
                let mut scene = scene(work);
                let (columns, rows) = scene.size(terminal_columns).unwrap();
                for frame in 0..5 {
                    let clock = Clock {
                        seconds: frame as f32 * 0.7,
                        step: 0.1,
                    };
                    scene.draw(&mut Canvas::new(columns * 10, rows * 20, 1.0), &clock);
                }
            }
        }
        assert!(scene(Work::default()).size(20).is_none());
    }

    #[test]
    fn rods_show_what_is_used_and_what_this_query_adds() {
        let colours = |used, this_query| {
            let meter = Meter::DailyLimit { used, this_query };
            std::array::from_fn::<_, ROD_COUNT, _>(|rod| meter.rod_colour(rod, 0.0))
        };
        let count = |rods: &[Rgb], colour: Rgb| rods.iter().filter(|rod| **rod == colour).count();
        let normal = colours(0.30, 0.14);
        assert_eq!((count(&normal, USED), count(&normal, DIM)), (6, 11));
        for (used, this_query) in [(0.0, 0.0), (0.5, 0.0001), (1.4, 0.2), (0.0, 3.0)] {
            let rods = colours(used, this_query);
            let lit = ROD_COUNT - count(&rods, USED) - count(&rods, DIM);
            assert!(lit >= 1, "{used} {this_query}");
        }
    }

    #[test]
    fn only_the_daily_limit_turns_red() {
        let is_red = |meter: Meter| meter.rod_colour(19, 0.4)[0] > 0.6;
        assert!(is_red(Meter::DailyLimit {
            used: 0.97,
            this_query: 0.1
        }));
        assert!(!is_red(Meter::Progress(1.0)));
    }

    #[test]
    fn captions_name_the_work_and_the_limit() {
        let captions = scene(Work {
            title: "4.2 GB".into(),
            quota: Some(Quota {
                used_percent: 30.0,
                this_query_percent: 4.0,
            }),
            progress: None,
        })
        .captions(60);
        assert!(captions[0].contains("4.2 GB") && captions[0].contains("34% of today"));
    }

    #[test]
    fn without_a_terminal_the_caller_prints_progress_itself() {
        let scanning = start("reading", None);
        assert!(!scanning.show_progress("nushop", 1, 3));
    }
}
