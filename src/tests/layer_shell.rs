// SPDX-License-Identifier: GPL-3.0-or-later
//
// From niri, copyright Ivan Molodetskikh and the niri contributors.

use insta::assert_snapshot;
use smithay::backend::input::ButtonState;
use smithay::desktop::layer_map_for_output;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity,
};
use smithay::utils::Point;
use wayland_client::protocol::wl_surface::WlSurface;

use super::gnome::{pointer_motion_to, BTN_LEFT};
use super::*;
use crate::synoik::KeyboardFocus;
use crate::tests::client::{ClientId, LayerConfigureProps, LayerMargin};

#[test]
fn simple_top_anchor() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let layer = f.client(id).create_layer(None, Layer::Top, "");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        ..Default::default()
    });
    layer.commit();
    f.roundtrip(id);

    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.set_size(100, 100);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 50");
}

#[test]
fn margin_overflow() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let layer = f.client(id).create_layer(None, Layer::Top, "");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top | Anchor::Bottom),
        margin: Some(LayerMargin {
            top: i32::MAX,
            right: i32::MAX,
            bottom: i32::MAX,
            left: i32::MAX,
        }),
        exclusive_zone: Some(i32::MAX),
        ..Default::default()
    });
    layer.commit();
    f.roundtrip(id);

    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.set_size(100, 100);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"size: 0 × 0");

    // Add a second one for good measure.
    let layer = f.client(id).create_layer(None, Layer::Top, "");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top | Anchor::Bottom),
        margin: Some(LayerMargin {
            top: i32::MAX,
            right: i32::MAX,
            bottom: i32::MAX,
            left: i32::MAX,
        }),
        exclusive_zone: Some(i32::MAX),
        ..Default::default()
    });
    layer.commit();
    f.roundtrip(id);

    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.set_size(100, 100);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"size: 0 × 0");
}

#[test]
fn unmap_through_null_buffer() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let layer = f.client(id).create_layer(None, Layer::Top, "");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 50");

    layer.attach_new_buffer();
    layer.set_size(100, 100);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // No new configure since nothing changed.
    assert_snapshot!(layer.format_recent_configures(), @"");

    // Unmap by attaching a null buffer. This moves the surface back to pre-initial-commit stage.
    layer.attach_null();
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // Configures must be empty because we haven't done an initial commit yet.
    assert_snapshot!(layer.format_recent_configures(), @"");

    // Do the initial commit again.
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 100)),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // This is the new initial configure.
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 100");

    layer.attach_new_buffer();
    layer.set_size(100, 100);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"");
}

#[test]
fn multiple_commits_before_mapping() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let layer = f.client(id).create_layer(None, Layer::Top, "");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 50");

    // Change something that won't cause a configure.
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        kb_interactivity: Some(KeyboardInteractivity::OnDemand),
        ..Default::default()
    });
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // No new configure since the size hasn't changed.
    assert_snapshot!(layer.format_recent_configures(), @"");

    // Change something that will cause a configure.
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 100)),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // Configure with new size.
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 100");

    // Map.
    layer.attach_new_buffer();
    layer.set_size(100, 100);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // No new configure since nothing changed.
    assert_snapshot!(layer.format_recent_configures(), @"");

    // Unmap by attaching a null buffer. This moves the surface back to pre-initial-commit stage.
    layer.attach_null();
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // Configures must be empty because we haven't done an initial commit yet.
    assert_snapshot!(layer.format_recent_configures(), @"");

    // Same configure props as before, but since we unmapped, we should get a new initial
    // configure (that will happen to match the previous configure we had got while mapped).
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 100)),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 100");

    // Change something that won't cause a configure.
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 100)),
        kb_interactivity: Some(KeyboardInteractivity::OnDemand),
        ..Default::default()
    });
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // No new configure since the size hasn't changed.
    assert_snapshot!(layer.format_recent_configures(), @"");

    // Change something that will cause a configure.
    layer.set_configure_props(LayerConfigureProps {
        anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top),
        size: Some((0, 50)),
        ..Default::default()
    });
    layer.commit();
    f.double_roundtrip(id);

    let layer = f.client(id).layer(&surface);
    // Configure with new size.
    assert_snapshot!(layer.format_recent_configures(), @"size: 1920 × 50");
}

/// Map a layer surface and return the client's handle to it.
fn map_layer(
    f: &mut Fixture,
    id: ClientId,
    layer: Layer,
    size: (u16, u16),
    props: LayerConfigureProps,
) -> WlSurface {
    let l = f.client(id).create_layer(None, layer, "test");
    let surface = l.surface.clone();
    l.set_configure_props(LayerConfigureProps {
        size: Some((u32::from(size.0), u32::from(size.1))),
        ..props
    });
    l.commit();
    f.roundtrip(id);

    let l = f.client(id).layer(&surface);
    l.attach_new_buffer();
    // 0 asks for the anchored extent; any buffer size will do for the content.
    l.set_size(size.0.max(1), size.1.max(1));
    l.ack_last_and_commit();
    f.double_roundtrip(id);
    f.settle();
    surface
}

