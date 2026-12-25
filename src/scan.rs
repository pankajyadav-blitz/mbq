//! The table scan shown while Metabase or BigQuery is working. Terminal only:
//! piped output, `--plain` and the workbench never see it.

use crate::pixel::canvas::{Canvas, Particles, Rgb, blend, ease_out, hex, scatter};
use crate::pixel::{Clock, Live, Scene, clip, painted};
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SHOW_AFTER: Duration = Duration::from_millis(300);
const PICTURE_ROWS: usize = 8;
const WIDEST_PICTURE: usize = 76;
const NARROWEST_PICTURE: usize = 30;
const SWEEP_SECONDS: f32 = 2.4;
const TILE: (f32, f32) = (27.0, 15.0);
const TANK_COLUMNS: f32 = 160.0;

const BEAM: Rgb = hex(0x7df9ff);
const VIOLET: Rgb = hex(0x8b7bff);
const AZURE: Rgb = hex(0x3aa0ff);
const GOLD: Rgb = hex(0xffc857);
const WHITE: Rgb = [1.0; 3];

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
    found: Particles,
    shown_level: f32,
}

impl ScanScene {
    fn new(work: SharedWork) -> ScanScene {
        ScanScene {
            work,
            started_at: Instant::now(),
            found: Particles::default(),
            shown_level: 0.0,
        }
    }
}

