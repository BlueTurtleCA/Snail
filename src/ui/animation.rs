//! The startup animation: a snail slinking across the screen while the agent
//! boots. Configurable via `[ui] startup_animation` and
//! `[ui] startup_animation_ms` in `~/.snail/config.toml`.
//!
//! The motion math is pure (and unit-tested); [`draw`] renders one frame.
//! [`run_animated_startup`] runs the animation for the full configured window
//! while the actual startup work runs concurrently underneath it — the snail
//! hides any future startup latency, and the TUI only appears once the work is
//! done.

use std::future::Future;
use std::io;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Block;

use super::guard::TerminalGuard;
use crate::config::Config;

/// Frame pacing (~30 fps).
const FRAME_DELAY: Duration = Duration::from_millis(33);

/// The snail's ASCII art (the user's art, verbatim).
pub const SNAIL_ART: &str = r#".----.   @   @
   / .-"-.`.  \v/
   | | '\ \ \_/ )
 ,-\ `-.' /.'  /
'---`----'----'"#;

/// The snail's art, one string per row.
pub fn art_lines() -> Vec<&'static str> {
    SNAIL_ART.lines().collect()
}

/// The widest row of the art.
pub fn art_width() -> usize {
    art_lines()
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
}

/// The number of rows in the art.
pub fn art_height() -> usize {
    art_lines().len()
}

/// The snail's horizontal travel progress after `elapsed` has passed.
/// Slow at first, then fast (quadratic ease-in). Returns 1.0 once the total
/// duration has elapsed, or instantly when the duration is zero.
pub fn motion_progress(elapsed: Duration, total: Duration) -> f64 {
    if total.is_zero() {
        return 1.0;
    }
    let t = elapsed.as_secs_f64() / total.as_secs_f64();
    let t = t.clamp(0.0, 1.0);
    t * t
}

/// The widest centered band the snail travels. On terminals wider than this
/// the travel distance (and so the speed) is capped; on narrower terminals
/// the snail uses the full width. 80 columns is the de-facto terminal minimum,
/// and 120 is a common generous width.
const MAX_BAND_WIDTH: usize = 120;

/// The centered horizontal band the snail travels through: (left edge, width).
/// The band is centered on the screen and capped at [`MAX_BAND_WIDTH`] columns.
fn travel_band(screen_width: usize) -> (usize, usize) {
    let width = screen_width.min(MAX_BAND_WIDTH);
    ((screen_width - width) / 2, width)
}

/// The snail's left edge, in columns. `progress` is 0.0 when the snail is
/// hidden to the left of the band and 1.0 when it has fully slid past the
/// right edge of the band.
pub fn snail_position(progress: f64, screen_width: usize, art_width: usize) -> isize {
    let (band_start, band_width) = travel_band(screen_width);
    // Fully hidden to the left of the band at progress 0.
    let start = band_start as isize - art_width as isize;
    // Fully past the band at progress 1: the snail's left edge reaches the band's right edge.
    let end = band_start as isize + band_width as isize;
    (start as f64 + (end - start) as f64 * progress).round() as isize
}

/// Where the art is vertically centered (its top row).
pub fn snail_y(screen_height: usize, art_height: usize) -> usize {
    screen_height.saturating_sub(art_height) / 2
}

/// Renders one animation frame.
pub fn draw(frame: &mut Frame, elapsed: Duration, total: Duration) {
    let area = frame.area();

    // Full-screen clear (same black background as the TUI).
    frame.render_widget(
        Block::default().style(Style::default().bg(Color::Black)),
        area,
    );

    let art = art_lines();
    let art_height = art.len();
    let y = snail_y(area.height as usize, art_height);
    let x = snail_position(
        motion_progress(elapsed, total),
        area.width as usize,
        art_width(),
    );

    let style = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD)
        .bg(Color::Black);

    let buf = frame.buffer_mut();
    for (row, line) in art.iter().enumerate() {
        let y_row = y + row;
        if y_row >= area.height as usize {
            break;
        }
        draw_line(buf, x, y_row, line, style, area.width as usize);
    }

    // Dim caption below the art (kept clear of the art itself).
    let caption = "starting up";
    let caption_y = y + art_height + 1;
    if caption_y < area.height as usize {
        let caption_x = area.width.saturating_sub(caption.len() as u16) / 2;
        buf.set_string(
            caption_x,
            caption_y as u16,
            caption,
            Style::default().fg(Color::DarkGray).bg(Color::Black),
        );
    }
}

