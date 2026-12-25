// SPDX-License-Identifier: GPL-3.0-only
//
// Based on niri, copyright Ivan Molodetskikh and the niri contributors,
// distributed under the GNU General Public License version 3 or later.
// Modified for synoik in 2026.

use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::Kind;
use smithay::desktop::{LayerSurface, PopupManager};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size};
use synoik_config::{BackgroundEffect, Config, CornerRadius};

use crate::render_helpers::background_effect::BackgroundEffectElement;
use crate::render_helpers::surface::push_elements_from_surface_tree;
use crate::render_helpers::vulkan::VulkanRenderer;
use crate::render_helpers::{background_effect, RenderCtx};
use crate::synoik_render_elements;

#[derive(Debug)]
pub struct MappedLayer {
    /// The surface itself.
    surface: LayerSurface,

    /// The blur config, passed for background effect rendering.
    blur_config: synoik_config::Blur,

    /// Size of the surface, rounded to physical pixels.
    size: Size<f64, Logical>,

    /// Scale of the output the layer surface is on (and rounds its sizes to).
    scale: f64,
}

synoik_render_elements! {
    LayerSurfaceRenderElement => {
        Wayland = WaylandSurfaceRenderElement<VulkanRenderer>,
        BackgroundEffect = BackgroundEffectElement,
    }
}

impl MappedLayer {
    pub fn new(surface: LayerSurface, scale: f64, config: &Config) -> Self {
        Self {
            surface,
            size: Size::default(),
            scale,
            blur_config: config.blur,
        }
    }

    pub fn update_config(&mut self, config: &Config) {
        self.blur_config = config.blur;
    }

    pub fn update_scale(&mut self, scale: f64) {
        self.scale = scale;
    }

    pub fn update_render_elements(&mut self, size: Size<f64, Logical>) {
        self.size = size
            .to_physical_precise_round(self.scale)
            .to_logical(self.scale);
    }

    pub fn surface(&self) -> &LayerSurface {
        &self.surface
    }

    pub fn render_normal(
        &self,
        ctx: RenderCtx,
        ns: Option<usize>,
        location: Point<f64, Logical>,
        alpha: f32,
        push: &mut dyn FnMut(LayerSurfaceRenderElement),
    ) {
        // Layer surfaces don't have extra geometry like windows.
        let geometry = Rectangle::new(location, self.size);
        let surface = self.surface.wl_surface();
        self.render_tree(ctx, ns, surface, Point::default(), geometry, alpha, push);
    }

    pub fn render_popups(
        &self,
        mut ctx: RenderCtx,
        ns: Option<usize>,
        location: Point<f64, Logical>,
        alpha: f32,
        push: &mut dyn FnMut(LayerSurfaceRenderElement),
    ) {
        for (popup, offset) in PopupManager::popups_for_surface(self.surface.wl_surface()) {
            let popup_geo = popup.geometry();
            let geometry = Rectangle::new(location + offset.to_f64(), popup_geo.size.to_f64());
            let surface_off = popup_geo.loc.upscale(-1).to_f64();
            let surface = popup.wl_surface();
            self.render_tree(ctx.r(), ns, surface, surface_off, geometry, alpha, push);
        }
    }

    /// Push one surface tree, and the blur behind it if the client asked for one. `surface_off` is
    /// where the tree's origin sits relative to `geometry`.
    #[allow(clippy::too_many_arguments)]
    fn render_tree(
        &self,
        ctx: RenderCtx,
        ns: Option<usize>,
        surface: &WlSurface,
        surface_off: Point<f64, Logical>,
        geometry: Rectangle<f64, Logical>,
        alpha: f32,
        push: &mut dyn FnMut(LayerSurfaceRenderElement),
    ) {
        let scale = Scale::from(self.scale);
        // One rounding for the tree and the blur behind it, or they land a pixel apart.
        let origin: Point<i32, Physical> =
            (geometry.loc + surface_off).to_physical_precise_round(scale);
        push_elements_from_surface_tree(
            ctx.renderer,
            surface,
            origin,
            scale,
            alpha,
            Kind::ScanoutCandidate,
            &mut |elem| push(elem.into()),
        );

        let geometry = Rectangle::new(
            origin.to_f64().to_logical(scale) - surface_off,
            geometry.size,
        );
        background_effect::render_for_tile(
            ctx,
            ns,
            geometry,
            self.scale,
            surface,
            surface_off,
            Scale::from(1.),
            self.blur_config,
            CornerRadius::default(),
            BackgroundEffect::default(),
            false,
            &mut |elem| {
                let BackgroundEffectElement::FramebufferEffect(elem) = elem;
                push(BackgroundEffectElement::from(elem.with_alpha(alpha)).into());
            },
        );
    }
}
