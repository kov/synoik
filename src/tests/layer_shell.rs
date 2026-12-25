// SPDX-License-Identifier: GPL-3.0-or-later
//
// From niri, copyright Ivan Molodetskikh and the niri contributors.

use std::time::Duration;

use insta::assert_snapshot;
use smithay::backend::input::ButtonState;
use smithay::desktop::{layer_map_for_output, PopupManager};
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity,
};
use smithay::utils::Point;
use synoik_config::Action;
use wayland_client::protocol::wl_surface::WlSurface;

use super::gnome::{
    map_an_urgent_window, map_window_for_app, map_window_sized, pointer_motion_to,
    setup_two_desktops_in_overview, summon_peek, switcher_apps, tap, thumbnail_center, BTN_LEFT,
    KEY_LEFTMETA, KEY_LEFTSHIFT,
};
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
    let surface = map_layer_unsettled(f, id, layer, size, props);
    f.settle();
    surface
}

/// [`map_layer`], leaving what it animates still moving.
fn map_layer_unsettled(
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
    surface
}

/// Open the overview, or App Exposé over the focused window's app.
fn open_shell_view(f: &mut Fixture, app_expose: bool) {
    if app_expose {
        f.synoik_state().do_action(Action::ToggleAppExpose, false);
    } else {
        f.synoik().layout.open_overview();
    }
    f.settle();
    assert_eq!(f.synoik().layout.is_app_expose_open(), app_expose);
    assert_eq!(f.synoik().layout.is_overview_open(), !app_expose);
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
        assert_eq!(f.synoik().pointer_contents.layer.is_some(), covers);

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
    for ((layer, kb_interactivity, ends), app_expose) in [
        (Layer::Background, NoKeyboard, true),
        (Layer::Bottom, NoKeyboard, true),
        (Layer::Bottom, OnDemand, true),
        (Layer::Top, NoKeyboard, true),
        (Layer::Top, OnDemand, true),
        (Layer::Overlay, NoKeyboard, false),
    ]
    .into_iter()
    .flat_map(|case| [(case, false), (case, true)])
    {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        switcher_apps(&mut f);
        let id = f.add_client();
        map_window_for_app(&mut f, id, "org.example.One");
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

        open_shell_view(&mut f, app_expose);
        let case = format!("{layer:?} {kb_interactivity:?} app_expose={app_expose}");
        assert_eq!(grabbed(&mut f), !ends, "{case}");
        let view_has_keyboard = matches!(
            f.synoik().keyboard_focus,
            KeyboardFocus::Overview | KeyboardFocus::AppExpose
        );
        assert!(view_has_keyboard, "{case}: {:?}", f.synoik().keyboard_focus);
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

/// App Exposé covers the desktop's own layers, so a press where one of them lies is a press on the
/// backdrop: it leaves, and the client hears nothing.
#[test]
fn a_desktop_layer_is_inert_under_app_expose() {
    for (layer, touch) in [
        (Layer::Bottom, false),
        (Layer::Bottom, true),
        (Layer::Background, false),
        (Layer::Background, true),
    ] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        switcher_apps(&mut f);
        let id = f.add_client();
        map_window_for_app(&mut f, id, "org.example.One");
        let props = LayerConfigureProps {
            anchor: Some(Anchor::Left | Anchor::Bottom),
            ..Default::default()
        };
        // The seat has touch once a touch device appears, and the fixture has none.
        f.synoik().seat.add_touch();
        map_layer(&mut f, id, layer, (200, 200), props);
        pointer_motion_to(&mut f, 20., 1000.);
        f.settle();
        let case = format!("{layer:?} touch={touch}");
        assert!(f.synoik().pointer_contents.layer.is_some(), "{case}");

        open_shell_view(&mut f, true);
        assert!(f.synoik().pointer_contents.layer.is_none(), "{case}");
        if touch {
            f.touch_down(20., 1000.);
            f.touch_up();
        } else {
            f.pointer_button(BTN_LEFT, ButtonState::Pressed);
            f.pointer_button(BTN_LEFT, ButtonState::Released);
        }
        assert!(!f.synoik().layout.is_app_expose_open(), "{case}");
    }
}

/// A `Top` launcher that holds the keyboard is drawn over the previews, so it takes the pointer
/// from them and from their close buttons.
#[test]
fn a_launcher_takes_the_pointer_from_the_previews_beneath() {
    for app_expose in [false, true] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        switcher_apps(&mut f);
        let id = f.add_client();
        let surface = map_window_for_app(&mut f, id, "org.example.One");
        let window = f.synoik().layout.focus().unwrap().window.clone();
        open_shell_view(&mut f, app_expose);

        let output = f.synoik_output(1);
        let preview = |f: &mut Fixture| {
            let mon = f.synoik().layout.monitor_for_output(&output).unwrap();
            let rects = mon.preview_rects();
            let (_, rect, hover) = rects.iter().find(|(id, ..)| *id == window).unwrap();
            (*rect, *hover)
        };
        let (rect, _) = preview(&mut f);
        let center = rect.loc + rect.size.downscale(2.).to_point();
        pointer_motion_to(&mut f, center.x, center.y);
        f.settle();
        assert!(preview(&mut f).1 > 0., "precondition: the preview is lit");

        let props = LayerConfigureProps {
            anchor: Some(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right),
            exclusive_zone: Some(-1),
            kb_interactivity: Some(KeyboardInteractivity::Exclusive),
            ..Default::default()
        };
        // The button is live while its overlay still fades, so hold the fade.
        f.freeze_clock();
        map_layer_unsettled(&mut f, id, Layer::Top, (1920, 1080), props);
        assert!(preview(&mut f).1 > 0., "precondition: the button is live");
        let close = crate::ui::window_preview::close_rect(rect);
        for target in [close, rect] {
            let at = target.loc + target.size.downscale(2.).to_point();
            pointer_motion_to(&mut f, at.x, at.y);
            f.pointer_button(BTN_LEFT, ButtonState::Pressed);
            f.pointer_button(BTN_LEFT, ButtonState::Released);
            f.double_roundtrip(id);
            assert_eq!(f.synoik().layout.is_app_expose_open(), app_expose);
            assert!(f.synoik().pointer_contents.layer.is_some());
            assert_eq!(f.synoik().preview_close_hovered, None);
            assert!(!f.client(id).window(&surface).close_requested);
        }
        f.advance_clock(Duration::from_millis(1000));
        f.settle();
        assert_eq!(preview(&mut f).1, 0., "app_expose={app_expose}");
    }
}

