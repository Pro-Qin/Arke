//! The window's look: light or dark, accent, tint, material and the other appearance settings,
//! applied from settings and the system.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use gpui::{App, Context, Window, WindowAppearance};

use super::Workspace;
use crate::explorer::Explorer;
use crate::settings::{CornerStyle, IconTint, Material, MotionCurve, SettingsStore};
use crate::theme;

/// Actual accent color for the setting; `None` is the default Arke orange.
pub(crate) fn chosen_accent(accent: crate::settings::Accent) -> Option<u32> {
    match accent {
        crate::settings::Accent::Arke => None,
        // Fall back to the default if the system color cannot be read.
        crate::settings::Accent::Windows => crate::platform::sys::system_accent(),
        crate::settings::Accent::Color(color) => Some(color),
    }
}

/// The radius the window edge is drawn at, in pixels at `scale`. Zero when the setting leaves the
/// corners to the system — Windows 11 rounds them itself, with a radius of its own to mirror — or
/// asks for square corners; the chosen radius otherwise.
/// The material to ask for once the window draws its own corners.
///
/// The accents a system without real materials has instead fill the whole window rectangle,
/// corners and all: behind one of them the corners read as a blurred dark square, which is a
/// frame. Where the platform draws the material itself it is cut to the window's shape, so only
/// the accent path has to give way.
fn backdrop_for(
    radius: u8,
    backdrop: crate::platform::sys::Backdrop,
) -> crate::platform::sys::Backdrop {
    if radius > 0 && !crate::platform::sys::supports_mica() {
        crate::platform::sys::Backdrop::Solid
    } else {
        backdrop
    }
}

pub(crate) fn window_radius(style: CornerStyle, scale: f32) -> u8 {
    match style {
        CornerStyle::System => 0,
        corner => corner.radius(scale).unwrap_or(0),
    }
}

/// What to tell GPUI the window background is. Everything translucent asks for the blur when
/// Mica is unavailable, or the renderer paints an opaque background over it; and a rounded corner
/// is a transparent pixel while the opaque clear is white, so a solid window that rounds its
/// corners asks to be translucent too.
fn appearance_of(material: Material, radius: u8) -> gpui::WindowBackgroundAppearance {
    if material == Material::Solid && radius == 0 {
        return gpui::WindowBackgroundAppearance::Opaque;
    }
    match material {
        Material::Solid | Material::Blur => gpui::WindowBackgroundAppearance::Blurred,
        Material::Acrylic if theme::mica() => gpui::WindowBackgroundAppearance::AcrylicBackdrop,
        Material::MicaAlt if theme::mica() => gpui::WindowBackgroundAppearance::MicaAltBackdrop,
        Material::Mica if theme::mica() => gpui::WindowBackgroundAppearance::MicaBackdrop,
        Material::Acrylic | Material::Mica | Material::MicaAlt => {
            gpui::WindowBackgroundAppearance::Blurred
        }
    }
}

