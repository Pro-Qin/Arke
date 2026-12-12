//! The icons, from arke-ui, plus the colored place icon, which draws a plain folder as the file
//! list does (`explorer::kind_icon`).

use arke_core::filetype::FileKind;
pub(crate) use arke_ui::assets::{Assets, Icon, RING_TRACK, ring_arc};
use gpui::{AnyElement, Hsla, IntoElement, ParentElement, Pixels, Rgba, Styled, div, svg};

use crate::theme;

/// A place icon in its own color, like the known folders in File Explorer and Files: a soft
/// tinted fill under the line, both from [`theme::place_tint`]. A plain folder is the amber
/// folder; any other icon is a plain line in `color`. For the sidebar, Home and Ctrl+T; menus and
/// settings keep one-color line icons.
/// What a drive was given of its own in Settings ([`crate::settings::DriveLook`]).
pub(crate) struct DrivePaint {
    /// The color its icon is drawn in, when it has one of its own.
    pub(crate) tint: Option<Hsla>,
    /// An icon file to draw instead of the built-in glyph.
    pub(crate) icon: Option<std::path::PathBuf>,
}

/// Whether `path` is a drive's own root (the `C:` of a drive, plugged in or not) and not
/// something that merely lives on that drive.
fn is_drive_root(path: &std::path::Path) -> bool {
    let mut parts = path.components();
    if !matches!(parts.next(), Some(std::path::Component::Prefix(_))) {
        return false;
    }
    match parts.next() {
        Some(std::path::Component::RootDir) | None => parts.next().is_none(),
        _ => false,
    }
}

/// What a drive has of its own in Settings (`drive_looks`), if anything: its icon's color, a
/// file to draw instead of the built-in glyph, or both. Every place a drive is drawn (the tree,
/// the sidebar's tiles) asks for it, so the setting reaches all of them.
pub(crate) fn drive_paint(
    path: &std::path::Path,
    settings: &crate::settings::Settings,
) -> Option<DrivePaint> {
    // A drive's color is for the drive itself: the root wears it, a folder that simply lives on
    // that drive keeps the icon and color it would have anyway.
    if !is_drive_root(path) {
        return None;
    }
    let key = crate::settings::drive_key_of(path)?;
    let look = settings.drive_looks.iter().find(|look| look.key == key)?;
    let tint = match look.tint {
        Some(crate::settings::Tint::Color(color)) => Some(theme::accent_preview(color).into()),
        Some(crate::settings::Tint::Accent) => Some(theme::accent_default().into()),
        _ => None,
    };
    (tint.is_some() || look.icon.is_some()).then(|| DrivePaint {
        tint,
        icon: look.icon.clone(),
    })
}

/// [`tinted`] for a place on a drive: what that drive was given wins over the icon it would be
/// drawn with.
pub(crate) fn tinted_in(
    icon: Icon,
    size: Pixels,
    color: impl Into<Hsla>,
    drive: Option<DrivePaint>,
) -> AnyElement {
    let color = color.into();
    match drive {
        Some(DrivePaint {
            tint,
            icon: Some(file),
        }) => svg()
            .path(format!("drive/{}", file.to_string_lossy()))
            .flex_none()
            .size(size)
            .text_color(tint.unwrap_or(color))
            .into_any_element(),
        Some(DrivePaint {
            tint: Some(tint), ..
        }) => match icon.tint_layer() {
            // The icon is drawn in two layers, both from the built-in blue; a drive's own
            // color has to replace both, which `tinted` does not do (it keeps the fill it
            // worked out for the icon, so the icon stayed its default blue).
            Some(under) => {
                let (line, fill) = theme::place_tint_of(Rgba::from(tint));
                layered(icon, size, under, line.into(), fill.into())
            }
            None => plain(icon, size, tint),
        },
        _ => tinted(icon, size, color),
    }
}

pub(crate) fn tinted(icon: Icon, size: Pixels, color: impl Into<Hsla>) -> AnyElement {
    let color = color.into();
    if icon == Icon::Folder {
        return crate::explorer::kind_icon(FileKind::Folder, size);
    }
    match (theme::place_tint(icon), icon.tint_layer()) {
        (Some((line, fill)), Some(under)) => layered(icon, size, under, line.into(), fill.into()),
        _ => plain(icon, size, color),
    }
}

/// The icon drawn twice: `under` in `fill`, the icon itself in `line`.
fn layered(icon: Icon, size: Pixels, under: Icon, line: Hsla, fill: Hsla) -> AnyElement {
    let layer = |icon: Icon, color: Hsla| {
        svg()
            .absolute()
            .top_0()
            .left_0()
            .size(size)
            .path(icon.path())
            .text_color(color)
    };
    div()
        .relative()
        .size(size)
        .flex_none()
        .child(layer(under, fill))
        .child(layer(icon, line))
        .into_any_element()
}

/// The icon in one color: a plain line glyph.
fn plain(icon: Icon, size: Pixels, color: Hsla) -> AnyElement {
    svg()
        .path(icon.path())
        .size(size)
        .flex_none()
        .text_color(color)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::is_drive_root;
    use std::path::Path;

    /// A drive's color reaches its own root and nothing that lives on it: the favorites on C:
    /// are not the drive, and used to take its color all the same.
    #[test]
    fn a_drive_root_is_the_root_alone() {
        assert!(is_drive_root(Path::new("C:/")));
        assert!(is_drive_root(Path::new("C:")));
        assert!(is_drive_root(Path::new("D:/")));
        assert!(!is_drive_root(Path::new("C:/Users")));
        assert!(!is_drive_root(Path::new("C:/Users/me/Desktop")));
        // A share is not a drive; `drive_key_of` has no key for it either.
        assert!(!is_drive_root(Path::new("//server/share/folder")));
    }
}