/// The dock is drawn over a client's bar on the `Top` layer, so it takes the pointer there.
#[test]
fn the_dock_takes_the_pointer_from_a_bar_beneath() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let props = LayerConfigureProps {
        anchor: Some(Anchor::Bottom),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Top, (1920, 200), props);
    let output = f.synoik_output(1);
    pointer_motion_to(&mut f, 960., 1079.);
    f.settle();
    assert!(f.synoik().pointer_contents.layer.is_some());
    for _ in 0..10 {
        f.pointer_motion(0., 20.);
    }
    f.settle();
    let area = f.synoik().dock.area(&output).expect("the dock is out");

    pointer_motion_to(&mut f, 960., area.loc.y + area.size.h / 2.);
    f.settle();
    assert!(f.synoik().pointer_contents.layer.is_none());
    // Above the dock, and to the side of its pill, the bar still has it.
    for (x, y) in [(960., 890.), (20., area.loc.y + area.size.h / 2.)] {
        pointer_motion_to(&mut f, x, y);
        f.settle();
        assert!(f.synoik().dock.area(&output).is_some());
        assert!(f.synoik().pointer_contents.layer.is_some(), "({x}, {y})");
    }
}

/// A poking dock draws only the urgent icons, so a bar keeps the rest of the strip.
#[test]
fn a_poking_dock_takes_the_pointer_only_where_an_icon_is() {
    let mut f = Fixture::new();
    map_an_urgent_window(&mut f);
    let id = f.add_client();
    let props = LayerConfigureProps {
        anchor: Some(Anchor::Bottom),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Top, (1920, 200), props);
    f.synoik().sync_running_apps();
    f.synoik().sync_dash_favorites();
    f.synoik().sync_dock_urgency();
    f.settle();

    let output = f.synoik_output(1);
    assert!(f.synoik().dock.is_poking_on(&output));
    let area = f.synoik().dash_area(&output).unwrap();
    let icon = f.synoik().dash.tile_center(0, area).unwrap();
    let show_apps = f.synoik().dash.items().len();
    let undrawn = f.synoik().dash.tile_center(show_apps, area).unwrap();
    for (x, covered) in [(icon.x, true), (undrawn.x, false), (20., false)] {
        pointer_motion_to(&mut f, x, icon.y);
        f.settle();
        assert_eq!(f.synoik().pointer_contents.layer.is_none(), covered, "{x}");
    }
}