/// Applies light/dark mode and accent. Mode priority: ARKE_THEME, then settings, then system.
/// With Mica the window frame follows too, so Mica picks up the same color.
pub(crate) fn apply_theme(window: &mut Window, cx: &mut App) {
    let forced = std::env::var("ARKE_THEME")
        .ok()
        .and_then(|v| match v.as_str() {
            "light" => Some(false),
            "dark" => Some(true),
            _ => None,
        });
    let look = SettingsStore::global(cx).read(cx).settings.clone();
    let accent = chosen_accent(look.accent);
    // Before the accent and tint: they are worked out against the dark palette.
    theme::set_dark_gray(look.dark_shade == crate::settings::DarkShade::Gray);
    theme::set_sidebar_collapsed(look.sidebar_collapsed);
    theme::set_accent(accent);
    theme::set_tint(match look.tint {
        crate::settings::Tint::None | crate::settings::Tint::Paper => None,
        crate::settings::Tint::Accent => Some(accent.unwrap_or(theme::ARKE_ACCENT)),
        crate::settings::Tint::Color(color) => Some(color),
    });
    // The sidebar and top bar in the file list's color (#576).
    theme::set_frame_paper(look.tint == crate::settings::Tint::Paper);
    crate::prefs::apply(&look, cx);
    // Animation timing and the icon color are app-wide too: every window reads them as it draws.
    crate::motion::set_speed(look.motion_speed);
    crate::motion::set_curve(match look.motion_curve {
        MotionCurve::Linear => crate::motion::Curve::Linear,
        MotionCurve::EaseOut => crate::motion::Curve::EaseOut,
        MotionCurve::EaseOutSoft => crate::motion::Curve::EaseOutSoft,
        MotionCurve::Spring => crate::motion::Curve::Spring,
        MotionCurve::Bezier(numbers) => {
            crate::motion::Curve::Bezier(numbers.map(|thousandth| f32::from(thousandth) / 1000.))
        }
    });

    theme::set_icon_tint(match look.icon_tint {
        IconTint::Category => theme::IconColor::Category,
        IconTint::Accent => theme::IconColor::Accent,
        IconTint::Tint => theme::IconColor::Tint,
        IconTint::Paper => theme::IconColor::Paper,
        IconTint::Color(color) => theme::IconColor::Color(color),
    });
    theme::set_font(&look.font);
    theme::set_scale(look.ui_scale);
    theme::set_sidebar_base(look.sidebar_width);
    theme::set_density(look.density);
    theme::set_backdrop(look.background_image.clone().map(|path| {
        (
            path,
            f32::from(look.background_opacity.clamp(5, 100)) / 100.,
        )
    }));
    // Material follows the setting. Mica and Acrylic are Windows 11 22H2 materials; where they
    // are unavailable, and for Blur itself, the platform layer's blur stands in, and the frame
    // and paper layers thin out to let it show (see `theme::blur`).
    let material = look.material;
    let backdrop = match material {
        Material::Solid => crate::platform::sys::Backdrop::Solid,
        Material::Blur => crate::platform::sys::Backdrop::Blur,
        Material::Acrylic => crate::platform::sys::Backdrop::Acrylic,
        Material::Mica => crate::platform::sys::Backdrop::Mica { alt: false },
        Material::MicaAlt => crate::platform::sys::Backdrop::Mica { alt: true },
    };
    theme::set_mica(matches!(
        material,
        Material::Mica | Material::MicaAlt | Material::Acrylic
    ));
    theme::set_acrylic(material == Material::Acrylic);
    theme::set_blur(material == Material::Blur || (!theme::mica() && material != Material::Solid));
    theme::set_material_alpha(look.material_opacity);
    let radius = window_radius(look.corner, window.scale_factor());
    theme::set_window_radius(radius);
    set_appearance(window, appearance_of(material, radius));
    let chosen = match SettingsStore::global(cx).read(cx).settings.theme {
        crate::settings::ThemeMode::Light => Some(false),
        crate::settings::ThemeMode::Dark => Some(true),
        crate::settings::ThemeMode::System => None,
    };
    // Run as another account than the desktop's, "System" is the desktop's (#1118).
    let dark = forced
        .or(chosen)
        .or_else(|| crate::platform::sys::desktop_user_light_theme().map(|light| !light))
        .unwrap_or_else(|| is_dark(window.appearance()));
    if dark != theme::is_dark() {
        theme::set_dark(dark);
        window.refresh();
    }
    if let Some(hwnd) = Explorer::owner_from(window) {
        if theme::material_on() {
            crate::platform::sys::set_dark_frame(hwnd, dark);
        }
        // After GPUI's own backdrop call above: this is the one that decides, since it also
        // carries the opacity and the Windows 10 fallback.
        let opacity = u32::from(look.material_opacity.min(100));
        let alpha = u8::try_from((opacity * 255 / 100).max(1)).unwrap_or(255);
        crate::platform::sys::set_backdrop(hwnd, backdrop_for(radius, backdrop), alpha);
        crate::platform::sys::set_window_corner(
            hwnd,
            match look.corner {
                // Whatever the system draws: rounded on Windows 11, square on Windows 10.
                CornerStyle::System => None,
                _ => Some(radius),
            },
        );
        // The frame has to go wherever the window draws the edge itself, and only there: with
        // the corners left to the system, its frame is what those corners are cut into.
        crate::platform::sys::set_window_frame_hidden(hwnd, radius > 0);
        // The drawn edge steps in from the window by the same margin on every side, so that its
        // four corners sit at the same distance from the window's own edges.
        theme::set_window_inset(if radius > 0 {
            crate::platform::sys::window_frame_inset(hwnd)
        } else {
            0
        });
    }
}