fn on_demand(anchor: Anchor) -> LayerConfigureProps {
    LayerConfigureProps {
        anchor: Some(anchor),
        kb_interactivity: Some(KeyboardInteractivity::OnDemand),
        ..Default::default()
    }
}

fn layer_has_keyboard(f: &mut Fixture) -> bool {
    matches!(f.synoik().keyboard_focus, KeyboardFocus::LayerShell { .. })
}

/// Type-to-search needs the keyboard, so opening the overview takes it from a layer surface that
/// was holding it on demand — on either of the layers above the windows.
#[test]
fn opening_the_overview_ends_on_demand_layer_focus() {
    for layer in [Layer::Top, Layer::Overlay] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        let id = f.add_client();
        map_layer(&mut f, id, layer, (200, 40), on_demand(Anchor::Bottom));
        assert!(layer_has_keyboard(&mut f), "precondition: {layer:?} has it");

        f.synoik().layout.open_overview();
        f.settle();
        assert!(
            matches!(f.synoik().keyboard_focus, KeyboardFocus::Overview),
            "{layer:?} kept the keyboard: {:?}",
            f.synoik().keyboard_focus
        );

        // A launcher that arrives while the overview is up is asking for the keyboard now.
        map_layer(
            &mut f,
            id,
            Layer::Overlay,
            (200, 40),
            on_demand(Anchor::Bottom),
        );
        assert!(layer_has_keyboard(&mut f));
    }
}

/// A surface below the windows is part of the desktop: mapping one must not take the keyboard from
/// the window being typed into. One above them is a launcher, and gets it.
#[test]
fn only_layers_above_the_windows_take_focus_on_map() {
    for (layer, takes) in [
        (Layer::Background, false),
        (Layer::Bottom, false),
        (Layer::Top, true),
        (Layer::Overlay, true),
    ] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        let id = f.add_client();
        map_layer(&mut f, id, layer, (200, 40), on_demand(Anchor::Bottom));
        assert_eq!(layer_has_keyboard(&mut f), takes, "{layer:?}");
    }
}

/// An `Overlay` surface is above the panel, so where it covers a panel button the pointer is the
/// client's: the button neither lights up nor takes the press. A `Top` one is under the panel.
#[test]
fn an_overlay_surface_takes_the_pointer_from_the_panel() {
    for (layer, covers) in [(Layer::Top, false), (Layer::Overlay, true)] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        let id = f.add_client();
        map_layer(
            &mut f,
            id,
            layer,
            (600, 200),
            LayerConfigureProps {
                anchor: Some(Anchor::Top | Anchor::Left),
                exclusive_zone: Some(-1),
                ..Default::default()
            },
        );

        let output = f.synoik_output(1);
        let ws = f.synoik().workspace_state_for(&output);
        let button = f.synoik().panel.activities_rect(ws);
        let (x, y) = (button.loc.x + button.size.w / 2., button.size.h / 2.);
        pointer_motion_to(&mut f, x, y);
        f.settle();
        assert_eq!(f.synoik().panel.hovered_role().is_none(), covers);
        assert!(f.synoik().pointer_contents.layer.is_some());

        f.pointer_button(BTN_LEFT, ButtonState::Pressed);
        f.pointer_button(BTN_LEFT, ButtonState::Released);
        assert_eq!(f.synoik().layout.is_overview_open(), !covers, "{layer:?}");
    }
}

/// With a popover open the shell holds the pointer, but a press on an `Overlay` surface over the
/// popover dismisses it rather than reaching a control nobody can see.
#[test]
fn a_press_on_an_overlay_surface_misses_the_popover_beneath() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();

    let clock = f.synoik().panel.date_menu_rect(1920.).unwrap();
    pointer_motion_to(&mut f, clock.loc.x + clock.size.w / 2., 10.);
    f.pointer_button(BTN_LEFT, ButtonState::Pressed);
    f.pointer_button(BTN_LEFT, ButtonState::Released);
    f.settle();
    assert!(f.synoik().panel_popover.grabs_input());
    let output = f.synoik_output(1);
    let inside = Point::from((clock.loc.x + clock.size.w / 2., 200.));
    assert!(f.synoik().panel_popover.contains(&output, inside));

    let props = LayerConfigureProps {
        anchor: Some(Anchor::Top | Anchor::Right),
        exclusive_zone: Some(-1),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Overlay, (1200, 1000), props);
    pointer_motion_to(&mut f, inside.x, inside.y);
    f.pointer_button(BTN_LEFT, ButtonState::Pressed);
    f.pointer_button(BTN_LEFT, ButtonState::Released);
    assert!(!f.synoik().panel_popover.grabs_input());
}