/// The shell's chrome is not App Exposé's backdrop: a finger on the panel does not leave it.
#[test]
fn a_touch_on_the_panel_does_not_leave_app_expose() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    switcher_apps(&mut f);
    let id = f.add_client();
    map_window_for_app(&mut f, id, "org.example.One");
    f.synoik().seat.add_touch();
    open_shell_view(&mut f, true);
    for (y, open) in [(10., true), (1078., false)] {
        f.touch_down(2., y);
        f.touch_up();
        assert_eq!(f.synoik().layout.is_app_expose_open(), open, "y={y}");
    }
}

/// A client may ask for its menu's grab after the shell has taken the input. It is refused: focus
/// would never come back to the window to end it.
#[test]
fn a_late_menu_gets_no_grab_from_an_open_shell_view() {
    for view in [None, Some(false), Some(true)] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        switcher_apps(&mut f);
        let id = f.add_client();
        let window = map_window_for_app(&mut f, id, "org.example.One");
        f.settle();
        if let Some(app_expose) = view {
            open_shell_view(&mut f, app_expose);
        }

        let popup = f.client(id).create_grabbing_window_popup(&window, 100);
        f.double_roundtrip(id);
        if view.is_none() {
            // A dismissed popup never gets the configure that lets it map.
            f.client(id).map_popup(&popup);
            f.double_roundtrip(id);
        }
        f.settle();
        let grabbed = f.synoik().seat.get_pointer().unwrap().is_grabbed();
        assert_eq!(grabbed, view.is_none(), "{view:?}");
        assert_eq!(f.synoik().popup_grab.is_some(), view.is_none());
    }
}

/// Large Text makes the panel taller, and the room it reserves follows at once: for the windows and
/// for a client's bar.
#[test]
fn the_reserved_strip_follows_the_panels_height() {
    use crate::gnome::A11yToggle;
    use crate::ui::popover::PopoverAction;

    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let props = LayerConfigureProps {
        anchor: Some(Anchor::Top | Anchor::Left | Anchor::Right),
        exclusive_zone: Some(30),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Top, (0, 30), props);
    let before = crate::ui::panel::panel_height();

    let output = f.synoik_output(1);
    for on in [true, false] {
        f.synoik_state()
            .apply_popover_action(PopoverAction::SetA11yToggle {
                toggle: A11yToggle::LargeText,
                on,
            });
        f.settle();
        let panel = crate::ui::panel::panel_height();
        assert_eq!(panel > before, on, "precondition: the panel's height moved");
        let map = layer_map_for_output(&output);
        let bar = map.layers().next().unwrap();
        assert_eq!(f64::from(map.layer_geometry(bar).unwrap().loc.y), panel);
        drop(map);
        let area = f.synoik().layout.active_workspace().unwrap().working_area();
        assert_eq!(area.loc.y, panel + 30.);
    }
}

/// A launcher or a password prompt on `Top` holds the keyboard exclusively, so it goes over a
/// fullscreen window, with the pointer and the keyboard. A bar does not.
#[test]
fn a_prompt_goes_over_a_fullscreen_window_and_a_bar_does_not() {
    use KeyboardInteractivity::{None as NoKeyboard, OnDemand};
    for (kb_interactivity, over) in [
        (NoKeyboard, false),
        (OnDemand, false),
        (KeyboardInteractivity::Exclusive, true),
    ] {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));
        let id = f.add_client();
        let window = map_window_sized(&mut f, id, (800, 600), None);
        let mapped = f.synoik().layout.focus().unwrap().window.clone();
        f.synoik().layout.toggle_fullscreen(&mapped);
        f.double_roundtrip(id);
        let w = f.client(id).window(&window);
        w.set_size(1920, 1080);
        w.ack_last_and_commit();
        f.double_roundtrip(id);
        f.settle();

        let props = LayerConfigureProps {
            kb_interactivity: Some(kb_interactivity),
            ..Default::default()
        };
        let layer = map_layer(&mut f, id, Layer::Top, (400, 400), props);
        pointer_motion_to(&mut f, 960., 540.);
        f.settle();
        assert_eq!(layer_has_keyboard(&mut f), over, "{kb_interactivity:?}");
        let contents = &f.synoik().pointer_contents;
        assert_eq!(contents.layer.is_some(), over, "{kb_interactivity:?}");
        assert_eq!(contents.window.is_none(), over, "{kb_interactivity:?}");
        // A press must not reach past it to the window, and beside it the window still answers.
        let at = Point::from((960., 540.));
        assert_eq!(f.synoik().window_under(at).is_none(), over);
        assert!(f.synoik().window_under(Point::from((100., 540.))).is_some());

        // The window has the keyboard back.
        f.client(id).layer(&layer).attach_null();
        f.client(id).layer(&layer).commit();
        f.double_roundtrip(id);
        f.settle();
        let focus = f.synoik().keyboard_focus.surface().cloned();
        assert_eq!(
            focus.as_ref(),
            Some(mapped.toplevel().unwrap().wl_surface())
        );
    }
}

