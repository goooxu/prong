//! The logo is hidden entirely on legacy Windows consoles: the ConHost raster fonts do not cover the U+2800 braille block, so it renders as tofu.

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::render::color::blend_color;
use crate::theme::color_support::{ColorLevel, detect_terminal_level, quantize_color};
use crate::theme::{Theme, ThemeKind};

const LOGO: &str = include_str!("../../../assets/logo/logo07.txt");
const LOGO_SMALL: &str = include_str!("../../../assets/logo/logo05.txt");

/// Height at or above which the small logo is shown (below it, no logo).
const SMALL_LOGO_MIN_HEIGHT: u16 = 22;
/// Height at or above which the full logo is shown.
const FULL_LOGO_MIN_HEIGHT: u16 = 26;

/// Which logo art the stacked column shows.
/// The terminal height picks the tier; the stacked layout steps it down only while the column would not fit beside the draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoTier {
    Full,
    Compact,
    Hidden,
}

impl LogoTier {
    pub fn for_height(window_height: u16) -> Self {
        Self::for_height_and_hidden(window_height, logo_hidden())
    }

    /// Takes the legacy-console flag as a parameter so tests can drive it directly.
    fn for_height_and_hidden(window_height: u16, hidden: bool) -> Self {
        if hidden || window_height < SMALL_LOGO_MIN_HEIGHT {
            Self::Hidden
        } else if window_height < FULL_LOGO_MIN_HEIGHT {
            Self::Compact
        } else {
            Self::Full
        }
    }

    fn art(self) -> Option<&'static str> {
        match self {
            Self::Full => Some(LOGO),
            Self::Compact => Some(LOGO_SMALL),
            Self::Hidden => None,
        }
    }

    pub fn rows(self) -> u16 {
        self.art().map_or(0, count_lines)
    }

    /// The next smaller tier; `None` once hidden.
    pub fn step_down(self) -> Option<Self> {
        match self {
            Self::Full => Some(Self::Compact),
            Self::Compact => Some(Self::Hidden),
            Self::Hidden => None,
        }
    }
}

fn pick_logo(window_height: u16) -> Option<&'static str> {
    pick_logo_for(window_height, logo_hidden())
}

fn pick_logo_for(window_height: u16, hidden: bool) -> Option<&'static str> {
    LogoTier::for_height_and_hidden(window_height, hidden).art()
}

/// The braille art has no ASCII stand-in; see the module doc.
fn logo_hidden() -> bool {
    crate::glyphs::is_legacy_windows_console()
}

fn non_empty_lines(logo: &str) -> impl Iterator<Item = &str> {
    logo.lines().filter(|l| !l.is_empty())
}

fn count_lines(logo: &str) -> u16 {
    non_empty_lines(logo).count() as u16
}

fn visual_width(logo: &str) -> u16 {
    non_empty_lines(logo)
        .map(unicode_width::UnicodeWidthStr::width)
        .max()
        .unwrap_or(24) as u16
}

/// Animation phase in seconds since the first render.
/// The phase is wall-clock based so the shimmer speed is independent of the frame rate.
fn anim_phase_secs() -> f32 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f32()
}

/// Shimmer redraw cadence in frames per second.
/// The sweep is slow, so a few fps looks smooth while sparing the long-lived welcome screen from full-rate repaints.
const SHIMMER_FPS: f32 = 12.0;

/// Quantized shimmer frame for the current wall-clock phase.
/// The welcome screen redraws only when this advances, throttling the animation to ~`SHIMMER_FPS` rather than the full event-loop tick rate.
/// The frame is pinned to 0 when the logo is hidden.
pub fn shimmer_frame() -> u64 {
    if logo_hidden() {
        return 0;
    }
    (anim_phase_secs() * SHIMMER_FPS) as u64
}

