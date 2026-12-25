// SPDX-License-Identifier: GPL-3.0-only

//! The front-to-back order of what clients put on a display.
//!
//! Drawing (`Synoik::render_inner`) and the pointer (`Synoik::contents_under` and the
//! `is_*_obscured_under` tests) take the order from here, and the keyboard goes to the prompt that
//! is on top in it (`Synoik::wanted_keyboard_focus`; the rest of the focus order is its own). The
//! rules, and why they are so, are in `docs/fork/layer-shell.md`.
//!
//! Whether a surface is on the display at all is a separate question, asked per surface:
//! `Synoik::layer_surface_alpha` for drawing and `Synoik::is_layer_surface_inert` for input.

use smithay::desktop::LayerSurface;
use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer};

/// The layer surfaces that share a place in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerSet {
    Overlay,
    Top,
    /// The part of `Top` that a fullscreen window does not cover: see [`is_prompt`].
    TopPrompts,
    /// The rest of `Top`.
    TopBars,
    Bottom,
    Background,
}

impl LayerSet {
    pub fn layer(self) -> Layer {
        match self {
            LayerSet::Overlay => Layer::Overlay,
            LayerSet::Top | LayerSet::TopPrompts | LayerSet::TopBars => Layer::Top,
            LayerSet::Bottom => Layer::Bottom,
            LayerSet::Background => Layer::Background,
        }
    }

    /// Whether a surface of [`Self::layer`] is in the set.
    pub fn contains(self, surface: &LayerSurface) -> bool {
        match self {
            LayerSet::TopPrompts => is_prompt(surface),
            LayerSet::TopBars => !is_prompt(surface),
            _ => true,
        }
    }

    /// Whether these surfaces are part of the desktop, and so move with each workspace, rather than
    /// being fixed to the display.
    pub fn moves_with_workspaces(self) -> bool {
        matches!(self, LayerSet::Bottom | LayerSet::Background)
    }
}

/// Whether a surface holds the keyboard exclusively: a launcher or a password prompt, which the
/// user is in the middle of. It stays up when the bars of its layer leave.
pub fn is_prompt(surface: &LayerSurface) -> bool {
    surface.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
}

/// A place in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stratum {
    /// The popups of these layer surfaces.
    Popups(LayerSet),
    /// These layer surfaces themselves.
    Surfaces(LayerSet),
    /// A window that is being dragged.
    MovedWindow,
    /// The workspace thumbnails: the overview's, or a peek's over the live desktop.
    ThumbnailStrip,
    /// The windows of the workspaces, or their previews.
    Windows,
}

/// What is above the shell's own chrome: the panel and its popovers, the banner, the dock, and the
/// overview's controls.
pub const ABOVE_CHROME: &[Stratum] = &[
    Stratum::Popups(LayerSet::Overlay),
    Stratum::Surfaces(LayerSet::Overlay),
];

/// What is below the chrome. `fullscreen` is `Monitor::render_above_top_layer`: a fullscreen window
/// is at rest on the display, and covers the bars. No thumbnail strip comes out over one.
pub fn below_chrome(fullscreen: bool) -> &'static [Stratum] {
    use LayerSet::*;
    use Stratum::*;
    if fullscreen {
        &[
            Popups(TopPrompts),
            Surfaces(TopPrompts),
            MovedWindow,
            Windows,
            Popups(TopBars),
            Surfaces(TopBars),
            Popups(Bottom),
            Popups(Background),
            Surfaces(Bottom),
            Surfaces(Background),
        ]
    } else {
        &[
            Popups(Top),
            Surfaces(Top),
            MovedWindow,
            ThumbnailStrip,
            Popups(Bottom),
            Popups(Background),
            Windows,
            Surfaces(Bottom),
            Surfaces(Background),
        ]
    }
}

/// The part of [`below_chrome`] in front of `stratum`.
pub fn in_front_of(stratum: Stratum, fullscreen: bool) -> &'static [Stratum] {
    let strata = below_chrome(fullscreen);
    let end = strata.iter().position(|s| *s == stratum);
    &strata[..end.unwrap_or(strata.len())]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every layer surface has one place for itself and one for its popups, in either order, or it
    /// would be drawn twice or not at all.
    #[test]
    fn each_layer_has_one_place() {
        for fullscreen in [false, true] {
            let all: Vec<_> = ABOVE_CHROME
                .iter()
                .chain(below_chrome(fullscreen))
                .copied()
                .collect();
            for prompt in [false, true] {
                for layer in [Layer::Overlay, Layer::Top, Layer::Bottom, Layer::Background] {
                    let holds = |set: LayerSet| {
                        set.layer() == layer
                            && match set {
                                LayerSet::TopPrompts => prompt,
                                LayerSet::TopBars => !prompt,
                                _ => true,
                            }
                    };
                    let popups = all
                        .iter()
                        .filter(|s| matches!(s, Stratum::Popups(set) if holds(*set)));
                    let surfaces = all
                        .iter()
                        .filter(|s| matches!(s, Stratum::Surfaces(set) if holds(*set)));
                    assert_eq!((popups.count(), surfaces.count()), (1, 1), "{layer:?}");
                }
            }
        }
    }

    /// The renderer draws what moves with the workspaces as one group, so nothing fixed to the
    /// display can come after the first of it.
    #[test]
    fn what_moves_with_the_workspaces_is_contiguous() {
        let moves = |s: &Stratum| match s {
            Stratum::Popups(set) | Stratum::Surfaces(set) => set.moves_with_workspaces(),
            Stratum::Windows => true,
            Stratum::MovedWindow | Stratum::ThumbnailStrip => false,
        };
        let strata = below_chrome(false);
        let first = strata.iter().position(moves).unwrap();
        assert!(strata[first..].iter().all(moves));
    }
}