/// Of two prompts on one layer, the one on top has the keyboard: it is the one to be seen.
#[test]
fn the_prompt_on_top_has_the_keyboard() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let mut last = None;
    for _ in 0..2 {
        let props = LayerConfigureProps {
            kb_interactivity: Some(KeyboardInteractivity::Exclusive),
            ..Default::default()
        };
        map_layer(&mut f, id, Layer::Top, (400, 400), props);
        pointer_motion_to(&mut f, 960., 540.);
        f.settle();
        let under = f.synoik().pointer_contents.layer.clone().unwrap();
        let focus = f.synoik().keyboard_focus.surface().cloned();
        assert_eq!(focus.as_ref(), Some(under.wl_surface()));
        assert_ne!(last, focus, "precondition: the new one is on top");
        last = focus;
    }
}

/// The peeked strip is drawn over a menu of a desktop widget, so it takes the pointer from it.
#[test]
fn the_peeked_strip_takes_the_pointer_from_a_desktop_menu() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    setup_two_desktops_in_overview(&mut f, id);
    tap(&mut f, KEY_LEFTMETA);
    f.settle();
    summon_peek(&mut f);
    let (x, y) = thumbnail_center(&mut f, 0);
    f.key_release(KEY_LEFTSHIFT);
    f.key_release(KEY_LEFTMETA);
    f.settle();

    let props = LayerConfigureProps {
        anchor: Some(Anchor::Top | Anchor::Left),
        exclusive_zone: Some(-1),
        margin: Some(LayerMargin {
            top: y as i32,
            left: x as i32,
            ..Default::default()
        }),
        ..Default::default()
    };
    let widget = map_layer(&mut f, id, Layer::Bottom, (10, 10), props);
    let popup = f.client(id).create_grabbing_layer_popup(&widget, 20);
    f.double_roundtrip(id);
    f.client(id).map_popup(&popup);
    f.double_roundtrip(id);
    f.settle();
    // Its content is one pixel. Find it.
    let output = f.synoik_output(1);
    let map = layer_map_for_output(&output);
    let bar = map.layers().next().unwrap();
    let (_, offset) = PopupManager::popups_for_surface(bar.wl_surface())
        .next()
        .expect("the menu is up");
    let at = (map.layer_geometry(bar).unwrap().loc + offset).to_f64() + Point::from((0.5, 0.5));
    drop(map);
    assert!(f.synoik().contents_under(at).layer.is_some());

    summon_peek(&mut f);
    assert!(f.synoik().layout.peek_takes_pointer(&output, at));
    let under = f.synoik().contents_under(at);
    assert!(under.layer.is_none() && under.surface.is_none());
    assert!(f.synoik().thumbnail_under(at).is_some());
}

/// A prompt has the keyboard over a menu too, or a password would be typed into the menu.
#[test]
fn a_prompt_takes_the_keyboard_from_a_bars_menu() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let bar = map_layer(&mut f, id, Layer::Top, (40, 300), on_demand(Anchor::Left));
    let popup = f.client(id).create_grabbing_layer_popup(&bar, 100);
    f.double_roundtrip(id);
    f.client(id).map_popup(&popup);
    f.double_roundtrip(id);
    f.settle();
    assert!(f.synoik().popup_grab.as_ref().unwrap().has_keyboard_grab);
    let before = f.synoik().keyboard_focus.surface().cloned();
    assert!(before.is_some());

    let props = LayerConfigureProps {
        kb_interactivity: Some(KeyboardInteractivity::Exclusive),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Top, (400, 400), props);
    pointer_motion_to(&mut f, 960., 540.);
    f.settle();
    let prompt = f.synoik().pointer_contents.layer.clone().unwrap();
    let focus = f.synoik().keyboard_focus.surface().cloned();
    assert_eq!(focus.as_ref(), Some(prompt.wl_surface()));
    assert!(f.synoik().popup_grab.is_none());
}