/// Per-glyph shine opacity in `[0, 1]` at normalized diagonal position `diag` (0 is bottom-left, 1 is top-right) and animation time `secs`.
/// A raised-cosine band sweeps from bottom-left to top-right and parks off-screen between sweeps; a gentle global pulse breathes underneath it.
/// 0 keeps the resting gray, 1 is full bright.
fn shine_opacity(diag: f32, secs: f32) -> f32 {
    const BAND: f32 = 0.38; // half-width of the shine band; wider means a more gradual falloff
    const CYCLE: f32 = 4.0; // seconds for one sweep plus its rest
    const SWEEP_FRAC: f32 = 0.32; // portion of the cycle spent sweeping (~1.3s glint, rest idles)
    const SHINE: f32 = 0.33; // peak shine strength
    const PULSE: f32 = 0.06; // global breathing amount
    const PULSE_SECS: f32 = 5.0; // breathing period

    let p = (secs % CYCLE) / CYCLE;
    let q = (p / SWEEP_FRAC).min(1.0); // parks the band off-screen during the rest
    let band_pos = -BAND + q * (1.0 + 2.0 * BAND);
    let pulse = PULSE * (0.5 - 0.5 * (std::f32::consts::TAU * secs / PULSE_SECS).cos());

    let d = (diag - band_pos).abs();
    let shine = if d < BAND {
        0.5 * (1.0 + (std::f32::consts::PI * d / BAND).cos())
    } else {
        0.0
    };
    (pulse + SHINE * shine).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Copy)]
struct ProngLogoPalette {
    horn_top: Color,
    horn_mid: Color,
    horn_bot: Color,
    ear_left: Color,
    ear_right: Color,
    face_left: Color,
    face_right: Color,
    nose: Color,
}