/// Slots of [`set_appearance`]'s cache, picked from the window handle.
const APPEARANCE_SLOTS: usize = 8;
/// The window each slot holds; 0 is empty.
static APPEARANCE_WINDOW: [AtomicUsize; APPEARANCE_SLOTS] =
    [const { AtomicUsize::new(0) }; APPEARANCE_SLOTS];
/// Its appearance, as [`appearance_code`] packs it; `u32::MAX` is empty.
static APPEARANCE_SEEN: [AtomicU32; APPEARANCE_SLOTS] =
    [const { AtomicU32::new(u32::MAX) }; APPEARANCE_SLOTS];

/// Tells GPUI what the window's background is, once per change. GPUI's call lands on the accent
/// policy with no alpha at all — a window with no material — before the platform layer puts the
/// real one back, so asking for the same appearance again blanks the backdrop for a frame. That
/// is what showed as the material flashing on every tab switch.
fn set_appearance(window: &mut Window, wanted: gpui::WindowBackgroundAppearance) {
    let Some(hwnd) = Explorer::owner_from(window) else {
        window.set_background_appearance(wanted);
        return;
    };
    let key = hwnd.raw() as usize;
    let slot = (key >> 4) % APPEARANCE_SLOTS;
    let code = appearance_code(wanted);
    if APPEARANCE_WINDOW[slot].load(Ordering::Relaxed) == key
        && APPEARANCE_SEEN[slot].load(Ordering::Relaxed) == code
    {
        return;
    }
    APPEARANCE_WINDOW[slot].store(key, Ordering::Relaxed);
    APPEARANCE_SEEN[slot].store(code, Ordering::Relaxed);
    window.set_background_appearance(wanted);
}

const fn appearance_code(appearance: gpui::WindowBackgroundAppearance) -> u32 {
    match appearance {
        gpui::WindowBackgroundAppearance::Opaque => 0,
        gpui::WindowBackgroundAppearance::Transparent => 1,
        gpui::WindowBackgroundAppearance::Blurred => 2,
        gpui::WindowBackgroundAppearance::MicaBackdrop => 3,
        gpui::WindowBackgroundAppearance::MicaAltBackdrop => 4,
        gpui::WindowBackgroundAppearance::AcrylicBackdrop => 5,
    }
}

const fn is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

impl Workspace {
    /// Applies the configured mode and accent, and repaints everything if it differs from what this
    /// window last drew. The look is app-wide, so another window may have applied it first.
    pub(super) fn sync_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        apply_theme(window, cx);
        let look = theme::look();
        if look != self.look_seen {
            self.look_seen = look;
            window.refresh();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_edge_is_square_unless_a_radius_is_chosen() {
        // The keys corners are Windows 11 to draw, and there is no radius of ours to mirror.
        assert_eq!(window_radius(CornerStyle::System, 1.), 0);
        assert_eq!(window_radius(CornerStyle::Square, 2.), 0);
    }

    #[test]
    fn a_chosen_radius_grows_with_the_scale_and_stops_where_the_setting_does() {
        // A design value, so it grows with the interface scale like every other size.
        assert_eq!(window_radius(CornerStyle::Rounded(8), 1.), 8);
        assert_eq!(window_radius(CornerStyle::Rounded(8), 1.5), 12);
        assert_eq!(window_radius(CornerStyle::Rounded(16), 2.), 16);
    }

    #[test]
    fn a_solid_window_only_stays_opaque_with_square_corners() {
        // The opaque clear is white, so a solid window that rounds its corners would show a
        // square of white outside them; it asks to be translucent instead.
        assert!(matches!(
            appearance_of(Material::Solid, 0),
            gpui::WindowBackgroundAppearance::Opaque
        ));
        assert!(matches!(
            appearance_of(Material::Solid, 8),
            gpui::WindowBackgroundAppearance::Blurred
        ));
        assert!(matches!(
            appearance_of(Material::Blur, 0),
            gpui::WindowBackgroundAppearance::Blurred
        ));
    }
}