/// The same with the prompt there first: the menu opens, and the keys stay with the prompt. The
/// seat is what is asked, since a grab sends keys past `keyboard_focus`.
#[test]
fn a_menu_opened_beside_a_prompt_does_not_get_its_keys() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let bar = map_layer(&mut f, id, Layer::Top, (40, 300), on_demand(Anchor::Left));
    let props = LayerConfigureProps {
        kb_interactivity: Some(KeyboardInteractivity::Exclusive),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Top, (400, 400), props);
    f.settle();
    let prompt = f.synoik().keyboard_focus.surface().cloned().unwrap();

    let popup = f.client(id).create_grabbing_layer_popup(&bar, 100);
    f.double_roundtrip(id);
    f.client(id).map_popup(&popup);
    f.double_roundtrip(id);
    f.settle();
    assert!(f.synoik().popup_grab.is_some(), "the menu is open");

    const KEY_A: u32 = 30;
    f.key_press(KEY_A);
    f.key_release(KEY_A);
    f.settle();
    let keyboard = f.synoik().seat.get_keyboard().unwrap();
    assert_eq!(keyboard.current_focus(), Some(prompt));
}

/// A tool that shares the pointer with another machine locks it on a strip that has no keyboard,
/// and may, as long as no prompt is waiting.
#[test]
fn a_layer_surface_locks_the_pointer_without_the_keyboard() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let props = LayerConfigureProps {
        anchor: Some(Anchor::Left),
        ..Default::default()
    };
    let strip = map_layer(&mut f, id, Layer::Top, (400, 400), props);
    pointer_motion_to(&mut f, 100., 540.);
    f.settle();
    f.client(id).lock_pointer(&strip);
    f.double_roundtrip(id);
    assert!(!pointer_moves(&mut f));

    let props = LayerConfigureProps {
        anchor: Some(Anchor::Right),
        kb_interactivity: Some(KeyboardInteractivity::Exclusive),
        ..Default::default()
    };
    map_layer(&mut f, id, Layer::Top, (400, 400), props);
    assert!(pointer_moves(&mut f));
}

/// Whether the pointer moves when the mouse does, and so is not locked.
fn pointer_moves(f: &mut Fixture) -> bool {
    let at = |f: &mut Fixture| f.synoik().seat.get_pointer().unwrap().current_location();
    let before = at(f);
    f.pointer_motion(5., 0.);
    f.settle();
    at(f) != before
}

/// A game locks the pointer only while it has the keyboard, as in mutter
/// (`should_constraint_be_enabled`, `meta-wayland-pointer-constraints.c:462`). Otherwise a prompt
/// over it could not be reached.
#[test]
fn a_prompt_frees_the_pointer_from_the_game_beneath() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let window = map_window_sized(&mut f, id, (1920, 1000), None);
    pointer_motion_to(&mut f, 960., 540.);
    f.settle();
    f.client(id).lock_pointer(&window);
    f.double_roundtrip(id);
    assert!(
        !pointer_moves(&mut f),
        "precondition: the pointer is locked"
    );

    // Away from the pointer, so the surface beneath it is still the game.
    let props = LayerConfigureProps {
        anchor: Some(Anchor::Left),
        kb_interactivity: Some(KeyboardInteractivity::Exclusive),
        ..Default::default()
    };
    let prompt = map_layer(&mut f, id, Layer::Top, (400, 400), props);
    assert!(f.synoik().pointer_contents.window.is_some());
    assert!(pointer_moves(&mut f));
    assert!(pointer_moves(&mut f), "and it does not lock again");

    f.client(id).layer(&prompt).attach_null();
    f.client(id).layer(&prompt).commit();
    f.double_roundtrip(id);
    f.settle();
    assert!(
        !pointer_moves(&mut f),
        "the game has the keyboard, and so the pointer"
    );
}