fn has_room_for_tank(width: f32) -> bool {
    width >= TANK_COLUMNS * 2.6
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
        let (quota, progress) = {
            let work = lock(&self.work);
            (work.quota.clone(), work.progress)
        };
        let (width, height) = canvas.logical_size();
        let level = match (&quota, progress) {
            (_, Some((done, total))) => Some((done as f32 / total.max(1) as f32, 0.0)),
            (Some(q), None) => Some((q.used_percent / 100.0, q.this_query_percent / 100.0)),
            (None, None) => None,
        };
        let has_tank = level.is_some() && has_room_for_tank(width);
        let table_width = if has_tank {
            width - TANK_COLUMNS
        } else {
            width
        };

        canvas.sky(hex(0x0a0b1f), hex(0x141338));
        canvas.glow(table_width * 0.3, height * 1.1, 190.0, VIOLET, 0.2);
        self.draw_table(
            canvas,
            clock,
            table_width,
            height,
            has_tank.then_some(width - TANK_COLUMNS / 2.0),
        );
        if let Some((full, extra)) = level.filter(|_| has_tank) {
            let glide = (clock.step * 3.0).min(1.0);
            self.shown_level += (full.clamp(0.0, 1.0) - self.shown_level) * glide;
            let centre = (width - TANK_COLUMNS / 2.0 - 6.0, height / 2.0);
            draw_tank(canvas, centre, self.shown_level, extra, clock.seconds);
        }
        self.found.advance(clock.step, 60.0);
        self.found.draw_sparks(canvas);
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

impl ScanScene {
    fn draw_table(
        &mut self,
        canvas: &mut Canvas,
        clock: &Clock,
        width: f32,
        height: f32,
        tank_x: Option<f32>,
    ) {
        let margin = 16.0;
        let columns = ((width - margin * 2.0) / TILE.0).floor().max(1.0);
        let rows = ((height - margin * 2.0) / TILE.1).floor();
        let left = (width - columns * TILE.0) / 2.0;
        let top = (height - rows * TILE.1) / 2.0;

        let pass = clock.seconds / SWEEP_SECONDS;
        let is_forward = (pass as u32).is_multiple_of(2);
        let eased = 0.5 - 0.5 * (pass.fract() * TAU / 2.0).cos();
        let travel = if is_forward { eased } else { 1.0 - eased };
        let beam_x = left - 6.0 + travel * (columns * TILE.0 + 12.0);

        for column in 0..columns as u32 {
            for row in 0..rows as u32 {
                let seed = column * 53 + row * 17;
                let (x, y) = (left + column as f32 * TILE.0, top + row as f32 * TILE.1);
                let distance = beam_x - (x + TILE.0 / 2.0);
                let behind = if is_forward { distance } else { -distance };
                let heat = if behind >= 0.0 {
                    (1.0 - behind / 130.0).max(0.0).powi(2)
                } else {
                    (1.0 + behind / 16.0).max(0.0)
                };
                let is_match = scatter(seed + (pass as u32) * 7919) > 0.86;
                let base = blend(hex(0x25285a), hex(0x2f3a78), scatter(seed));
                let lit = if is_match {
                    GOLD
                } else {
                    blend(AZURE, VIOLET, row as f32 / rows)
                };
                let colour = blend(base, lit, heat);
                let lift = heat * 1.8;
                let tile_width = (TILE.0 - 4.0) * (0.45 + 0.55 * scatter(seed + 9));
                canvas.block(
                    [x + 1.0, y + 1.0, x + TILE.0 - 3.0, y + TILE.1 - 3.0],
                    3.0,
                    hex(0x191b41),
                    hex(0x15163a),
                    1.0,
                );
                canvas.block(
                    [
                        x + 1.0,
                        y + 1.0 - lift,
                        x + 1.0 + tile_width,
                        y + TILE.1 - 3.0 - lift,
                    ],
                    3.0,
                    blend(colour, WHITE, 0.22 * heat + 0.08),
                    colour,
                    1.0,
                );
                let was_just_passed = (0.0..90.0 * clock.step).contains(&behind);
                if is_match && heat > 0.4 {
                    canvas.glow(x + tile_width / 2.0, y + 6.0, 22.0, GOLD, heat * 0.55);
                }
                if is_match && was_just_passed {
                    self.throw_match((x + tile_width / 2.0, y + 6.0), tank_x);
                }
            }
        }
        let (beam_top, beam_bottom) = (top - 9.0, top + rows * TILE.1 + 6.0);
        for (thickness, alpha) in [(26.0, 0.07), (12.0, 0.16), (2.2, 0.95)] {
            canvas.line(
                (beam_x, beam_top),
                (beam_x, beam_bottom),
                thickness,
                BEAM,
                alpha,
            );
        }
        for end in [beam_top, beam_bottom] {
            canvas.glow(beam_x, end, 20.0, BEAM, 0.9);
            canvas.disc(beam_x, end, 3.2, WHITE, 1.0);
        }
    }

    fn throw_match(&mut self, from: (f32, f32), tank_x: Option<f32>) {
        for _ in 0..3 {
            let sideways = match tank_x {
                Some(x) => (x - from.0) * (0.75 + 0.3 * self.found.next_random()),
                None => 70.0 * (self.found.next_random() - 0.5),
            };
            let upwards = -26.0 - 60.0 * self.found.next_random();
            let lifetime = 0.8 + 0.4 * self.found.next_random();
            self.found
                .emit(from, (sideways, upwards), lifetime, 1.5, GOLD);
        }
    }
}

// How full today's scan limit is; the lighter layer on top is this query.
fn draw_tank(canvas: &mut Canvas, (cx, cy): (f32, f32), level: f32, extra: f32, seconds: f32) {
    let radius = 58.0;
    let filled = level + extra;
    let danger = ((filled - 0.6) / 0.4).clamp(0.0, 1.0);
    let water = blend(AZURE, hex(0xff4f6d), danger);
    canvas.glow(cx, cy, radius * 1.55, water, 0.26);
    canvas.disc(cx, cy, radius + 5.0, hex(0x2a2d63), 1.0);
    canvas.ring(cx, cy, radius + 5.0, 1.5, hex(0x9aa2ff), 0.85);
    canvas.disc(cx, cy, radius, hex(0x0a0c26), 1.0);

    let surface = |x: f32, share: f32, speed: f32| {
        let wave =
            (x * 0.085 + seconds * speed).sin() * 3.2 + (x * 0.05 - seconds * 1.7).sin() * 2.0;
        cy + radius - share.clamp(0.0, 1.0) * radius * 2.0 + wave
    };
    let pulse = 0.55 + 0.25 * (seconds * 4.0).sin();
    let layers = [
        (filled, blend(water, BEAM, 0.75), pulse, 2.4),
        (level, water, 0.92, 3.1),
    ];
    for (share, colour, alpha, speed) in layers {
        if share < 0.002 {
            continue;
        }
        canvas.shape(
            [cx - radius, cy - radius, cx + radius, cy + radius],
            |x, y| ((x - cx).hypot(y - cy) - radius).max(surface(x, share, speed) - y),
            |_, y| {
                let depth = ((y - cy) / radius * 0.5 + 0.5).clamp(0.0, 1.0);
                (
                    blend(
                        blend(colour, WHITE, 0.25),
                        blend(colour, hex(0x0a0c26), 0.45),
                        depth,
                    ),
                    alpha,
                )
            },
        );
    }
    for bubble in 0..7u32 {
        let rise = (seconds * (0.22 + 0.2 * scatter(bubble)) + scatter(bubble + 40)).fract();
        let x = cx
            + (scatter(bubble + 80) - 0.5) * radius * 1.1
            + (seconds * 2.0 + bubble as f32).sin() * 2.0;
        let y = cy + radius - 6.0 - rise * filled.min(1.0) * radius * 1.9;
        if (x - cx).hypot(y - cy) < radius - 5.0 && filled > 0.05 {
            canvas.ring(
                x,
                y,
                1.4 + 1.6 * scatter(bubble + 3),
                0.8,
                WHITE,
                0.55 * ease_out(1.0 - rise),
            );
        }
    }
    canvas.shape(
        [cx - radius, cy - radius, cx, cy],
        |x, y| ((x - cx).hypot(y - cy) - radius * 0.84).abs() - 2.2,
        |x, y| {
            (
                WHITE,
                0.4 * ((cx - x) * (cy - y) / (radius * radius) * 2.0).clamp(0.0, 1.0),
            )
        },
    );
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