/// Brand palettes per session mode, adapted for dark RGB, light RGB (`GrokDay`),
/// polarity-safe `terminal_native`, ANSI-16 (`ColorLevel::Basic`), and `NO_COLOR`:
/// - Default `prong`: Sky-blue → Teal → Emerald (mirrors `assets/icon.svg`)
/// - `--grok`:        Amber → Orange → Coral
/// - `--freehand`:    Violet → Indigo → Orchid
fn prong_palette(
    mode: xai_grok_shell::freehand::SessionMode,
    kind: ThemeKind,
    level: ColorLevel,
    terminal_native: bool,
) -> ProngLogoPalette {
    use xai_grok_shell::freehand::SessionMode;
    match level {
        ColorLevel::None => ProngLogoPalette {
            horn_top: Color::Reset,
            horn_mid: Color::Reset,
            horn_bot: Color::Reset,
            ear_left: Color::Reset,
            ear_right: Color::Reset,
            face_left: Color::Reset,
            face_right: Color::Reset,
            nose: Color::Reset,
        },
        ColorLevel::Basic => match mode {
            SessionMode::Prong => ProngLogoPalette {
                horn_top: Color::LightBlue,
                horn_mid: Color::Cyan,
                horn_bot: Color::Green,
                ear_left: Color::DarkGray,
                ear_right: Color::DarkGray,
                face_left: Color::Reset,
                face_right: Color::DarkGray,
                nose: Color::Cyan,
            },
            SessionMode::Grok => ProngLogoPalette {
                horn_top: Color::Yellow,
                horn_mid: Color::LightRed,
                horn_bot: Color::Red,
                ear_left: Color::DarkGray,
                ear_right: Color::DarkGray,
                face_left: Color::Reset,
                face_right: Color::DarkGray,
                nose: Color::Yellow,
            },
            SessionMode::Freehand => ProngLogoPalette {
                horn_top: Color::LightMagenta,
                horn_mid: Color::Magenta,
                horn_bot: Color::LightBlue,
                ear_left: Color::DarkGray,
                ear_right: Color::DarkGray,
                face_left: Color::Reset,
                face_right: Color::DarkGray,
                nose: Color::LightMagenta,
            },
        },
        ColorLevel::Ansi256 | ColorLevel::TrueColor => {
            let (ear_left, ear_right, face_left, face_right) = if kind == ThemeKind::GrokDay {
                (
                    Color::Rgb(100, 116, 139), // #64748B slate
                    Color::Rgb(71, 85, 105),   // #475569 deep slate
                    Color::Rgb(30, 41, 59),    // #1E293B charcoal
                    Color::Rgb(71, 85, 105),   // #475569 slate
                )
            } else if terminal_native {
                (
                    Color::Rgb(100, 116, 139), // #64748B slate
                    Color::Rgb(71, 85, 105),   // #475569 deep slate
                    Color::Reset,              // native terminal fg
                    Color::Rgb(148, 163, 184), // #94A3B8 cool silver
                )
            } else {
                (
                    Color::Rgb(100, 116, 139), // #64748B slate
                    Color::Rgb(71, 85, 105),   // #475569 deep slate
                    Color::Rgb(241, 245, 249), // #F1F5F9 ivory white
                    Color::Rgb(148, 163, 184), // #94A3B8 cool silver
                )
            };

            let (horn_top, horn_mid, horn_bot, nose) = match mode {
                // Default `prong`: Sky → Teal → Emerald (matches assets/icon.svg)
                SessionMode::Prong => {
                    if kind == ThemeKind::GrokDay {
                        (
                            Color::Rgb(2, 132, 199),  // #0284C7 rich sky
                            Color::Rgb(13, 148, 136), // #0D9488 deep teal
                            Color::Rgb(5, 150, 105),  // #059669 emerald
                            Color::Rgb(13, 148, 136), // #0D9488 deep teal
                        )
                    } else if terminal_native {
                        (
                            Color::Rgb(14, 165, 233), // #0EA5E9 vivid sky
                            Color::Rgb(20, 184, 166), // #14B8A6 vibrant teal
                            Color::Rgb(16, 185, 129), // #10B981 emerald
                            Color::Rgb(20, 184, 166), // #14B8A6 vibrant teal
                        )
                    } else {
                        (
                            Color::Rgb(56, 189, 248), // #38BDF8 sky blue
                            Color::Rgb(45, 212, 191), // #2DD4BF teal
                            Color::Rgb(52, 211, 153), // #34D399 emerald
                            Color::Rgb(45, 212, 191), // #2DD4BF teal
                        )
                    }
                }
                // `--grok`: Amber → Orange → Coral
                SessionMode::Grok => {
                    if kind == ThemeKind::GrokDay {
                        (
                            Color::Rgb(217, 119, 6),  // #D97706 deep amber
                            Color::Rgb(234, 88, 12),  // #EA580C rich orange
                            Color::Rgb(225, 29, 72),  // #E11D48 deep coral
                            Color::Rgb(234, 88, 12),  // #EA580C rich orange
                        )
                    } else if terminal_native {
                        (
                            Color::Rgb(245, 158, 11), // #F59E0B vivid amber
                            Color::Rgb(249, 115, 22), // #F97316 vibrant orange
                            Color::Rgb(244, 63, 94),  // #F43F5E rose-coral
                            Color::Rgb(249, 115, 22), // #F97316 vibrant orange
                        )
                    } else {
                        (
                            Color::Rgb(251, 191, 36),  // #FBBF24 warm amber
                            Color::Rgb(251, 146, 60),  // #FB923C bright orange
                            Color::Rgb(251, 113, 133), // #FB7185 coral
                            Color::Rgb(251, 146, 60),  // #FB923C bright orange
                        )
                    }
                }
                // `--freehand`: Violet → Indigo → Orchid
                SessionMode::Freehand => {
                    if kind == ThemeKind::GrokDay {
                        (
                            Color::Rgb(147, 51, 234), // #9333EA deep purple
                            Color::Rgb(79, 70, 229),  // #4F46E5 deep indigo
                            Color::Rgb(192, 38, 211), // #C026D3 rich fuchsia
                            Color::Rgb(147, 51, 234), // #9333EA deep purple
                        )
                    } else if terminal_native {
                        (
                            Color::Rgb(168, 85, 247), // #A855F7 vivid violet
                            Color::Rgb(99, 102, 241), // #6366F1 vibrant indigo
                            Color::Rgb(217, 70, 239), // #D946EF bright orchid
                            Color::Rgb(168, 85, 247), // #A855F7 vivid violet
                        )
                    } else {
                        (
                            Color::Rgb(192, 132, 252), // #C084FC soft violet
                            Color::Rgb(129, 140, 248), // #818CF8 soft indigo
                            Color::Rgb(232, 121, 249), // #E879F9 luminous orchid
                            Color::Rgb(192, 132, 252), // #C084FC soft violet
                        )
                    }
                }
            };

            ProngLogoPalette {
                horn_top,
                horn_mid,
                horn_bot,
                ear_left,
                ear_right,
                face_left,
                face_right,
                nose,
            }
        }
    }
}