/// A bar's open menu goes with the bar when the overview opens. Its pointer grab has to end there,
/// or the whole overview would answer to a menu nobody can see — including for a bar that takes no
/// keyboard, whose grab no focus change ends (Waybar).
#[test]
fn opening_the_overview_ends_a_bars_popup_grab() {
    use KeyboardInteractivity::{None as NoKeyboard, OnDemand};
    for (layer, kb_interactivity, ends) in [
        (Layer::Top, NoKeyboard, true),
        (Layer::Top, OnDemand, true),
        (Layer::Overlay, NoKeyboard, false),
    ] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        let id = f.add_client();
        let props = LayerConfigureProps {
            anchor: Some(Anchor::Left),
            kb_interactivity: Some(kb_interactivity),
            ..Default::default()
        };
        let bar = map_layer(&mut f, id, layer, (40, 300), props);
        let popup = f.client(id).create_grabbing_layer_popup(&bar, 100);
        f.double_roundtrip(id);
        f.client(id).map_popup(&popup);
        f.double_roundtrip(id);
        f.settle();
        let grabbed = |f: &mut Fixture| f.synoik().seat.get_pointer().unwrap().is_grabbed();
        assert!(grabbed(&mut f), "precondition: the menu has a grab");

        f.synoik().layout.open_overview();
        f.settle();
        assert_eq!(grabbed(&mut f), !ends, "{layer:?} {kb_interactivity:?}");
        assert_eq!(f.synoik().popup_grab.is_none(), ends);
    }
}

/// Our panel reserves its strip before any client does, so a client's top bar sits right under it
/// and the windows start under the bar. A surface that ignores exclusive zones, such as a
/// wallpaper or an area selector, still gets the whole output.
#[test]
fn a_top_bar_goes_below_our_panel() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let output = f.synoik_output(1);
    let panel = crate::ui::panel::panel_height();

    let full = map_layer(
        &mut f,
        id,
        Layer::Background,
        (0, 0),
        LayerConfigureProps {
            anchor: Some(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right),
            exclusive_zone: Some(-1),
            ..Default::default()
        },
    );
    let bar = map_layer(
        &mut f,
        id,
        Layer::Top,
        (0, 30),
        LayerConfigureProps {
            anchor: Some(Anchor::Top | Anchor::Left | Anchor::Right),
            exclusive_zone: Some(30),
            ..Default::default()
        },
    );

    assert_eq!(
        f.client(id).layer(&full).configures_received[0].1.size,
        (1920, 1080)
    );
    assert_eq!(
        f.client(id).layer(&bar).configures_received[0].1.size,
        (1920, 30)
    );
    let zone = layer_map_for_output(&output).non_exclusive_zone().to_f64();
    let top_bar_y = |f: &mut Fixture| {
        let map = layer_map_for_output(&output);
        let y = map
            .layers_on(smithay::wayland::shell::wlr_layer::Layer::Top)
            .map(|l| f64::from(map.layer_geometry(l).unwrap().loc.y))
            .next();
        drop(map);
        let working_area = f.synoik().layout.active_workspace().unwrap().working_area();
        (y.unwrap(), working_area)
    };
    let (y, working_area) = top_bar_y(&mut f);
    assert_eq!(y, panel);
    assert_eq!(working_area, zone);
    assert_eq!(working_area.loc.y, panel + 30.);
    assert_eq!(working_area.size.h, 1080. - panel - 30.);
}

/// A client's bar leaves with the desktop when the overview opens: it takes neither pointer nor
/// keyboard, and comes back after. A surface holding the keyboard exclusively is a launcher, and
/// stays, as does anything on the `Overlay` layer. Its reserved zone is kept throughout.
#[test]
fn a_top_layer_bar_is_inert_in_the_overview() {
    use KeyboardInteractivity::{Exclusive, None as NoKeyboard, OnDemand};
    for (layer, kb_interactivity, stays) in [
        (Layer::Top, NoKeyboard, false),
        (Layer::Top, OnDemand, false),
        (Layer::Top, Exclusive, true),
        (Layer::Overlay, NoKeyboard, true),
    ] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        let id = f.add_client();
        let props = LayerConfigureProps {
            anchor: Some(Anchor::Left),
            exclusive_zone: Some(40),
            kb_interactivity: Some(kb_interactivity),
            ..Default::default()
        };
        map_layer(&mut f, id, layer, (40, 300), props);
        let output = f.synoik_output(1);
        let zone = layer_map_for_output(&output).non_exclusive_zone();
        let has_pointer = |f: &mut Fixture| {
            pointer_motion_to(f, 19., 540.);
            pointer_motion_to(f, 20., 540.);
            f.settle();
            f.synoik().pointer_contents.layer.is_some()
        };
        let case = format!("{layer:?} {kb_interactivity:?}");
        assert!(has_pointer(&mut f), "{case}");

        f.synoik().layout.open_overview();
        f.settle();
        assert_eq!(has_pointer(&mut f), stays, "{case}");
        assert_eq!(layer_has_keyboard(&mut f), kb_interactivity == Exclusive);
        assert_eq!(layer_map_for_output(&output).non_exclusive_zone(), zone);

        // One mapped now is hidden from the start, and must not hold the keyboard unseen.
        if kb_interactivity == OnDemand {
            map_layer(&mut f, id, layer, (40, 300), props);
            assert!(!layer_has_keyboard(&mut f), "{case}");
        }

        f.synoik().layout.close_overview();
        f.settle();
        assert!(has_pointer(&mut f), "{case}");
    }
}