/// Draws one line of `line` at horizontal offset `x` (which may be negative,
/// meaning the art is partially off the left edge), clipped to `width`.
fn draw_line(
    buf: &mut ratatui::buffer::Buffer,
    x: isize,
    y: usize,
    line: &str,
    style: Style,
    width: usize,
) {
    if x >= width as isize {
        return; // fully off the right edge
    }
    let col = x.max(0);
    let skip = if x < 0 { (-x) as usize } else { 0 };
    let visible: String = line
        .chars()
        .skip(skip)
        .take(width.saturating_sub(col as usize))
        .collect();
    if visible.is_empty() {
        return;
    }
    buf.set_string(col as u16, y as u16, visible, style);
}

/// Returns the animation duration for the given config, or `None` when the
/// animation should not run (disabled, or a zero-length animation).
pub fn animation_duration(config: &Config) -> Option<Duration> {
    if !config.startup_animation || config.startup_animation_ms == 0 {
        return None;
    }
    Some(Duration::from_millis(config.startup_animation_ms))
}

/// Runs `startup` concurrently with the startup animation. The animation plays
/// for the full configured window (short splash, hidden latency); the startup
/// work may finish earlier, in which case its result is stored and the splash
/// keeps playing. Once the window elapses we wait for the startup work to
/// finish and return its result. If the terminal cannot be entered, the
/// startup work runs without the animation.
pub async fn run_animated_startup<'a, F, T>(config: &'a Config, startup: F) -> T
where
    F: Future<Output = T> + 'a,
{
    let Some(duration) = animation_duration(config) else {
        return startup.await;
    };

    let guard = match TerminalGuard::enter() {
        Ok(guard) => guard,
        Err(_) => return startup.await,
    };
    let mut stdout = io::stdout();
    let mut terminal = match Terminal::new(CrosstermBackend::new(&mut stdout)) {
        Ok(terminal) => terminal,
        Err(_) => return startup.await,
    };

    let start = Instant::now();
    let mut startup_fut = Box::pin(startup);
    let mut startup_result: Option<T> = None;
    let result = loop {
        let elapsed = start.elapsed();
        if elapsed >= duration {
            // Animation window over: wait for the startup work now.
            break match startup_result.take() {
                Some(result) => result,
                None => startup_fut.await,
            };
        }
        tokio::select! {
            result = &mut startup_fut, if startup_result.is_none() => {
                // Startup done early: keep the splash playing, store the result.
                startup_result = Some(result);
            }
            _ = tokio::time::sleep(FRAME_DELAY) => {
                let _ = terminal.draw(|frame| draw(frame, start.elapsed(), duration));
            }
        }
    };
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_progress_is_slow_then_fast() {
        let total = Duration::from_millis(2000);
        assert_eq!(motion_progress(Duration::ZERO, total), 0.0);
        assert_eq!(motion_progress(total, total), 1.0);
        // Slow at first: halfway through the window the snail is less than
        // halfway across.
        let mid = motion_progress(total / 2, total);
        assert!(mid < 0.5, "expected slow start, got {mid}");
        // Monotone increasing.
        let p1 = motion_progress(total / 4, total);
        let p2 = motion_progress(total * 3 / 4, total);
        assert!(p1 < p2);
    }

    #[test]
    fn motion_progress_is_instant_for_zero_duration() {
        assert_eq!(motion_progress(Duration::ZERO, Duration::ZERO), 1.0);
    }

    #[test]
    fn snail_position_travels_off_the_edges() {
        let width = 100; // narrower than the travel cap: full width
        let art = 17;
        // Hidden to the left of the band at t=0, fully past the band at t=1.
        assert_eq!(snail_position(0.0, width, art), -(art as isize));
        assert_eq!(snail_position(1.0, width, art), width as isize);
        // Halfway through the window (quadratic ease-in) it is less than a
        // band-width across.
        let x = snail_position(
            motion_progress(Duration::from_millis(1000), Duration::from_millis(2000)),
            width,
            art,
        );
        assert!(x > -(art as isize) && x < width as isize);
    }

    #[test]
    fn snail_position_is_bounded_on_wide_terminals() {
        let width = 200; // wider than the cap
        let art = 17;
        // Centered band of MAX_BAND_WIDTH columns (left edge = (200 - 120) / 2 = 40).
        let x0 = snail_position(0.0, width, art);
        let x1 = snail_position(1.0, width, art);
        let (start, band_width) = travel_band(width);
        assert_eq!(start, 40);
        assert_eq!(band_width, MAX_BAND_WIDTH);
        assert_eq!(x0, 40 - art as isize);
        assert_eq!(x1, 40 + MAX_BAND_WIDTH as isize);
        // The travel distance is capped: band + art, not the full 200 columns.
        assert_eq!(x1 - x0, (MAX_BAND_WIDTH + art) as isize);
        assert!(x1 - x0 < width as isize);
    }

    #[test]
    fn travel_band_uses_full_width_on_narrow_terminals() {
        assert_eq!(travel_band(80), (0, 80));
        assert_eq!(travel_band(120), (0, 120));
        assert_eq!(travel_band(121), (0, 120)); // capped, left edge 0
    }

    #[test]
    fn snail_y_centers_the_art() {
        assert_eq!(snail_y(20, 5), 7);
        assert_eq!(snail_y(4, 5), 0); // taller art than screen: stick to the top
    }

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// The leftmost on-screen column that holds the snail's eye (`@`), or
    /// `None` if the snail is entirely off the screen.
    fn snail_eye_x(buffer: &ratatui::buffer::Buffer) -> Option<u16> {
        let area = buffer.area();
        let mut min_x: Option<u16> = None;
        for y in 0..area.height {
            for x in 0..area.width {
                if buffer.cell((x, y)).map(|c| c.symbol()) == Some("@") {
                    min_x = Some(min_x.map_or(x, |m: u16| m.min(x)));
                }
            }
        }
        min_x
    }

    fn render_frame(width: u16, height: u16, elapsed: Duration, total: Duration) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, elapsed, total)).unwrap();
        let buffer = terminal.backend().buffer();
        let area = buffer.area();
        let mut text = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                text.push_str(buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            text.push('\n');
        }
        text
    }

    fn render_snail_x(width: u16, height: u16, elapsed: Duration, total: Duration) -> Option<u16> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, elapsed, total)).unwrap();
        snail_eye_x(terminal.backend().buffer())
    }

    #[test]
    fn frame_renders_art_and_caption_on_screen() {
        let total = Duration::from_millis(2000);
        let text = render_frame(60, 12, Duration::from_millis(800), total);
        assert!(text.contains("@"), "snail art missing from frame:\n{text}");
        assert!(
            text.contains("starting up"),
            "caption missing from frame:\n{text}"
        );
    }

    #[test]
    fn snail_starts_hidden_and_ends_off_right() {
        let total = Duration::from_millis(2000);
        // Narrow screen: the snail enters from off-screen at t=0 and is fully
        // past the right edge at the end.
        assert_eq!(render_snail_x(60, 12, Duration::ZERO, total), None);
        assert_eq!(render_snail_x(60, 12, total, total), None);
    }

    #[test]
    fn snail_is_visible_on_wide_terminals() {
        let total = Duration::from_millis(2000);
        // On a 200-column screen the snail stays in the centered band and is
        // visible halfway through the window.
        let x = render_snail_x(200, 12, Duration::from_millis(800), total);
        assert!(x.is_some(), "snail missing on a wide terminal");
    }

    #[test]
    fn snail_moves_right_over_time() {
        let total = Duration::from_millis(2000);
        let x1 = render_snail_x(60, 12, Duration::from_millis(800), total).unwrap();
        let x2 = render_snail_x(60, 12, Duration::from_millis(1600), total).unwrap();
        assert!(x2 > x1, "snail did not move right: {x1} -> {x2}");
    }

    #[test]
    fn art_is_well_formed() {
        let art = art_lines();
        assert_eq!(art.len(), 5);
        let width = art_width();
        assert!(width >= 14, "art looks suspiciously narrow: {width}");
        // All rows non-empty.
        for line in art {
            assert!(!line.trim().is_empty());
        }
    }
}