/// Primary brand accent color for the `Prong` title in the welcome card (tracks active session mode).
pub fn brand_accent_color() -> Color {
    let mode = xai_grok_shell::freehand::effective_session_mode_fast(None);
    let level = detect_terminal_level();
    let terminal_native = crate::theme::cache::terminal_native_locked();
    quantize_color(
        prong_palette(mode, Theme::current_kind(), level, terminal_native).nose,
        level,
    )
}

/// Assign each braille cell its Pronghorn anatomical color for both `logo05.txt` (5×11)
/// and `logo07.txt` (7×15).
fn prong_cell_color(
    row: usize,
    col: usize,
    rows: usize,
    cols: usize,
    palette: ProngLogoPalette,
) -> Color {
    let center = cols / 2;
    let ear_row = rows / 2;

    // 1. Lyre horns (rows above the ear/crown line): sky-blue → teal → emerald gradient
    if row < ear_row {
        let horn_rows = ear_row.max(1);
        let vertical_t = if horn_rows <= 1 {
            0.0
        } else {
            row as f32 / (horn_rows - 1) as f32
        };
        let horiz_t = if cols <= 1 {
            0.5
        } else {
            col as f32 / (cols - 1) as f32
        };
        let t = (0.65 * vertical_t + 0.35 * horiz_t).clamp(0.0, 1.0);
        return if t < 0.5 {
            blend_color(palette.horn_top, palette.horn_mid, t * 2.0).unwrap_or(palette.horn_top)
        } else {
            blend_color(palette.horn_mid, palette.horn_bot, (t - 0.5) * 2.0)
                .unwrap_or(palette.horn_bot)
        };
    }

    // 2. Swept-back ears & forehead crown
    if row == ear_row {
        let crown_half_w = if rows <= 5 { 1 } else { 2 };
        let dist = col.abs_diff(center);
        if dist > crown_half_w {
            return if col < center {
                palette.ear_left
            } else {
                palette.ear_right
            };
        }
        return if col <= center {
            palette.face_left
        } else {
            palette.face_right
        };
    }

    // 3. Bottom row: crisp teal muzzle/nose accent
    if row + 1 >= rows {
        return palette.nose;
    }

    // 4. Origami dual-facet face
    if col <= center {
        palette.face_left
    } else {
        palette.face_right
    }
}

