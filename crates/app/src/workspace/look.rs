//! The window's look: light or dark, accent, tint, material and the other appearance settings,
//! applied from settings and the system.

use gpui::{App, Context, Window, WindowAppearance};

use super::Workspace;
use crate::explorer::Explorer;
use crate::settings::{IconTint, Material, MotionCurve, SettingsStore};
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
    // GPUI has to know the window is translucent, or the renderer draws an opaque background
    // over the blur: everything that is not solid asks for the blur when Mica is unavailable.
    window.set_background_appearance(match material {
        Material::Solid => gpui::WindowBackgroundAppearance::Opaque,
        Material::Blur => gpui::WindowBackgroundAppearance::Blurred,
        Material::Acrylic if theme::mica() => gpui::WindowBackgroundAppearance::AcrylicBackdrop,
        Material::MicaAlt if theme::mica() => gpui::WindowBackgroundAppearance::MicaAltBackdrop,
        Material::Mica if theme::mica() => gpui::WindowBackgroundAppearance::MicaBackdrop,
        Material::Acrylic | Material::Mica | Material::MicaAlt => {
            gpui::WindowBackgroundAppearance::Blurred
        }
    });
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
        crate::platform::sys::set_backdrop(hwnd, backdrop, alpha);
        let scale = window.scale_factor();
        crate::platform::sys::set_window_corner(hwnd, look.corner.radius(scale), scale);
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