fn render_into(area: Rect, buf: &mut Buffer, theme: &Theme, logo: &str, animated: bool) {
    let lines: Vec<&str> = non_empty_lines(logo).collect();
    let row_count = lines.len().max(1);
    let col_count = lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(1)
        .max(1);
    let rows = row_count as f32;
    let cols = col_count as f32;
    let secs = if animated { anim_phase_secs() } else { 0.0 };
    let mode = xai_grok_shell::freehand::effective_session_mode_fast(None);
    let level = detect_terminal_level();
    let terminal_native = crate::theme::cache::terminal_native_locked();
    let palette = prong_palette(mode, Theme::current_kind(), level, terminal_native);
    let hilite = theme.text_primary;

    let logo_lines: Vec<Line> = lines
        .iter()
        .enumerate()
        .map(|(row, line)| {
            let mut spans: Vec<Span> = Vec::new();
            let mut run = String::new();
            let mut run_color: Option<Color> = None;
            for (col, ch) in line.chars().enumerate() {
                let raw = prong_cell_color(row, col, row_count, col_count, palette);
                let color = quantize_color(
                    if animated {
                        let diag = (col as f32 + (rows - 1.0 - row as f32)) / (cols + rows);
                        blend_color(raw, hilite, shine_opacity(diag, secs) * 0.45).unwrap_or(raw)
                    } else {
                        raw
                    },
                    level,
                );
                if run_color != Some(color) {
                    if let Some(prev) = run_color {
                        spans.push(Span::styled(
                            std::mem::take(&mut run),
                            Style::default().fg(prev),
                        ));
                    }
                    run_color = Some(color);
                }
                run.push(ch);
            }
            if let Some(prev) = run_color {
                spans.push(Span::styled(run, Style::default().fg(prev)));
            }
            Line::from(spans).alignment(Alignment::Center)
        })
        .collect();
    Paragraph::new(logo_lines).render(area, buf);
}

pub fn logo_line_count(window_height: u16) -> u16 {
    pick_logo(window_height).map_or(0, count_lines)
}

pub fn logo_visual_width(window_height: u16) -> u16 {
    pick_logo(window_height).map_or(24, visual_width)
}

pub fn render_logo(area: Rect, buf: &mut Buffer, theme: &Theme, window_height: u16) {
    if let Some(logo) = pick_logo(window_height) {
        render_into(area, buf, theme, logo, true);
    }
}

/// Paint the tier the layout reserved rows for, so the art can never outgrow its slot.
pub fn render_logo_tier(area: Rect, buf: &mut Buffer, theme: &Theme, tier: LogoTier) {
    if let Some(logo) = tier.art() {
        render_into(area, buf, theme, logo, true);
    }
}

/// The hero box always shows the full logo: it is laid out beside the menu, so it fits whenever the box does.
/// These report and render that logo directly, independent of the height-based [`pick_logo`] tiers used by the stacked layout.
/// When [`logo_hidden`], they report 0 and render nothing.
pub fn full_logo_line_count() -> u16 {
    full_logo_line_count_for(logo_hidden())
}

fn full_logo_line_count_for(hidden: bool) -> u16 {
    if hidden { 0 } else { count_lines(LOGO) }
}

pub fn full_logo_visual_width() -> u16 {
    full_logo_visual_width_for(logo_hidden())
}

fn full_logo_visual_width_for(hidden: bool) -> u16 {
    if hidden { 0 } else { visual_width(LOGO) }
}

pub fn render_full_logo(area: Rect, buf: &mut Buffer, theme: &Theme) {
    if !logo_hidden() {
        render_into(area, buf, theme, LOGO, true);
    }
}

/// Line count of the small logo used in minimal's committed welcome card (0 on a legacy Windows console, where the braille art is suppressed).
pub fn compact_logo_line_count() -> u16 {
    if logo_hidden() {
        0
    } else {
        count_lines(LOGO_SMALL)
    }
}

/// Render the small braille logo (centered) into `area` for minimal's welcome card.
/// No-op when the logo is hidden.
pub fn render_compact_logo(area: Rect, buf: &mut Buffer, theme: &Theme) {
    if !logo_hidden() {
        render_into(area, buf, theme, LOGO_SMALL, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_sizes_by_height() {
        assert!(pick_logo_for(SMALL_LOGO_MIN_HEIGHT - 1, false).is_none());
        assert_eq!(
            pick_logo_for(SMALL_LOGO_MIN_HEIGHT, false),
            Some(LOGO_SMALL)
        );
        assert_eq!(
            pick_logo_for(FULL_LOGO_MIN_HEIGHT - 1, false),
            Some(LOGO_SMALL)
        );
        assert_eq!(pick_logo_for(FULL_LOGO_MIN_HEIGHT, false), Some(LOGO));
    }

    // The braille art has no legacy-safe stand-in, so every height tier must collapse to no logo when the legacy-console flag is set
    #[test]
    fn logo_hidden_on_legacy_console_at_every_height() {
        for h in [0, SMALL_LOGO_MIN_HEIGHT, FULL_LOGO_MIN_HEIGHT, u16::MAX] {
            assert!(pick_logo_for(h, true).is_none(), "height {h}");
        }
    }

    #[test]
    fn hero_box_always_uses_full_logo() {
        // The box renders the full logo regardless of height (it's laid out beside the menu), and it's the large variant, never the small one
        assert_eq!(full_logo_line_count_for(false), count_lines(LOGO));
        assert_eq!(full_logo_visual_width_for(false), visual_width(LOGO));
        assert!(full_logo_line_count_for(false) > count_lines(LOGO_SMALL));
        assert!(full_logo_visual_width_for(false) > visual_width(LOGO_SMALL));
    }

    #[test]
    fn full_logo_helpers_collapse_when_hidden() {
        assert_eq!(full_logo_line_count_for(true), 0);
        assert_eq!(full_logo_visual_width_for(true), 0);
    }

    #[test]
    fn compact_logo_line_count_matches_small_logo_when_visible() {
        // The minimal welcome card budgets exactly the small logo's rows
        if !logo_hidden() {
            assert_eq!(compact_logo_line_count(), count_lines(LOGO_SMALL));
            assert!(compact_logo_line_count() < count_lines(LOGO));
            assert!(compact_logo_line_count() > 0);
        } else {
            assert_eq!(compact_logo_line_count(), 0);
        }
    }

    #[test]
    fn shine_opacity_stays_in_unit_range() {
        let mut secs = 0.0;
        while secs < 10.0 {
            for i in 0..=20 {
                let diag = i as f32 / 20.0;
                let op = shine_opacity(diag, secs);
                assert!(
                    (0.0..=1.0).contains(&op),
                    "opacity {op} out of range at diag {diag}, secs {secs}"
                );
            }
            secs += 0.13;
        }
    }

    #[test]
    fn prong_cell_color_distinguishes_horns_ears_face_and_nose() {
        let p = prong_palette(ThemeKind::GrokNight, ColorLevel::TrueColor, false);
        // Compact 5x11 logo (`logo05.txt`)
        let horn_tip = prong_cell_color(0, 2, 5, 11, p);
        let ear_left = prong_cell_color(2, 1, 5, 11, p);
        let face_left = prong_cell_color(3, 4, 5, 11, p);
        let face_right = prong_cell_color(3, 6, 5, 11, p);
        let nose = prong_cell_color(4, 5, 5, 11, p);
        assert_ne!(horn_tip, ear_left);
        assert_ne!(horn_tip, face_left);
        assert_ne!(face_left, face_right);
        assert_eq!(ear_left, p.ear_left);
        assert_eq!(nose, p.nose);
    }

    #[test]
    fn shine_band_sweeps_across() {
        // The brightest point along the diagonal advances from left to right as the sweep progresses through its active phase
        let brightest = |secs: f32| -> f32 {
            (0..=100)
                .map(|i| i as f32 / 100.0)
                .max_by(|a, b| {
                    shine_opacity(*a, secs)
                        .partial_cmp(&shine_opacity(*b, secs))
                        .unwrap()
                })
                .unwrap()
        };
        let early = brightest(0.1);
        let mid = brightest(0.4);
        let late = brightest(0.7);
        assert!(early < mid, "early {early} should precede mid {mid}");
        assert!(mid < late, "mid {mid} should precede late {late}");
    }

    #[test]
    fn shine_rests_dim_between_sweeps() {
        // During the rest phase the band is parked off-screen, so an interior glyph falls back to at most the gentle pulse, never full bright
        let op = shine_opacity(0.5, 6.0); // secs % 4.0 = 2.0, past SWEEP_FRAC, in the rest phase
        assert!(op < 0.2, "resting opacity {op} should stay dim");
    }
}
