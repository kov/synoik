// SPDX-License-Identifier: GPL-3.0-only
//
// Copyright (C) 2026 Gustavo Noronha Silva <gustavo@noronha.dev.br>
//
// Based on niri, copyright Ivan Molodetskikh and the niri contributors,
// distributed under the GNU General Public License version 3 or later.
// Modified for synoik in 2026.

use std::cmp::min;
use std::collections::VecDeque;
use std::iter::zip;
use std::rc::Rc;
use std::time::Duration;

use smithay::backend::renderer::element::utils::{
    CropRenderElement, Relocate, RelocateRenderElement, RescaleRenderElement,
};
use smithay::output::Output;
use smithay::utils::{Logical, Point, Rectangle, Scale, Size};
use synoik_config::{CornerRadius, LayoutPart, WindowingMode};

use super::app_expose::AppExposeItem;
use super::focus_ring::FocusRing;
use super::insert_hint_element::{InsertHintElement, InsertHintRenderElement};
use super::scrolling::{Column, ColumnWidth};
use super::shadow::Shadow;
use super::thumbnails::{self, Strip};
use super::tile::{Tile, TileRenderElement};
use super::workspace::{
    active_workspace_shadow_config, compute_working_area, Workspace, WorkspaceAddWindowTarget,
    WorkspaceId, WorkspaceRenderElement,
};
use super::{compute_overview_zoom, ActivateWindow, HitType, LayoutElement, Options};
use crate::animation::{Animation, Clock};
use crate::frame_log::AnimCauses;
use crate::gnome::EdgeTileTarget;
use crate::input::swipe_tracker::{self, SwipeTracker};
use crate::output_identity::OutputIdentity;
use crate::render_helpers::offscreen::OffscreenBuffer;
use crate::render_helpers::rounded_texture::RoundedTextureRenderElement;
use crate::render_helpers::shadow::ShadowRenderElement;
use crate::render_helpers::solid_color::SolidColorRenderElement;
use crate::render_helpers::vulkan::VkTexture;
use crate::render_helpers::RenderCtx;
use crate::rubber_band::RubberBand;
use crate::synoik_render_elements;
use crate::ui::overview_layout::{self, ControlsLayout};
use crate::utils::transaction::Transaction;
use crate::utils::{
    output_size, round_logical_in_physical, round_logical_in_physical_max1, ResizeEdge,
};
use crate::wallpaper::Wallpaper;

/// The fewest workspaces a monitor ever has, gnome-shell's `MIN_NUM_WORKSPACES`
/// (`js/ui/windowManager.js:42`, enforced at `:273-276` and `:286`): a fresh session
/// shows two desktops in the overview, not one.
pub const MIN_NUM_WORKSPACES: usize = 2;

/// The most workspaces session restore will grow a monitor to.
///
/// GNOME's own sanity bound on a workspace count: `org.gnome.desktop.wm.preferences
/// num-workspaces` is declared `<range min="1" max="36"/>`. Nothing else in this fork caps the
/// strip — it grows as you fill the trailing empty — but a restore index is a `u32` read back
/// from an on-disk file a user can edit, so it is the one path that must not be trusted to be
/// small.
pub const MAX_NUM_WORKSPACES: usize = 36;

/// Amount of touchpad movement to scroll the height of one workspace.
const WORKSPACE_GESTURE_MOVEMENT: f64 = 300.;

/// Amount of touchpad movement to scroll the width of one workspace in GNOME's
/// horizontal row — `TOUCHPAD_BASE_WIDTH` (`swipeTracker.js:14`), used by both the
/// three-finger swipe and the overview's two-finger scroll (`:181-184,283-284`).
const WORKSPACE_GESTURE_MOVEMENT_HORIZONTAL: f64 = 400.;

const WORKSPACE_GESTURE_RUBBER_BAND: RubberBand = RubberBand {
    stiffness: 0.5,
    limit: 0.05,
};

/// Amount of DnD edge scrolling to scroll the height of one workspace.
///
/// This constant is tied to the default dnd-edge-workspace-switch max-speed setting.
const WORKSPACE_DND_EDGE_SCROLL_MOVEMENT: f64 = 1500.;

/// Grace period between DnD edge-scroll snaps in GNOME mode.
///
/// GNOME has no counterpart for this affordance; 750 ms is its usual
/// "the pointer is still interacting, hold off" delay (gnome-shell's
/// WINDOW_REPOSITIONING_DELAY).
const WORKSPACE_DND_EDGE_SNAP_GRACE: Duration = Duration::from_millis(750);

/// The exposure one frame's motion blur stands for.
///
/// A shutter time, deliberately not the output's refresh interval: the smear should describe the
/// same motion whether the screen runs at 60 or 144 Hz, and a refresh-derived exposure would make
/// a fast monitor look sharper for the same gesture. Deterministic, so a test can pin it.
///
/// Wall-clock, so the sampling that uses it scales by the animation clock's rate.
const MOTION_BLUR_EXPOSURE: Duration = Duration::from_micros(16_667);

/// Travel below which the switch is not blurred at all.
///
/// The floor is not just thrift. A directional chain always descends at least one rung (the smear
/// has to land in a same-size twin, and only the shrinking levels have one), so a one-pixel radius
/// would still pay a halving and a resample along the axis — softening the last few frames of
/// every switch precisely where the strip is settling and the eye is coming to rest.
const MOTION_BLUR_MIN_TRAVEL: f64 = 6.;

/// How long after its latest input event a swipe's speed still stands, in frame time.
///
/// Two exposures: a frame is drawn about one ahead of the input it shows, and the next event of a
/// moving finger is up to one more away. A finger that stops sends stationary events, which run
/// the speed down on their own; this is only for input that simply ends.
const MOTION_BLUR_STALE: Duration = Duration::from_micros(2 * 16_667);

/// The cap on reported travel, as a multiple of the strip-axis extent.
///
/// Must not exceed `MotionBlur::MAX_TRAVEL_FACTOR` in
/// `render_helpers::vulkan::motion_blur`, which is the radius the smear's pyramid is built deep
/// enough for; asking past it would silently clamp to a shallower descent and a softer result.
const MOTION_BLUR_MAX_TRAVEL_FACTOR: f64 = 1.5;

/// Travel per exposure, as a fraction of one workspace, below which a switch the user is steering
/// — a swipe under the finger, or the fling a slow release eases into — is not blurred.
///
/// A slow, deliberate swipe is the hand tracking content it wants to read, and a smear would
/// blur what it is looking for. Above the threshold the radius ramps from nothing up to the full
/// travel at twice the threshold, so a swipe that speeds up eases into the smear instead of
/// popping into it. A release past gnome-shell's flick speed skips this entirely: a flick asks
/// for the next workspace the way Super+Page Down does, and its fling smears the same way.
///
/// Measured on a touchpad at 400 px per workspace: slow drags run at up to 0.06 under the finger,
/// with lone frames up to 0.11 that nobody sees, and 0.064 in the settle; fast drags run at
/// 0.19–0.48.
const SWIPE_MOTION_BLUR_THRESHOLD: f64 = 0.075;

/// How long the row's scroll stays held after the pointer leaves its band — see
/// [`StripFreeze`]. The same `WINDOW_REPOSITIONING_DELAY` the picker's close freeze runs on,
/// because it is the same question about the same pointer.
const STRIP_FREEZE_MS: u32 = 750;

/// How quickly the row catches up with a sideways scroll — see [`StripKinetic::pending`]. One
/// touchpad report's worth and a half: enough to even out reports that land two to one frame and
/// none to the next, short enough that the row still reads as under the fingers.
const STRIP_SCROLL_SMOOTHING: Duration = Duration::from_millis(25);

/// The speed, in pixels a second, under which a fling has stopped.
const STRIP_FLING_THRESHOLD: f64 = 20.;

/// How opaque the phantom slot draws while a drag is over it — see
/// [`thumbnails::Phantom::refused`].
const PHANTOM_REFUSED_ALPHA: f32 = 0.35;

/// How far in from either end of the row's band a drag starts scrolling it, as a fraction of a
/// thumbnail's width — see [`Monitor::strip_edge_scroll`].
const STRIP_EDGE_SCROLL_ZONE: f64 = 0.25;

/// How fast a drag pressed right up against the band's edge scrolls the row, in thumbnail
/// widths a second.
const STRIP_EDGE_SCROLL_SPEED: f64 = 2.5;

/// How long a drag has to linger in one strip gap before the row parts for it — see
/// [`PlaceholderLinger`]. The same `WINDOW_REPOSITIONING_DELAY` every other
/// hold-the-pointer-still answer on this row runs on.
const PLACEHOLDER_LINGER_MS: u32 = 750;

/// gnome-shell's `WORKSPACE_MIN_SPACING` / `WORKSPACE_MAX_SPACING`
/// (`workspacesView.js:22-23`), the clamp on the overview row's inter-workspace
/// gap.
const WORKSPACE_MIN_SPACING: f64 = 24.;
const WORKSPACE_MAX_SPACING: f64 = 80.;

/// gnome-shell's `BACKGROUND_CORNER_RADIUS_PIXELS` (`workspace.js:30`), kept in
/// sync with `.workspace-background`'s `border-radius` (`_window-picker.scss:58`).
const WORKSPACE_BACKGROUND_CORNER_RADIUS: f64 = 30.;

/// The preview height GNOME's flat 30px radius is *for*: the window picker's preview on
/// the reference canvas ([`crate::ui::overview_layout::chrome_ramp`]), which is a hair
/// over half its 800px height. Below it the radius follows the preview down.
const REFERENCE_PREVIEW_H: f64 = 520.;

/// …and never below this, so a corner stays a corner (the interactive-floor rule).
const MIN_WORKSPACE_BACKGROUND_CORNER_RADIUS: f64 = 8.;

/// How far past its band a thumbnail's shadow is allowed to reach, so the active
/// workspace's deeper shadow is not cut flat at the thumbnail's top and bottom edges.
/// Comfortably more than that shadow's own extent (softness + spread, both already
/// multiplied by `ACTIVE_SHADOW_REACH`).
///
/// **Adaptive chrome, rule 1 — ramped.**
const SHADOW_GLOW_MARGIN: f64 = 48.;

/// How far the workspace peek's band sits below the top of the work area
/// (`docs/fork/workspace-peek.md`). The strip is a transient thing resting *on* the desktop, and
/// one flush against the panel reads as part of it.
///
/// **Adaptive chrome, rule 1 — ramped**: a fixed logical constant, so it multiplies by
/// `overview_layout::chrome_ramp`.
const PEEK_BAND_PADDING: f64 = 12.;

/// How opaque the strip is while a peek holds it there.
///
/// The overview draws its row over a backdrop it owns; a peek draws over the user's own windows,
/// and the point of the gesture is that they are still there. Translucent enough to read as
/// resting on the desktop rather than replacing it, opaque enough that a thumbnail still reads as
/// its workspace.
pub const PEEK_STRIP_ALPHA: f32 = 0.88;

/// A crop rect that crops nothing. `CropRenderElement` has no "no bounds" mode, so callers that
/// only want the wrapper for its type pass this; the element still has to survive the intersection,
/// hence half of `i32::MAX` on each side rather than the full range (which would overflow).
fn uncropped() -> Rectangle<i32, smithay::utils::Physical> {
    Rectangle::new(
        Point::from((-i32::MAX / 2, -i32::MAX / 2)),
        Size::from((i32::MAX, i32::MAX)),
    )
}

/// gnome-shell's `WORKSPACE_INACTIVE_SCALE` (`workspacesView.js:25`): how far a
/// workspace shrinks once the row has scrolled off it.
pub const WORKSPACE_INACTIVE_SCALE: f64 = 0.94;

/// How gnome-shell's overview arranges the workspace row (`FitMode`,
/// `workspacesView.js:85-88`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FitMode {
    /// One workspace centered, its neighbors peeking off the screen edges — the
    /// desktop and window-picker arrangement.
    Single,
    /// Every workspace fitted side by side, the row centered as a whole — the
    /// app-grid arrangement.
    All,
}

#[derive(Debug)]
pub struct Monitor<W: LayoutElement> {
    /// Output for this monitor.
    pub(super) output: Output,
    /// Cached name of the output.
    output_name: String,
    /// Latest known scale for this output.
    scale: smithay::output::Scale,
    /// Latest known size for this output.
    pub(super) view_size: Size<f64, Logical>,
    /// Latest known working area for this output.
    ///
    /// Not rounded to physical pixels.
    // FIXME: since this is used for things like DnD scrolling edges in the overview, ideally this
    // should only consider overlay and top layer-shell surfaces. However, Smithay doesn't easily
    // let you do this at the moment.
    working_area: Rectangle<f64, Logical>,
    // Must always contain at least one.
    pub(super) workspaces: Vec<Workspace<W>>,
    /// Index of the currently active workspace.
    pub(super) active_workspace_idx: usize,
    /// ID of the previously active workspace.
    pub(super) previous_workspace_id: Option<WorkspaceId>,
    /// In-progress switch between workspaces.
    pub(super) workspace_switch: Option<WorkspaceSwitch>,
    /// Whether the in-progress switch came from a gesture — a swipe still under the finger, or the
    /// fling it was released into.
    ///
    /// Carried separately because the two become indistinguishable the moment the finger lifts:
    /// [`Self::workspace_switch_gesture_end`] replaces the `Gesture` with a plain `Animation`, and
    /// the only trace left in the animation is a non-zero initial velocity, which is not a
    /// provenance. [`Self::workspace_switch_motion`] is what needs to tell them apart.
    pub(super) workspace_switch_from_gesture: bool,
    /// Whether the gesture was released as a flick — past gnome-shell's own flick speed — so the
    /// fling it became smears like a keyboard switch; see [`SWIPE_MOTION_BLUR_THRESHOLD`].
    pub(super) workspace_switch_flung: bool,
    /// Indication where an interactively-moved window is about to be placed.
    pub(super) insert_hint: Option<InsertHint>,
    /// Insert hint element for rendering.
    insert_hint_element: InsertHintElement,
    /// Location to render the insert hint element.
    insert_hint_render_loc: Option<InsertHintRenderLoc>,
    /// The **active** workspace's shadow: the workspace shadow every other workspace casts
    /// (`Workspace::render_shadow`), thrown further and darker. Monitor-owned rather than
    /// per-workspace because only one workspace wears it at a time. See
    /// [`workspace::active_workspace_shadow_config`].
    active_shadow: Shadow,
    /// The strip's new-workspace drop placeholder pill (gnome-shell's
    /// `.placeholder`).
    thumb_placeholder: FocusRing,
    /// The hairline marking the gap a drag is aiming at, before it has lingered there —
    /// see [`PlaceholderLinger`].
    thumb_hairline: FocusRing,
    /// The strip gap a drag is currently aiming at, and the linger that promotes it from a
    /// hairline to the row-parting pill.
    thumb_placeholder_linger: Option<PlaceholderLinger>,
    /// A thumbnail being dragged along the strip to reorder the workspaces.
    thumb_drag: Option<ThumbDrag>,
    /// The slot the row holds open for a workspace a drop would create — see
    /// [`PhantomSlot`].
    thumb_phantom: Option<PhantomSlot>,
    /// The row easing to where it belongs after a drop or a reorder — see [`RowSlide`].
    thumb_row_slide: Option<RowSlide>,
    /// The strip closing the gap left by a workspace you dismissed — see
    /// [`Self::close_workspace`].
    thumb_close_slide: Option<CloseSlide>,
    /// The row's scroll, held past a click on one of its own thumbnails — see
    /// [`StripFreeze`].
    thumb_scroll_freeze: Option<StripFreeze>,
    /// When a drag parked at the row's edge last scrolled it — see
    /// [`Self::strip_edge_scroll`]. `None` while nothing is in an edge zone.
    thumb_edge_scroll: Option<Duration>,
    /// The fingers on a sideways scroll of the row, for the release speed — see
    /// [`Self::scroll_strip_begin`].
    thumb_scroll_tracker: Option<SwipeTracker>,
    /// See [`StripKinetic`].
    thumb_kinetic: Option<StripKinetic>,
    /// Whether the overview is open.
    pub(super) overview_open: bool,
    /// Progress of the overview zoom animation, 1 is fully in overview.
    overview_progress: Option<OverviewProgress>,
    /// How far the workspace peek has slid the strip onto the live desktop, 0 when it is not
    /// there (`docs/fork/workspace-peek.md`). Pushed in from the parent layout, which owns the
    /// animation, exactly as [`Self::overview_progress`] is.
    peek_progress: f64,
    /// App Exposé as the parent layout last told it — see [`super::app_expose`].
    pub(super) app_expose: Option<super::app_expose::MonitorAppExpose<W>>,
    /// This display's App Exposé grid decision, held across queries.
    pub(super) app_expose_held: super::expose::HeldLayout,
    /// The offscreens the other apps' windows fade through while App Exposé comes and goes, one
    /// per window, kept across the animation's frames and dropped with App Exposé.
    pub(super) app_expose_fades: super::app_expose::AppExposeFades<W>,
    /// gnome-shell's `ControlsState` show-apps fraction (0 = window picker, 1 = app
    /// grid): eased when the show-apps state flips, shrinking the picker box and
    /// sliding the app grid up (`overviewControls.js` state adjustment). The target.
    app_grid_shown: bool,
    /// The ease driving [`Self::app_grid_shown`].
    app_grid_expand: Option<Animation>,
    /// The show-apps fraction while a touchpad swipe along the overview's state axis
    /// holds it; overrides [`Self::app_grid_expand`]. Frames come from the input
    /// driving it, so it is not an animation.
    app_grid_gesture: Option<f64>,
    /// Clock for driving animations.
    pub(super) clock: Clock,
    /// Configurable properties of the layout as received from the parent layout.
    pub(super) base_options: Rc<Options>,
    /// Configurable properties of the layout.
    pub(super) options: Rc<Options>,
    /// Layout config overrides for this monitor.
    layout_config: Option<synoik_config::LayoutPart>,
}

#[derive(Debug)]
pub enum WorkspaceSwitch {
    Animation(Animation),
    Gesture(WorkspaceSwitchGesture),
}

#[derive(Debug)]
pub struct WorkspaceSwitchGesture {
    /// Index of the workspace where the gesture was started.
    center_idx: usize,
    /// Fractional workspace index where the gesture was started.
    ///
    /// Can differ from center_idx when starting a gesture in the middle between workspaces, for
    /// example by "catching" an animation.
    start_idx: f64,
    /// Current, fractional workspace index.
    pub(super) current_idx: f64,
    /// Animation for the extra offset to the current position.
    ///
    /// For example, if there's a workspace switch during a DnD scroll.
    animation: Option<Animation>,
    tracker: SwipeTracker,
    /// Whether the gesture is controlled by the touchpad.
    is_touchpad: bool,
    /// Whether the gesture is clamped to +-1 workspace around the center.
    is_clamped: bool,

    // If this gesture is for drag-and-drop scrolling, this is the last event's unadjusted
    // timestamp.
    dnd_last_event_time: Option<Duration>,
    // Time when the drag-and-drop scroll delta became non-zero, used for debouncing.
    //
    // If `None` then the scroll delta is currently zero.
    dnd_nonzero_start_time: Option<Duration>,
    // When the last GNOME-mode DnD edge snap switched workspaces; the next
    // snap waits out [`WORKSPACE_DND_EDGE_SNAP_GRACE`] from here.
    dnd_snap_last_switch: Option<Duration>,
    /// Where the strip has been over the last couple of exposures, oldest first. What the motion
    /// blur reads a finger-driven switch's speed off — the *strip's* travel, after clamping and
    /// rubber-banding, not the finger's.
    motion: VecDeque<MotionSample>,
}

/// One input event's effect on the strip, for [`WorkspaceSwitchGesture::travel_idx`].
#[derive(Debug, Clone, Copy)]
struct MotionSample {
    /// The input event's own timestamp: the finger's cadence, which a burst of events handled
    /// together does not flatten.
    event_time: Duration,
    /// The unadjusted clock when the event was handled — the frames' timebase, which event
    /// timestamps need not share.
    received: Duration,
    idx: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InsertPosition {
    NewColumn(usize),
    InColumn(usize, usize),
    Floating,
    /// Floating, but dropped on a screen edge: tile or maximize (GNOME).
    EdgeTile(EdgeTileTarget),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InsertWorkspace {
    Existing(WorkspaceId),
    NewAt(usize),
}

#[derive(Debug)]
pub(super) struct InsertHint {
    pub workspace: InsertWorkspace,
    pub position: InsertPosition,
    pub corner_radius: CornerRadius,
    /// Whether the hover is on the thumbnails strip (renders the strip's
    /// drop placeholder rather than the between-workspaces bar).
    pub via_strip: bool,
}

#[derive(Debug, Clone, Copy)]
struct InsertHintRenderLoc {
    workspace: InsertWorkspace,
    location: Point<f64, Logical>,
    /// The box the hint was sized to. Kept beside the location so the pair describes the
    /// drawn rect on its own — the element itself does not report its size, and nothing on
    /// the render path needs to ask (it draws from the element's own state).
    #[cfg(test)]
    size: Size<f64, Logical>,
}

#[derive(Debug)]
pub(super) enum OverviewProgress {
    Animation(Animation),
    Value(f64),
}

/// A workspace thumbnail being dragged along the overview strip.
///
/// **Divergence (approved 2026-07-28).** gnome-shell's thumbnails do not reorder — a drag
/// on that strip is only ever a *window* being moved to another workspace, which we keep.
/// This adds macOS Mission Control's other gesture on top: grab the thumbnail itself and
/// the workspaces reorder. The two never collide, because they are told apart by what the
/// press landed on.
#[derive(Debug, Clone, Copy)]
struct ThumbDrag {
    /// The workspace the drag picked up.
    from: usize,
    /// Where in the thumbnail the pointer grabbed it, so it doesn't jump on the
    /// first motion.
    grab_offset: f64,
    /// The pointer's current position, in view coordinates.
    pos: Point<f64, Logical>,
}

/// The strip closing the gap a dismissed workspace left behind.
///
/// The workspace is gone from the model the instant it is closed — nothing may keep a
/// removed workspace alive for an animation's sake, or every index in the layout is a lie
/// for 250ms. What is animated is only *where the survivors are drawn*: the row is laid out
/// twice, once at the old count and once at the new, and the thumbnails ease between the
/// two. A workspace vanishing with no motion reads as a glitch rather than as something
/// you did.
#[derive(Debug)]
struct CloseSlide {
    /// The index the closed workspace occupied, so the old row can be reconstructed.
    removed_idx: usize,
    /// Whether the active workspace was below it, i.e. whether the old row's focus index
    /// was one higher than the current one.
    active_was_below: bool,
    /// 0 = the row as it stood with the workspace still in it, 1 = closed up.
    anim: Animation,
}

/// The row catching up with a rearrangement, from where it was drawn to where it belongs.
///
/// Three things arm it, and they are the same event seen three ways — the row's contents
/// changed under a gesture that had been holding them still:
///
/// - a drop appended a workspace, so the slot that hung off the right end (`thumbnails::Phantom`)
///   is real and the run owes itself half a slot of recentring;
/// - a reorder drag crossed a neighbour, so that neighbour owes the slot it just gave up;
/// - a reorder drag ended, so the thumbnail the pointer was carrying owes its slot.
///
/// A snapshot of drawn positions rather than a re-lay of the old row (which is how
/// [`CloseSlide`] does it), because in none of those three can the old row be
/// reconstructed afterwards: the workspaces themselves have moved.
#[derive(Debug)]
struct RowSlide {
    /// Where each thumbnail was drawn when the row changed, indexed by its workspace's
    /// index *after* the change.
    from: Vec<f64>,
    /// 0 = that row, 1 = the row it is heading for.
    anim: Animation,
}

/// The row's scroll offset, held past a workspace activation made *on the strip itself*, so
/// the thumbnails do not slide out from under a pointer that is still working in them.
///
/// This is the picker's [`Workspace`](super::workspace::Workspace) close freeze applied to the
/// row: same problem, same 750ms, same two-stage hold. Activating a workspace recentres the row
/// on it ([`center_on_focus`]), and with more workspaces than the band holds that moves every
/// thumbnail — including the one the pointer is resting on, which the second click of "switch
/// there, then leave the overview there" is aimed at. Without the hold that second click lands
/// on whichever workspace the scroll brought under the pointer, and scrolls the row again.
///
/// **Divergence.** gnome-shell cannot have this: its row shrinks every thumbnail to fit
/// instead of scrolling, so there is nothing to hold still
/// (`docs/fork/dynamic-workspaces-divergence.md`).
#[derive(Debug)]
struct StripFreeze {
    /// The fractional workspace index the row was scrolled to when the freeze was taken —
    /// [`Monitor::workspace_render_idx`] from just before the activation. Frozen as the focus
    /// rather than as an offset so it survives everything else the row re-lays around: a
    /// reorder drag, a close slide, the phantom slot.
    focus: f64,
    /// `None` holds indefinitely — the pointer is in the row's band, where a thumbnail has to
    /// stay put for a second click. Like the picker's, it deliberately claims no animation: the
    /// hold lasts as long as the user leaves the pointer there, and pinning the frame loop for
    /// that would cost 60fps of an unchanging picture.
    ///
    /// `Some` releases when it is done, and *does* claim one, which is what guarantees a frame
    /// arrives to notice.
    hold: Option<Animation>,
    /// The user put the row here — a sideways scroll, or a drag parked at its edge — rather
    /// than a click leaving it where it was. Such a hold does not run out when the pointer
    /// leaves the band: the row stays where it was scrolled to until something activates a
    /// workspace, which recentres it the way any activation does.
    scrolled: bool,
}

/// The row's scroll in motion: easing towards where a sideways scroll asked for, and flinging on
/// after the fingers lift.
///
/// Applied a frame at a time, rather than each scroll event moving the row as it arrives: a
/// touchpad reports at about the display's rate, but not in step with it, so frames would get two
/// reports and then none, and the row would judder.
#[derive(Debug)]
struct StripKinetic {
    /// Pixels the input has scrolled that the row has not been moved by yet. Each frame takes
    /// its share, [`STRIP_SCROLL_SMOOTHING`] being the time constant.
    pending: f64,
    /// The fling after the fingers lifted — libadwaita's touchpad deceleration on the release
    /// speed, the same projection the swipe tracker uses — and how much of it has been applied.
    fling: Option<(Animation, f64)>,
    /// When the last frame took its share.
    last: Duration,
}

/// A drag hovering one of the row's interior gaps, waiting to be taken seriously.
///
/// Aiming at a gap while carrying a window across the row is mostly *passing through* it, and
/// the pill that marks a gap parts the row to make space — so opening it on the first frame
/// the pointer is inside makes the whole row shuffle under a drag that was only travelling.
/// Two stages instead: the gap gets a hairline immediately (which lays nothing out, see
/// [`thumbnails::Insert::Hairline`]), and only a pointer that stays in the *same* gap for
/// [`PLACEHOLDER_LINGER_MS`] promotes it to the pill.
///
/// **Divergence.** gnome-shell has no delay here — but it also never parts the row during a
/// drag (`docs/fork/dynamic-workspaces-divergence.md`); our pill does, so it has to be asked
/// for. Moving to a different gap re-arms from scratch, so sweeping across the row never
/// promotes anything.
#[derive(Debug)]
struct PlaceholderLinger {
    /// The insertion index the pointer is holding on. A change re-arms [`Self::hold`].
    idx: usize,
    /// Running: hairline. Done: pill. It claims a frame (see `Monitor::animation_causes`),
    /// which is what guarantees a parked pointer is noticed at all — nothing else about a
    /// still drag would draw the frame that promotes it.
    hold: Animation,
}

/// The row holding a slot open for a workspace that does not exist yet.
///
/// While the drag is in flight the reveal is **recomputed from the pointer every frame**
/// (see [`Monitor::phantom_for_drag`]) rather than animated: the user asked for the row to
/// open as the window approaches, so the drag *is* the timeline. The animation only appears
/// when the drag stops driving it — a drag that wanders off, or ends without making the
/// workspace real, has to ease the slot shut rather than snap it.
///
/// The reveal is measured against the row **at rest**, never against the row as drawn — see
/// [`Monitor::phantom_target`]. Two reasons it has to be, and they are the same reason: a
/// reveal read off the row it is itself moving is a feedback loop, and a row that shifts
/// under the pointer changes which drop the pointer is asking for. The row is therefore
/// held still for the whole drag and catches up afterwards, in one [`RowSlide`].
#[derive(Debug)]
struct PhantomSlot {
    /// The workspace index the slot stands in for.
    idx: usize,
    /// The reveal the drag last asked for, 0..=1.
    reveal: f64,
    /// Set once the drag stops driving it: eases [`Self::reveal`] back to 0.
    closing: Option<Animation>,
    /// The drag is over the slot itself — see [`thumbnails::Phantom::refused`].
    refused: bool,
}

impl PhantomSlot {
    /// The two stages gnome-shell runs in sequence — `collapse_fraction` to 0, then
    /// `slide_position` to 0 (`workspaceThumbnail.js:1144-1181`) — laid end to end over
    /// one driver, since ours is a continuous approach rather than two eases. The row
    /// makes room over the first half and the workspace materializes over the second.
    fn phantom(&self) -> thumbnails::Phantom {
        let t = match &self.closing {
            Some(anim) => anim.clamped_value().clamp(0., 1.),
            None => self.reveal,
        };
        thumbnails::Phantom {
            idx: self.idx,
            reveal: (t * 2.).min(1.),
            emerge: (t * 2. - 1.).max(0.),
            refused: self.refused && self.closing.is_none(),
        }
    }
}

/// The index an armed drag would drop at: how many of the *other* thumbnails the carried
/// one still sits after. Taken against the strip at rest, so the row parting out of the way
/// underneath cannot feed back into the answer and make the target oscillate.
///
/// A neighbour is passed once the carried thumbnail's **centre comes inside its box** — the
/// two are the same width, so that is exactly half overlap, which is the moment they read
/// as having crossed. Comparing the two centres instead (the obvious rule, and what this
/// did first) needs a whole slot of travel, because the carried centre starts a whole slot
/// away: by the time it fires the carried thumbnail is sitting squarely on top of the
/// neighbour and has been for a while, which reads as the row refusing to get out of the
/// way. Half a slot, and half overlap, is the same crossing seen from the rectangles rather
/// than from their midpoints.
fn thumb_drag_target(strip: &Strip, drag: ThumbDrag) -> usize {
    let width = strip.thumbs[drag.from].size.w;
    let center = drag.pos.x - drag.grab_offset + width / 2.;
    strip
        .thumbs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != drag.from)
        .filter(|(i, rect)| {
            if *i < drag.from {
                // To the left, and still ahead of the carried one until its centre
                // crosses this box's right edge.
                center >= rect.loc.x + rect.size.w
            } else {
                // To the right, and behind the carried one until its centre crosses this
                // box's left edge.
                center > rect.loc.x
            }
        })
        .count()
}

/// Where to put a newly added window.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum MonitorAddWindowTarget<'a, W: LayoutElement> {
    /// No particular preference.
    #[default]
    Auto,
    /// On this workspace.
    Workspace {
        /// Id of the target workspace.
        id: WorkspaceId,
        /// Override where the window will open as a new column.
        column_idx: Option<usize>,
    },
    /// Next to this existing window.
    NextTo(&'a W::Id),
}

impl<'a, W: LayoutElement> Copy for MonitorAddWindowTarget<'a, W> {}

impl<'a, W: LayoutElement> Clone for MonitorAddWindowTarget<'a, W> {
    fn clone(&self) -> Self {
        *self
    }
}

synoik_render_elements! {
    MonitorInnerRenderElement => {
        Workspace = CropRenderElement<WorkspaceRenderElement>,
        // The insert hint, and the thumbnail-strip rings clipped to their band.
        InsertHint = CropRenderElement<InsertHintRenderElement>,
        // Insert hint between workspaces, and the thumbnail-strip indicator.
        Ring = InsertHintRenderElement,
        Shadow = ShadowRenderElement,
        CroppedShadow = CropRenderElement<ShadowRenderElement>,
        SolidColor = SolidColorRenderElement,
        CroppedSolidColor = CropRenderElement<SolidColorRenderElement>,
        // The wallpaper in a workspace thumbnail.
        RoundedTexture = RoundedTextureRenderElement<VkTexture>,
        CroppedRoundedTexture = CropRenderElement<RoundedTextureRenderElement<VkTexture>>,
    }
}

pub type MonitorRenderElement =
    RelocateRenderElement<RescaleRenderElement<MonitorInnerRenderElement>>;

impl WorkspaceSwitch {
    pub fn current_idx(&self) -> f64 {
        match self {
            WorkspaceSwitch::Animation(anim) => anim.value(),
            WorkspaceSwitch::Gesture(gesture) => {
                gesture.current_idx + gesture.animation.as_ref().map_or(0., |anim| anim.value())
            }
        }
    }

    /// [`Self::current_idx`] as of `at` rather than now — the switch's position read off the
    /// animation curve at an arbitrary time, which is how a velocity is taken without depending on
    /// when frames happened to land.
    pub fn current_idx_at(&self, at: Duration) -> f64 {
        match self {
            WorkspaceSwitch::Animation(anim) => anim.value_at(at),
            WorkspaceSwitch::Gesture(gesture) => {
                gesture.current_idx
                    + gesture
                        .animation
                        .as_ref()
                        .map_or(0., |anim| anim.value_at(at))
            }
        }
    }

    pub fn target_idx(&self) -> f64 {
        match self {
            WorkspaceSwitch::Animation(anim) => anim.to(),
            WorkspaceSwitch::Gesture(gesture) => gesture.current_idx,
        }
    }

    pub fn offset(&mut self, delta: isize) {
        match self {
            WorkspaceSwitch::Animation(anim) => anim.offset(delta as f64),
            WorkspaceSwitch::Gesture(gesture) => {
                if delta >= 0 {
                    gesture.center_idx += delta as usize;
                } else {
                    gesture.center_idx -= (-delta) as usize;
                }
                gesture.start_idx += delta as f64;
                gesture.current_idx += delta as f64;
            }
        }
    }

    fn is_animation_ongoing(&self) -> bool {
        match self {
            WorkspaceSwitch::Animation(_) => true,
            // A DnD scroll with the pointer in the trigger zone
            // (dnd_nonzero_start_time) counts as ongoing: its delay and
            // snap-grace timers are evaluated frame by frame, so frames must
            // keep coming while the pointer sits still on the edge.
            WorkspaceSwitch::Gesture(gesture) => {
                gesture.animation.is_some() || gesture.dnd_nonzero_start_time.is_some()
            }
        }
    }
}

impl WorkspaceSwitchGesture {
    /// Record where an input event left the strip, dropping samples no exposure window can reach.
    ///
    /// The first event of a swipe also records where the strip stood before it, so the travel
    /// that event caused counts.
    fn record_motion(&mut self, event_time: Duration, received: Duration, idx_before: f64) {
        if self.motion.is_empty() {
            self.motion.push_back(MotionSample {
                event_time,
                received,
                idx: idx_before,
            });
        }
        self.motion.push_back(MotionSample {
            event_time,
            received,
            idx: self.current_idx,
        });
        let horizon = event_time.saturating_sub(MOTION_BLUR_EXPOSURE * 2);
        // Keep one sample at or before the horizon, so a window starting there can interpolate.
        while self.motion.len() > 2 && self.motion[1].event_time <= horizon {
            self.motion.pop_front();
        }
    }

    /// Where the strip was at event time `at`, interpolated between recorded samples; before the
    /// first sample it was where the swipe began.
    fn idx_at(&self, at: Duration) -> f64 {
        let Some(last) = self.motion.back() else {
            return self.current_idx;
        };
        if at >= last.event_time {
            return last.idx;
        }
        let mut later = last;
        for sample in self.motion.iter().rev().skip(1) {
            if sample.event_time <= at {
                let span = (later.event_time - sample.event_time).as_secs_f64();
                if span == 0. {
                    return later.idx;
                }
                let f = (at - sample.event_time).as_secs_f64() / span;
                return sample.idx + (later.idx - sample.idx) * f;
            }
            later = sample;
        }
        later.idx
    }

    /// How many workspaces the strip moved across the exposure ending at the latest input event,
    /// or nothing once no event has come for [`MOTION_BLUR_STALE`] of frame time `now`.
    ///
    /// The window ends at the *event*, not at `now`, because a frame's clock is pinned at its
    /// target presentation time, about a frame ahead of the input it shows: a window ending at
    /// `now` has slid past the latest event by the time the frame draws, and read a swipe at a
    /// steady 60 Hz of events as standing still. A reversal inside the window cancels against
    /// itself, which is what makes the smear follow the hand rather than its history.
    fn travel_idx(&self, now: Duration) -> f64 {
        let Some(last) = self.motion.back() else {
            return 0.;
        };
        if now.saturating_sub(last.received) > MOTION_BLUR_STALE {
            return 0.;
        }
        (last.idx - self.idx_at(last.event_time.saturating_sub(MOTION_BLUR_EXPOSURE))).abs()
    }

    fn min_max(&self, workspace_count: usize) -> (f64, f64) {
        if self.is_clamped {
            let min = self.center_idx.saturating_sub(1) as f64;
            let max = (self.center_idx + 1).min(workspace_count - 1) as f64;
            (min, max)
        } else {
            (0., (workspace_count - 1) as f64)
        }
    }

    fn animate_from(&mut self, from: f64, clock: Clock, config: synoik_config::Animation) {
        let current = self.animation.as_ref().map_or(0., Animation::value);
        self.animation = Some(Animation::new(clock, from + current, 0., 0., config));
    }
}

impl InsertWorkspace {
    fn existing_id(self) -> Option<WorkspaceId> {
        match self {
            InsertWorkspace::Existing(id) => Some(id),
            InsertWorkspace::NewAt(_) => None,
        }
    }
}

impl OverviewProgress {
    pub fn value(&self) -> f64 {
        match self {
            OverviewProgress::Animation(anim) => anim.value(),
            OverviewProgress::Value(v) => *v,
        }
    }

    pub fn clamped_value(&self) -> f64 {
        match self {
            OverviewProgress::Animation(anim) => anim.clamped_value(),
            OverviewProgress::Value(v) => *v,
        }
    }

    fn is_animation(&self) -> bool {
        matches!(self, OverviewProgress::Animation(_))
    }
}

impl From<&super::OverviewProgress> for OverviewProgress {
    fn from(value: &super::OverviewProgress) -> Self {
        match value {
            super::OverviewProgress::Animation(anim) => Self::Animation(anim.clone()),
            super::OverviewProgress::Gesture(gesture) => Self::Value(gesture.value()),
            super::OverviewProgress::Open => Self::Value(1.),
        }
    }
}

impl<W: LayoutElement> Monitor<W> {
    pub fn new(
        output: Output,
        mut workspaces: Vec<Workspace<W>>,
        ws_id_to_activate: Option<WorkspaceId>,
        clock: Clock,
        base_options: Rc<Options>,
        layout_config: Option<LayoutPart>,
    ) -> Self {
        let options =
            Rc::new(Options::clone(&base_options).with_merged_layout(layout_config.as_ref()));

        let scale = output.current_scale();
        let view_size = output_size(&output);
        let working_area = compute_working_area(&output, &options);

        // Prepare the workspaces: set output, empty last, at least MIN_NUM_WORKSPACES.
        let mut active_workspace_idx = 0;

        for (idx, ws) in workspaces.iter_mut().enumerate() {
            ws.set_output(Some(output.clone()));
            ws.update_config(options.clone());

            if ws_id_to_activate.is_some_and(|id| ws.id() == id) {
                active_workspace_idx = idx;
            }
        }

        // The trailing empty workspace, then gnome-shell's minimum on top of it, in that
        // order: a fresh monitor comes up showing two desktops
        // (`windowManager.js:267-276`).
        let new_workspace = || Workspace::new(output.clone(), clock.clone(), options.clone());
        if workspaces
            .last()
            .is_none_or(|ws: &Workspace<W>| ws.has_windows_or_name())
        {
            workspaces.push(new_workspace());
        }
        while workspaces.len() < MIN_NUM_WORKSPACES {
            workspaces.push(new_workspace());
        }

        let mut monitor = Self {
            output_name: output.name(),
            output,
            scale,
            view_size,
            working_area,
            workspaces,
            active_workspace_idx,
            previous_workspace_id: None,
            insert_hint: None,
            insert_hint_element: InsertHintElement::new(options.layout.insert_hint),
            active_shadow: Shadow::new(active_workspace_shadow_config(
                options.overview.workspace_shadow,
                view_size,
            )),
            thumb_placeholder: FocusRing::new(thumbnail_placeholder_config()),
            thumb_hairline: FocusRing::new(thumbnail_hairline_config()),
            thumb_placeholder_linger: None,
            thumb_drag: None,
            thumb_edge_scroll: None,
            thumb_scroll_tracker: None,
            thumb_kinetic: None,
            thumb_phantom: None,
            thumb_row_slide: None,
            thumb_close_slide: None,
            thumb_scroll_freeze: None,
            insert_hint_render_loc: None,
            overview_open: false,
            overview_progress: None,
            peek_progress: 0.,
            app_expose: None,
            app_expose_held: super::expose::HeldLayout::default(),
            app_expose_fades: Default::default(),
            app_grid_shown: false,
            app_grid_expand: None,
            app_grid_gesture: None,
            workspace_switch: None,
            workspace_switch_from_gesture: false,
            workspace_switch_flung: false,
            clock,
            base_options,
            options,
            layout_config,
        };

        // A strip is born with its ordinals true, like every other state it passes through. A
        // monitor built short grows its trailing empty here, and an unranked workspace sorts to
        // the top of its display's block the next time two displays share a strip.
        monitor.stamp_home_ordinals();
        monitor
    }

    /// The strip, detached: every workspace, in order, with no output.
    ///
    /// Which of them survive on another display and which are parked is
    /// [`Layout::remove_output`](super::Layout::remove_output)'s call, not this one's.
    pub fn into_workspaces(mut self) -> Vec<Workspace<W>> {
        // The last chance to read the strip this display had; after this they are just a list.
        self.stamp_home_ordinals();

        for ws in &mut self.workspaces {
            ws.set_output(None);
        }

        self.workspaces
    }

    pub fn workspaces_ref(&self) -> &[Workspace<W>] {
        &self.workspaces
    }

    pub fn output(&self) -> &Output {
        &self.output
    }

    pub fn output_name(&self) -> &String {
        &self.output_name
    }

    /// The active thumbnail's own shadow config — deliberately deeper than a workspace's, see
    /// [`active_workspace_shadow_config`].
    pub fn active_shadow_config(&self) -> &synoik_config::Shadow {
        self.active_shadow.config()
    }

    pub fn active_workspace_idx(&self) -> usize {
        self.active_workspace_idx
    }

    /// Number of workspaces on this monitor (including the trailing empty one). Drives the panel's
    /// workspace-dot indicator count (GNOME's `WorkspacesAdjustment.upper`).
    pub fn n_workspaces(&self) -> usize {
        self.workspaces.len()
    }

    pub fn active_workspace_ref(&self) -> &Workspace<W> {
        &self.workspaces[self.active_workspace_idx]
    }

    /// The workspace at this index on the monitor, which is also its index along the
    /// overview thumbnails strip.
    pub fn workspace_at(&self, idx: usize) -> Option<&Workspace<W>> {
        self.workspaces.get(idx)
    }

    pub fn find_named_workspace(&self, workspace_name: &str) -> Option<&Workspace<W>> {
        self.workspaces.iter().find(|ws| {
            ws.name
                .as_ref()
                .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
        })
    }

    pub fn find_named_workspace_index(&self, workspace_name: &str) -> Option<usize> {
        self.workspaces.iter().position(|ws| {
            ws.name
                .as_ref()
                .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
        })
    }

    pub fn active_workspace(&mut self) -> &mut Workspace<W> {
        &mut self.workspaces[self.active_workspace_idx]
    }

    pub fn windows(&self) -> impl Iterator<Item = &W> {
        self.workspaces.iter().flat_map(|ws| ws.windows())
    }

    pub fn has_window(&self, window: &W::Id) -> bool {
        self.windows().any(|win| win.id() == window)
    }

    pub fn add_workspace_at(&mut self, idx: usize) {
        let ws = Workspace::new(
            self.output.clone(),
            self.clock.clone(),
            self.options.clone(),
        );

        self.workspaces.insert(idx, ws);
        if idx <= self.active_workspace_idx {
            self.active_workspace_idx += 1;
        }

        if let Some(switch) = &mut self.workspace_switch {
            if idx as f64 <= switch.target_idx() {
                switch.offset(1);
            }
        }

        // Every insertion funnels through here, and a workspace with no rank sorts to the top of
        // its display's block the next time two displays share a strip. `clean_up_workspaces` also
        // stamps, but not every caller goes through it — the trailing empty a window landing on
        // the last desktop grows is added straight from here.
        self.stamp_home_ordinals();
    }

    pub fn add_workspace_top(&mut self) {
        self.add_workspace_at(0);
    }

    pub fn add_workspace_bottom(&mut self) {
        self.add_workspace_at(self.workspaces.len());
    }

    /// Grows the strip until `idx` exists, and returns that workspace.
    ///
    /// Session restore's one caller. Restoring a set of windows must not depend on the order the
    /// client happens to ask in, and clamping a missing index to the last workspace made it
    /// depend on exactly that: three windows saved on desktops 0/1/2 restored correctly in
    /// ascending order — each landing on the trailing empty grew the strip in time for the next —
    /// and collapsed two of them onto one desktop in any other order.
    ///
    /// **Divergence from mutter (approved 2026-08-08).** It appends a *single* workspace
    /// (`meta_window_change_workspace_by_index(.., append = TRUE)`, `window.c:5557-5565`), which
    /// is order-independent for a contiguous set but lands a sparse index on the wrong desktop.
    /// Growing to the index restores what was actually saved. That is a cheaper trade here than
    /// upstream because this fork does not reap empty workspaces
    /// (`docs/fork/dynamic-workspaces-divergence.md`), so an empty desktop in the middle of the
    /// strip is already a legal, first-class state rather than something the reaper would fight.
    ///
    /// Past [`MAX_NUM_WORKSPACES`] the index is clamped instead: growth is driven by a number
    /// read off disk, and a corrupt record must not be able to inflate the strip without bound.
    ///
    /// How many workspaces on this strip are this display's own — the size of its block.
    pub(super) fn own_workspace_count(&self) -> usize {
        self.workspaces
            .iter()
            .filter(|ws| ws.original_output.matches_output(&self.output))
            .count()
    }

    /// One past this display's last own workspace: where its block ends, and so where growing it
    /// inserts. Blocks are contiguous, so that position is still inside the block.
    pub(super) fn own_block_end(&self) -> usize {
        self.workspaces
            .iter()
            .rposition(|ws| ws.original_output.matches_output(&self.output))
            .map_or(self.workspaces.len(), |idx| idx + 1)
    }

    /// Where this display's `idx`-th own workspace sits in the strip.
    pub(super) fn own_block_position(&self, idx: usize) -> Option<usize> {
        self.workspaces
            .iter()
            .enumerate()
            .filter(|(_, ws)| ws.original_output.matches_output(&self.output))
            .map(|(pos, _)| pos)
            .nth(idx)
    }

    pub fn activate_workspace(&mut self, idx: usize) {
        self.activate_workspace_with_anim_config(idx, None);
    }

    pub fn activate_workspace_with_anim_config(
        &mut self,
        idx: usize,
        config: Option<synoik_config::Animation>,
    ) {
        // Any other route to a workspace — a key, the wheel, a DnD edge scroll — is the user
        // asking the row to move, so it lets go of a hold the strip took and eases the row to
        // where the new active workspace puts it.
        self.release_strip_freeze();
        self.activate_workspace_inner(idx, config);
    }

    /// Activate the workspace a click on its own thumbnail picked, holding the row's scroll
    /// still afterwards — see [`StripFreeze`].
    pub fn activate_workspace_from_strip(&mut self, idx: usize) {
        // Before the activation: this is the scroll that is on screen, and the one the pointer
        // aimed at. A second click inside the hold shares the freeze and only re-arms it, the
        // way a second removal shares the picker's — the focus already held is where the row
        // *is*, a fresh one would be where it was going.
        let focus = self.workspace_render_idx();
        self.activate_workspace_inner(idx, None);
        match &mut self.thumb_scroll_freeze {
            Some(freeze) => {
                freeze.hold = None;
                // From here on it is a click's hold: the row stays put under the pointer, and
                // recentres on the new workspace once the pointer leaves.
                freeze.scrolled = false;
            }
            None => {
                self.thumb_scroll_freeze = Some(StripFreeze {
                    focus,
                    hold: None,
                    scrolled: false,
                })
            }
        }
    }

    fn activate_workspace_inner(
        &mut self,
        mut idx: usize,
        config: Option<synoik_config::Animation>,
    ) {
        // The sticky windows come along, and they move before anything else does: the carry reads
        // the *outgoing* workspace's active window to decide whether the focus travels with them.
        // Moving a window out can cull the workspace it left, so the target is re-found by id.
        let mut keep_focus = None;
        if idx != self.active_workspace_idx {
            let target_id = self.workspaces[idx].id();
            keep_focus = self.carry_sticky_to(target_id);
            let Some(found) = self.workspaces.iter().position(|ws| ws.id() == target_id) else {
                return;
            };
            idx = found;
        }

        // FIXME: also compute and use current velocity.
        let current_idx = self.workspace_render_idx();

        if self.active_workspace_idx != idx {
            self.previous_workspace_id = Some(self.workspaces[self.active_workspace_idx].id());
        }

        let prev_active_idx = self.active_workspace_idx;
        self.active_workspace_idx = idx;

        // A sticky window that had the focus keeps it. Activating it on its new workspace rather
        // than through `activate_workspace` avoids re-entering this function.
        if let Some(id) = keep_focus {
            self.workspaces[idx].activate_window(&id);
        }

        let config = config.unwrap_or(self.options.animations.workspace_switch.0);

        match &mut self.workspace_switch {
            // During a DnD scroll, we want to visually animate even if idx matches the active idx.
            Some(WorkspaceSwitch::Gesture(gesture)) if gesture.dnd_last_event_time.is_some() => {
                gesture.center_idx = idx;

                // Adjust start_idx to make current_idx point at idx.
                let current_pos = gesture.current_idx - gesture.start_idx;
                gesture.start_idx = idx as f64 - current_pos;
                let prev_current_idx = gesture.current_idx;
                gesture.current_idx = idx as f64;

                let current_idx_delta = gesture.current_idx - prev_current_idx;
                gesture.animate_from(-current_idx_delta, self.clock.clone(), config);
            }
            _ => {
                // Don't animate if nothing changed.
                if prev_active_idx == idx {
                    return;
                }

                self.workspace_switch = Some(WorkspaceSwitch::Animation(Animation::new(
                    self.clock.clone(),
                    current_idx,
                    idx as f64,
                    0.,
                    config,
                )));
                self.workspace_switch_from_gesture = false;
                self.workspace_switch_flung = false;
            }
        }
    }

    /// Move every sticky window onto the workspace with `target_id`. Returns the one that had
    /// the focus, if a carried window did — see `docs/fork/window-menu-port.md`.
    fn carry_sticky_to(&mut self, target_id: WorkspaceId) -> Option<W::Id> {
        let was_active = self.active_window().map(|win| win.id().clone());
        let carried: Vec<W::Id> = self
            .workspaces
            .iter()
            .filter(|ws| ws.id() != target_id)
            .flat_map(|ws| ws.sticky_window_ids())
            .collect();

        let mut keep_focus = None;
        for id in carried {
            if Some(&id) == was_active.as_ref() {
                keep_focus = Some(id.clone());
            }
            let Some(idx) = self.workspaces.iter().position(|ws| ws.id() == target_id) else {
                break;
            };
            self.move_to_workspace(Some(&id), idx, ActivateWindow::No);
        }
        keep_focus
    }

    /// Set or clear Always on Visible Workspace. Unsticking sends the window — and whatever rode
    /// along with it — back to the workspace it was stuck on, which is mutter's behavior and can
    /// take it out of the current view (`window_unstick_impl`, `window.c:5288-5299`).
    pub fn set_window_sticky(&mut self, window: &W::Id, sticky: bool) -> bool {
        let Some(ws_idx) = self
            .workspaces
            .iter()
            .position(|ws| ws.holds_window(window))
        else {
            return false;
        };

        if sticky {
            return self.workspaces[ws_idx].set_sticky(window, true);
        }

        let home = self.workspaces[ws_idx].sticky_home(window);
        let before = self.workspaces[ws_idx].sticky_window_ids();
        if !self.workspaces[ws_idx].set_sticky(window, false) {
            return false;
        }
        // Whatever stopped being sticky is what goes home: the window, and the dialogs that were
        // only sticky because of it.
        let after = self.workspaces[ws_idx].sticky_window_ids();
        let leaving: Vec<W::Id> = before
            .into_iter()
            .filter(|id| !after.contains(id))
            .collect();

        let Some(home) = home else {
            return true;
        };
        for id in leaving {
            let Some(idx) = self.workspaces.iter().position(|ws| ws.id() == home) else {
                break;
            };
            if idx == ws_idx {
                break;
            }
            self.move_to_workspace(Some(&id), idx, ActivateWindow::No);
        }
        true
    }

    pub(super) fn resolve_add_window_target<'a>(
        &mut self,
        target: MonitorAddWindowTarget<'a, W>,
    ) -> (usize, WorkspaceAddWindowTarget<'a, W>) {
        match target {
            MonitorAddWindowTarget::Auto => {
                (self.active_workspace_idx, WorkspaceAddWindowTarget::Auto)
            }
            MonitorAddWindowTarget::Workspace { id, column_idx } => {
                let idx = self.workspaces.iter().position(|ws| ws.id() == id).unwrap();
                let target = if let Some(column_idx) = column_idx {
                    WorkspaceAddWindowTarget::NewColumnAt(column_idx)
                } else {
                    WorkspaceAddWindowTarget::Auto
                };
                (idx, target)
            }
            MonitorAddWindowTarget::NextTo(win_id) => {
                let idx = self
                    .workspaces
                    .iter_mut()
                    .position(|ws| ws.has_window(win_id))
                    .unwrap();
                (idx, WorkspaceAddWindowTarget::NextTo(win_id))
            }
        }
    }

    pub fn add_window(
        &mut self,
        window: W,
        target: MonitorAddWindowTarget<W>,
        activate: ActivateWindow,
        width: ColumnWidth,
        is_full_width: bool,
        is_floating: bool,
    ) {
        // Currently, everything a workspace sets on a Tile is the same across all workspaces of a
        // monitor. So we can use any workspace, not necessarily the exact target workspace.
        let tile = self.workspaces[0].make_tile(window);

        self.add_tile(
            tile,
            target,
            activate,
            true,
            width,
            is_full_width,
            is_floating,
        );
    }

    pub fn add_column(&mut self, workspace_idx: usize, column: Column<W>, activate: bool) {
        let workspace = &mut self.workspaces[workspace_idx];

        workspace.add_column(column, activate);

        // After adding a new window, workspace becomes this output's own.
        if workspace.name().is_none() {
            workspace.adopt_home(&self.output);
        }

        if workspace_idx == self.workspaces.len() - 1 {
            self.add_workspace_bottom();
        }
        if activate {
            self.activate_workspace(workspace_idx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_tile(
        &mut self,
        tile: Tile<W>,
        target: MonitorAddWindowTarget<W>,
        activate: ActivateWindow,
        // FIXME: Refactor ActivateWindow enum to make this better.
        allow_to_activate_workspace: bool,
        width: ColumnWidth,
        is_full_width: bool,
        is_floating: bool,
    ) {
        let (workspace_idx, target) = self.resolve_add_window_target(target);

        let workspace = &mut self.workspaces[workspace_idx];

        workspace.add_tile(tile, target, activate, width, is_full_width, is_floating);

        // After adding a new window, workspace becomes this output's own.
        if workspace.name().is_none() {
            workspace.adopt_home(&self.output);
        }

        if workspace_idx == self.workspaces.len() - 1 {
            // Insert a new empty workspace.
            self.add_workspace_bottom();
        }

        if allow_to_activate_workspace && activate.map_smart(|| false) {
            self.activate_workspace(workspace_idx);
        }
    }

    pub fn add_tile_to_column(
        &mut self,
        workspace_idx: usize,
        column_idx: usize,
        tile_idx: Option<usize>,
        tile: Tile<W>,
        activate: bool,
        // FIXME: Refactor ActivateWindow enum to make this better.
        allow_to_activate_workspace: bool,
    ) {
        let workspace = &mut self.workspaces[workspace_idx];

        workspace.add_tile_to_column(column_idx, tile_idx, tile, activate);

        // After adding a new window, workspace becomes this output's own.
        if workspace.name().is_none() {
            workspace.adopt_home(&self.output);
        }

        // Since we're adding window to an existing column, the workspace isn't empty, and
        // therefore cannot be the last one, so we never need to insert a new empty workspace.

        if allow_to_activate_workspace && activate {
            self.activate_workspace(workspace_idx);
        }
    }

    /// Restores the workspace-list invariants: the last workspace is empty and unnamed,
    /// and there are at least [`MIN_NUM_WORKSPACES`] of them.
    ///
    /// **Divergence (approved 2026-08-03).** gnome-shell's `_checkWorkspaces`
    /// (`js/ui/windowManager.js:278-291`) also *reaps* every empty non-active workspace
    /// but the last, so emptying a desktop makes it vanish under you. We keep empties
    /// around and let you dismiss them by hand, macOS-style — see
    /// [`Self::workspace_is_closable`] and `docs/fork/dynamic-workspaces-divergence.md`.
    /// Everything the reaper *maintained* still holds; only the reaping is gone.
    pub fn clean_up_workspaces(&mut self) {
        assert!(self.workspace_switch.is_none());

        // "If we don't have an empty workspace at the end, add one", then "enforce minimum
        // number of workspaces" (`windowManager.js:267-276`).
        if self
            .workspaces
            .last()
            .is_none_or(|ws| ws.has_windows_or_name())
        {
            self.add_workspace_bottom();
        }
        while self.workspaces.len() < MIN_NUM_WORKSPACES {
            self.add_workspace_bottom();
        }

        // Every reorder, insertion and removal funnels through here, which makes it the one place
        // the home ordinals can be kept true without enumerating them.
        self.stamp_home_ordinals();
    }

    /// Every closable workspace's close-button rect, in view coordinates — the strip's
    /// hover chrome and the hit test read the same list, so a button you can see is a
    /// button you can press. See [`Self::workspace_is_closable`].
    ///
    /// At rest (the only time this is asked: the buttons are hover-driven and the pointer
    /// is not aiming at anything mid-slide), so no slide offset is applied.
    pub fn thumbnail_close_rects(&self) -> Vec<(WorkspaceId, Rectangle<f64, Logical>)> {
        let Some(strip) = self.thumbnail_strip() else {
            return Vec::new();
        };
        let ramp = overview_layout::chrome_ramp(self.view_size);
        let slide = self.strip_slide(&strip);
        zip(&self.workspaces, &strip.thumbs)
            .enumerate()
            .filter(|(idx, _)| self.workspace_is_closable(*idx))
            .map(|(idx, (ws, slot))| {
                let thumb = thumbnail_drawn_rect(
                    *slot,
                    self.strip_render_scale(idx),
                    slide,
                    self.scale.fractional_scale(),
                );
                (ws.id(), thumbnails::close_rect(thumb, ramp))
            })
            .collect()
    }

    /// Every named workspace's thumbnail and the name to draw on it, in strip order.
    ///
    /// Unnamed workspaces are absent rather than labelled with their index: a workspace has no
    /// default name (`Workspace::name` is `None` until something sets one), and inventing one for
    /// the strip would put a label on every thumbnail to say what its position already says.
    pub fn thumbnail_names(&self) -> Vec<(WorkspaceId, Rectangle<f64, Logical>, String)> {
        let Some(strip) = self.thumbnail_strip() else {
            return Vec::new();
        };
        let slide = self.strip_slide(&strip);
        zip(&self.workspaces, &strip.thumbs)
            .enumerate()
            .filter_map(|(idx, (ws, slot))| {
                let name = ws.name.clone()?;
                let thumb = thumbnail_drawn_rect(
                    *slot,
                    self.strip_render_scale(idx),
                    slide,
                    self.scale.fractional_scale(),
                );
                Some((ws.id(), thumb, name))
            })
            .collect()
    }

    /// Where a particular workspace's thumbnail is drawn, named or not — what the name entry
    /// needs, since a workspace being *given* a name has no label to find it by.
    pub fn thumbnail_rect_for(&self, id: WorkspaceId) -> Option<Rectangle<f64, Logical>> {
        let strip = self.thumbnail_strip()?;
        let idx = self.workspaces.iter().position(|ws| ws.id() == id)?;
        let slot = strip.thumbs.get(idx)?;
        Some(thumbnail_drawn_rect(
            *slot,
            self.strip_render_scale(idx),
            self.strip_slide(&strip),
            self.scale.fractional_scale(),
        ))
    }

    /// The workspace whose thumbnail close button is under the position.
    pub fn thumbnail_close_under(&self, pos: Point<f64, Logical>) -> Option<WorkspaceId> {
        // Clipped to the band like everything else the strip draws: a button scrolled out
        // of the band is not drawn, so it is not there to aim at either.
        let strip = self.thumbnail_strip()?;
        if !strip.band.contains(pos) {
            return None;
        }
        self.thumbnail_close_rects()
            .into_iter()
            .find(|(_, rect)| rect.contains(pos))
            .map(|(id, _)| id)
    }

    /// Closes the workspace with this id, if it is closable. Returns whether it went.
    ///
    /// The remaining workspaces slide up into the gap: `move_workspace_to_idx`-style
    /// reordering is what the strip already animates, and a workspace vanishing with no
    /// motion reads as a glitch rather than as something you did.
    pub fn close_workspace(&mut self, id: WorkspaceId) -> bool {
        let Some(idx) = self.workspaces.iter().position(|ws| ws.id() == id) else {
            return false;
        };
        if !self.workspace_is_closable(idx) {
            return false;
        }

        // A switch in flight indexes workspaces by position, so it cannot survive one
        // being spliced out from under it.
        self.workspace_switch = None;
        self.workspaces.remove(idx);
        let active_was_below = self.active_workspace_idx > idx;
        if active_was_below {
            self.active_workspace_idx -= 1;
        }
        self.clean_up_workspaces();

        // gnome-shell's own strip transitions run on `SIDE_CONTROLS_ANIMATION_TIME`
        // (250ms, EASE_OUT_QUAD, `overviewControls.js:360-366`) — a fixed duration, not the
        // configurable overview open/close one. Only whether animations run at all is
        // inherited from the config.
        let config = synoik_config::Animation {
            off: self.options.animations.overview_open_close.0.off,
            kind: synoik_config::animations::Kind::Easing(
                synoik_config::animations::EasingParams {
                    duration_ms: 250,
                    curve: synoik_config::animations::Curve::EaseOutQuad,
                },
            ),
        };
        self.thumb_close_slide = Some(CloseSlide {
            removed_idx: idx,
            active_was_below,
            anim: Animation::new(self.clock.clone(), 0., 1., 0., config),
        });
        true
    }

    /// How many workspaces this monitor has, never fewer than [`MIN_NUM_WORKSPACES`].
    pub fn workspace_count(&self) -> usize {
        self.workspaces.len()
    }

    /// Whether this workspace may be closed from its thumbnail: it has to be windowless, it
    /// can't be the trailing empty one — closing that would just re-append it — and closing it
    /// can't take us below [`MIN_NUM_WORKSPACES`].
    ///
    /// A *named* workspace is closable, and closing it is how a user is rid of one: a name now
    /// outlives the session (`docs/fork/multi-display.md` §6), so without this the only way to
    /// drop a workspace that persists across reboots would be to clear its name first and close
    /// it second. Closing is deliberate enough on its own — it is a menu row, or a button that
    /// appears on hover.
    pub fn workspace_is_closable(&self, idx: usize) -> bool {
        idx + 1 < self.workspaces.len()
            && self.workspaces.len() > MIN_NUM_WORKSPACES
            && !self.workspaces[idx].has_windows()
    }

    pub fn unname_workspace(&mut self, id: WorkspaceId) -> bool {
        let Some(ws) = self.workspaces.iter_mut().find(|ws| ws.id() == id) else {
            return false;
        };

        ws.unname();

        if self.workspace_switch.is_none() {
            self.clean_up_workspaces();
        }

        true
    }

    pub fn remove_workspace_by_idx(&mut self, idx: usize) -> Workspace<W> {
        if idx == self.workspaces.len() - 1 {
            self.add_workspace_bottom();
        }

        let mut ws = self.workspaces.remove(idx);
        ws.set_output(None);

        // For monitor current workspace removal, we focus previous rather than next (<= rather
        // than <). This is different from columns and tiles, but it lets move-workspace-to-monitor
        // back and forth to preserve position.
        if idx <= self.active_workspace_idx && self.active_workspace_idx > 0 {
            self.active_workspace_idx -= 1;
        }

        self.workspace_switch = None;
        self.clean_up_workspaces();

        ws
    }

    pub fn insert_workspace(&mut self, mut ws: Workspace<W>, mut idx: usize, activate: bool) {
        ws.set_output(Some(self.output.clone()));
        ws.update_config(self.options.clone());

        // Don't insert past the last empty workspace.
        if idx == self.workspaces.len() {
            idx -= 1;
        }

        self.workspaces.insert(idx, ws);

        if idx <= self.active_workspace_idx {
            self.active_workspace_idx += 1;
        }

        if activate {
            self.workspace_switch = None;
            self.activate_workspace(idx);
        }

        self.workspace_switch = None;
        self.clean_up_workspaces();
    }

    pub fn append_workspaces(&mut self, mut workspaces: Vec<Workspace<W>>) {
        if workspaces.is_empty() {
            return;
        }

        for ws in &mut workspaces {
            ws.set_output(Some(self.output.clone()));
            ws.update_config(self.options.clone());
        }

        let empty_was_focused = self.active_workspace_idx == self.workspaces.len() - 1;

        // Push the workspaces from the removed monitor in the end, right before the
        // last, empty, workspace.
        let empty = self.workspaces.remove(self.workspaces.len() - 1);
        self.workspaces.extend(workspaces);
        self.workspaces.push(empty);

        // If the empty workspace was focused on the primary monitor, keep it focused.
        if empty_was_focused {
            self.active_workspace_idx = self.workspaces.len() - 1;
        }

        // FIXME: if we're adding workspaces to currently invisible positions
        // (outside the workspace switch), we don't need to cancel it.
        self.workspace_switch = None;
        self.clean_up_workspaces();
    }

    pub fn move_down_or_to_workspace_down(&mut self) {
        if !self.active_workspace().move_down() {
            self.move_to_workspace_down(true);
        }
    }

    pub fn move_up_or_to_workspace_up(&mut self) {
        if !self.active_workspace().move_up() {
            self.move_to_workspace_up(true);
        }
    }

    pub fn focus_window_or_workspace_down(&mut self) {
        if !self.active_workspace().focus_down() {
            self.switch_workspace_down();
        }
    }

    pub fn focus_window_or_workspace_up(&mut self) {
        if !self.active_workspace().focus_up() {
            self.switch_workspace_up();
        }
    }

    pub fn move_to_workspace_up(&mut self, focus: bool) {
        let source_workspace_idx = self.active_workspace_idx;

        let new_idx = source_workspace_idx.saturating_sub(1);
        if new_idx == source_workspace_idx {
            return;
        }
        let new_id = self.workspaces[new_idx].id();

        // A window leaving holds the source picker still, exactly as a close does: gnome-shell
        // reaches `_doRemoveWindow` through `_windowRemoved` here too (`workspace.js:1260-1262`).
        // Only when there is something to remove — a freeze armed over a no-op would hold the
        // picker for 750ms and then ease nothing.
        let freeze = self.picker_showing();
        let workspace = &mut self.workspaces[source_workspace_idx];
        if freeze && workspace.has_windows() {
            workspace.freeze_expose_for_close();
        }
        let Some(removed) = workspace.remove_active_tile(Transaction::new()) else {
            return;
        };

        let activate = if focus {
            ActivateWindow::Yes
        } else {
            ActivateWindow::Smart
        };

        self.add_tile(
            removed.tile,
            MonitorAddWindowTarget::Workspace {
                id: new_id,
                column_idx: None,
            },
            activate,
            true,
            removed.width,
            removed.is_full_width,
            removed.is_floating,
        );
    }

    pub fn move_to_workspace_down(&mut self, focus: bool) {
        let source_workspace_idx = self.active_workspace_idx;

        let new_idx = min(source_workspace_idx + 1, self.workspaces.len() - 1);
        if new_idx == source_workspace_idx {
            return;
        }
        let new_id = self.workspaces[new_idx].id();

        // A window leaving holds the source picker still, exactly as a close does: gnome-shell
        // reaches `_doRemoveWindow` through `_windowRemoved` here too (`workspace.js:1260-1262`).
        // Only when there is something to remove — a freeze armed over a no-op would hold the
        // picker for 750ms and then ease nothing.
        let freeze = self.picker_showing();
        let workspace = &mut self.workspaces[source_workspace_idx];
        if freeze && workspace.has_windows() {
            workspace.freeze_expose_for_close();
        }
        let Some(removed) = workspace.remove_active_tile(Transaction::new()) else {
            return;
        };

        let activate = if focus {
            ActivateWindow::Yes
        } else {
            ActivateWindow::Smart
        };

        self.add_tile(
            removed.tile,
            MonitorAddWindowTarget::Workspace {
                id: new_id,
                column_idx: None,
            },
            activate,
            true,
            removed.width,
            removed.is_full_width,
            removed.is_floating,
        );
    }

    pub fn move_to_workspace(
        &mut self,
        window: Option<&W::Id>,
        idx: usize,
        activate: ActivateWindow,
    ) {
        let source_workspace_idx = if let Some(window) = window {
            self.workspaces
                .iter()
                .position(|ws| ws.has_window(window))
                .unwrap()
        } else {
            self.active_workspace_idx
        };

        let new_idx = min(idx, self.workspaces.len() - 1);
        if new_idx == source_workspace_idx {
            return;
        }
        let new_id = self.workspaces[new_idx].id();

        let activate = activate.map_smart(|| {
            window.is_none_or(|win| self.active_window().map(|win| win.id()) == Some(win))
        });

        // See `move_to_workspace_up`.
        let freeze = self.picker_showing();
        let workspace = &mut self.workspaces[source_workspace_idx];
        if freeze && workspace.has_windows() {
            workspace.freeze_expose_for_close();
        }
        let transaction = Transaction::new();
        let removed = if let Some(window) = window {
            workspace.remove_tile(window, transaction)
        } else if let Some(removed) = workspace.remove_active_tile(transaction) {
            removed
        } else {
            return;
        };

        self.add_tile(
            removed.tile,
            MonitorAddWindowTarget::Workspace {
                id: new_id,
                column_idx: None,
            },
            if activate {
                ActivateWindow::Yes
            } else {
                ActivateWindow::No
            },
            true,
            removed.width,
            removed.is_full_width,
            removed.is_floating,
        );

        if self.workspace_switch.is_none() {
            self.clean_up_workspaces();
        }
    }

    pub fn move_column_to_workspace_up(&mut self, activate: bool) {
        let source_workspace_idx = self.active_workspace_idx;

        let new_idx = source_workspace_idx.saturating_sub(1);
        if new_idx == source_workspace_idx {
            return;
        }

        let freeze = self.picker_showing();
        let workspace = &mut self.workspaces[source_workspace_idx];
        if workspace.floating_is_active() {
            self.move_to_workspace_up(activate);
            return;
        }

        // See `move_to_workspace_up`.
        if freeze && workspace.has_windows() {
            workspace.freeze_expose_for_close();
        }
        let Some(column) = workspace.remove_active_column() else {
            return;
        };

        self.add_column(new_idx, column, activate);
    }

    pub fn move_column_to_workspace_down(&mut self, activate: bool) {
        let source_workspace_idx = self.active_workspace_idx;

        let new_idx = min(source_workspace_idx + 1, self.workspaces.len() - 1);
        if new_idx == source_workspace_idx {
            return;
        }

        let freeze = self.picker_showing();
        let workspace = &mut self.workspaces[source_workspace_idx];
        if workspace.floating_is_active() {
            self.move_to_workspace_down(activate);
            return;
        }

        // See `move_to_workspace_up`.
        if freeze && workspace.has_windows() {
            workspace.freeze_expose_for_close();
        }
        let Some(column) = workspace.remove_active_column() else {
            return;
        };

        self.add_column(new_idx, column, activate);
    }

    pub fn move_column_to_workspace(&mut self, idx: usize, activate: bool) {
        let source_workspace_idx = self.active_workspace_idx;

        let new_idx = min(idx, self.workspaces.len() - 1);
        if new_idx == source_workspace_idx {
            return;
        }

        let freeze = self.picker_showing();
        let workspace = &mut self.workspaces[source_workspace_idx];
        if workspace.floating_is_active() {
            let activate = if activate {
                ActivateWindow::Smart
            } else {
                ActivateWindow::No
            };
            self.move_to_workspace(None, idx, activate);
            return;
        }

        // See `move_to_workspace_up`.
        if freeze && workspace.has_windows() {
            workspace.freeze_expose_for_close();
        }
        let Some(column) = workspace.remove_active_column() else {
            return;
        };

        self.add_column(new_idx, column, activate);
    }

    pub fn switch_workspace_up(&mut self) {
        let new_idx = match &self.workspace_switch {
            // During a DnD scroll, select the prev apparent workspace.
            Some(WorkspaceSwitch::Gesture(gesture)) if gesture.dnd_last_event_time.is_some() => {
                let current = gesture.current_idx;
                let new = current.ceil() - 1.;
                new.clamp(0., (self.workspaces.len() - 1) as f64) as usize
            }
            _ => self.active_workspace_idx.saturating_sub(1),
        };

        self.activate_workspace(new_idx);
    }

    pub fn switch_workspace_down(&mut self) {
        let new_idx = match &self.workspace_switch {
            // During a DnD scroll, select the next apparent workspace.
            Some(WorkspaceSwitch::Gesture(gesture)) if gesture.dnd_last_event_time.is_some() => {
                let current = gesture.current_idx;
                let new = current.floor() + 1.;
                new.clamp(0., (self.workspaces.len() - 1) as f64) as usize
            }
            _ => min(self.active_workspace_idx + 1, self.workspaces.len() - 1),
        };

        self.activate_workspace(new_idx);
    }

    fn previous_workspace_idx(&self) -> Option<usize> {
        let id = self.previous_workspace_id?;
        self.workspaces.iter().position(|w| w.id() == id)
    }

    pub fn switch_workspace(&mut self, idx: usize) {
        self.activate_workspace(min(idx, self.workspaces.len() - 1));
    }

    /// The same, for a click on the workspace's own thumbnail — see [`StripFreeze`].
    pub fn switch_workspace_from_strip(&mut self, idx: usize) {
        self.activate_workspace_from_strip(min(idx, self.workspaces.len() - 1));
    }

    pub fn switch_workspace_auto_back_and_forth(&mut self, idx: usize) {
        let idx = min(idx, self.workspaces.len() - 1);

        if idx == self.active_workspace_idx {
            if let Some(prev_idx) = self.previous_workspace_idx() {
                self.switch_workspace(prev_idx);
            }
        } else {
            self.switch_workspace(idx);
        }
    }

    pub fn switch_workspace_previous(&mut self) {
        if let Some(idx) = self.previous_workspace_idx() {
            self.switch_workspace(idx);
        }
    }

    pub fn active_window(&self) -> Option<&W> {
        self.active_workspace_ref().active_window()
    }

    pub fn advance_animations(&mut self) {
        self.advance_strip_kinetic();
        match &mut self.workspace_switch {
            Some(WorkspaceSwitch::Animation(anim)) => {
                if anim.is_done() {
                    self.workspace_switch = None;
                    self.clean_up_workspaces();
                }
            }
            Some(WorkspaceSwitch::Gesture(gesture)) => {
                // Make sure the last event time doesn't go too much out of date (for
                // monitors not under cursor), causing sudden jumps.
                //
                // This happens after any dnd_scroll_gesture_scroll() calls (in
                // Layout::advance_animations()), so it doesn't mess up the time delta there.
                if let Some(last_time) = &mut gesture.dnd_last_event_time {
                    let now = self.clock.now_unadjusted();
                    if *last_time != now {
                        *last_time = now;

                        // If last_time was already == now, then dnd_scroll_gesture_scroll() must've
                        // updated the gesture already. Therefore, when this code runs, the pointer
                        // must be outside the DnD scrolling zone.
                        gesture.dnd_nonzero_start_time = None;
                    }
                }

                if let Some(anim) = &mut gesture.animation {
                    if anim.is_done() {
                        gesture.animation = None;
                    }
                }
            }
            None => (),
        }

        for ws in &mut self.workspaces {
            ws.advance_animations();
        }

        self.update_app_grid_expand();
    }

    /// Which animations are running on this monitor, or an empty set if none are.
    ///
    /// Replaced a bool: the frame log needs to *name* what a slow frame was
    /// animating, and callers that only want "is anything running" ask
    /// `!…is_empty()`. Keeping one predicate means a new animation cannot be added
    /// to the named set and forgotten in the bool.
    pub(super) fn animation_causes(&self) -> AnimCauses {
        let mut causes = AnimCauses::empty();
        if self
            .workspace_switch
            .as_ref()
            .is_some_and(|s| s.is_animation_ongoing())
        {
            causes |= AnimCauses::WORKSPACE_SWITCH;
        }
        // A swipe's frames come from the input driving it — until the fingers stop. The smear
        // then runs down over one exposure with no event to repaint it, so keep frames coming
        // until the strip has been still for a whole one and the last frame drawn is sharp.
        if let Some(WorkspaceSwitch::Gesture(gesture)) = &self.workspace_switch {
            if gesture.dnd_last_event_time.is_none()
                && gesture.travel_idx(self.clock.now_unadjusted()) > 0.
            {
                causes |= AnimCauses::WORKSPACE_SWITCH;
            }
        }
        if self.app_grid_expand.is_some() {
            causes |= AnimCauses::APP_GRID_EXPAND;
        }
        if self.thumb_close_slide.is_some() {
            causes |= AnimCauses::THUMB_CLOSE_SLIDE;
        }
        // Only the ease shut queues frames; a reveal the drag is driving gets its frames
        // from the pointer motion that changes it.
        if self
            .thumb_phantom
            .as_ref()
            .is_some_and(|slot| slot.closing.is_some())
        {
            causes |= AnimCauses::THUMB_PHANTOM;
        }
        if self.thumb_row_slide.is_some() {
            causes |= AnimCauses::THUMB_ROW_SLIDE;
        }
        // Only while it is still counting down: a promoted linger holds the pill up with no
        // further frames of its own, exactly like a settled freeze.
        if self
            .thumb_placeholder_linger
            .as_ref()
            .is_some_and(|l| !l.hold.is_done())
        {
            causes |= AnimCauses::THUMB_PLACEHOLDER_LINGER;
        }
        // Only a hold that is running out needs frames to run out *on*; an indefinite one
        // deliberately asks for none — see [`StripFreeze::hold`].
        if self
            .thumb_scroll_freeze
            .as_ref()
            .is_some_and(|f| f.hold.is_some())
        {
            causes |= AnimCauses::THUMB_SCROLL_FREEZE;
        }
        // A window drag keeps its own frames coming; a thumbnail being carried does not, and
        // a pointer parked at the edge sends no motion to scroll on.
        if self.thumb_edge_scroll.is_some() {
            causes |= AnimCauses::THUMB_EDGE_SCROLL;
        }
        if self.thumb_kinetic.is_some() {
            causes |= AnimCauses::THUMB_KINETIC_SCROLL;
        }
        if self.workspaces.iter().any(|ws| ws.are_animations_ongoing()) {
            causes |= AnimCauses::WINDOWS;
        }
        causes
    }

    /// Whether a workspace switch is in progress *at all*, including a touchpad
    /// gesture that is being dragged rather than animating.
    ///
    /// Deliberately separate from [`Self::animation_causes`], which answers "must we
    /// queue another frame ourselves". A swipe in progress answers no — its frames
    /// come from the input events driving it — but it is still a workspace switch,
    /// and a frame log that only named the animated case would be silent for exactly
    /// the interaction a person is most likely to call janky. This is for labelling
    /// a frame, never for deciding whether to draw one.
    pub fn workspace_switch_in_progress(&self) -> bool {
        self.workspace_switch.is_some()
    }

    pub fn are_transitions_ongoing(&self) -> bool {
        self.workspace_switch.is_some()
            || self.app_grid_expand.is_some()
            || self.thumb_close_slide.is_some()
            || self
                .thumb_phantom
                .as_ref()
                .is_some_and(|slot| slot.closing.is_some())
            || self.thumb_row_slide.is_some()
            || self
                .workspaces
                .iter()
                .any(|ws| ws.are_transitions_ongoing())
    }

    /// The corner radius the workspace background is rounded to in the overview,
    /// in **pre-zoom workspace units** — the row is scaled by the zoom afterwards,
    /// so dividing it out here is what lands the radius at 30 physical px.
    ///
    /// gnome-shell's `.workspace-background` is `border-radius: 30px` with a
    /// matching `box-shadow` on the same box (`_window-picker.scss:56-60`), lerped
    /// 0 → 30 on the workspace's state adjustment
    /// (`WorkspaceBackground._updateBorderRadius`, `workspace.js:1002-1009`).
    ///
    /// One accessor because the wallpaper and the shadow both need it and must
    /// agree: they were derived separately, the shadow's stayed square, and the
    /// backdrop showed through each rounded corner as a pointy dark tab.
    pub fn workspace_background_radius(&self) -> f64 {
        let progress = self.expose_progress().unwrap_or(0.);
        let zoom = self.overview_zoom();
        // **Adaptive chrome, rule 1 — self-derived** (`docs/fork/adaptive-overview-chrome.md`).
        // The preview's box already scales with the canvas, so its corner is a fraction of
        // its own height rather than a flat 30: 30px on a 200px-tall preview is a lozenge,
        // not a rounded rectangle. Capped at GNOME's constant, so every canvas at or above
        // the reference is unchanged, and floored so the corner never disappears.
        let preview_h = self.view_size.h * zoom;
        let radius = (WORKSPACE_BACKGROUND_CORNER_RADIUS * preview_h / REFERENCE_PREVIEW_H).clamp(
            MIN_WORKSPACE_BACKGROUND_CORNER_RADIUS,
            WORKSPACE_BACKGROUND_CORNER_RADIUS,
        );
        radius * progress / zoom
    }

    pub fn update_render_elements(&mut self, is_active: bool) {
        // The active workspace's shadow, baked exactly as each workspace bakes its own
        // (`Workspace::update_render_elements`) — same size, same radius — so the two are
        // interchangeable and both rows can draw either through the same transform. Rebuilt
        // every frame because the radius rides the overview's opening ramp.
        let active_config =
            active_workspace_shadow_config(self.options.overview.workspace_shadow, self.view_size);
        self.active_shadow.update_config(active_config);
        self.active_shadow.update_render_elements(
            self.view_size,
            true,
            CornerRadius::from(self.workspace_background_radius() as f32),
            self.scale.fractional_scale(),
            1.,
        );

        let drawn_strip = self.drawn_strip();

        if let Some((strip, _)) = &drawn_strip {
            let scale = self.scale.fractional_scale();

            if let Some((rect, is_pill)) = self.strip_gap_mark(strip) {
                let view_rect = Rectangle::new(rect.loc.upscale(-1.), self.view_size);
                let ring = if is_pill {
                    &mut self.thumb_placeholder
                } else {
                    &mut self.thumb_hairline
                };
                ring.update_render_elements(
                    rect.size,
                    true,
                    false,
                    false,
                    view_rect,
                    CornerRadius::from((rect.size.w / 2.) as f32),
                    scale,
                    1.,
                );
            }
        }

        let insert_hint_ws_id = self
            .insert_hint
            .as_ref()
            .and_then(|hint| hint.workspace.existing_id());

        // Deliberately NOT the culled iteration. A drop onto the thumbnail strip names a workspace
        // by index (`insert_position`), so the hint can point at a workspace that is scrolled out
        // of the overview and therefore culled from rendering — and it still needs its geometry.
        // Harvesting this inside the culled loop below is what made that case unwrap a None.
        let insert_hint_ws_geo = insert_hint_ws_id.and_then(|id| {
            zip(self.workspaces.iter(), self.workspaces_render_geo())
                .find(|(ws, _)| ws.id() == id)
                .map(|(_, geo)| geo)
        });

        let background_radius = self.workspace_background_radius();
        // The cull drops every workspace whose geometry misses the output — with no strip on
        // screen, that is all of them but the active one.
        //
        // Every workspace the strip draws has to be baked here. `render_thumbnails` walks all of
        // them, while only the slots next to the active one have full-size geometry that still
        // meets the output, so a culled workspace draws its miniature out of whatever shader
        // rects it last baked. That is invisible while nothing about it changes and wrong the
        // moment something does: a workspace moved between outputs of different sizes keeps the
        // source output's shadow — too small arriving on a larger output, overflowing the strip
        // arriving on a smaller one — because the move refreshes its config and only this loop
        // rebakes the shape.
        let cull = drawn_strip.is_none();
        for (ws, _) in self.workspaces_with_render_geo_mut(cull) {
            ws.update_render_elements(is_active, background_radius);
        }

        self.insert_hint_render_loc = None;
        if let Some(hint) = &self.insert_hint {
            match hint.workspace {
                InsertWorkspace::Existing(ws_id) => {
                    if let Some(ws) = self.workspaces.iter().find(|ws| ws.id() == ws_id) {
                        if let Some(mut area) = ws.insert_hint_area(hint.position) {
                            let scale = ws.scale().fractional_scale();
                            let view_size = ws.view_size();

                            // Make sure the hint is at least partially visible.
                            let clamp_to = insert_hint_ws_geo
                                .filter(|_| matches!(hint.position, InsertPosition::NewColumn(_)));
                            if let Some(geo) = clamp_to {
                                let zoom = self.overview_zoom();
                                let geo = geo.downscale(zoom);

                                area.loc.x = area.loc.x.max(-geo.loc.x - area.size.w / 2.);
                                area.loc.x =
                                    area.loc.x.min(geo.loc.x + geo.size.w - area.size.w / 2.);
                            }

                            // Round to physical pixels.
                            area = area.to_physical_precise_round(scale).to_logical(scale);

                            let view_rect = Rectangle::new(area.loc.upscale(-1.), view_size);
                            self.insert_hint_element.update_render_elements(
                                area.size,
                                view_rect,
                                hint.corner_radius,
                                scale,
                            );
                            self.insert_hint_render_loc = Some(InsertHintRenderLoc {
                                workspace: hint.workspace,
                                location: area.loc,
                                #[cfg(test)]
                                size: area.size,
                            });
                        }
                    } else {
                        error!("insert hint workspace missing from monitor");
                    }
                }
                InsertWorkspace::NewAt(ws_idx) => {
                    if hint.via_strip {
                        // The strip renders its drop placeholder instead of
                        // the between-workspaces bar.
                        return;
                    }

                    let scale = self.scale.fractional_scale();
                    let zoom = self.overview_zoom();
                    // Fit-single: dropping into a new workspace is a window-picker
                    // gesture, and the app grid is not a drop target.
                    let gap = self.workspace_gap(zoom, FitMode::Single);

                    let hint_gap = round_logical_in_physical(scale, gap * 0.1);
                    let hint_thickness = gap - hint_gap * 2.;

                    // The bar goes in the middle of the gap **as drawn**, which is not the
                    // middle of `gap`: `workspaces_render_geo` shrinks every inactive
                    // workspace about its slot's centre (`workspace_render_scale`), so the
                    // visible space between two neighbours is `gap` plus each one's share of
                    // that shrink. Measuring from the following workspace's left edge alone
                    // put the whole surplus on one side, which read as a bar glued to the
                    // right-hand workspace on both sides of the active one.
                    //
                    // `workspaces_render_geo` yields one rect past the end, but that slot
                    // holds no workspace, so the outermost insertion points measure the gap
                    // off the one neighbour they do have.
                    let n = self.workspaces.len();
                    let next_ws_geo =
                        (ws_idx < n).then(|| self.workspaces_render_geo().nth(ws_idx).unwrap());
                    let prev_ws_geo = ws_idx
                        .checked_sub(1)
                        .map(|i| self.workspaces_render_geo().nth(i).unwrap());
                    // A monitor always has at least one workspace, so at least one side is real.
                    let ref_ws_geo = next_ws_geo.or(prev_ws_geo).unwrap();

                    // A bar across the gap: horizontal strips get a vertical
                    // bar, vertical strips a horizontal one.
                    let (hint_loc, hint_size) = if self.workspaces_horizontal() {
                        let start =
                            prev_ws_geo.map_or(ref_ws_geo.loc.x - gap, |g| g.loc.x + g.size.w);
                        let end = next_ws_geo
                            .map_or(ref_ws_geo.loc.x + ref_ws_geo.size.w + gap, |g| g.loc.x);
                        let hint_length =
                            round_logical_in_physical(scale, ref_ws_geo.size.h * 0.75);
                        let loc = Point::from((
                            round_logical_in_physical(scale, (start + end - hint_thickness) / 2.),
                            round_logical_in_physical(
                                scale,
                                ref_ws_geo.loc.y + (ref_ws_geo.size.h - hint_length) / 2.,
                            ),
                        ));
                        (loc, Size::from((hint_thickness, hint_length)))
                    } else {
                        let start =
                            prev_ws_geo.map_or(ref_ws_geo.loc.y - gap, |g| g.loc.y + g.size.h);
                        let end = next_ws_geo
                            .map_or(ref_ws_geo.loc.y + ref_ws_geo.size.h + gap, |g| g.loc.y);
                        let hint_length =
                            round_logical_in_physical(scale, ref_ws_geo.size.w * 0.75);
                        let loc = Point::from((
                            round_logical_in_physical(
                                scale,
                                ref_ws_geo.loc.x + (ref_ws_geo.size.w - hint_length) / 2.,
                            ),
                            round_logical_in_physical(scale, (start + end - hint_thickness) / 2.),
                        ));
                        (loc, Size::from((hint_length, hint_thickness)))
                    };

                    // Sometimes the hint ends up 1 px wider than necessary and/or 1 px
                    // narrower than necessary. The values here seem correct. Might have to do with
                    // how zooming out currently doesn't round to output scale properly.

                    // Compute view rect as if we're above the reference workspace (rather than
                    // below the previous one).
                    let view_rect = Rectangle::new(ref_ws_geo.loc - hint_loc, ref_ws_geo.size);

                    // In GNOME windowing mode the bar reads as a drop
                    // placeholder: give it the pill shape.
                    let radius = if self.options.layout.windowing_mode == WindowingMode::Floating {
                        CornerRadius::from((hint_size.w.min(hint_size.h) / 2.) as f32)
                    } else {
                        CornerRadius::default()
                    };
                    self.insert_hint_element
                        .update_render_elements(hint_size, view_rect, radius, scale);
                    self.insert_hint_render_loc = Some(InsertHintRenderLoc {
                        workspace: hint.workspace,
                        location: hint_loc,
                        #[cfg(test)]
                        size: hint_size,
                    });
                }
            }
        }
    }

    pub fn update_config(&mut self, base_options: Rc<Options>) {
        let options =
            Rc::new(Options::clone(&base_options).with_merged_layout(self.layout_config.as_ref()));

        for ws in &mut self.workspaces {
            ws.update_config(options.clone());
        }

        self.insert_hint_element
            .update_config(options.layout.insert_hint);

        self.base_options = base_options;
        self.options = options;
    }

    pub fn update_layout_config(
        &mut self,
        layout_config: Option<synoik_config::LayoutPart>,
    ) -> bool {
        if self.layout_config == layout_config {
            return false;
        }

        self.layout_config = layout_config;
        self.update_config(self.base_options.clone());

        true
    }

    pub fn update_shaders(&mut self) {
        for ws in &mut self.workspaces {
            ws.update_shaders();
        }

        self.insert_hint_element.update_shaders();
    }

    pub fn update_output_size(&mut self) {
        self.scale = self.output.current_scale();
        self.view_size = output_size(&self.output);
        self.working_area = compute_working_area(&self.output, &self.options);

        for ws in &mut self.workspaces {
            ws.update_output_size();
        }
    }

    pub fn move_workspace_down(&mut self) {
        let new_idx = min(self.active_workspace_idx + 1, self.workspaces.len() - 1);
        if new_idx == self.active_workspace_idx {
            return;
        }

        self.workspaces.swap(self.active_workspace_idx, new_idx);

        if new_idx == self.workspaces.len() - 1 {
            // Insert a new empty workspace.
            self.add_workspace_bottom();
        }

        let previous_workspace_id = self.previous_workspace_id;
        self.activate_workspace(new_idx);
        self.workspace_switch = None;
        self.previous_workspace_id = previous_workspace_id;

        self.clean_up_workspaces();
    }

    pub fn move_workspace_up(&mut self) {
        let new_idx = self.active_workspace_idx.saturating_sub(1);
        if new_idx == self.active_workspace_idx {
            return;
        }

        self.workspaces.swap(self.active_workspace_idx, new_idx);

        if self.active_workspace_idx == self.workspaces.len() - 1 {
            // Insert a new empty workspace.
            self.add_workspace_bottom();
        }

        let previous_workspace_id = self.previous_workspace_id;
        self.activate_workspace(new_idx);
        self.workspace_switch = None;
        self.previous_workspace_id = previous_workspace_id;

        self.clean_up_workspaces();
    }

    pub fn move_workspace_to_idx(&mut self, old_idx: usize, new_idx: usize) {
        if self.workspaces.len() <= old_idx {
            return;
        }

        let new_idx = new_idx.clamp(0, self.workspaces.len() - 1);
        if old_idx == new_idx {
            return;
        }

        let ws = self.workspaces.remove(old_idx);
        self.workspaces.insert(new_idx, ws);

        // Whichever index ended up last, the trailing workspace must stay empty.
        let moved_into_last = if new_idx > old_idx { new_idx } else { old_idx };
        if moved_into_last == self.workspaces.len() - 1 {
            // Insert a new empty workspace.
            self.add_workspace_bottom();
        }

        // Only refocus the workspace if it was already focused
        if self.active_workspace_idx == old_idx {
            self.active_workspace_idx = new_idx;
        // If the workspace order was switched so that the current workspace moved down the
        // workspace stack, focus correctly
        } else if new_idx <= self.active_workspace_idx && old_idx > self.active_workspace_idx {
            self.active_workspace_idx += 1;
        } else if new_idx >= self.active_workspace_idx && old_idx < self.active_workspace_idx {
            self.active_workspace_idx = self.active_workspace_idx.saturating_sub(1);
        }

        self.workspace_switch = None;

        self.clean_up_workspaces();
    }

    /// Returns the geometry of the active window relative to and clamped to the output.
    ///
    /// During animations, assumes the final view position.
    pub fn active_window_visual_rectangle(&self) -> Option<Rectangle<f64, Logical>> {
        if self.overview_open {
            return None;
        }

        self.active_workspace_ref().active_window_visual_rectangle()
    }

    /// Returns the geometry of the active window relative to the output, *unclamped*.
    ///
    /// Anything that maps a point *inside* the window has to use this one: the clamped rectangle
    /// moves its own origin to the view edge when the window is partly scrolled out, which is
    /// exactly when a point mapped through it lands in the wrong place.
    pub fn active_window_rectangle(&self) -> Option<Rectangle<f64, Logical>> {
        if self.overview_open {
            return None;
        }

        self.active_workspace_ref().active_window_rectangle()
    }

    fn workspace_size(&self, zoom: f64) -> Size<f64, Logical> {
        let ws_size = self.view_size.upscale(zoom);
        let scale = self.scale.fractional_scale();
        ws_size.to_physical_precise_ceil(scale).to_logical(scale)
    }

    /// GNOME (40+) arranges the overview workspaces in a horizontal row with
    /// the active one centered (gnome-shell `WorkspacesView`); niri's
    /// overview is a vertical strip. Applies to all workspace-strip geometry.
    pub fn workspaces_horizontal(&self) -> bool {
        self.options.layout.windowing_mode == WindowingMode::Floating
    }

    /// The gap between two workspaces at a given [`FitMode`] — gnome-shell's
    /// `WorkspacesView._getSpacing` (`workspacesView.js:207-226`):
    /// `(availableSpace - workspaceSize * 0.4) * (1 - fitMode)`, clamped to
    /// `WORKSPACE_MIN_SPACING`..`WORKSPACE_MAX_SPACING` (24..80).
    ///
    /// At [`FitMode::Single`] and the window picker's zoom the workspace takes
    /// most of the width, so the raw value goes negative and clamps to the
    /// minimum — which is the point: the side margins stay free so the neighbor
    /// workspaces peek in at the screen edges. The app grid's much smaller zoom
    /// would instead run the formula up to the maximum; there the
    /// [`FitMode::All`] `(1 - fitMode)` factor zeroes it, so the fitted row packs
    /// back at the minimum.
    /// [`Self::workspace_gap`] at the picker's own zoom — a probe for the conformance
    /// corpus, which asserts the ramped clamps rather than the raw formula.
    #[cfg(test)]
    pub fn workspace_gap_for_test(&self) -> f64 {
        self.workspace_gap(self.overview_zoom(), FitMode::Single)
    }

    fn workspace_gap(&self, zoom: f64, fit_mode: FitMode) -> f64 {
        let scale = self.scale.fractional_scale();
        let gap = if self.workspaces_horizontal() {
            let ws_width = self.view_size.w * zoom;
            let available = (self.view_size.w - ws_width) / 2.;
            let raw = match fit_mode {
                FitMode::Single => available - ws_width * 0.4,
                FitMode::All => 0.,
            };
            // **Adaptive chrome, rule 2 — ramped.** The clamps are fixed logical
            // constants, and on a small canvas the formula runs straight into the 80px
            // maximum, which is where "comical" spacing came from.
            let ramp = crate::ui::overview_layout::chrome_ramp(self.view_size);
            raw.clamp(WORKSPACE_MIN_SPACING * ramp, WORKSPACE_MAX_SPACING * ramp)
        } else {
            self.view_size.h * 0.1 * zoom
        };
        round_logical_in_physical_max1(scale, gap)
    }

    fn workspace_size_with_gap(&self, zoom: f64) -> Size<f64, Logical> {
        let gap = self.workspace_gap(zoom, FitMode::Single);
        if self.workspaces_horizontal() {
            self.workspace_size(zoom) + Size::from((gap, 0.))
        } else {
            self.workspace_size(zoom) + Size::from((0., gap))
        }
    }

    /// The strip-axis extent of one workspace plus the fit-single gap.
    fn workspace_extent_with_gap(&self, zoom: f64) -> f64 {
        let size = self.workspace_size_with_gap(zoom);
        if self.workspaces_horizontal() {
            size.w
        } else {
            size.h
        }
    }

    /// Where we sit on gnome-shell's state axis: 0 `HIDDEN`, 1 `WINDOW_PICKER`,
    /// 2 `APP_GRID` (`_stateAdjustment`, `overviewControls.js:278-308`).
    ///
    /// gnome-shell carries exactly one adjustment over that range and derives the
    /// fit mode, the workspaces box and the app-display box from it, so hiding
    /// from the app grid travels 2 → 0 *through* `WINDOW_PICKER` and every blend
    /// unwinds in order. We carry two scalars — how far the overview is open and
    /// how far the app grid is in — and reconstruct the axis here: the show-apps
    /// fraction is a *second unit* on top of the first, so it is scaled by the
    /// open progress. A close from the grid freezes the show-apps scalar and runs
    /// the open one down, which lands here as the 2 → 0 sweep.
    ///
    /// Every state-dependent blend must go through this rather than through the
    /// raw open progress, or the two scalars can describe a state the reference
    /// never passes through — e.g. an app-grid row at a near-desktop zoom.
    fn overview_state(&self) -> f64 {
        let progress = self
            .overview_progress
            .as_ref()
            .map_or(0., |p| p.clamped_value())
            .clamp(0., 1.);
        progress * (1. + self.app_grid_fraction())
    }

    /// [`Self::overview_state`] for instrumentation: `None` when the overview is
    /// closed, so a log line can say "overview 1.42" or nothing at all.
    pub fn overview_state_value(&self) -> Option<f64> {
        let state = self.overview_state();
        (state > 0.).then_some(state)
    }

    /// The peek's own progress, for instrumentation: `Some` only while the strip is on the live
    /// desktop rather than inside the overview, so a log line can say "peek 1.00" or nothing.
    ///
    /// A *settled* peek animates nothing, so the frame line's `animating workspace-peek` tag is
    /// gone by the time the peek is costing anything — which left a held peek stamping no field at
    /// all, and a live dump with no way to say whether the peek was up. That is the state the whole
    /// question is about.
    pub fn peek_state_value(&self) -> Option<f64> {
        self.strip_is_peek()
            .then(|| self.strip_progress())
            .flatten()
    }

    /// The `HIDDEN` → `WINDOW_PICKER` leg of [`Self::overview_state`], which is what the
    /// zoom and the exposé spread ride: 0 on the desktop, 1 at the picker, and **1 for the
    /// whole app-grid leg above it**.
    ///
    /// That saturation is the ordering gnome-shell's single adjustment gives for free. A
    /// close from the app grid travels 2 → 0 *through* `WINDOW_PICKER`, so the grid goes
    /// away first, at a parked zoom, and only then does the overview zoom into the active
    /// workspace. Blending both at once instead — which is what the raw progress does —
    /// runs the entire return-to-the-desktop behind an app grid that is still on screen.
    ///
    /// With no app grid in play this is the raw progress, **overshoot included**: the open
    /// is a spring, and clamping it here would quietly flatten the bounce.
    /// [`Self::overview_state`] must stay clamped instead — an overshoot past 1 there would
    /// read as "starting to show the apps".
    fn open_fraction(&self) -> f64 {
        if self.app_grid_fraction() > 0. {
            self.overview_state().min(1.)
        } else {
            self.overview_progress.as_ref().map_or(0., |p| p.value())
        }
    }

    /// Where the row currently sits on the workspace axis — gnome-shell's
    /// `_scrollAdjustment.value`, which eases to the active index over a switch
    /// (`WorkspacesView._scrollToActive`, `workspacesView.js:441-455`) and is
    /// what `_updateWorkspacesState` measures each workspace's distance from.
    ///
    /// Deliberately *not* [`Self::workspace_render_idx`]: that one carries a
    /// correction term for a switch synchronized with the overview animation, so
    /// it is a row offset rather than a workspace index.
    fn workspace_scroll_position(&self) -> f64 {
        match &self.workspace_switch {
            Some(switch) => switch.current_idx(),
            None => self.active_workspace_idx as f64,
        }
    }

    /// How far the inactive-workspace shrink is faded in — see
    /// [`workspace_render_scale`] for why it is ramped rather than constant.
    fn workspace_inactive_ramp(&self) -> f64 {
        if self.workspaces_horizontal() {
            self.expose_progress().unwrap_or(0.)
        } else {
            0.
        }
    }

    /// This monitor's [`workspace_render_scale`] for one workspace.
    /// The strip's own version of [`Self::workspace_background_radius`].
    ///
    /// The desktop one rides `expose_progress` because it also bakes the corners of the *live*
    /// workspace (`update_render_elements`) — feed it the peek and the real desktop grows rounded
    /// corners behind the strip. This one rides [`Self::strip_progress`], and takes the zoom the
    /// overview would be at if it were open, so a thumbnail's corner is the same curve whether the
    /// overview or a peek put it on screen.
    fn strip_background_radius(&self) -> f64 {
        let Some(progress) = self.strip_progress() else {
            return 0.;
        };
        let zoom = if self.strip_is_peek() {
            self.zoom_at(Some(1.))
        } else {
            self.overview_zoom()
        };
        let preview_h = self.view_size.h * zoom;
        let radius = (WORKSPACE_BACKGROUND_CORNER_RADIUS * preview_h / REFERENCE_PREVIEW_H).clamp(
            MIN_WORKSPACE_BACKGROUND_CORNER_RADIUS,
            WORKSPACE_BACKGROUND_CORNER_RADIUS,
        );
        radius * progress / zoom
    }

    /// The strip's own version of [`Self::workspace_render_scale`]: how far a thumbnail shrinks
    /// for not being the active one.
    ///
    /// Split for the same reason as the radius. [`Self::workspace_inactive_ramp`] feeds
    /// `workspaces_render_geo`, which is the geometry of the **real desktop** — driving it from
    /// the peek would shrink the live desktop mid-switch, overview-style, which is precisely what
    /// a peek must not do.
    pub fn strip_render_scale(&self, idx: usize) -> f64 {
        let ramp = if self.workspaces_horizontal() {
            self.strip_progress().unwrap_or(0.)
        } else {
            0.
        };
        workspace_render_scale(self.workspace_inactive_distance(), idx, ramp)
    }

    pub fn workspace_render_scale(&self, idx: usize) -> f64 {
        workspace_render_scale(
            self.workspace_inactive_distance(),
            idx,
            self.workspace_inactive_ramp(),
        )
    }

    /// What the inactive shrink measures distance against — see [`InactiveDistance`].
    fn workspace_inactive_distance(&self) -> InactiveDistance {
        let switch = match &self.workspace_switch {
            // A fling counts as the gesture it continues: the user has been dragging the row
            // through these workspaces and is still watching that same motion settle.
            Some(WorkspaceSwitch::Animation(anim)) if !self.workspace_switch_from_gesture => {
                let (from, to) = (anim.from(), anim.to());
                let progress = if to == from {
                    1.
                } else {
                    ((anim.value() - from) / (to - from)).clamp(0., 1.)
                };
                Some((from, to, progress))
            }
            _ => None,
        };
        InactiveDistance {
            scroll_position: self.workspace_scroll_position(),
            switch,
        }
    }

    /// Where workspace 0 starts on the strip axis, and how far apart consecutive
    /// workspaces sit — both relative to the centered slot
    /// [`Self::workspaces_static_offset`] places.
    ///
    /// This is gnome-shell's fit-single row (`_getFirstFitSingleWorkspaceBox`,
    /// `workspacesView.js:171-204`): the whole row slides so the active workspace lands on
    /// the centered slot.
    ///
    /// **Divergence (approved 2026-08-03).** `WorkspacesView.vfunc_allocate`
    /// (`workspacesView.js:330-388`) also walks a *fit-all* row and lerps the two on the
    /// app-grid state, which is how gnome-shell's picker becomes its app-grid row. Ours
    /// never makes that trip: the small row is drawn in both states by
    /// [`Self::thumbnail_strip`], and the picker fades away over it instead. So the picker
    /// is fit-single always, and the fit-all row lives with the row that actually uses it
    /// ([`thumbnails::strip_geometry`]).
    fn workspaces_strip_axis(&self, zoom: f64) -> (f64, f64) {
        let render_idx = self.workspace_render_idx();

        if !self.workspaces_horizontal() {
            let extent = self.workspace_extent_with_gap(zoom);
            return (-render_idx * extent, extent);
        }

        let view_w = self.view_size.w;
        // Expressed against the slot the drawn size is centered on.
        let slot = (view_w - self.workspace_size(zoom).w) / 2.;
        let (x, extent) = fit_single_row(
            view_w,
            self.workspace_size(zoom).w,
            self.workspace_gap(zoom, FitMode::Single),
            render_idx,
        );
        (x - slot, extent)
    }

    /// The allocated box of every piece of overview chrome on this monitor
    /// (gnome-shell's `ControlsManagerLayout`). One place decides where the
    /// search entry, workspace row, dash and window picker go; everything else
    /// consumes these boxes.
    pub fn controls_layout(&self) -> ControlsLayout {
        // WINDOW_PICKER (1) → APP_GRID (2) as the show-apps leg eases in. Below
        // the picker the chrome keeps its picker layout and the *zoom* blends it
        // toward the desktop, which is how gnome-shell's HIDDEN box relates to the
        // WINDOW_PICKER one (`overviewControls.js:207-216`).
        let mut layout =
            self.controls_layout_at(overview_layout::state::WINDOW_PICKER + self.app_grid_leg());
        layout.dash.loc.y += self.dash_slide_offset(layout.dash);
        layout
    }

    /// How far below its resting place the overview transition holds the dash — the strip's
    /// slide from the top ([`Self::thumbnail_slide_offset`]), mirrored at the bottom edge.
    ///
    /// **Divergence.** gnome-shell fades the dash with the rest of the overview; it only rises
    /// from the bottom in the session-startup animation (`translation_y = dash.height +
    /// margin_bottom`, `overviewControls.js:845-853`), which is the motion borrowed here. Applied
    /// to the layout's box rather than at the draw, so every hit-test, hover and menu anchor
    /// follows the dash that is on screen.
    fn dash_slide_offset(&self, dash: Rectangle<f64, Logical>) -> f64 {
        let Some(progress) = self.expose_progress() else {
            return 0.;
        };
        (self.view_size.h - dash.loc.y) * (1. - progress)
    }

    /// The `WINDOW_PICKER` → `APP_GRID` leg of [`Self::overview_state`]: 0 at the picker,
    /// 1 at the grid.
    ///
    /// **This, not [`Self::app_grid_fraction`], is what every app-grid blend consumes** —
    /// the grid's own opacity and box, the picker's fade behind it, and the inertness of
    /// the previews. The raw scalar is *frozen* across a close (the overview must not
    /// animate the grid shut and close at the same time), so reading it directly leaves the
    /// grid "fully in" for the whole close: the picker stays at alpha 0 and the return to
    /// the desktop happens invisibly behind it. Going through the state axis is what makes
    /// the close unwind in gnome-shell's order — see [`Self::open_fraction`].
    pub fn app_grid_leg(&self) -> f64 {
        (self.overview_state() - overview_layout::state::WINDOW_PICKER).clamp(0., 1.)
    }

    /// The same chrome layout at an arbitrary point on gnome-shell's state axis
    /// — how the geometry of an *endpoint* state is asked for while a transition
    /// is in flight (`getWorkspacesBoxForState`, `overviewControls.js:196-215`).
    fn controls_layout_at(&self, state: f64) -> ControlsLayout {
        use crate::ui::overview_search;
        let ramp = overview_layout::chrome_ramp(self.view_size);
        overview_layout::layout(
            self.view_size,
            self.working_area.loc.y,
            overview_layout::Measured {
                search_entry_height: overview_search::preferred_entry_height(ramp),
                search_entry_width: overview_search::entry_width(ramp),
                dash_preferred_height: crate::ui::dash::preferred_height(self.view_size),
            },
            state,
        )
    }

    /// Retires the show-apps and close-slide eases when they land.
    fn update_app_grid_expand(&mut self) {
        if self.app_grid_expand.as_ref().is_some_and(|a| a.is_done()) {
            self.app_grid_expand = None;
        }
        if self
            .thumb_close_slide
            .as_ref()
            .is_some_and(|s| s.anim.is_done())
        {
            self.thumb_close_slide = None;
        }
        // A slot that finished easing shut is gone; one still being driven by a drag is
        // not an animation and never retires here.
        if self
            .thumb_phantom
            .as_ref()
            .is_some_and(|slot| slot.closing.as_ref().is_some_and(Animation::is_done))
        {
            self.thumb_phantom = None;
        }
        if self
            .thumb_row_slide
            .as_ref()
            .is_some_and(|s| s.anim.is_done())
        {
            self.thumb_row_slide = None;
        }
        // The pointer has been away from the row long enough — see [`StripFreeze`]. Released
        // here rather than only on motion, because a pointer that leaves the band and stops
        // would otherwise hold the row for good.
        if self
            .thumb_scroll_freeze
            .as_ref()
            .is_some_and(|f| f.hold.as_ref().is_some_and(Animation::is_done))
        {
            self.release_strip_freeze();
        }
    }

    /// The show-apps state fraction (0 = window picker, 1 = app grid), eased.
    pub fn app_grid_fraction(&self) -> f64 {
        if let Some(value) = self.app_grid_gesture {
            return value;
        }
        match &self.app_grid_expand {
            Some(anim) => anim.clamped_value().clamp(0., 1.),
            None => {
                if self.app_grid_shown {
                    1.
                } else {
                    0.
                }
            }
        }
    }

    /// Ease the app grid in or out.
    pub(super) fn set_app_grid(&mut self, shown: bool) {
        if shown == self.app_grid_shown && self.app_grid_gesture.is_none() {
            return;
        }
        let from = self.app_grid_fraction();
        self.app_grid_gesture = None;
        self.app_grid_shown = shown;
        self.ease_app_grid_from(from);
    }

    /// Hold the show-apps fraction at `value` for a swipe along the overview's state
    /// axis, or, with `None`, let a held one ease on to [`Self::app_grid_shown`] from
    /// wherever the swipe left it.
    pub(super) fn set_app_grid_gesture(&mut self, value: Option<f64>) {
        match value {
            Some(value) => {
                self.app_grid_gesture = Some(value);
                self.app_grid_expand = None;
            }
            None => {
                if let Some(from) = self.app_grid_gesture.take() {
                    self.ease_app_grid_from(from);
                }
            }
        }
    }

    /// Commit a released swipe's show-apps state and ease there from where it let go.
    pub(super) fn finish_app_grid_gesture(&mut self, shown: bool) {
        self.app_grid_shown = shown;
        self.set_app_grid_gesture(None);
    }

    /// Ease the show-apps fraction from `from` to [`Self::app_grid_shown`]. gnome-shell
    /// drives the show-apps state adjustment with `EASE_OUT_SINE` over
    /// `SIDE_CONTROLS_ANIMATION_TIME` (250ms, `overviewControls.js:654-657`); our `Curve`
    /// has no sine, so the equivalent cubic-bézier reproduces it. Only whether animations
    /// run is inherited from the config (like [`Self::update_app_grid_expand`]).
    fn ease_app_grid_from(&mut self, from: f64) {
        let to = if self.app_grid_shown { 1. } else { 0. };
        if from == to {
            self.app_grid_expand = None;
            return;
        }
        let config = synoik_config::Animation {
            off: self.options.animations.overview_open_close.0.off,
            kind: synoik_config::animations::Kind::Easing(
                synoik_config::animations::EasingParams {
                    duration_ms: 250,
                    curve: synoik_config::animations::Curve::CubicBezier(0.39, 0.575, 0.565, 1.),
                },
            ),
        };
        self.app_grid_expand = Some(Animation::new(self.clock.clone(), from, to, 0., config));
    }

    /// Snap the app grid back to the window picker with no animation — for when the
    /// overview is fully hidden (the close deliberately froze the state) or freshly
    /// entered, so it always opens in the picker.
    pub(super) fn reset_app_grid(&mut self) {
        self.app_grid_shown = false;
        self.app_grid_expand = None;
        self.app_grid_gesture = None;
    }

    /// The workspace zoom at an arbitrary overview progress.
    ///
    /// In GNOME mode the fully-zoomed-out size is not a constant: gnome-shell
    /// fits the workspace by height into whatever the window-picker box works
    /// out to, so the zoom follows the chrome. `progress` of `None` means the
    /// overview is closed (zoom 1).
    pub(super) fn zoom_at(&self, progress: Option<f64>) -> f64 {
        let zoom = if self.options.layout.windowing_mode == WindowingMode::Floating {
            // GNOME's overview geometry is by design, not configuration.
            self.controls_layout().workspaces.size.h / self.view_size.h
        } else {
            // Clamp to some sane values.
            self.options.overview.zoom.clamp(0.0001, 0.75)
        };

        compute_overview_zoom(zoom, progress)
    }

    pub fn overview_zoom(&self) -> f64 {
        if self.options.layout.windowing_mode == WindowingMode::Floating {
            // The open leg of the state axis, so that closing from the app grid
            // re-fits the row first and zooms up after, rather than doing both at
            // once through states the reference never visits.
            return self.zoom_at(Some(self.open_fraction()));
        }
        let progress = self.overview_progress.as_ref().map(|p| p.value());
        self.zoom_at(progress)
    }

    /// Where the workspace row sits within the view, before the strip offset.
    ///
    /// Closed, the active workspace covers the view exactly (`zoom == 1`, so
    /// this is zero — a pointer against the screen edge at y = 0 must still hit
    /// it). Open, it lands on its allocated picker box. In between the two
    /// interpolate on the same progress that drives the zoom, which is how
    /// gnome-shell blends its `HIDDEN` and `WINDOW_PICKER` boxes
    /// (`overviewControls.js:207-216`).
    fn workspaces_static_offset(&self, zoom: f64) -> Point<f64, Logical> {
        let ws_size = self.workspace_size(zoom);
        // Full width is available, so the row stays horizontally centered.
        let x = (self.view_size.w - ws_size.w) / 2.;

        let y = if self.options.layout.windowing_mode == WindowingMode::Floating {
            // The same open leg the zoom rides, so the row's box and its size stay
            // consistent all the way down a close from the app grid.
            self.controls_layout().workspaces.loc.y * self.open_fraction()
        } else {
            (self.view_size.h - ws_size.h) / 2.
        };

        let scale = self.scale.fractional_scale();
        Point::from((x, y))
            .to_physical_precise_round(scale)
            .to_logical(scale)
    }

    /// Whether the overview is still *animating open* on this monitor.
    ///
    /// gnome-shell's overlay-key handler asks the same question of its state
    /// adjustment — `transitioning && finalState > initialState`
    /// (`overviewControls.js:426-433`) — to tell a second Super tap that lands
    /// mid-open (shift a state up, into the app grid) from one that lands after it
    /// settled (toggle the overview back shut).
    pub fn is_overview_opening(&self) -> bool {
        let Some(progress) = &self.overview_progress else {
            return false;
        };
        progress.is_animation() && self.overview_open && progress.clamped_value() < 1.
    }

    /// In GNOME windowing mode, the overview spreads each workspace's windows
    /// into picker slots (gnome-shell's window picker); this is how far along
    /// that spread is, if it's on at all.
    pub fn expose_progress(&self) -> Option<f64> {
        if self.options.layout.windowing_mode != WindowingMode::Floating {
            return None;
        }
        self.overview_progress.as_ref()?;
        // The `HIDDEN` → `WINDOW_PICKER` leg, so the spread is *parked* across the app-grid
        // leg rather than unwinding underneath it: a close from the grid must not collapse
        // the previews back to their desktop positions while the grid is still on screen.
        let progress = self.open_fraction().clamp(0., 1.);
        (progress > 0.).then_some(progress)
    }

    /// Whether the overview draws the small workspace row.
    ///
    /// **Divergence (approved 2026-08-03).** gnome-shell hides its strip below
    /// `NUM_WORKSPACES_THRESHOLD + 1` workspaces (`workspaceThumbnail.js:697-706`) and
    /// eases an `expandFraction` when the count crosses it. We always show it, whatever the
    /// count and in both overview states: the row is the desktop switcher, and one that
    /// appears and disappears under you is not one you can aim at. See
    /// `docs/fork/dynamic-workspaces-divergence.md`.
    pub fn thumbnails_visible(&self) -> bool {
        self.strip_progress().is_some()
    }

    /// How far the thumbnail strip is on screen, and why — the overview exposing it, or the
    /// workspace peek bringing it down over the live desktop (`docs/fork/workspace-peek.md`).
    ///
    /// **Read this, not [`Self::expose_progress`], for anything that shapes the strip.** The two
    /// differ in exactly the way that matters: `expose_progress` also drives the window spread and
    /// the desktop's own geometry, which the peek must leave alone.
    /// Each thumbnail's rect **as drawn**, in view coordinates — the slot shrunk by that
    /// thumbnail's render scale and re-centred in it, with the row's slide applied.
    ///
    /// A thumbnail is drawn inset inside its slot ([`thumbnail_drawn_rect`]) by an amount that
    /// depends on its distance from the active one, so the slot is not where the miniature — or
    /// the shadow hugging it — actually lands. Anything measuring against what is on screen wants
    /// this, not `Strip::thumbs`.
    pub fn thumbnail_drawn_rects(&self) -> Vec<Rectangle<f64, Logical>> {
        let Some(strip) = self.thumbnail_strip() else {
            return Vec::new();
        };
        let Some(progress) = self.strip_progress() else {
            return Vec::new();
        };
        let slide = Point::from((0., self.thumbnail_slide_offset(&strip, progress)));
        (0..self.workspaces.len().min(strip.thumbs.len()))
            .map(|idx| self.thumbnail_drawn_rect_at(idx, &strip, slide))
            .collect()
    }

    /// One thumbnail's drawn rect. The render loop has `strip` and `slide` in hand already, so it
    /// goes through here rather than through [`Self::thumbnail_drawn_rects`], which would lay the
    /// row out again for every frame — but both derive the rect the same single way, so what a
    /// test measures cannot drift from what the renderer drew.
    fn thumbnail_drawn_rect_at(
        &self,
        idx: usize,
        strip: &Strip,
        slide: Point<f64, Logical>,
    ) -> Rectangle<f64, Logical> {
        thumbnail_drawn_rect(
            strip.thumbs[idx],
            self.strip_render_scale(idx),
            slide,
            self.scale.fractional_scale(),
        )
    }

    pub fn strip_progress(&self) -> Option<f64> {
        if let Some(progress) = self.expose_progress() {
            return Some(progress);
        }
        if self.options.layout.windowing_mode != WindowingMode::Floating {
            return None;
        }
        // The order over a fullscreen window has no strip in it (`crate::stacking`,
        // `docs/fork/workspace-peek.md` §8), so a peek has nowhere to draw here. Refusing it at
        // the strip's one funnel is what keeps that honest: nothing is drawn, nothing is hit, and
        // no drop lands. The dock is held back to match, so a peek over a fullscreen window
        // presents nothing at all rather than the dash on its own.
        if self.render_above_top_layer() {
            return None;
        }
        (self.peek_progress > 0.).then_some(self.peek_progress)
    }

    /// The strip as it will be drawn: its layout, and the progress it is drawn at.
    ///
    /// The single predicate for "the strip puts thumbnails on screen". `render_thumbnails` draws
    /// exactly when this is `Some`, and `update_render_elements` bakes every workspace exactly
    /// when this is `Some`, so what is drawn cannot outrun what is baked.
    pub fn drawn_strip(&self) -> Option<(Strip, f64)> {
        Some((self.thumbnail_strip()?, self.strip_progress()?))
    }

    /// Whether the strip on screen is the peek's rather than the overview's — which is what
    /// picks its band, since the overview's row is allocated among the overview's chrome and the
    /// peek's is not.
    pub fn strip_is_peek(&self) -> bool {
        self.expose_progress().is_none() && self.strip_progress().is_some()
    }

    /// The peek's band: full width, pinned at the top of the work area, a thumbnail's height.
    ///
    /// The overview's row sits at the floating search entry's midline, well down the canvas —
    /// that band is a position among the overview's other chrome, and there is no other chrome
    /// here. The height is the overview row's, computed from the same `start_y`, so a thumbnail
    /// is the same size in both and the strip does not resize if the overview opens over a peek.
    fn peek_band(&self) -> Rectangle<f64, Logical> {
        let start_y = self.working_area.loc.y;
        let h = overview_layout::small_workspace_height(self.view_size, start_y);
        let pad = PEEK_BAND_PADDING * overview_layout::chrome_ramp(self.view_size);
        Rectangle::new(
            Point::from((0., start_y + pad)),
            Size::from((self.view_size.w, h)),
        )
    }

    /// The thumbnails strip, laid out in the band [`Self::controls_layout`]
    /// allocates it. While a drag hovers one of its gaps, the strip makes room
    /// for the new-workspace drop placeholder there; while a *thumbnail* is
    /// being dragged, the row parts around where it would land.
    pub fn thumbnail_strip(&self) -> Option<Strip> {
        let strip = self.lay_strip(self.thumb_phantom.as_ref().map(PhantomSlot::phantom))?;
        let strip = self.apply_thumb_drag(strip);
        Some(self.apply_row_slide(strip))
    }

    /// The box of whichever mark the row is carrying in a gap — the drop pill, or the
    /// hairline that precedes it — in the same coordinates as `strip.thumbs` (the render's
    /// slide is added by the caller).
    ///
    /// Measured off the thumbnails **as drawn**: `strip.thumbs` are slots, and an inactive
    /// thumbnail is drawn inset inside its slot ([`thumbnail_drawn_rect`]), so centring
    /// between the slots leans the mark toward whichever neighbour is at full size. The pill
    /// reserves a slot in the run all the same — that reservation is what parts the row, and
    /// it is what [`Strip::bounds`] grows the drop region by; only the drawing is re-centred.
    fn strip_gap_mark(&self, strip: &Strip) -> Option<(Rectangle<f64, Logical>, bool)> {
        let (idx, width, is_pill) = match strip.insert? {
            thumbnails::Insert::Hairline(idx) => (idx, thumbnails::HAIRLINE_WIDTH, false),
            thumbnails::Insert::Placeholder(idx) => (idx, thumbnails::PLACEHOLDER_WIDTH, true),
            thumbnails::Insert::Phantom(_) => return None,
        };
        let drawn = |i: usize| {
            strip.thumbs.get(i).map(|slot| {
                thumbnail_drawn_rect(
                    *slot,
                    self.strip_render_scale(i),
                    Point::default(),
                    self.scale.fractional_scale(),
                )
            })
        };
        let prev = idx.checked_sub(1);
        let slot = *strip.thumbs.get(idx).or_else(|| strip.thumbs.get(prev?))?;
        let rect =
            thumbnails::gap_mark_rect(prev.and_then(drawn), drawn(idx), slot, strip.gap, width)?;
        Some((rect, is_pill))
    }

    /// [`Self::strip_gap_mark`] for the conformance corpus, which pins where in the gap the
    /// mark lands.
    #[cfg(test)]
    pub fn strip_gap_mark_for_test(&self, strip: &Strip) -> Option<Rectangle<f64, Logical>> {
        self.strip_gap_mark(strip).map(|(rect, _)| rect)
    }

    /// The strip as laid out with neither the phantom slot nor a reorder drag applied.
    /// Every drag computation works off this, so the row it re-lays does not feed back
    /// into where the drag thinks the slots are.
    fn thumbnail_strip_at_rest(&self) -> Option<Strip> {
        self.lay_strip(None)
    }

    fn lay_strip(&self, phantom: Option<thumbnails::Phantom>) -> Option<Strip> {
        if !self.thumbnails_visible() {
            return None;
        }
        // The phantom wins where it is open: whichever gap it is holding needs no pill
        // marking it, it *is* the mark.
        let insert = phantom.map(thumbnails::Insert::Phantom).or_else(|| {
            let linger = self.thumb_placeholder_linger.as_ref()?;
            // The pill only once the linger has run out; until then the gap is marked by a
            // hairline, which takes no room and so leaves the row where the drag found it.
            Some(if linger.hold.is_done() {
                thumbnails::Insert::Placeholder(linger.idx)
            } else {
                thumbnails::Insert::Hairline(linger.idx)
            })
        });
        let band = if self.strip_is_peek() {
            self.peek_band()
        } else {
            self.controls_layout().workspace_row
        };
        let zoom = band.size.h / self.view_size.h;
        let scale = self.scale.fractional_scale();
        let thumb_w = round_logical_in_physical(scale, self.view_size.w * zoom);
        let gap = self.workspace_gap(zoom, FitMode::All);
        let lay = |n: usize, focus: f64| {
            thumbnails::strip_geometry(
                thumbnails::Metrics {
                    view_size: self.view_size,
                    band,
                    thumb_w,
                    gap,
                    scale,
                },
                n,
                insert,
                focus,
            )
        };
        let focus = self.strip_focus();
        let strip = lay(self.workspaces.len(), focus);
        Some(self.apply_close_slide(strip, &lay, focus))
    }

    /// Eases the row from the positions it was drawn at when it last changed to the ones it
    /// is heading for — see [`RowSlide`].
    ///
    /// Applied **after** the reorder drag, not before: while a thumbnail is being carried
    /// its position is the pointer's and nothing may interpolate it, and the slots the
    /// others are easing towards are the ones the drag just decided.
    fn apply_row_slide(&self, mut strip: Strip) -> Strip {
        let Some(slide) = &self.thumb_row_slide else {
            return strip;
        };
        if slide.from.len() != strip.thumbs.len() {
            return strip;
        }
        let carried = self.thumb_drag.map(|drag| drag.from);
        let t = slide.anim.clamped_value().clamp(0., 1.);
        for (i, (rect, from)) in zip(&mut strip.thumbs, &slide.from).enumerate() {
            if carried == Some(i) {
                continue;
            }
            rect.loc.x = from + (rect.loc.x - from) * t;
        }
        strip
    }

    /// Arms [`RowSlide`] to ease from `from` — the positions the row was drawn at just
    /// before whatever change is about to be, or has just been, made.
    fn arm_row_slide(&mut self, from: Vec<f64>) {
        if from.len() != self.workspaces.len() {
            return;
        }
        self.thumb_row_slide = Some(RowSlide {
            from,
            anim: Animation::new(
                self.clock.clone(),
                0.,
                1.,
                0.,
                strip_transition_config(&self.options),
            ),
        });
    }

    /// The workspace index the row scrolls to follow: the live one, unless a click on the
    /// strip is holding it — see [`StripFreeze`].
    fn strip_focus(&self) -> f64 {
        match &self.thumb_scroll_freeze {
            Some(freeze) => freeze.focus,
            None => self.workspace_render_idx(),
        }
    }

    /// Let the row scroll again, easing it from where the freeze was holding it to where the
    /// active workspace puts it. The ordinary row ease, not one of its own: what a release owes
    /// is exactly what a drop or a reorder owes.
    fn release_strip_freeze(&mut self) {
        if self.thumb_scroll_freeze.is_none() {
            return;
        }
        let from = self.thumb_positions_now();
        self.thumb_scroll_freeze = None;
        // A fling still running would only scroll the row away again.
        self.thumb_kinetic = None;
        self.arm_row_slide(from);
    }

    /// Drop the hold outright, with no ease. For a visit boundary, where the row the freeze
    /// was holding is not on screen to ease away from.
    pub(super) fn clear_strip_freeze(&mut self) {
        self.thumb_scroll_freeze = None;
        self.thumb_edge_scroll = None;
        self.thumb_scroll_tracker = None;
        self.thumb_kinetic = None;
    }

    /// Fingers down on a sideways scroll of the row: catches a fling that is still running, and
    /// starts measuring the speed this one will be let go at.
    pub fn scroll_strip_begin(&mut self) {
        if let Some(kinetic) = &mut self.thumb_kinetic {
            kinetic.fling = None;
        }
        self.thumb_scroll_tracker = Some(SwipeTracker::new());
    }

    /// Whether this monitor's row has fingers on it — see [`Self::scroll_strip_begin`].
    pub fn is_strip_scrolling(&self) -> bool {
        self.thumb_scroll_tracker.is_some()
    }

    /// Scroll the row by `dx` pixels, eased in over the next frames (see [`StripKinetic`]).
    /// `timestamp` is the input event's, when this is a touchpad's. Returns whether there is a
    /// row to scroll.
    pub fn scroll_strip_smoothly(&mut self, dx: f64, timestamp: Option<Duration>) -> bool {
        if let (Some(tracker), Some(timestamp)) = (&mut self.thumb_scroll_tracker, timestamp) {
            tracker.push(dx, timestamp);
        }
        let can_scroll = self.thumbnail_strip_at_rest().is_some_and(|strip| {
            thumbnails::scrolled_focus(&strip, self.strip_focus(), 0.).is_some()
        });
        if !can_scroll {
            return false;
        }
        let now = self.clock.now();
        self.thumb_kinetic
            .get_or_insert(StripKinetic {
                pending: 0.,
                fling: None,
                last: now,
            })
            .pending += dx;
        true
    }

    /// Fingers up: the row flings on at the speed it was let go at.
    pub fn scroll_strip_end(&mut self, timestamp: Duration) {
        let Some(mut tracker) = self.thumb_scroll_tracker.take() else {
            return;
        };
        tracker.release(timestamp);
        let velocity = tracker.velocity();
        if velocity.abs() < STRIP_FLING_THRESHOLD {
            return;
        }
        let fling = Animation::decelerate(
            self.clock.clone(),
            0.,
            velocity,
            swipe_tracker::DECELERATION_TOUCHPAD,
            STRIP_FLING_THRESHOLD,
        );
        let now = self.clock.now();
        self.thumb_kinetic
            .get_or_insert(StripKinetic {
                pending: 0.,
                fling: None,
                last: now,
            })
            .fling = Some((fling, 0.));
    }

    /// Moves the row by this frame's share of [`StripKinetic`].
    fn advance_strip_kinetic(&mut self) {
        let Some(kinetic) = &mut self.thumb_kinetic else {
            return;
        };
        let now = self.clock.now();
        let dt = now.saturating_sub(kinetic.last);
        kinetic.last = now;

        let share = 1. - (-dt.as_secs_f64() / STRIP_SCROLL_SMOOTHING.as_secs_f64()).exp();
        let mut step = kinetic.pending * share;
        // The last of it in one go, rather than an ever-smaller tail.
        if (kinetic.pending - step).abs() < 0.5 {
            step = kinetic.pending;
        }
        kinetic.pending -= step;

        if let Some((anim, applied)) = &mut kinetic.fling {
            let value = anim.value();
            step += value - *applied;
            *applied = value;
            if anim.is_done() {
                kinetic.fling = None;
            }
        }
        let idle = kinetic.pending == 0. && kinetic.fling.is_none();

        // Stopped dead by an end of the row: what is left of the scroll has nowhere to go.
        if (!self.scroll_strip(step) && step != 0.) || idle {
            self.thumb_kinetic = None;
        }
    }

    /// Scroll the row sideways by `dx` pixels without activating anything — positive reveals
    /// more of it to the right. Returns whether it moved; a row that fits its band never does.
    ///
    /// **Divergence.** gnome-shell's row always fits (see [`StripFreeze`]), so it has nothing
    /// to scroll; ours scrolls to follow the active workspace, and this lets the rest of an
    /// overflowing row be looked at, and dropped onto, without switching to get there.
    pub fn scroll_strip(&mut self, dx: f64) -> bool {
        let Some(strip) = self.thumbnail_strip_at_rest() else {
            return false;
        };
        let focus = self.strip_focus();
        let Some(scrolled) = thumbnails::scrolled_focus(&strip, focus, dx) else {
            return false;
        };
        let unchanged = self
            .thumb_scroll_freeze
            .as_ref()
            .is_some_and(|f| f.scrolled && f.focus == scrolled);
        self.thumb_scroll_freeze = Some(StripFreeze {
            focus: scrolled,
            hold: None,
            scrolled: true,
        });
        !unchanged
    }

    /// [`Self::scroll_strip_smoothly`] by `thumbs` thumbnail widths.
    pub fn scroll_strip_by_thumbs(&mut self, thumbs: f64) -> bool {
        let Some(w) = self
            .thumbnail_strip_at_rest()
            .and_then(|strip| strip.thumbs.first().map(|thumb| thumb.size.w))
        else {
            return false;
        };
        self.scroll_strip_smoothly(thumbs * w, None)
    }

    /// Scroll the row while a drag rests near either end of its band, so a window can be
    /// carried to a workspace that was off screen when the drag began. `pos` is the drag's
    /// pointer on this monitor, if it is on this one; a thumbnail being carried along the row
    /// is a drag too, and speaks for itself. Called once a frame; returns whether the row moved.
    ///
    /// The speed ramps from nothing at the inner edge of the zone to
    /// [`STRIP_EDGE_SCROLL_SPEED`] at the band's edge, so drifting in to drop on a thumbnail
    /// half in view nudges the row rather than flinging it.
    pub fn strip_edge_scroll(&mut self, pos: Option<Point<f64, Logical>>) -> bool {
        let pos = pos.or(self.thumb_drag.map(|drag| drag.pos));
        let strip = pos.and_then(|_| self.thumbnail_strip_at_rest());
        let (Some(pos), Some(strip)) = (pos, strip) else {
            self.thumb_edge_scroll = None;
            return false;
        };
        let band = strip.band;
        let zone = strip
            .thumbs
            .first()
            .map_or(0., |thumb| thumb.size.w * STRIP_EDGE_SCROLL_ZONE);
        let depth = if !band.contains(pos) || zone <= 0. {
            0.
        } else if pos.x < band.loc.x + zone {
            -(band.loc.x + zone - pos.x) / zone
        } else if pos.x > band.loc.x + band.size.w - zone {
            (pos.x - (band.loc.x + band.size.w - zone)) / zone
        } else {
            0.
        };
        // A row that fits, or one already at the end being pushed against, has nothing to do;
        // dropping the clock there keeps it from claiming frames for a scroll that cannot move.
        let focus = self.strip_focus();
        let can_move = depth != 0.
            && thumbnails::scrolled_focus(&strip, focus, 0.)
                != thumbnails::scrolled_focus(&strip, focus, depth.signum());
        if !can_move {
            self.thumb_edge_scroll = None;
            return false;
        }

        let now = self.clock.now_unadjusted();
        let Some(last) = self.thumb_edge_scroll.replace(now) else {
            // The first frame in the zone only starts the clock.
            return false;
        };
        // Capped, so a frame that came late does not jump the row a long way at once.
        let dt = now.saturating_sub(last).min(Duration::from_millis(50));
        let speed = STRIP_EDGE_SCROLL_SPEED * strip.thumbs[0].size.w;
        let moved = self.scroll_strip(depth * speed * dt.as_secs_f64());
        if moved {
            if let Some(drag) = self.thumb_drag {
                // The row moved under a still pointer: the carried thumbnail may have crossed a
                // neighbour, which motion would otherwise be what notices.
                self.update_thumb_drag(drag.pos);
            }
        }
        moved
    }

    /// The pointer moved; `pos_within_output` is where it is on this monitor, or `None` if it is
    /// on another one. Returns whether the freeze state changed.
    ///
    /// The picker's counterpart ([`Workspace::expose_pointer_moved`](super::workspace::Workspace))
    /// re-checks its own hover at expiry, because a close button can leave a hover behind with no
    /// motion to clear it. Nothing here can: the pointer entering the band always arrives as a
    /// motion, which puts the hold back to indefinite, so a hold that ran out is a pointer that
    /// was last seen outside the row.
    /// Point the strip's drop affordance at `idx`, or at nothing.
    ///
    /// Re-arms the linger whenever the gap changes, so a drag sweeping across the row leaves
    /// a trail of hairlines and parts it nowhere. Called from every recomputation of the
    /// insert hint, which is the one place that knows where the pointer is aiming.
    pub(super) fn note_placeholder_linger(&mut self, idx: Option<usize>) {
        let Some(idx) = idx else {
            self.thumb_placeholder_linger = None;
            return;
        };
        if self
            .thumb_placeholder_linger
            .as_ref()
            .is_some_and(|l| l.idx == idx)
        {
            return;
        }
        let hold = Animation::new(
            self.clock.clone(),
            0.,
            1.,
            0.,
            synoik_config::Animation {
                // Deliberately **not** the animation switch: this is a dwell, not a
                // transition. Turning animations off must not make the row part the instant
                // a drag crosses a gap — that is the behaviour the linger exists to stop.
                off: false,
                kind: synoik_config::animations::Kind::Easing(
                    synoik_config::animations::EasingParams {
                        duration_ms: PLACEHOLDER_LINGER_MS,
                        curve: synoik_config::animations::Curve::Linear,
                    },
                ),
            },
        );
        self.thumb_placeholder_linger = Some(PlaceholderLinger { idx, hold });
    }

    pub(super) fn strip_pointer_moved(
        &mut self,
        pos_within_output: Option<Point<f64, Logical>>,
    ) -> bool {
        let Some(freeze) = &self.thumb_scroll_freeze else {
            return false;
        };
        if freeze.scrolled {
            return false;
        }
        // Laying the row out to answer this is only worth it once a freeze exists to answer for.
        let over_band = pos_within_output.is_some_and(|pos| self.strip_band_contains(pos));
        if over_band {
            let changed = freeze.hold.is_some();
            self.thumb_scroll_freeze.as_mut().unwrap().hold = None;
            return changed;
        }
        if freeze.hold.is_some() {
            return false;
        }
        let hold = Animation::new(
            self.clock.clone(),
            0.,
            1.,
            0.,
            synoik_config::Animation {
                off: self.options.animations.overview_open_close.0.off,
                kind: synoik_config::animations::Kind::Easing(
                    synoik_config::animations::EasingParams {
                        duration_ms: STRIP_FREEZE_MS,
                        curve: synoik_config::animations::Curve::Linear,
                    },
                ),
            },
        );
        self.thumb_scroll_freeze.as_mut().unwrap().hold = Some(hold);
        true
    }

    /// Whether this row's band covers the point.
    fn strip_band_contains(&self, pos_within_output: Point<f64, Logical>) -> bool {
        self.thumbnail_strip()
            .is_some_and(|strip| strip.band.contains(pos_within_output))
    }

    /// Eases the row from where it stood with a just-closed workspace still in it to where
    /// it stands without — see [`CloseSlide`]. The survivors keep their identity
    /// (`thumbs[i]` is still `workspaces[i]`); only their positions are interpolated.
    ///
    /// `focus` is the row's effective focus ([`Self::strip_focus`]), threaded in rather than
    /// re-read: a close during a scroll freeze must lay its *before* row at the frozen scroll
    /// too, or the survivors ease out of positions the row was never drawn at.
    fn apply_close_slide(
        &self,
        mut strip: Strip,
        lay: &dyn Fn(usize, f64) -> Strip,
        focus: f64,
    ) -> Strip {
        let Some(slide) = &self.thumb_close_slide else {
            return strip;
        };
        let t = slide.anim.clamped_value().clamp(0., 1.);

        // The row as it was: one more workspace, and the focus index shifted back up if the
        // closed one sat above the active workspace.
        let focus_before = focus + f64::from(u8::from(slide.active_was_below));
        let before = lay(self.workspaces.len() + 1, focus_before);

        for (i, rect) in strip.thumbs.iter_mut().enumerate() {
            // Map this survivor back onto the slot it held in the old row.
            let was = if i < slide.removed_idx { i } else { i + 1 };
            let Some(from) = before.thumbs.get(was) else {
                continue;
            };
            rect.loc.x = from.loc.x + (rect.loc.x - from.loc.x) * t;
        }
        strip
    }

    /// Re-lays a strip around a reorder drag: the dragged thumbnail follows the
    /// pointer, and the others close up and part around the slot it would land
    /// in.
    ///
    /// The returned `thumbs` stay in **workspace order** (`thumbs[i]` belongs to
    /// `workspaces[i]`), which is what every consumer — rendering, `thumb_under`,
    /// `drop_target` — assumes.
    fn apply_thumb_drag(&self, mut strip: Strip) -> Strip {
        let Some(drag) = self.thumb_drag else {
            return strip;
        };
        if drag.from >= strip.thumbs.len() {
            return strip;
        }

        // Where it would land, and hence the order the others take.
        let target = thumb_drag_target(&strip, drag);
        let mut order: Vec<usize> = (0..strip.thumbs.len())
            .filter(|i| *i != drag.from)
            .collect();
        order.insert(target.min(order.len()), drag.from);

        let slots: Vec<_> = strip.thumbs.clone();
        for (slot, ws) in order.into_iter().enumerate() {
            strip.thumbs[ws].loc = slots[slot].loc;
        }
        // …and the dragged one is wherever the pointer holds it.
        strip.thumbs[drag.from].loc.x = drag.pos.x - drag.grab_offset;

        strip
    }

    /// Opens the row for the workspace a drop at `pos` would **append**, by however close
    /// the drag has come to earning it — the reveal reaches 1 when the pointer is on the
    /// trailing workspace, which is exactly where a drop creates one, so the row is
    /// already in its final shape by the time the button comes up.
    ///
    /// Only the trailing workspace arms this way. An interior gap is a target you have to
    /// aim into, and a proximity ramp would have the row breathing open a gap under the
    /// pointer wherever it went; those keep the fixed pill
    /// (`thumbnails::PLACEHOLDER_WIDTH`).
    ///
    /// `None` while no drag is in flight, which is what eases the slot back shut.
    pub fn update_thumb_phantom(&mut self, pos: Option<Point<f64, Logical>>) {
        let target = pos.and_then(|pos| self.phantom_target(pos));
        let refused = pos.is_some_and(|pos| {
            self.full_phantom_slot()
                .is_some_and(|slot| slot.contains(pos))
        });

        match (&mut self.thumb_phantom, target) {
            (Some(slot), Some((idx, reveal))) if slot.idx == idx => {
                slot.reveal = reveal;
                slot.closing = None;
                slot.refused = refused;
            }
            (_, Some((idx, reveal))) => {
                self.thumb_phantom = Some(PhantomSlot {
                    idx,
                    reveal,
                    closing: None,
                    refused,
                });
            }
            (Some(slot), None) => {
                if slot.closing.is_none() {
                    // Ease shut from wherever the drag left it, and retire once closed
                    // (`update_app_grid_expand`).
                    slot.closing = Some(Animation::new(
                        self.clock.clone(),
                        slot.reveal,
                        0.,
                        0.,
                        strip_transition_config(&self.options),
                    ));
                }
            }
            (None, None) => (),
        }
    }

    /// Retires the phantom slot at the end of a drop.
    ///
    /// If the drop earned the workspace, the new thumbnail takes over the slot exactly as
    /// it stood — same place, same width, since a drop can only land there with the slot
    /// fully open — and the row eases into its recentred shape from `was`, the positions
    /// the caller snapshotted before the drop. If it did not earn one, the slot eases shut
    /// and the row, which never moved, has nothing to do.
    pub fn settle_thumb_phantom(&mut self, created: bool, was: Vec<f64>) {
        if !created {
            self.update_thumb_phantom(None);
            return;
        }
        let had_slot = self.thumb_phantom.take().is_some();
        // Only a drop into the slot owes the row a move. A drop that grew the row some
        // other way — an interior insert, a window arriving from elsewhere — is not what
        // was snapshotted, and easing to it from the wrong row is worse than not easing.
        if had_slot && was.len() == self.workspaces.len() {
            self.arm_row_slide(was);
        }
    }

    /// The row as drawn right now, the phantom's slot appended — the snapshot
    /// [`Self::settle_thumb_phantom`] eases away from.
    pub fn thumb_positions_now(&self) -> Vec<f64> {
        let Some(strip) = self.thumbnail_strip() else {
            return Vec::new();
        };
        strip
            .thumbs
            .iter()
            .map(|r| r.loc.x)
            .chain(strip.phantom.map(|(r, _)| r.loc.x))
            .collect()
    }

    /// Where the row would open, and by how much, for a drag at `pos`.
    fn phantom_target(&self, pos: Point<f64, Logical>) -> Option<(usize, f64)> {
        // At rest, always: the reveal must not be a function of the row it is widening,
        // or opening the slot moves the thumbnail the distance is measured to and the two
        // chase each other. See [`PhantomSlot`].
        let strip = self.thumbnail_strip_at_rest()?;
        let last = *strip.thumbs.last()?;

        // A drag aimed into an interior gap means *that* gap, and the pill is what marks
        // it. Opening the end slot as well — which proximity alone would do, since an
        // interior gap near the end of the row is within a thumbnail's width of the
        // trailing one — would have the row pointing at a workspace the drop is not
        // going to create.
        if let Some(thumbnails::DropTarget::NewAt(idx)) = strip.drop_target(pos) {
            if idx < strip.thumbs.len() {
                return None;
            }
        }

        // A drop on the trailing workspace fills it, and `clean_up_workspaces` appends a
        // fresh empty one after it — so the slot that opens is the one past the end, and
        // the trailing thumbnail and that slot are one target: both drops grow the row.
        //
        // The ramp is measured to that whole target, not to the thumbnail alone, so a
        // pointer anywhere a drop would land finds the slot already all the way open —
        // which is what lets the drop hand a full-width slot over to a full-width
        // thumbnail with no jump in between.
        let idx = strip.thumbs.len();
        let slot = self.full_phantom_slot()?;
        let target = last.merge(slot);
        let reveal = 1. - (distance_to(target, pos) / last.size.w).clamp(0., 1.);
        (reveal > 0.).then_some((idx, reveal))
    }

    /// The slot the row would hold open for an appended workspace, fully revealed — the
    /// box the drag is aiming at, whatever the reveal happens to be right now.
    fn full_phantom_slot(&self) -> Option<Rectangle<f64, Logical>> {
        let phantom = thumbnails::Phantom {
            idx: self.workspaces.len(),
            reveal: 1.,
            emerge: 0.,
            refused: false,
        };
        Some(self.lay_strip(Some(phantom))?.phantom?.0)
    }

    /// Picks up the thumbnail at `idx` for reordering (**divergence**, see
    /// [`ThumbDrag`]). Returns whether there was a thumbnail there to pick up.
    pub fn begin_thumb_drag(&mut self, idx: usize, pos: Point<f64, Logical>) -> bool {
        let Some(strip) = self.thumbnail_strip_at_rest() else {
            return false;
        };
        let Some(rect) = strip.thumbs.get(idx) else {
            return false;
        };
        let frac = (pos.x - rect.loc.x) / rect.size.w;
        self.begin_thumb_drag_at(idx, pos, frac)
    }

    /// Picks the thumbnail at `idx` up with the pointer `frac` of the way across it.
    ///
    /// The fraction, rather than a pixel offset, is what a drag arriving from another display
    /// carries: two displays' rows are different widths, so the same offset would land the pointer
    /// somewhere else on the thumbnail, or clean off it.
    fn begin_thumb_drag_at(&mut self, idx: usize, pos: Point<f64, Logical>, frac: f64) -> bool {
        let Some(strip) = self.thumbnail_strip_at_rest() else {
            return false;
        };
        let Some(rect) = strip.thumbs.get(idx) else {
            return false;
        };
        self.thumb_drag = Some(ThumbDrag {
            from: idx,
            grab_offset: frac * rect.size.w,
            pos,
        });
        true
    }

    /// Where an incoming thumbnail would land in this row: past every thumbnail the pointer is
    /// already beyond the middle of.
    ///
    /// Measured against the row **at rest**, the same reference
    /// [`thumb_drag_target`] takes its answer by — the row as drawn is mid-slide half the time.
    pub fn thumb_drop_idx(&self, pos: Point<f64, Logical>) -> usize {
        let Some(strip) = self.thumbnail_strip_at_rest() else {
            return 0;
        };
        strip
            .thumbs
            .iter()
            .filter(|rect| pos.x >= rect.loc.x + rect.size.w / 2.)
            .count()
    }

    /// Hands the carried thumbnail off to another display: takes its workspace out of this
    /// monitor and ends the drag, leaving the row to close up behind it.
    ///
    /// Returns the workspace, the index it was carried from, and how far across the thumbnail the
    /// pointer had hold of it.
    pub fn take_dragged_workspace(&mut self) -> Option<(Workspace<W>, usize, f64)> {
        let drag = self.thumb_drag?;
        let frac = self
            .thumbnail_strip_at_rest()
            .and_then(|strip| {
                strip
                    .thumbs
                    .get(drag.from)
                    .map(|r| drag.grab_offset / r.size.w)
            })
            .unwrap_or(0.5);

        let was = self.thumb_xs();
        self.thumb_drag = None;
        let ws = self.remove_workspace_by_idx(drag.from);
        self.arm_row_slide_by_id(was);

        Some((ws, drag.from, frac))
    }

    /// Takes over a workspace carried from another display, dropping it into the row at `idx` and
    /// continuing the drag here.
    /// `shed_to` is the count this display had before the carry last left it, if it has been here
    /// before — see [`Self::shed_carry_padding_to`]. It is shed *before* the drag is re-armed, and
    /// that order is the point: shedding renumbers the row, and a drag armed on a stale index
    /// carries the wrong workspace.
    pub fn take_over_dragged_workspace(
        &mut self,
        ws: Workspace<W>,
        idx: usize,
        frac: f64,
        pos: Point<f64, Logical>,
        shed_to: Option<usize>,
    ) {
        // `insert_workspace` refuses to put anything past the trailing empty, so the index it
        // actually used has to be clamped the same way here.
        let idx = idx.min(self.workspaces.len().saturating_sub(1));

        let was = self.thumb_xs();
        let id = ws.id();
        self.insert_workspace(ws, idx, false);
        if let Some(n) = shed_to {
            self.shed_carry_padding_to(n);
        }
        self.arm_row_slide_by_id(was);

        let Some(idx) = self.workspaces.iter().position(|ws| ws.id() == id) else {
            return;
        };
        self.begin_thumb_drag_at(idx, pos, frac);
    }

    /// Sheds the empty desktops this display was padded with while a carried workspace was away,
    /// back down to the `n` it had before the carry left it.
    ///
    /// A workspace leaving cannot leave the row short — [`Self::remove_workspace_by_idx`] restores
    /// the trailing empty and `MIN_NUM_WORKSPACES` on the way out — so a carry that wanders across
    /// a seam and comes back would otherwise hand the display an extra empty desktop per round
    /// trip, which the user then has to close by hand.
    ///
    /// Never sheds more than was added, and never a desktop with windows or a name. *Which* empty
    /// goes is not defined beyond that: empty unnamed desktops are indistinguishable, and the last
    /// one that is not the trailing empty is the cheapest to take.
    pub fn shed_carry_padding_to(&mut self, n: usize) {
        while self.workspaces.len() > n.max(MIN_NUM_WORKSPACES) {
            let Some(idx) = (0..self.workspaces.len() - 1)
                .rev()
                .find(|&i| !self.workspaces[i].has_windows_or_name())
            else {
                break;
            };
            self.remove_workspace_by_idx(idx);
        }
    }

    /// Makes this monitor the workspace's home (niri's `original_output`), which is what an
    /// **explicit** move means and an evacuation does not — `docs/fork/multi-display.md` §2.
    pub fn rehome_workspace(&mut self, idx: usize) {
        if let Some(ws) = self.workspaces.get_mut(idx) {
            ws.original_output = OutputIdentity::from_output(&self.output);
        }
        self.stamp_home_ordinals();
    }

    /// Keeps every workspace's [home ordinal](Workspace::home_ordinal) true for this strip.
    ///
    /// Two rules, because a strip holds two kinds of workspace:
    ///
    /// - **This display's own** get their rank among the own group. All of them are here, so the
    ///   rank is the position, and adding or reordering one is reflected immediately.
    /// - **Visitors**, evacuated from a display that is away, keep their *set* of ordinals and only
    ///   permute it to match the order they are in now. Their group is incomplete — the empties of
    ///   it are parked, not here — so re-ranking them would close the holes in the arrangement
    ///   their display is going to come back to. Permuting honours a reorder the user makes while
    ///   they are visiting without inventing positions for the ones that are not here.
    fn stamp_home_ordinals(&mut self) {
        let mut own_rank = 0;
        let mut visiting = Vec::new();
        for idx in 0..self.workspaces.len() {
            if self.workspaces[idx]
                .original_output
                .matches_output(&self.output)
            {
                self.workspaces[idx].home_ordinal = own_rank;
                own_rank += 1;
            } else {
                visiting.push(idx);
            }
        }

        let mut done = vec![false; visiting.len()];
        for i in 0..visiting.len() {
            if done[i] {
                continue;
            }

            let group: Vec<usize> = (i..visiting.len())
                .filter(|&j| {
                    self.workspaces[visiting[j]]
                        .original_output
                        .matches(&self.workspaces[visiting[i]].original_output)
                })
                .collect();

            let mut slots: Vec<usize> = group
                .iter()
                .map(|&j| self.workspaces[visiting[j]].home_ordinal)
                .collect();
            slots.sort_unstable();

            for (&j, slot) in group.iter().zip(slots) {
                self.workspaces[visiting[j]].home_ordinal = slot;
                done[j] = true;
            }
        }
    }

    /// Follows the pointer, and eases the row apart when the carried thumbnail crosses a
    /// neighbour rather than letting the neighbour jump to its new slot.
    pub fn update_thumb_drag(&mut self, pos: Point<f64, Logical>) {
        let Some(drag) = self.thumb_drag else {
            return;
        };
        // Snapshotted before the move, because the crossing is decided by it.
        let was = self.thumb_xs();

        if let Some(drag) = &mut self.thumb_drag {
            drag.pos = pos;
        }

        let Some(strip) = self.thumbnail_strip_at_rest() else {
            return;
        };
        let moved = ThumbDrag { pos, ..drag };
        if thumb_drag_target(&strip, moved) != thumb_drag_target(&strip, drag) {
            self.arm_row_slide_by_id(was);
        }
    }

    /// Where each thumbnail is drawn right now, tagged with whose it is.
    ///
    /// By identity, not by index, because the callers snapshot *before* a move that can
    /// renumber the row — and [`Self::move_workspace_to_idx`] does more than shuffle: it
    /// appends an empty workspace when the moved one lands last, and reaps empties on the
    /// way out. A positional snapshot would silently skew by one.
    fn thumb_xs(&self) -> Vec<(WorkspaceId, f64)> {
        let Some(strip) = self.thumbnail_strip() else {
            return Vec::new();
        };
        zip(&self.workspaces, &strip.thumbs)
            .map(|(ws, rect)| (ws.id(), rect.loc.x))
            .collect()
    }

    /// Arms [`RowSlide`] from a [`Self::thumb_xs`] snapshot taken before the row was
    /// renumbered. A workspace the snapshot does not know starts where it belongs, so it
    /// simply appears rather than flying in from an address it never had.
    fn arm_row_slide_by_id(&mut self, was: Vec<(WorkspaceId, f64)>) {
        let Some(rest) = self.thumbnail_strip_at_rest() else {
            return;
        };
        if rest.thumbs.len() != self.workspaces.len() {
            return;
        }
        let from = zip(&self.workspaces, &rest.thumbs)
            .map(|(ws, rect)| {
                was.iter()
                    .find(|(id, _)| *id == ws.id())
                    .map_or(rect.loc.x, |(_, x)| *x)
            })
            .collect();
        self.arm_row_slide(from);
    }

    /// Ends the drag, reordering the workspaces to where the thumbnail was
    /// dropped. Returns whether anything moved.
    pub fn finish_thumb_drag(&mut self) -> Option<usize> {
        // Taken while the drag is still on, so the carried thumbnail's snapshot is the box
        // it was let go at: it flies from there into its slot rather than appearing in it.
        let was = self.thumb_xs();

        let drag = self.thumb_drag.take()?;
        let strip = self.thumbnail_strip_at_rest()?;
        let target = thumb_drag_target(&strip, drag);
        if target == drag.from {
            // Nothing reordered, but the thumbnail is still out where the pointer left it.
            self.arm_row_slide_by_id(was);
            return Some(target);
        }
        self.move_workspace_to_idx(drag.from, target);
        self.arm_row_slide_by_id(was);
        Some(target)
    }

    /// Drops the drag without reordering (the overview closing under it, a
    /// cancelled grab).
    /// Whether a thumbnail is currently being carried along the strip.
    pub fn is_thumb_dragging(&self) -> bool {
        self.thumb_drag.is_some()
    }

    pub fn cancel_thumb_drag(&mut self) {
        let was = self.thumb_xs();
        if self.thumb_drag.take().is_some() {
            self.arm_row_slide_by_id(was);
        }
    }

    /// Whether a reorder drag is under way.
    pub fn thumb_drag_active(&self) -> bool {
        self.thumb_drag.is_some()
    }

    /// How far the strip is displaced from its resting place by the overview transition — zero
    /// once it is open, and what the row is drawn with while it slides in or out.
    ///
    /// Every rect the strip's *chrome* is placed by carries it too: a label or a close button
    /// placed at rest while the thumbnail it belongs to slides away stays behind on screen, at
    /// full size, attached to nothing.
    fn strip_slide(&self, strip: &Strip) -> Point<f64, Logical> {
        let Some(progress) = self.strip_progress() else {
            return Point::default();
        };
        Point::from((0., self.thumbnail_slide_offset(strip, progress)))
    }

    /// The band the strip is clipped to, where it currently is. Everything the strip draws is
    /// clipped to it, chrome included — a row scrolls, and a label whose thumbnail has been
    /// scrolled out of the band must go with it.
    pub fn thumbnail_band(&self) -> Option<Rectangle<f64, Logical>> {
        let strip = self.thumbnail_strip()?;
        let slide = self.strip_slide(&strip);
        Some(Rectangle::new(strip.band.loc + slide, strip.band.size))
    }

    /// The strip slides in from above the screen with the overview
    /// transition (gnome-shell translates its box in and out).
    ///
    /// Divergence: gnome-shell instead eases `expandFraction` into the box
    /// height when the strip appears mid-overview; we fold the expand into the
    /// same slide, so the strip slides down as the picker makes room for it.
    fn thumbnail_slide_offset(&self, strip: &Strip, progress: f64) -> f64 {
        let bounds = strip.bounds();
        let extent = bounds.loc.y + bounds.size.h + thumbnails::INDICATOR_WIDTH;
        -extent * (1. - progress)
    }

    /// The workspace whose strip thumbnail is under the position.
    pub fn thumbnail_workspace_under(
        &self,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<&Workspace<W>> {
        let strip = self.thumbnail_strip()?;
        let idx = strip.thumb_under(pos_within_output)?;
        Some(&self.workspaces[idx])
    }

    /// Whether anything is showing the picker's spread here — see `Layout::remove_window`.
    /// The peek renders it with the overview shut, and `peek_progress` is restated every frame
    /// from the pointer's distance to the strip, so a non-zero one *is* a peek in progress.
    pub(super) fn picker_showing(&self) -> bool {
        self.overview_open || self.peek_progress > 0.
    }

    pub(super) fn set_peek_progress(&mut self, progress: f64) {
        self.peek_progress = progress;
    }

    pub(super) fn set_overview_progress(&mut self, progress: Option<&super::OverviewProgress>) {
        let prev_render_idx = self.workspace_render_idx();
        self.overview_progress = progress.map(OverviewProgress::from);
        let new_render_idx = self.workspace_render_idx();

        // If the view jumped (can happen when going from corrected to uncorrected render_idx, for
        // example when toggling the overview in the middle of an overview animation), then restart
        // the workspace switch to avoid jumps.
        if prev_render_idx != new_render_idx {
            if let Some(WorkspaceSwitch::Animation(anim)) = &mut self.workspace_switch {
                // FIXME: maintain velocity.
                *anim = anim.restarted(prev_render_idx, anim.to(), 0.);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn overview_progress_value(&self) -> Option<f64> {
        self.overview_progress.as_ref().map(|p| p.value())
    }

    pub fn workspace_render_idx(&self) -> f64 {
        // If workspace switch and overview progress are matching animations, then compute a
        // correction term to make the movement appear monotonic.
        if let (
            Some(WorkspaceSwitch::Animation(switch_anim)),
            Some(OverviewProgress::Animation(progress_anim)),
        ) = (&self.workspace_switch, &self.overview_progress)
        {
            if switch_anim.start_time() == progress_anim.start_time()
                && (switch_anim.duration().as_secs_f64() - progress_anim.duration().as_secs_f64())
                    .abs()
                    <= 0.001
            {
                #[rustfmt::skip]
                // How this was derived:
                //
                // - Assume we're animating a zoom + switch. Consider switch "from" and "to".
                //   These are render_idx values, so first workspace to second would have switch
                //   from = 0. and to = 1. regardless of the zoom level.
                //
                // - At the start, the point at "from" is at Y = 0. We're moving the point at "to"
                //   to Y = 0. We want this to be a monotonic motion in apparent coordinates (after
                //   zoom).
                //
                // - Height at the start:
                //   from_height = (size.h + gap) * from_zoom.
                //
                // - Current height:
                //   current_height = (size.h + gap) * zoom.
                //
                // - We're moving the "to" point to Y = 0:
                //   to_y = 0.
                //
                // - The initial position of the point we're moving:
                //   from_y = (to - from) * from_height.
                //
                // - We want this point to travel monotonically in apparent coordinates:
                //   current_y = from_y + (to_y - from_y) * progress,
                //   where progress is from 0 to 1, equals to the animation progress (switch and
                //   zoom are the same since they are synchronized).
                //
                // - Derive the Y of the first workspace from this:
                //   first_y = current_y - to * current_height.
                //
                // Now, let's substitute and rearrange the terms.
                //
                // - current_y = from_y + (0 - (to - from) * from_height) * progress
                // - progress = (switch_anim.value() - from) / (to - from)
                // - current_y = from_y - (to - from) * from_height * (switch_anim.value() - from) / (to - from)
                // - current_y = from_y - from_height * (switch_anim.value() - from)
                // - first_y = from_y - from_height * (switch_anim.value() - from) - to * current_height
                // - first_y = (to - from) * from_height - from_height * (switch_anim.value() - from) - to * current_height
                // - first_y = to * from_height - switch_anim.value() * from_height - to * current_height
                // - first_y = -switch_anim.value() * from_height + to * (from_height - current_height)
                let from = progress_anim.from();
                let from_zoom = self.zoom_at(Some(from));
                let from_ws_extent_with_gap = self.workspace_extent_with_gap(from_zoom);

                let zoom = self.overview_zoom();
                let ws_extent_with_gap = self.workspace_extent_with_gap(zoom);

                let first_ws_pos = -switch_anim.value() * from_ws_extent_with_gap
                    + switch_anim.to() * (from_ws_extent_with_gap - ws_extent_with_gap);

                return -first_ws_pos / ws_extent_with_gap;
            }
        };

        if let Some(switch) = &self.workspace_switch {
            switch.current_idx()
        } else {
            self.active_workspace_idx as f64
        }
    }

    /// How far the workspace strip travels during one frame's exposure, in logical pixels along
    /// the strip axis — the radius of the switch's motion blur. `None` when there should be none.
    ///
    /// **Divergence from gnome-shell (approved 2026-09-17).** GNOME never faces this: a keyboard
    /// switch there lays out only the two workspaces involved, adjacent, so seven-to-one slides
    /// exactly as far as two-to-one (`workspaceAnimation.js:436-459`). We keep niri's continuous
    /// strip because scrolling past the workspaces in between is what tells you *where* you went,
    /// and blur the sweep instead of shortening it. See
    /// `docs/fork/workspace-switch-motion-blur.md`.
    ///
    /// The travel is never differenced between frames, so it does not depend on when frames
    /// actually landed — a dropped frame must not change how the next one is blurred. An animation
    /// is read off its curve around `now`; a swipe under the finger has no curve, and is read off
    /// where the strip has been over the exposure just ended.
    pub fn workspace_switch_motion(&self) -> Option<f64> {
        let switch = self.workspace_switch.as_ref()?;

        // A switch that runs *with* an overview zoom has a rendered index corrected against the
        // zoom's own curve (see [`Self::workspace_render_idx`]), so this animation alone no longer
        // describes what moves. Leave it alone: the workspaces are shrinking into the overview
        // there, not sweeping past, and a smear along the strip axis would be claiming travel that
        // is only one component of what the eye is following.
        if matches!(self.overview_progress, Some(OverviewProgress::Animation(_))) {
            return None;
        }

        let travel_idx = match switch {
            WorkspaceSwitch::Animation(_) => {
                let now = self.clock.now();
                // The exposure is a wall-clock quantity, but the curve is sampled in *clock*
                // time, which `org.synoik.animations speed` scales. At half speed one real frame
                // advances the animation half as far, so without this the smear would claim twice
                // the travel that actually lands on screen — and slow motion is exactly when
                // someone is looking closely.
                let half = MOTION_BLUR_EXPOSURE.mul_f64(self.clock.rate()) / 2;
                (switch.current_idx_at(now + half)
                    - switch.current_idx_at(now.saturating_sub(half)))
                .abs()
            }
            // A drag-and-drop edge scroll is the pointer parked on an edge, not a hand sweeping.
            WorkspaceSwitch::Gesture(gesture) if gesture.dnd_last_event_time.is_some() => {
                return None;
            }
            // Under the finger: real time, so the animation speed does not apply.
            WorkspaceSwitch::Gesture(gesture) => gesture.travel_idx(self.clock.now_unadjusted()),
        };
        let extent = self.workspace_extent_with_gap(self.overview_zoom());
        let mut travel = travel_idx * extent;

        // A switch the user is steering — the swipe, or a fling it was eased into — tracks their
        // hand, and only smears once it moves fast enough to strobe; a flick's fling smears like
        // a keyboard switch. See [`SWIPE_MOTION_BLUR_THRESHOLD`].
        if self.workspace_switch_from_gesture && !self.workspace_switch_flung {
            let threshold = SWIPE_MOTION_BLUR_THRESHOLD * extent;
            if threshold > 0. {
                travel *= ((travel - threshold) / threshold).clamp(0., 1.);
            }
        }

        if travel < MOTION_BLUR_MIN_TRAVEL {
            return None;
        }

        // Cap so a pathological velocity cannot ask for more pyramid than the chain was built
        // with. Past about a screen of travel per frame the smear is a uniform wash anyway, so the
        // clamp costs nothing anyone can see.
        let axis_extent = if self.workspaces_horizontal() {
            self.view_size.w
        } else {
            self.view_size.h
        };
        Some(travel.min(axis_extent * MOTION_BLUR_MAX_TRAVEL_FACTOR))
    }

    pub fn workspaces_render_geo(&self) -> impl Iterator<Item = Rectangle<f64, Logical>> {
        let scale = self.scale.fractional_scale();
        let zoom = self.overview_zoom();
        let horizontal = self.workspaces_horizontal();

        let ws_size = self.workspace_size(zoom);
        let (first_ws_pos, ws_extent_with_gap) = self.workspaces_strip_axis(zoom);

        let static_offset = self.workspaces_static_offset(zoom);

        let first_ws_pos = round_logical_in_physical(scale, first_ws_pos);

        // The *slot* keeps the full workspace size, so neither the row's advance
        // nor its centered anchor move; only the workspace drawn in it shrinks,
        // about the slot's center like gnome-shell's centered pivot.
        let ramp = self.workspace_inactive_ramp();
        let distance = self.workspace_inactive_distance();
        let view_size = self.view_size;

        // Return position for one-past-last workspace too.
        (0..=self.workspaces.len()).map(move |idx| {
            let pos = first_ws_pos + idx as f64 * ws_extent_with_gap;
            let loc = if horizontal {
                Point::from((pos, 0.))
            } else {
                Point::from((0., pos))
            };
            let loc = loc + static_offset;

            let ws_scale = workspace_render_scale(distance, idx, ramp);
            let size = if ws_scale == 1. {
                ws_size
            } else {
                let size = view_size.upscale(zoom * ws_scale);
                size.to_physical_precise_ceil(scale).to_logical(scale)
            };
            let loc = loc + Point::from(((ws_size.w - size.w) / 2., (ws_size.h - size.h) / 2.));

            // Even though all components that go into loc are rounded to physical pixels, the
            // floating point addition may lose precision. This can result for example in the
            // current workspace having y = 0.0000000000002 and thus missing pointer hits at the
            // monitor edge with y = 0. So, post-round the location too.
            let loc = loc.to_physical_precise_round(scale).to_logical(scale);

            Rectangle::new(loc, size)
        })
    }

    pub fn workspaces_with_render_geo(
        &self,
    ) -> impl Iterator<Item = (&Workspace<W>, Rectangle<f64, Logical>)> {
        let output_geo = Rectangle::from_size(self.view_size);

        let geo = self.workspaces_render_geo();
        zip(self.workspaces.iter(), geo)
            // Cull out workspaces outside the output.
            .filter(move |(_ws, geo)| geo.intersection(output_geo).is_some())
    }

    pub fn workspaces_with_render_geo_idx(
        &self,
    ) -> impl Iterator<Item = ((usize, &Workspace<W>), Rectangle<f64, Logical>)> {
        let output_geo = Rectangle::from_size(self.view_size);

        let geo = self.workspaces_render_geo();
        zip(self.workspaces.iter().enumerate(), geo)
            // Cull out workspaces outside the output.
            .filter(move |(_ws, geo)| geo.intersection(output_geo).is_some())
    }

    pub fn workspaces_with_render_geo_mut(
        &mut self,
        cull: bool,
    ) -> impl Iterator<Item = (&mut Workspace<W>, Rectangle<f64, Logical>)> {
        let output_geo = Rectangle::from_size(self.view_size);

        let geo = self.workspaces_render_geo();
        zip(self.workspaces.iter_mut(), geo)
            // Cull out workspaces outside the output.
            .filter(move |(_ws, geo)| !cull || geo.intersection(output_geo).is_some())
    }

    pub fn workspace_under(
        &self,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<(&Workspace<W>, Rectangle<f64, Logical>)> {
        let horizontal = self.workspaces_horizontal();
        let (ws, geo) = self.workspaces_with_render_geo().find_map(|(ws, geo)| {
            // Extend the cross axis to the entire output.
            let bounds = if horizontal {
                Rectangle::new(
                    Point::from((geo.loc.x, 0.)),
                    Size::from((geo.size.w, self.view_size.h)),
                )
            } else {
                Rectangle::new(
                    Point::from((0., geo.loc.y)),
                    Size::from((self.view_size.w, geo.size.h)),
                )
            };

            bounds.contains(pos_within_output).then_some((ws, geo))
        })?;
        Some((ws, geo))
    }

    pub fn workspace_under_narrow(
        &self,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<&Workspace<W>> {
        self.workspaces_with_render_geo()
            .find_map(|(ws, geo)| geo.contains(pos_within_output).then_some(ws))
    }

    /// Every window preview showing its picker overlay on this monitor: the
    /// window, where it draws in output coordinates, and how far the overlay has
    /// faded in (`showOverlay`, `windowPreview.js:310`).
    pub fn preview_overlays(&self) -> Vec<(W::Id, Rectangle<f64, Logical>, f64)> {
        // Overlays are a property of the state, not of the last pointer motion: opening the app
        // grid drops them even if the pointer never moves (`_syncOverlay`, `workspace.js:775-777`
        // — see `window_under`).
        if self.app_grid_leg() > 0. {
            return Vec::new();
        }
        // Only previews actually *showing* an overlay: two hit tests rely on that
        // (`preview_hover_under`, `preview_close_under`) to avoid arming a hover
        // from a button that is not drawn.
        let mut overlays = self.preview_rects();
        overlays.retain(|(_, _, hover)| *hover > 0.);
        overlays
    }

    /// The app icon's scale on the overview axis — `_updateIconScale`
    /// (`windowPreview.js:238-252`): `1 - |WINDOW_PICKER - currentState|`, which on
    /// our two legs is the open progress times what is left of the app-grid one. 0
    /// draws no icon, which is also the reference's "the transition never touches
    /// WINDOW_PICKER" case.
    pub fn preview_icon_scale(&self) -> f64 {
        self.expose_progress().unwrap_or(0.) * (1. - self.app_grid_leg())
    }

    /// Every drawn window preview and its hover alpha — the shared source of
    /// [`preview_overlays`](Self::preview_overlays) (hover-gated chrome) and of the
    /// app icon, which is *not* hover-gated and survives into the app-grid
    /// transition while its scale ramps out.
    pub fn preview_rects(&self) -> Vec<(W::Id, Rectangle<f64, Logical>, f64)> {
        if self.app_expose.is_some() {
            // On its way out it shows no overlay, as the picker shows none off state 1.
            if !self.app_expose_takes_input() {
                return Vec::new();
            }
            return self.app_expose_preview_rects();
        }
        let Some(progress) = self.expose_progress() else {
            return Vec::new();
        };

        let zoom = self.overview_zoom();
        let mut overlays = Vec::new();
        for ((idx, ws), geo) in self.workspaces_with_render_geo_idx() {
            let ws_zoom = zoom * self.workspace_render_scale(idx);
            // Every window, not just the hovered ones: the app icon is drawn for
            // all of them, and a hover of 0 is exactly what an un-hovered
            // preview's chrome should fade to.
            for window in ws.windows().map(|w| w.id().clone()).collect::<Vec<_>>() {
                let Some(rect) = ws.expose_drawn_rect(&window, progress, ws_zoom) else {
                    continue;
                };
                overlays.push((
                    window.clone(),
                    Rectangle::new(
                        geo.loc + rect.loc.upscale(ws_zoom),
                        rect.size.upscale(ws_zoom),
                    ),
                    ws.expose_hover_value(&window) * progress,
                ));
            }
        }
        overlays
    }

    pub fn window_under(&self, pos_within_output: Point<f64, Logical>) -> Option<(&W, HitType)> {
        // With the app grid showing, the workspaces shrink into a row that is scenery, not a
        // picker: gnome-shell's workspace mode is 0 in the APP_GRID state
        // (`workspacesView.js:236`), and a preview's overlay — the hover growth, the close button,
        // the title — is enabled only at mode 1 (`workspace.js:775-777` `_syncOverlay`), with the
        // keyboard focus chain empty there too (`workspace.js:889-891`). The comparison is against
        // exactly 1, so the row goes inert the moment the transition starts — and comes back
        // live as the leg unwinds on the way out, which is the same comparison read backwards.
        if self.app_grid_leg() > 0. {
            return None;
        }

        // App Exposé's previews are activation hits, as the picker's are: a scaled window takes
        // no real input.
        if self.app_expose_takes_input() {
            return self.window_under_app_expose(pos_within_output).map(|win| {
                (
                    win,
                    HitType::Activate {
                        is_tab_indicator: false,
                    },
                )
            });
        }

        let (ws, geo) = self.workspace_under(pos_within_output)?;

        if self.overview_progress.is_some() {
            let zoom = self.overview_zoom();
            let pos_within_workspace = (pos_within_output - geo.loc).downscale(zoom);
            // In GNOME windowing mode the overview spreads windows into
            // picker slots; hit-test those.
            let (win, hit) = if self.expose_progress().is_some() {
                ws.window_under_expose(pos_within_workspace)?
            } else {
                ws.window_under(pos_within_workspace)?
            };
            // During the overview animation, we cannot do input hits because we cannot really
            // represent scaled windows properly.
            Some((win, hit.to_activate()))
        } else {
            let (win, hit) = ws.window_under(pos_within_output - geo.loc)?;
            Some((win, hit.offset_win_pos(geo.loc)))
        }
    }

    /// Whether a peeked thumbnail strip covers this point, and so owns the pointer there.
    ///
    /// The peek is the one place the strip is drawn over a *live* desktop, so it is the one place
    /// something under the strip is still an ordinary interactive window. It is not: the strip is
    /// chrome the user is actively holding open, and everything it covers is behind it.
    ///
    /// The region is the row, not the band. A band with two workspaces in it is mostly empty air
    /// showing the desktop through, and a dead zone the width of the screen with nothing drawn in
    /// it is worse than the leak. This is the same region [`Strip::drop_target`] accepts, so what
    /// swallows the pointer and what accepts a drop are the same rectangle.
    pub fn peek_takes_pointer(&self, pos_within_output: Point<f64, Logical>) -> bool {
        if !self.strip_is_peek() {
            return false;
        }
        let Some(strip) = self.thumbnail_strip() else {
            return false;
        };
        strip.band.contains(pos_within_output) && strip.bounds().contains(pos_within_output)
    }

    pub fn resize_edges_under(&self, pos_within_output: Point<f64, Logical>) -> Option<ResizeEdge> {
        if self.overview_progress.is_some() {
            return None;
        }

        // Under a peeked strip there is no window edge to grab: Mod+MMB there would otherwise
        // start resizing whatever the strip is covering.
        if self.peek_takes_pointer(pos_within_output) {
            return None;
        }

        let (ws, geo) = self.workspace_under(pos_within_output)?;
        ws.resize_edges_under(pos_within_output - geo.loc)
    }

    pub(super) fn insert_position(
        &self,
        pos_within_output: Point<f64, Logical>,
    ) -> (InsertWorkspace, Rectangle<f64, Logical>) {
        // The thumbnails strip takes drops too: onto a thumbnail, or into a
        // gap to insert a workspace there (gnome-shell's ThumbnailsBox
        // acceptDrop).
        if let Some(strip) = self.thumbnail_strip() {
            match strip.drop_target(pos_within_output) {
                Some(thumbnails::DropTarget::Workspace(idx)) => {
                    return (
                        InsertWorkspace::Existing(self.workspaces[idx].id()),
                        strip.thumbs[idx],
                    );
                }
                // Past the last thumbnail is the slot the row holds open for the empty
                // workspace that follows a drop on the trailing one. It is not a workspace a
                // window can go to — the drop would only fill the trailing empty and append
                // another — so it is answered as the trailing workspace, which is then the one
                // the drag highlights, and the slot draws ghosted
                // ([`thumbnails::Phantom::refused`]).
                Some(thumbnails::DropTarget::NewAt(idx))
                    if idx == self.workspaces.len()
                        && self.workspaces.last().is_some_and(|ws| !ws.has_windows()) =>
                {
                    let last = self.workspaces.len() - 1;
                    return (
                        InsertWorkspace::Existing(self.workspaces[last].id()),
                        strip.thumbs[last],
                    );
                }
                Some(thumbnails::DropTarget::NewAt(idx)) => {
                    return (InsertWorkspace::NewAt(idx), Rectangle::default());
                }
                None => (),
            }
        }

        let horizontal = self.workspaces_horizontal();

        // Strip-axis coordinates: where the pointer is, and a rect's span.
        let pos = if horizontal {
            pos_within_output.x
        } else {
            pos_within_output.y
        };
        let span = move |geo: Rectangle<f64, Logical>| {
            if horizontal {
                (geo.loc.x, geo.loc.x + geo.size.w)
            } else {
                (geo.loc.y, geo.loc.y + geo.size.h)
            }
        };
        let contains = move |geo: Rectangle<f64, Logical>| {
            let (start, end) = span(geo);
            start <= pos && pos < end
        };

        let mut iter = self.workspaces_with_render_geo_idx();

        let dummy = Rectangle::default();

        // Monitors always have at least one workspace.
        let ((idx, ws), geo) = iter.next().unwrap();

        // Check if before first.
        if pos < span(geo).0 {
            return (InsertWorkspace::NewAt(idx), dummy);
        }

        // Check first.
        if contains(geo) {
            return (InsertWorkspace::Existing(ws.id()), geo);
        }

        let mut last_geo = geo;
        let mut last_idx = idx;
        for ((idx, ws), geo) in iter {
            // Check the gap before this workspace.
            let gap_geo = if horizontal {
                let gap_loc = Point::from((last_geo.loc.x + last_geo.size.w, last_geo.loc.y));
                let gap_size = Size::from((geo.loc.x - gap_loc.x, geo.size.h));
                Rectangle::new(gap_loc, gap_size)
            } else {
                let gap_loc = Point::from((last_geo.loc.x, last_geo.loc.y + last_geo.size.h));
                let gap_size = Size::from((geo.size.w, geo.loc.y - gap_loc.y));
                Rectangle::new(gap_loc, gap_size)
            };
            if contains(gap_geo) {
                return (InsertWorkspace::NewAt(idx), dummy);
            }

            // Check workspace itself.
            if contains(geo) {
                return (InsertWorkspace::Existing(ws.id()), geo);
            }

            last_geo = geo;
            last_idx = idx;
        }

        // Anything past the last one.
        (InsertWorkspace::NewAt(last_idx + 1), dummy)
    }

    pub fn render_above_top_layer(&self) -> bool {
        // Render above the top layer only if the view is stationary.
        if self.workspace_switch.is_some()
            || self.overview_progress.is_some()
            || self.app_expose.is_some()
        {
            return false;
        }

        let ws = &self.workspaces[self.active_workspace_idx];
        ws.render_above_top_layer()
    }

    /// How far the top panel is slid off the top edge of this monitor: 0 fully down, 1 fully
    /// gone. A pure function of where the view *currently* is, so it needs no animation of
    /// its own — it rides the workspace switch and the overview.
    ///
    /// **Divergence.** gnome-shell toggles `panelBox.visible` outright on `monitor.inFullscreen`
    /// (`js/ui/layout.js:983`), which pops the panel in at the start of a switch and out again
    /// when it settles. We slide it instead, interpolated between the workspaces the view sits
    /// between, so entering a fullscreen workspace takes the panel up with the motion.
    ///
    /// The overview shows the panel over a fullscreen window (GNOME hides the window group
    /// there, so `inFullscreen` goes false), hence the second factor: opening the overview
    /// brings the panel back down, closing onto a fullscreen workspace takes it back up.
    pub fn panel_hidden_fraction(&self) -> f64 {
        // The whole overview leg, app grid included — the panel is down for all of it.
        let overview = self.open_fraction().clamp(0., 1.);
        if overview >= 1. {
            return 0.;
        }

        self.fullscreen_fraction() * (1. - overview)
    }

    /// How far the view stands on a workspace whose window covers the top layer: 1 on one, and
    /// between two while a switch moves. The overview does not enter into it.
    pub fn fullscreen_fraction(&self) -> f64 {
        let last = self.workspaces.len() - 1;
        // A gesture can pull the position past either end; there is no workspace out there to
        // interpolate towards, so the edge one holds.
        let pos = self.workspace_scroll_position().clamp(0., last as f64);
        let lo = pos.floor() as usize;
        let hi = pos.ceil() as usize;
        let hidden_at = |idx: usize| f64::from(self.workspaces[idx].render_above_top_layer());
        hidden_at(lo) + (hidden_at(hi) - hidden_at(lo)) * (pos - pos.floor())
    }

    /// The between-workspaces insert hint's box as drawn — for the conformance corpus,
    /// which pins where in the gap it lands.
    #[cfg(test)]
    pub fn insert_hint_rect(&self) -> Option<Rectangle<f64, Logical>> {
        let loc = self.insert_hint_render_loc.as_ref()?;
        matches!(loc.workspace, InsertWorkspace::NewAt(_))
            .then(|| Rectangle::new(loc.location, loc.size))
    }

    /// The workspace a drag would drop onto, when it is an existing one — for the conformance
    /// corpus.
    #[cfg(test)]
    pub fn insert_hint_workspace(&self) -> Option<WorkspaceId> {
        match self.insert_hint.as_ref()?.workspace {
            InsertWorkspace::Existing(id) => Some(id),
            InsertWorkspace::NewAt(_) => None,
        }
    }

    pub fn render_insert_hint_between_workspaces(
        &self,
        push: &mut dyn FnMut(MonitorRenderElement),
    ) {
        if self.options.layout.insert_hint.off {
            return;
        }
        let Some(render_loc) = self.insert_hint_render_loc else {
            return;
        };
        let InsertWorkspace::NewAt(_) = render_loc.workspace else {
            return;
        };

        self.insert_hint_element
            .render(render_loc.location, &mut |elem| {
                let elem = MonitorInnerRenderElement::Ring(elem);
                let elem = RescaleRenderElement::from_element(elem, Point::default(), 1.);
                let elem =
                    RelocateRenderElement::from_element(elem, Point::default(), Relocate::Relative);
                push(elem);
            });
    }

    /// Every number [`Self::render_thumbnails`] derives for the strip, as text.
    ///
    /// A shadow that measures wrong on screen has four candidate causes that a screenshot cannot
    /// tell apart: the caster's size, the shadow config derived from it, the 9-slice rects, and
    /// the crop each one is drawn through. This prints all four side by side, per workspace, so
    /// the one that disagrees with its neighbours names itself. Mirrors the render loop rather
    /// than sharing code with it deliberately — the point is to show what that loop *would*
    /// compute right now, including anything stale it is holding.
    pub fn debug_thumbnail_geometry(&self, out: &mut String) {
        use std::fmt::Write as _;

        let scale = self.scale.fractional_scale();
        let _ = writeln!(
            out,
            "output {} view_size={:?} scale={scale}",
            self.output.name(),
            self.view_size,
        );

        let Some(strip) = self.thumbnail_strip() else {
            let _ = writeln!(out, "  no thumbnail strip (the overview is not showing)");
            return;
        };
        let Some(progress) = self.strip_progress() else {
            let _ = writeln!(out, "  no strip progress");
            return;
        };
        let slide = Point::from((0., self.thumbnail_slide_offset(&strip, progress)));
        let band = Rectangle::new(strip.band.loc + slide, strip.band.size);
        let glow_margin = SHADOW_GLOW_MARGIN * overview_layout::chrome_ramp(self.view_size);
        let glow_bounds_logical = Rectangle::new(
            band.loc - Point::from((0., glow_margin)),
            band.size + Size::from((0., glow_margin * 2.)),
        );
        let _ = writeln!(
            out,
            "  strip scale={} band={:?} glow_bounds={:?} progress={progress} active={}",
            strip.scale, band, glow_bounds_logical, self.active_workspace_idx,
        );

        let n = self.workspaces.len().min(strip.thumbs.len());
        for idx in 0..n {
            let ws = &self.workspaces[idx];
            let thumb = self.thumbnail_drawn_rect_at(idx, &strip, slide);
            // Taken from the rect actually being drawn, not from the shrink that suggested it.
            // The rect is snapped to whole physical pixels at its resting sizes, so the ratio it
            // ends up at is not exactly the shrink; scaling the contents by the shrink instead
            // would fill a 262px rect with 262.66px of workspace, and the mismatch shows up as a
            // seam at the edges and as corners that land a fraction off where the damage
            // geometry says they will.
            let thumb_scale = thumb.size.h / self.view_size.h;
            // Reported as well as the ratio above, since the two no longer have to agree and a
            // dump that showed only one of them could not say which was wrong.
            let shrink = self.strip_render_scale(idx);
            let glow_crop = Rectangle::new(
                Point::from((
                    (glow_bounds_logical.loc.x - thumb.loc.x) / thumb_scale,
                    (glow_bounds_logical.loc.y - thumb.loc.y) / thumb_scale,
                )),
                glow_bounds_logical.size.downscale(thumb_scale),
            );

            // The active workspace casts the monitor-owned deeper shadow, every other one its
            // own. Reading the wrong one would make the active thumbnail look like the bug.
            let shadow = if idx == self.active_workspace_idx {
                &self.active_shadow
            } else {
                ws.shadow()
            };
            let cfg = shadow.config();
            let rects = shadow.shader_rects();
            // The union is what the shadow occupies; comparing it against the caster says how far
            // past the thumbnail it reaches, which is the number that differs when this is wrong.
            let hull = rects.iter().copied().reduce(|a, b| a.merge(b));
            let _ = writeln!(
                out,
                "  ws[{idx}]{} id={:?} view_size={:?} shrink={shrink} thumb={thumb:?} \
                 thumb_scale={thumb_scale}",
                if idx == self.active_workspace_idx {
                    " ACTIVE"
                } else {
                    ""
                },
                ws.id(),
                ws.view_size(),
            );
            let _ = writeln!(
                out,
                "         glow_crop={glow_crop:?} shadow(softness={} spread={} offset=({},{})) \
                 rects={} hull={hull:?}",
                cfg.softness,
                cfg.spread,
                cfg.offset.x.0,
                cfg.offset.y.0,
                rects.len(),
            );
        }
    }

    /// Renders the overview workspace thumbnails strip: each workspace in
    /// miniature (windows at their real positions over the wallpaper), the
    /// active one wrapped by the indicator ring.
    pub fn render_thumbnails(
        &self,
        mut ctx: RenderCtx,
        wallpaper: Option<&Wallpaper>,
        push: &mut dyn FnMut(MonitorRenderElement),
    ) {
        let Some((strip, progress)) = self.drawn_strip() else {
            return;
        };
        let _span = tracy_client::span!("Monitor::render_thumbnails");

        let scale = self.scale.fractional_scale();
        let slide = Point::from((0., self.thumbnail_slide_offset(&strip, progress)));

        // A scrolled row runs past the band it was allocated, and past that band is
        // where the floating search entry sits — so everything the strip draws is
        // clipped to it. The band slides with the row, or the clip would eat the whole
        // strip on the way in.
        let band = Rectangle::new(strip.band.loc + slide, strip.band.size);
        let band_physical = band.to_physical_precise_round(scale);
        // The clip is a *horizontal* concern: it exists to keep the row out of the
        // floating entry's column. A shadow clipped to the band as well is cut flat along
        // the thumbnail's top and bottom edges, which turns the active workspace's deeper
        // shadow into two side stripes — so shadows keep the band's x range and get the
        // band's height plus their own reach. It slides with the band, so the strip's
        // entrance still clips correctly.
        let glow_margin = SHADOW_GLOW_MARGIN * overview_layout::chrome_ramp(self.view_size);
        let glow_bounds_logical = Rectangle::new(
            band.loc - Point::from((0., glow_margin)),
            band.size + Size::from((0., glow_margin * 2.)),
        );
        // Each ring is in view coordinates already, so it clips against the band directly.
        let mut push_ring = |elem| {
            if let Some(elem) = CropRenderElement::from_element(elem, scale, band_physical) {
                let elem = MonitorInnerRenderElement::InsertHint(elem);
                let elem = RescaleRenderElement::from_element(elem, Point::default(), 1.);
                let elem =
                    RelocateRenderElement::from_element(elem, Point::default(), Relocate::Relative);
                push(elem);
            }
        };

        // The mark on the gap a drag is aiming at — the hairline, or the placeholder pill
        // once the linger has promoted it. First pushed = topmost, and it belongs over the
        // row it is parting.
        if let Some((rect, is_pill)) = self.strip_gap_mark(&strip) {
            let ring = if is_pill {
                &self.thumb_placeholder
            } else {
                &self.thumb_hairline
            };
            ring.render(rect.loc + slide, &mut push_ring);
        }

        // A carried thumbnail is drawn first — first pushed = topmost — so it passes over
        // its neighbours whichever way it is going. Left in workspace order it would go
        // under everything to its left, which is exactly half of any reorder.
        let carried = self.thumb_drag.map(|drag| drag.from);
        let n = self.workspaces.len().min(strip.thumbs.len());
        let order = carried
            .filter(|i| *i < n)
            .into_iter()
            .chain((0..n).filter(|i| carried != Some(*i)));
        for idx in order {
            let ws = &self.workspaces[idx];
            let thumb = self.thumbnail_drawn_rect_at(idx, &strip, slide);
            // Taken from the rect actually being drawn, not from the shrink that suggested it.
            // The rect is snapped to whole physical pixels at its resting sizes, so the ratio it
            // ends up at is not exactly the shrink; scaling the contents by the shrink instead
            // would fill a 262px rect with 262.66px of workspace, and the mismatch shows up as a
            // seam at the edges and as corners that land a fraction off where the damage
            // geometry says they will.
            let thumb_scale = thumb.size.h / self.view_size.h;
            let thumb_loc_physical = thumb.loc.to_physical_precise_round(scale);

            // Clip each miniature to its workspace, to the part of it the band leaves visible,
            // and to the work area — see [`thumbnail_crop`].
            let Some(crop_bounds) = thumbnail_crop(
                band,
                thumb,
                thumb_scale,
                self.view_size,
                self.working_area.loc.y,
            ) else {
                // Scrolled entirely out of the band, or still above the work area.
                continue;
            };
            let crop_bounds = crop_bounds.to_physical_precise_round(scale);

            macro_rules! push_thumb {
                () => {{
                    &mut |elem| {
                        if let Some(elem) =
                            CropRenderElement::from_element(elem, scale, crop_bounds)
                        {
                            let elem = MonitorInnerRenderElement::from(elem);
                            let elem = RescaleRenderElement::from_element(
                                elem,
                                Point::from((0, 0)),
                                thumb_scale,
                            );
                            let elem = RelocateRenderElement::from_element(
                                elem,
                                thumb_loc_physical,
                                Relocate::Relative,
                            );
                            push(elem);
                        }
                    }
                }};
            }

            // The **picker's** layout, not the workspace's own: the row shows the same
            // spread previews the window picker does, at the row's scale, so the two read
            // as one thing at two sizes (and so the show-apps transition, which fades the
            // picker away over this row, has nothing to reconcile).
            ws.render_expose(ctx.r(), progress, thumb_scale, push_thumb!());

            // The wallpaper behind, rounded exactly as the shadow under it is — the
            // drawn radius expressed in workspace coordinates, since this is applied
            // before the rescale. The solid color backs workspaces without one.
            let mut wallpapered = false;
            if let Some(wallpaper) = wallpaper {
                // The picker's own background radius, in workspace coordinates — this
                // miniature is the picker scaled, corners included, and the shadow under
                // it is baked on the very same radius (a square-cornered shadow around a
                // rounded background shows through each corner as a pointy tab).
                let radius = self.strip_background_radius();
                if let Some(elem) = wallpaper.render(
                    ctx.renderer,
                    Default::default(),
                    ws.view_size(),
                    radius,
                    Scale::from(scale * thumb_scale),
                ) {
                    if let Some(elem) = CropRenderElement::from_element(elem, scale, crop_bounds) {
                        let elem = MonitorInnerRenderElement::CroppedRoundedTexture(elem);
                        let elem = RescaleRenderElement::from_element(
                            elem,
                            Point::from((0, 0)),
                            thumb_scale,
                        );
                        let elem = RelocateRenderElement::from_element(
                            elem,
                            thumb_loc_physical,
                            Relocate::Relative,
                        );
                        push(elem);
                    }
                    wallpapered = true;
                }
            }
            if !wallpapered {
                if let Some(elem) =
                    CropRenderElement::from_element(ws.render_background(), scale, crop_bounds)
                {
                    let elem = MonitorInnerRenderElement::CroppedSolidColor(elem);
                    let elem =
                        RescaleRenderElement::from_element(elem, Point::from((0, 0)), thumb_scale);
                    let elem = RelocateRenderElement::from_element(
                        elem,
                        thumb_loc_physical,
                        Relocate::Relative,
                    );
                    push(elem);
                }
            }

            // Last pushed = bottommost: the shadow under everything the thumbnail draws —
            // the very shadow the workspace casts in the window picker, drawn through this
            // miniature's own transform, so the two rows are shadowed alike and the shadow
            // cannot drift from its caster mid-animation. The active workspace gets the
            // deeper one, our replacement for gnome-shell's indicator ring.
            //
            // The crop is expressed in the same pre-transform (workspace) space as the
            // contents' one above, widened by that shadow's reach so it is not sliced flat
            // along the band's top and bottom edges.
            let glow_crop = Rectangle::new(
                Point::from((
                    (glow_bounds_logical.loc.x - thumb.loc.x) / thumb_scale,
                    (glow_bounds_logical.loc.y - thumb.loc.y) / thumb_scale,
                )),
                glow_bounds_logical.size.downscale(thumb_scale),
            )
            .to_physical_precise_round(scale);
            let push_shadow = &mut |elem: ShadowRenderElement| {
                let elem = elem.with_alpha(progress.clamp(0., 1.) as f32);
                if let Some(elem) = CropRenderElement::from_element(elem, scale, glow_crop) {
                    let elem = MonitorInnerRenderElement::CroppedShadow(elem);
                    let elem =
                        RescaleRenderElement::from_element(elem, Point::from((0, 0)), thumb_scale);
                    let elem = RelocateRenderElement::from_element(
                        elem,
                        thumb_loc_physical,
                        Relocate::Relative,
                    );
                    push(elem);
                }
            };
            if idx == self.active_workspace_idx {
                self.active_shadow.render(Point::default(), push_shadow);
            } else {
                ws.render_shadow(push_shadow);
            }
        }

        // The workspace a drop would create, materializing in the slot the row has opened
        // for it. Pushed after the whole row — last pushed = bottommost — so that the
        // shadow it casts while it eases shut passes under its neighbours rather than
        // over them. Its own slot is exclusive, so nothing of it but that shadow reaches
        // a real thumbnail.
        if let Some((rect, phantom)) = strip.phantom {
            self.render_phantom_thumb(
                ctx.r(),
                wallpaper,
                Rectangle::new(rect.loc + slide, rect.size),
                strip.scale,
                phantom,
                progress,
                band,
                glow_bounds_logical,
                push,
            );
        }
    }

    /// Draws the slot the row is holding open for a workspace that does not exist yet:
    /// an empty desktop, materializing where a drop would put it.
    ///
    /// Only the chrome an empty workspace has — its wallpaper (or the backing colour) and
    /// the shadow under it. There is deliberately no `Workspace` behind it: nothing may
    /// put a workspace in the model for a drawing's sake, or every index in the layout is
    /// a lie for as long as the drag lasts (the same rule [`CloseSlide`] is written to).
    #[allow(clippy::too_many_arguments)]
    fn render_phantom_thumb(
        &self,
        ctx: RenderCtx,
        wallpaper: Option<&Wallpaper>,
        slot: Rectangle<f64, Logical>,
        strip_scale: f64,
        phantom: thumbnails::Phantom,
        progress: f64,
        band: Rectangle<f64, Logical>,
        glow_bounds_logical: Rectangle<f64, Logical>,
        push: &mut dyn FnMut(MonitorRenderElement),
    ) {
        // Stage one is the row making room; there is nothing to draw in the slot until
        // the workspace starts materializing in it.
        let alpha = (phantom.emerge * progress).clamp(0., 1.) as f32;
        if alpha <= 0. {
            return;
        }
        let alpha = if phantom.refused {
            alpha * PHANTOM_REFUSED_ALPHA
        } else {
            alpha
        };

        // `slide_position`: scale from 0.75 up, about the slot's centre so the slot it
        // grows into does not move (`workspaceThumbnail.js:319-333`).
        let grow = 0.75 + 0.25 * phantom.emerge.clamp(0., 1.);
        let thumb = Rectangle::new(
            slot.loc
                + Point::from((
                    slot.size.w * (1. - grow) / 2.,
                    slot.size.h * (1. - grow) / 2.,
                )),
            slot.size.upscale(grow),
        );
        let scale = self.scale.fractional_scale();
        let thumb_scale = strip_scale * grow;
        let thumb_loc_physical = thumb.loc.to_physical_precise_round(scale);

        // The same clip the real thumbnails get, in the same pre-transform (workspace)
        // coordinates.
        let Some(crop_bounds) = thumbnail_crop(
            band,
            thumb,
            thumb_scale,
            self.view_size,
            self.working_area.loc.y,
        ) else {
            return;
        };
        let crop_bounds = crop_bounds.to_physical_precise_round(scale);

        let radius = self.strip_background_radius();
        let mut wallpapered = false;
        if let Some(wallpaper) = wallpaper {
            if let Some(elem) = wallpaper.render_at_alpha(
                ctx.renderer,
                Default::default(),
                self.view_size,
                radius,
                Scale::from(scale * thumb_scale),
                alpha,
            ) {
                if let Some(elem) = CropRenderElement::from_element(elem, scale, crop_bounds) {
                    let elem = MonitorInnerRenderElement::CroppedRoundedTexture(elem);
                    let elem =
                        RescaleRenderElement::from_element(elem, Point::from((0, 0)), thumb_scale);
                    let elem = RelocateRenderElement::from_element(
                        elem,
                        thumb_loc_physical,
                        Relocate::Relative,
                    );
                    push(elem);
                }
                wallpapered = true;
            }
        }
        if !wallpapered {
            // The backing colour every workspace shares, so a session with no picture set
            // still sees the slot fill in rather than stay a hole.
            let Some(ws) = self.workspaces.last() else {
                return;
            };
            if let Some(elem) =
                CropRenderElement::from_element(ws.render_background(), scale, crop_bounds)
            {
                let elem = MonitorInnerRenderElement::CroppedSolidColor(elem);
                let elem =
                    RescaleRenderElement::from_element(elem, Point::from((0, 0)), thumb_scale);
                let elem = RelocateRenderElement::from_element(
                    elem,
                    thumb_loc_physical,
                    Relocate::Relative,
                );
                push(elem);
            }
        }

        // The shadow an inactive workspace casts — a phantom is never the active one.
        // Taken off an existing workspace because the config is per-monitor, not
        // per-workspace; there is no shadow of its own to build for something that does
        // not exist.
        let Some(ws) = self.workspaces.last() else {
            return;
        };
        let glow_crop = Rectangle::new(
            Point::from((
                (glow_bounds_logical.loc.x - thumb.loc.x) / thumb_scale,
                (glow_bounds_logical.loc.y - thumb.loc.y) / thumb_scale,
            )),
            glow_bounds_logical.size.downscale(thumb_scale),
        )
        .to_physical_precise_round(scale);
        ws.render_shadow(&mut |elem: ShadowRenderElement| {
            let elem = elem.with_alpha(alpha);
            if let Some(elem) = CropRenderElement::from_element(elem, scale, glow_crop) {
                let elem = MonitorInnerRenderElement::CroppedShadow(elem);
                let elem =
                    RescaleRenderElement::from_element(elem, Point::from((0, 0)), thumb_scale);
                let elem = RelocateRenderElement::from_element(
                    elem,
                    thumb_loc_physical,
                    Relocate::Relative,
                );
                push(elem);
            }
        });
    }

    pub fn render_workspaces(
        &self,
        mut ctx: RenderCtx,
        focus_ring: bool,
        push: &mut dyn FnMut(MonitorRenderElement),
    ) {
        let _span = tracy_client::span!("Monitor::render_workspaces");

        let scale = self.scale.fractional_scale();
        // Ceil the height in physical pixels.
        let height = (self.view_size.h * scale).ceil() as i32;

        // Crop the elements to prevent them overflowing, currently visible during a workspace
        // switch.
        //
        // HACK: crop to infinite bounds at least horizontally where we
        // know there's no workspace joining or monitor bounds, otherwise
        // it will cut pixel shaders and mess up the coordinate space.
        // There's also a damage tracking bug which causes glitched
        // rendering for maximized GTK windows.
        //
        // FIXME: use proper bounds after fixing the Crop element.
        //
        // The exact crop goes on the axis the workspaces join on, so a window
        // poking out of one workspace doesn't draw over its neighbor.
        //
        // The window picker is the exception — see `expose_crop_bounds` below.
        let crop_bounds = if self.workspace_switch.is_some() || self.overview_progress.is_some() {
            if self.workspaces_horizontal() {
                let width = (self.view_size.w * scale).ceil() as i32;
                Rectangle::new(
                    Point::from((0, -i32::MAX / 2)),
                    Size::from((width, i32::MAX)),
                )
            } else {
                Rectangle::new(
                    Point::from((-i32::MAX / 2, 0)),
                    Size::from((i32::MAX, height)),
                )
            }
        } else {
            uncropped()
        };

        // The window picker does not clip its previews to the workspace: gnome-shell's
        // `WorkspaceLayout.vfunc_allocate` calls `container.remove_clip()` for every state up to
        // and including WINDOW_PICKER (`js/ui/workspace.js:653-665`), and only the *background*
        // clips to its allocation (`WorkspaceBackground._bin`, `clip_to_allocation: true`,
        // `js/ui/workspace.js:967`). Previews are meant to spill past the workspace's rounded
        // rect — a preview against the edge otherwise loses its shadow and looks cramped.
        let expose_crop_bounds = uncropped();

        let zoom = self.overview_zoom();

        let insert_hint_render_loc = self
            .insert_hint_render_loc
            .filter(|_| !self.options.layout.insert_hint.off);

        // The workspace the row sits on draws a touch larger than its neighbors
        // (`workspace_render_scale`), so the zoom is per workspace, not per
        // monitor.
        let scale_relocate = move |ws_zoom: f64, geo: Rectangle<f64, Logical>, elem| {
            let elem = RescaleRenderElement::from_element(elem, Point::from((0, 0)), ws_zoom);
            RelocateRenderElement::from_element(
                elem,
                // The offset we get from workspaces_with_render_geo() is already
                // rounded to physical pixels, but it's in the logical coordinate
                // space, so we need to convert it to physical.
                geo.loc.to_physical_precise_round(scale),
                Relocate::Relative,
            )
        };

        let hidden = self.app_expose_hidden();
        // On the active workspace App Exposé draws every window itself, its own app's as
        // previews and the rest fading, so the two interleave in the stack.
        let active_hidden = self
            .app_expose
            .as_ref()
            .map(|_| self.workspaces[self.active_workspace_idx].tile_ids());

        for ((idx, ws), geo) in self.workspaces_with_render_geo_idx() {
            let hidden = match &active_hidden {
                Some(ids) if idx == self.active_workspace_idx => &ids[..],
                _ => hidden,
            };
            let ws_zoom = zoom * self.workspace_render_scale(idx);
            // Macro instead of closure because ws and insert hint have different elem types.
            macro_rules! push_cropped_to {
                ($bounds:expr) => {{
                    &mut |elem| {
                        let elem = CropRenderElement::from_element(elem, scale, $bounds);
                        if let Some(elem) = elem {
                            let elem = MonitorInnerRenderElement::from(elem);
                            push(scale_relocate(ws_zoom, geo, elem));
                        }
                    }
                }};
            }
            macro_rules! push {
                () => {
                    push_cropped_to!(crop_bounds)
                };
            }

            macro_rules! push_hint {
                () => {
                    if let Some(loc) = insert_hint_render_loc {
                        if loc.workspace == InsertWorkspace::Existing(ws.id()) {
                            self.insert_hint_element.render(loc.location, push!());
                        }
                    }
                };
            }

            // In GNOME windowing mode the overview renders the window picker
            // instead of the layers at their layout positions.
            if let Some(progress) = self.expose_progress() {
                push_hint!();
                ws.render_expose(
                    ctx.r(),
                    progress,
                    ws_zoom,
                    push_cropped_to!(expose_crop_bounds),
                );
                continue;
            }

            // First pushed = topmost. The scrolling insert hint goes between
            // the floating and scrolling layers; the edge-tile preview goes
            // above both, just below the dragged window (mutter's TilePreview
            // sits directly below the window actor). Same when the scrolling
            // layer renders on top: the hint must not hide under it.
            let hint_above_all = ws.scrolling_renders_on_top()
                || self
                    .insert_hint
                    .as_ref()
                    .is_some_and(|hint| matches!(hint.position, InsertPosition::EdgeTile(_)));
            if hint_above_all {
                push_hint!();
            }
            // A window on its way out draws above both layers: it is leaving the place it had,
            // and sliding under whatever took that place reads as the wrong window moving.
            ws.render_minimizing(ctx.r(), push!());
            if ws.scrolling_renders_on_top() {
                ws.render_scrolling(ctx.r(), focus_ring, push!());
                ws.render_floating(ctx.r(), focus_ring, hidden, push!());
            } else {
                ws.render_floating(ctx.r(), focus_ring, hidden, push!());
                if !hint_above_all {
                    push_hint!();
                }
                ws.render_scrolling(ctx.r(), focus_ring, push!());
            }
        }
    }

    /// App Exposé's previews (`docs/fork/app-expose.md`): the windows that were on screen when
    /// `on_screen`, flying from where they were, or the ones from other workspaces, which the
    /// caller fades in as one group — their slots never overlap, so a group alpha is each
    /// preview's own.
    pub fn render_app_expose(
        &self,
        mut ctx: RenderCtx,
        on_screen: bool,
        push: &mut dyn FnMut(MonitorRenderElement),
    ) {
        let Some(progress) = self.app_expose_progress() else {
            return;
        };
        let scale = self.scale.fractional_scale();

        // First pushed is topmost.
        for item in self.app_expose_draw_order() {
            match item {
                AppExposeItem::Preview(entry) => {
                    if entry.on_screen != on_screen {
                        continue;
                    }
                    let (pos, tile_scale) = entry.placement(progress);
                    let pos = pos.to_physical_precise_round(scale).to_logical(scale);
                    entry.tile.render(ctx.r(), pos, false, &mut |elem| {
                        push_app_expose_tile_elem(elem, pos, tile_scale, scale, push)
                    });
                }
                AppExposeItem::Fading { tile, pos, .. } => {
                    if on_screen {
                        self.render_app_expose_fading(ctx.r(), tile, pos, 1. - progress, push);
                    }
                }
            }
        }
    }

    /// Another app's window, in its place at `alpha` — leaving as App Exposé comes up, through an
    /// offscreen so the window fades as one picture rather than its shadow showing through it.
    fn render_app_expose_fading(
        &self,
        mut ctx: RenderCtx,
        tile: &Tile<W>,
        pos: Point<f64, Logical>,
        alpha: f64,
        push: &mut dyn FnMut(MonitorRenderElement),
    ) {
        let scale = self.scale.fractional_scale();
        if alpha <= 0.001 {
            return;
        }
        if alpha >= 0.999 {
            tile.render(ctx.r(), pos, false, &mut |elem| {
                push_app_expose_tile_elem(elem, pos, 1., scale, push)
            });
            return;
        }

        let mut elements = Vec::new();
        tile.render(ctx.r(), Point::default(), false, &mut |elem| {
            elements.push(elem)
        });
        let mut fades = self.app_expose_fades.borrow_mut();
        let id = tile.window().id();
        let idx = match fades.iter().position(|(fade_id, _)| fade_id == id) {
            Some(idx) => idx,
            None => {
                fades.push((id.clone(), OffscreenBuffer::default()));
                fades.len() - 1
            }
        };
        match fades[idx]
            .1
            .render(ctx.renderer, Scale::from(scale), &elements)
        {
            Ok((elem, _sync, _data)) => {
                let offset = elem.offset();
                let elem = elem.with_alpha(alpha as f32).with_offset(pos + offset);
                push_app_expose_tile_elem(elem.into(), pos, 1., scale, push);
            }
            // Shown whole rather than not at all: a window popping out at the end of the fade
            // beats one missing for the length of it.
            Err(err) => {
                warn!("error rendering a window fading for App Exposé: {err:?}");
                for elem in elements {
                    push_app_expose_tile_elem(elem, pos, 1., scale, push);
                }
            }
        }
    }

    pub fn render_workspace_shadows(&self, push: &mut dyn FnMut(MonitorRenderElement)) {
        let Some(progress) = self.overview_progress.as_ref().map(|p| p.clamped_value()) else {
            return;
        };
        let alpha = progress.clamp(0., 1.) as f32;

        let _span = tracy_client::span!("Monitor::render_workspace_shadows");

        let scale = self.scale.fractional_scale();
        let zoom = self.overview_zoom();

        for ((idx, ws), geo) in self.workspaces_with_render_geo_idx() {
            let ws_zoom = zoom * self.workspace_render_scale(idx);
            let push_shadow: &mut dyn FnMut(ShadowRenderElement) = &mut |elem| {
                let elem = elem.with_alpha(alpha);
                let elem = MonitorInnerRenderElement::Shadow(elem);
                let elem = RescaleRenderElement::from_element(elem, Point::from((0, 0)), ws_zoom);
                let elem = RelocateRenderElement::from_element(
                    elem,
                    geo.loc.to_physical_precise_round(scale),
                    Relocate::Relative,
                );
                push(elem);
            };
            // Deliberately *not* the deeper shadow the small row puts under its active
            // workspace: the row is a switcher, where "this is the one you are on" is
            // worth a cue, while the picker only ever shows one workspace whole and
            // centered. Lifting it there is decoration on something already unambiguous.
            ws.render_shadow(push_shadow);
        }
    }

    fn touchpad_workspace_gesture_movement(&self) -> f64 {
        if self.workspaces_horizontal() {
            WORKSPACE_GESTURE_MOVEMENT_HORIZONTAL
        } else {
            WORKSPACE_GESTURE_MOVEMENT
        }
    }

    pub fn workspace_switch_gesture_begin(&mut self, is_touchpad: bool) {
        // The row follows the switch the gesture drags, not a scroll held from before it.
        self.release_strip_freeze();
        let center_idx = self.active_workspace_idx;
        let current_idx = self.workspace_render_idx();

        let gesture = WorkspaceSwitchGesture {
            center_idx,
            start_idx: current_idx,
            current_idx,
            animation: None,
            tracker: SwipeTracker::new(),
            is_touchpad,
            is_clamped: !self.overview_open,
            dnd_last_event_time: None,
            dnd_nonzero_start_time: None,
            dnd_snap_last_switch: None,
            motion: VecDeque::new(),
        };
        self.workspace_switch = Some(WorkspaceSwitch::Gesture(gesture));
        self.workspace_switch_from_gesture = true;
        self.workspace_switch_flung = false;
    }

    pub fn dnd_scroll_gesture_begin(&mut self) {
        if let Some(WorkspaceSwitch::Gesture(WorkspaceSwitchGesture {
            dnd_last_event_time: Some(_),
            ..
        })) = &self.workspace_switch
        {
            // Already active.
            return;
        }

        if !self.overview_open {
            // This gesture is only for the overview.
            return;
        }

        let center_idx = self.active_workspace_idx;
        let current_idx = self.workspace_render_idx();

        let gesture = WorkspaceSwitchGesture {
            center_idx,
            start_idx: current_idx,
            current_idx,
            animation: None,
            tracker: SwipeTracker::new(),
            is_touchpad: false,
            is_clamped: false,
            dnd_last_event_time: Some(self.clock.now_unadjusted()),
            dnd_nonzero_start_time: None,
            dnd_snap_last_switch: None,
            motion: VecDeque::new(),
        };
        self.workspace_switch = Some(WorkspaceSwitch::Gesture(gesture));
        self.workspace_switch_from_gesture = true;
        self.workspace_switch_flung = false;
    }

    pub fn workspace_switch_gesture_update(
        &mut self,
        delta_y: f64,
        timestamp: Duration,
        is_touchpad: bool,
    ) -> Option<bool> {
        let Some(WorkspaceSwitch::Gesture(gesture)) = &self.workspace_switch else {
            return None;
        };

        if gesture.is_touchpad != is_touchpad || gesture.dnd_last_event_time.is_some() {
            return None;
        }

        let zoom = self.overview_zoom();
        let horizontal = self.workspaces_horizontal();
        let total_height = if gesture.is_touchpad {
            self.touchpad_workspace_gesture_movement()
        } else {
            self.workspace_size_with_gap(1.).h
        };

        let Some(WorkspaceSwitch::Gesture(gesture)) = &mut self.workspace_switch else {
            return None;
        };

        // Reduce the effect of zoom on the touchpad somewhat. GNOME's touchpad travel is
        // a fixed distance per workspace in and out of the overview alike.
        let delta_scale = if gesture.is_touchpad {
            if horizontal {
                1.
            } else {
                (zoom - 1.) / 2.5 + 1.
            }
        } else {
            zoom
        };

        let delta_y = delta_y / delta_scale;
        let mut rubber_band = WORKSPACE_GESTURE_RUBBER_BAND;
        rubber_band.limit /= zoom;

        gesture.tracker.push(delta_y, timestamp);

        let pos = gesture.tracker.pos() / total_height;

        let (min, max) = gesture.min_max(self.workspaces.len());
        let new_idx = gesture.start_idx + pos;
        let new_idx = rubber_band.clamp(min, max, new_idx);

        let idx_before = gesture.current_idx;
        let changed = idx_before != new_idx;
        gesture.current_idx = new_idx;
        // Stationary updates are recorded too: they are what says the strip has been standing
        // still, so a swipe that resumes after a pause measures its speed from the pause.
        gesture.record_motion(timestamp, self.clock.now_unadjusted(), idx_before);
        Some(changed)
    }

    pub fn dnd_scroll_gesture_scroll(&mut self, pos: Point<f64, Logical>, speed: f64) -> bool {
        let zoom = self.overview_zoom();
        // The strip is not necessarily centered in the view (in GNOME mode it
        // sits in its allocated picker box), so take the cross-axis band from
        // the same offset the row is rendered at.
        let offset = self.workspaces_static_offset(zoom);

        let gnome_mode = self.options.layout.windowing_mode == WindowingMode::Floating;

        // In GNOME windowing mode the desktop's screen edges belong to edge
        // tiling; the DnD edge scroll only runs in the overview.
        if gnome_mode && self.overview_progress.is_none() {
            return false;
        }

        let horizontal = self.workspaces_horizontal();

        let Some(WorkspaceSwitch::Gesture(gesture)) = &mut self.workspace_switch else {
            return false;
        };

        let Some(last_time) = gesture.dnd_last_event_time else {
            // Not a DnD scroll.
            return false;
        };

        let config = &self.options.gestures.dnd_edge_workspace_switch;
        let trigger_height = config.trigger_height;

        // The trigger zones sit at the ends of the axis the workspaces are
        // laid out on. Restrict the cross axis to the strip of workspaces to
        // avoid unwanted trigger after using the hot corner or during
        // cross-axis scroll; consider the working area on the main axis so
        // layer-shell docks and such don't prevent scrolling.
        let (main, extent, cross, cross_extent) = if horizontal {
            let cross_extent = self.view_size.h * zoom;
            let cross = pos.y - offset.y;
            let main = pos.x - self.working_area.loc.x;
            (main, self.working_area.size.w, cross, cross_extent)
        } else {
            let cross_extent = self.view_size.w * zoom;
            let cross = pos.x - offset.x;
            let main = pos.y - self.working_area.loc.y;
            (main, self.working_area.size.h, cross, cross_extent)
        };

        let main = main.clamp(0., extent);
        let trigger_height = trigger_height.clamp(0., extent / 2.);

        let delta = if cross < 0. || cross_extent <= cross {
            // Outside the bounds on the cross axis.
            0.
        } else if main < trigger_height {
            -(trigger_height - main)
        } else if extent - main < trigger_height {
            trigger_height - (extent - main)
        } else {
            0.
        };

        let delta = if trigger_height < 0.01 {
            // Sanity check for trigger-height 0 or small window sizes.
            0.
        } else {
            // Normalize to [0, 1].
            delta / trigger_height
        };
        let delta = delta * speed;

        let now = self.clock.now_unadjusted();
        gesture.dnd_last_event_time = Some(now);

        if delta == 0. {
            // We're outside the scrolling zone.
            gesture.dnd_nonzero_start_time = None;
            return false;
        }

        let nonzero_start = *gesture.dnd_nonzero_start_time.get_or_insert(now);

        // Delay starting the gesture a bit to avoid unwanted movement when dragging across
        // monitors.
        let delay = Duration::from_millis(u64::from(config.delay_ms));
        if now.saturating_sub(nonzero_start) < delay {
            return true;
        }

        // In GNOME mode, snap one workspace at a time instead of panning:
        // switch right away on entering the trigger zone, then wait out a
        // grace period before snapping again while the pointer stays there.
        if gnome_mode {
            let due = match gesture.dnd_snap_last_switch {
                None => true,
                Some(last) => now.saturating_sub(last) >= WORKSPACE_DND_EDGE_SNAP_GRACE,
            };
            if !due {
                return true;
            }

            let target = if delta < 0. {
                self.active_workspace_idx.checked_sub(1)
            } else {
                Some(self.active_workspace_idx + 1).filter(|idx| *idx < self.workspaces.len())
            };
            let Some(target) = target else {
                // Nothing beyond this end.
                return true;
            };

            gesture.dnd_snap_last_switch = Some(now);
            // activate_workspace() animates within the ongoing DnD gesture,
            // so the gesture (and this snap state) survives the switch.
            self.activate_workspace(target);
            return true;
        }

        let time_delta = now.saturating_sub(last_time).as_secs_f64();

        let delta = delta * time_delta * config.max_speed;

        gesture.tracker.push(delta, now);

        let total_height = WORKSPACE_DND_EDGE_SCROLL_MOVEMENT;
        let pos = gesture.tracker.pos() / total_height;
        let unclamped = gesture.start_idx + pos;

        let (min, max) = gesture.min_max(self.workspaces.len());
        let clamped = unclamped.clamp(min, max);

        // Make sure that DnD scrolling too much outside the min/max does not "build up".
        gesture.start_idx += clamped - unclamped;
        gesture.current_idx = clamped;

        true
    }

    /// Release a workspace swipe at `timestamp` — the input event's time when there is one, or
    /// now. A flick moves at least one workspace however short it was (`_endGesture`,
    /// `swipeTracker.js:633-657`).
    pub fn workspace_switch_gesture_end(
        &mut self,
        is_touchpad: Option<bool>,
        timestamp: Option<Duration>,
    ) -> bool {
        let Some(WorkspaceSwitch::Gesture(gesture)) = &self.workspace_switch else {
            return false;
        };

        if is_touchpad.is_some_and(|x| gesture.is_touchpad != x) {
            return false;
        }

        let zoom = self.overview_zoom();
        let total_height = if gesture.dnd_last_event_time.is_some() {
            WORKSPACE_DND_EDGE_SCROLL_MOVEMENT
        } else if gesture.is_touchpad {
            self.touchpad_workspace_gesture_movement()
        } else {
            self.workspace_size_with_gap(1.).h
        };

        let Some(WorkspaceSwitch::Gesture(gesture)) = &mut self.workspace_switch else {
            return false;
        };

        gesture
            .tracker
            .release(timestamp.unwrap_or_else(|| self.clock.now_unadjusted()));

        let mut rubber_band = WORKSPACE_GESTURE_RUBBER_BAND;
        rubber_band.limit /= zoom;

        // A DnD edge scroll is paced by the pointer's dwell, not flung: it settles where it is.
        let is_dnd = gesture.dnd_last_event_time.is_some();
        // `velocity()` is per second; the reference judges pixels per millisecond.
        let px_per_ms = if is_dnd {
            0.
        } else {
            gesture.tracker.velocity() / 1000.
        };
        // Read before the rubber band damps it: a flick is a flick wherever it lands.
        let flick_threshold = if gesture.is_touchpad {
            swipe_tracker::VELOCITY_THRESHOLD_TOUCHPAD
        } else {
            swipe_tracker::VELOCITY_THRESHOLD_TOUCH
        };
        let flung = px_per_ms.abs() >= flick_threshold;

        let mut velocity = gesture.tracker.velocity() / total_height;
        let current_pos = gesture.tracker.pos() / total_height;

        let (min, max) = gesture.min_max(self.workspaces.len());
        // The reference's progress is clamped to the bounds as it goes; ours rubber-bands past
        // them, which is only the visual.
        let progress = (gesture.start_idx + current_pos).clamp(min, max);
        let new_idx = swipe_tracker::end_progress(
            gesture.start_idx,
            progress,
            (min, max),
            px_per_ms,
            gesture.is_touchpad,
        );
        let what = match (is_dnd, gesture.is_touchpad) {
            (true, _) => "workspace dnd",
            (false, true) => "workspace touchpad",
            (false, false) => "workspace touch",
        };
        gesture
            .tracker
            .log_release(what, gesture.start_idx, progress, new_idx);
        let new_idx = new_idx as usize;

        velocity *= rubber_band.clamp_derivative(min, max, gesture.start_idx + current_pos);

        let current_idx = gesture.current_idx;

        // A swipe lands on a workspace the same way a keybinding does, so the sticky windows come
        // along here too. Nothing can be culled underneath us: `move_to_workspace` skips the
        // cleanup while a switch is running, so `new_idx` still names the same workspace after.
        let mut keep_focus = None;
        if self.active_workspace_idx != new_idx {
            let target_id = self.workspaces[new_idx].id();
            keep_focus = self.carry_sticky_to(target_id);
            self.previous_workspace_id = Some(self.workspaces[self.active_workspace_idx].id());
        }

        self.active_workspace_idx = new_idx;

        if let Some(id) = keep_focus {
            self.workspaces[new_idx].activate_window(&id);
        }

        self.workspace_switch = Some(WorkspaceSwitch::Animation(Animation::new(
            self.clock.clone(),
            current_idx,
            new_idx as f64,
            velocity,
            self.options.animations.workspace_switch.0,
        )));
        // The fling a swipe was released into is still the gesture, as far as the motion blur is
        // concerned: the user has been watching the strip track their finger, so the settle is a
        // continuation of a motion they are steering, not one sprung on them.
        self.workspace_switch_from_gesture = true;
        self.workspace_switch_flung = flung;

        true
    }

    pub fn dnd_scroll_gesture_end(&mut self) {
        if !matches!(
            self.workspace_switch,
            Some(WorkspaceSwitch::Gesture(WorkspaceSwitchGesture {
                dnd_last_event_time: Some(_),
                ..
            }))
        ) {
            // Not a DnD scroll.
            return;
        };

        self.workspace_switch_gesture_end(None, None);
    }

    pub fn scale(&self) -> smithay::output::Scale {
        self.scale
    }

    pub fn view_size(&self) -> Size<f64, Logical> {
        self.view_size
    }

    pub fn working_area(&self) -> Rectangle<f64, Logical> {
        self.working_area
    }

    pub fn layout_config(&self) -> Option<&synoik_config::LayoutPart> {
        self.layout_config.as_ref()
    }

    #[cfg(test)]
    pub(super) fn verify_invariants(&self) {
        use approx::assert_abs_diff_eq;

        let options =
            Options::clone(&self.base_options).with_merged_layout(self.layout_config.as_ref());
        assert_eq!(&*self.options, &options);

        assert!(
            self.workspaces.len() >= MIN_NUM_WORKSPACES,
            "monitor must have at least {MIN_NUM_WORKSPACES} workspaces"
        );
        assert!(self.active_workspace_idx < self.workspaces.len());

        if let Some(WorkspaceSwitch::Animation(anim)) = &self.workspace_switch {
            let before_idx = anim.from() as usize;
            let after_idx = anim.to() as usize;

            assert!(before_idx < self.workspaces.len());
            assert!(after_idx < self.workspaces.len());
        }

        assert!(
            !self.workspaces.last().unwrap().has_windows(),
            "monitor must have an empty workspace in the end"
        );

        assert!(
            self.workspaces.last().unwrap().name.is_none(),
            "monitor must have an unnamed workspace in the end"
        );
        // NOTE: empty non-last non-active workspaces are legal here — they are the whole
        // point of the manual-close divergence (see `clean_up_workspaces`). What is *not*
        // legal is a monitor with no trailing empty, which the two asserts above pin.

        for workspace in &self.workspaces {
            assert_eq!(self.clock, workspace.clock);

            assert_eq!(
                self.scale().integer_scale(),
                workspace.scale().integer_scale()
            );
            assert_eq!(
                self.scale().fractional_scale(),
                workspace.scale().fractional_scale()
            );
            assert_eq!(self.view_size, workspace.view_size());
            assert_eq!(self.working_area, workspace.working_area());

            assert_eq!(
                workspace.base_options, self.options,
                "workspace options must be synchronized with monitor"
            );
        }

        let scale = self.scale().fractional_scale();
        let iter = self.workspaces_with_render_geo();
        for (_ws, ws_geo) in iter {
            let pos = ws_geo.loc;
            let rounded_pos = pos.to_physical_precise_round(scale).to_logical(scale);

            // Workspace positions must be rounded to physical pixels.
            assert_abs_diff_eq!(pos.x, rounded_pos.x, epsilon = 1e-5);
            assert_abs_diff_eq!(pos.y, rounded_pos.y, epsilon = 1e-5);
        }
    }
}

/// How much the workspace at `idx` is scaled about its own center, given where
/// the row sits (`scroll_position`) and how far the shrink is faded in (`ramp`).
///
/// `WorkspacesView._updateWorkspacesState` (`workspacesView.js:243-266`) keeps
/// every workspace at [`WORKSPACE_INACTIVE_SCALE`] and grows it back to 1 as the
/// row scrolls onto it — `lerp(0.94, 1, 1 - clamp(|value - i|, 0, 1))` — about a
/// centered pivot (`workspace.js:1039`). It is what makes the workspace you are
/// on read as slightly larger than its neighbors, in the window picker and in
/// the app grid's fitted row alike.
///
/// **Divergence.** gnome-shell applies this to actors that only exist inside the
/// overview, so it can leave them scaled unconditionally. Our row *is* the
/// desktop, so the shrink is ramped in with the overview progress. At rest the
/// two agree — the workspace you are on is 1 either way; what the ramp avoids is
/// a plain desktop workspace switch, where the scroll position is briefly
/// fractional, shrinking both workspaces on screen to 0.97.
///
/// A free function so the render-geometry iterator can call it from a `move`
/// closure over plain `Copy` inputs without re-deriving the formula.
fn workspace_render_scale(distance: InactiveDistance, idx: usize, ramp: f64) -> f64 {
    1. - (1. - WORKSPACE_INACTIVE_SCALE) * distance.for_idx(idx) * ramp
}

/// How far each workspace counts as being from "the one you are on", which is what the inactive
/// shrink is a function of.
///
/// **Divergence.** gnome-shell measures this straight off the animated scroll position
/// (`_updateWorkspacesState`, `workspacesView.js:258`), and for gnome-shell that is complete: its
/// keyboard switch lays out only `[from, to]`, side by side, so nothing else ever moves. Our row is
/// continuous — a switch from 6 to 1 drags four intermediate workspaces through the middle of the
/// screen — and each one, passing the centre, would swell from 0.94 to 1 and shrink back. The
/// pitch between slots is fixed, so that pumps the gap between neighbours open and shut (measured:
/// 97px → 61px → 97px at 1920x1080) while the row flows past. It reads as the whole strip wobbling.
///
/// So during a switch the distance is interpolated between the layout at the start and the layout
/// at the end, rather than measured from a position part-way between them. The workspace being
/// left shrinks, the one being arrived at grows, and everything the row merely passes over stays
/// inactive-sized the whole way.
///
/// For an *adjacent* switch the two are the same expression: with `from` and `to` one apart, each
/// endpoint distance is linear in the scroll position over the whole range, so interpolating the
/// distances and taking the distance of the interpolated position agree exactly. The divergence
/// only bites where gnome-shell has no equivalent case.
///
/// A gesture is left alone deliberately. There the row is tracking a finger, the user is scrolling
/// *through* those workspaces rather than past them, and each one growing as it reaches the centre
/// is the point rather than an artifact.
#[derive(Debug, Clone, Copy)]
struct InactiveDistance {
    /// gnome-shell's `_scrollAdjustment.value` — see [`Monitor::workspace_scroll_position`].
    scroll_position: f64,
    /// An animated, non-gesture switch, as `(from, to, progress)`.
    switch: Option<(f64, f64, f64)>,
}

impl InactiveDistance {
    fn for_idx(self, idx: usize) -> f64 {
        let at = |pos: f64| (pos - idx as f64).abs().clamp(0., 1.);
        match self.switch {
            Some((from, to, t)) => at(from) + (at(to) - at(from)) * t,
            None => at(self.scroll_position),
        }
    }
}

/// Where a thumbnail is actually *drawn* inside its strip slot: inactive workspaces
/// shrink about the slot's centre, exactly as they do in the row this strip is modelled
/// on (`_updateWorkspacesState`, `workspacesView.js:243-266`) — the strip's own "which one
/// am I on" cue, under the deeper shadow.
///
/// One expression, because the close button has to land on the drawn rect and not on the
/// slot: the workspaces that grow a close button are the empty ones, which are hardly ever
/// the active one, so they are hardly ever drawn at slot size.
/// The part of a thumbnail that is actually visible: the band clips it along the strip as it
/// scrolls, and the work area clips it from above as it slides in.
///
/// In *workspace* coordinates, because the crop is applied before the thumbnail's rescale and
/// relocate. `None` once nothing is left of it.
///
/// The vertical half is what keeps the strip out of the panel. It slides in from above the top of
/// the screen, so on its way it crosses the panel's band; the panel is transparent while the
/// overview is up (`#panel:overview`, `_panel.scss:98-102`) and a thumbnail carries its own
/// *unblurred* wallpaper, so uncropped it shows straight through the panel for the two or three
/// frames the strip takes to clear it — measured on the seat as wallpaper-bright pixels reaching
/// row 13 of a 32px panel, on every overview transition, in both directions.
fn thumbnail_crop(
    band: Rectangle<f64, Logical>,
    thumb: Rectangle<f64, Logical>,
    thumb_scale: f64,
    view_size: Size<f64, Logical>,
    work_top: f64,
) -> Option<Rectangle<f64, Logical>> {
    let x0 = ((band.loc.x - thumb.loc.x) / thumb_scale).max(0.);
    let x1 = ((band.loc.x + band.size.w - thumb.loc.x) / thumb_scale).min(view_size.w);
    let y0 = ((work_top - thumb.loc.y) / thumb_scale).max(0.);
    let y1 = view_size.h;

    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    Some(Rectangle::new(
        Point::from((x0, y0)),
        Size::from((x1 - x0, y1 - y0)),
    ))
}

/// Where a thumbnail is drawn inside its slot, shrunk by `shrink` and re-centred.
///
/// The two ends of the shrink are put on the pixel grid and the *interpolation* runs between
/// them, rather than the interpolated rect being rounded at the end. Rounding the result would
/// quantise the motion, which is the thing being taken apart here; rounding neither would leave
/// a resting inactive thumbnail between pixels, since the shrink is an arbitrary ratio and the
/// re-centring halves whatever it leaves over. Snapping only the ends gets both: still
/// thumbnails land on whole pixels, and moving ones are free to sit between them.
fn thumbnail_drawn_rect(
    slot: Rectangle<f64, Logical>,
    shrink: f64,
    slide: Point<f64, Logical>,
    scale: f64,
) -> Rectangle<f64, Logical> {
    let rest = |shrink: f64| {
        let snap = |v: f64| round_logical_in_physical(scale, v);
        let size = Size::from((snap(slot.size.w * shrink), snap(slot.size.h * shrink)));
        let inset = Point::from((
            snap((slot.size.w - size.w) / 2.),
            snap((slot.size.h - size.h) / 2.),
        ));
        Rectangle::new(slot.loc + inset, size)
    };
    let (small, full) = (rest(WORKSPACE_INACTIVE_SCALE), rest(1.));
    let t = ((shrink - WORKSPACE_INACTIVE_SCALE) / (1. - WORKSPACE_INACTIVE_SCALE)).clamp(0., 1.);
    let lerp = |a: f64, b: f64| a + (b - a) * t;
    Rectangle::new(
        Point::from((lerp(small.loc.x, full.loc.x), lerp(small.loc.y, full.loc.y))) + slide,
        Size::from((
            lerp(small.size.w, full.size.w),
            lerp(small.size.h, full.size.h),
        )),
    )
}

/// The fit-single row: the active workspace centered in the view, its neighbours
/// hanging off the edges (`_getFirstFitSingleWorkspaceBox`,
/// `workspacesView.js:171-204`). Returns the first workspace's absolute
/// strip-axis position and the row's pitch.
///
/// Pure algebra, so the row's shape is pinned without a clock (the animated
/// geometry that goes through it is sampled separately).
fn fit_single_row(view_w: f64, ws_w: f64, gap: f64, render_idx: f64) -> (f64, f64) {
    let extent = ws_w + gap;
    ((view_w - ws_w) / 2. - render_idx * extent, extent)
}

/// Where a row of `run` length sits inside a `span`-wide viewport so that the item at
/// `focus` (a distance from the row's start) stays visible: a row that fits is centered,
/// and one that does not scrolls to center the focused item, clamped so the row never
/// leaves a gap at either end.
///
/// This is the one rule both overview rows follow when they overflow — the workspace row
/// ([`fit_all_row`]) and the thumbnail strip
/// ([`crate::layout::thumbnails::strip_geometry`]).
pub(super) fn scroll_to_follow(span: f64, run: f64, focus: f64) -> f64 {
    if run <= span {
        // gnome-shell's centering: `Math.max((availableWidth - workspaceWidth * n) / 2, 0)`.
        // There is also nothing to clamp against here — `span - run` is the *upper* bound,
        // so the clamp below would be inverted.
        return (span - run) / 2.;
    }
    center_on_focus(span, focus).clamp(span - run, 0.)
}

/// The offset that puts `focus` (a distance from the row's start) on the viewport's center,
/// whatever the row's length: the focused item sticks to the middle, and the ends carry dead
/// space rather than being pulled flush. The unclamped core of [`scroll_to_follow`].
pub(super) fn center_on_focus(span: f64, focus: f64) -> f64 {
    span / 2. - focus
}

/// How far a point lies outside a rect, 0 if inside.
fn distance_to(rect: Rectangle<f64, Logical>, pos: Point<f64, Logical>) -> f64 {
    let dx = (rect.loc.x - pos.x)
        .max(pos.x - (rect.loc.x + rect.size.w))
        .max(0.);
    let dy = (rect.loc.y - pos.y)
        .max(pos.y - (rect.loc.y + rect.size.h))
        .max(0.);
    f64::sqrt(dx * dx + dy * dy)
}

/// A strip transition: gnome-shell's `SLIDE_ANIMATION_TIME`, 200ms `EASE_OUT_QUAD`
/// (`workspaceThumbnail.js:21-22`, used by every `_updateStates` ease at `:1144-1181`) — a
/// fixed duration, not the configurable overview open/close one. Only whether animations
/// run at all is inherited from the config.
///
/// Note [`CloseSlide`] predates this and runs at 250ms, `SIDE_CONTROLS_ANIMATION_TIME`,
/// which is the strip *show/hide* constant rather than the per-thumbnail one. Worth
/// reconciling, but not while the two are being changed for different reasons.
fn strip_transition_config(options: &Options) -> synoik_config::Animation {
    synoik_config::Animation {
        off: options.animations.overview_open_close.0.off,
        kind: synoik_config::animations::Kind::Easing(synoik_config::animations::EasingParams {
            duration_ms: 200,
            curve: synoik_config::animations::Curve::EaseOutQuad,
        }),
    }
}

/// The strip's drop placeholder: a translucent pill marking where the new
/// workspace goes (gnome-shell's workspace-placeholder asset).
fn thumbnail_placeholder_config() -> synoik_config::FocusRing {
    let color = synoik_config::Color::from_rgba8_unpremul(0xff, 0xff, 0xff, 0x66);
    synoik_config::FocusRing {
        off: false,
        width: 0.,
        active_color: color,
        inactive_color: color,
        urgent_color: color,
        active_gradient: None,
        inactive_gradient: None,
        urgent_gradient: None,
    }
}

/// The hairline that marks the gap a drag is aiming at before the linger promotes it to the
/// pill — the same white, at the weight a hint rather than a placeholder deserves.
fn thumbnail_hairline_config() -> synoik_config::FocusRing {
    let color = synoik_config::Color::from_rgba8_unpremul(0xff, 0xff, 0xff, 0x40);
    synoik_config::FocusRing {
        off: false,
        width: 0.,
        active_color: color,
        inactive_color: color,
        urgent_color: color,
        active_gradient: None,
        inactive_gradient: None,
        urgent_gradient: None,
    }
}

/// Clock-free sweeps over the two row layouts. The animated geometry that lerps
/// between them is pinned separately, by sampling the real transition
/// (`overview_grid_transition_moves_the_row_monotonically` in the conformance
/// corpus); here we pin the endpoints themselves, as plain algebra, so a
/// regression in either row is attributable without an animation in the picture.
/// One of a tile's elements as App Exposé draws it: at `pos`, scaled by `tile_scale` about it,
/// uncropped.
fn push_app_expose_tile_elem(
    elem: TileRenderElement,
    pos: Point<f64, Logical>,
    tile_scale: f64,
    scale: f64,
    push: &mut dyn FnMut(MonitorRenderElement),
) {
    let elem = WorkspaceRenderElement::from(RescaleRenderElement::from_element(
        elem,
        pos.to_physical_precise_round(scale),
        tile_scale,
    ));
    let Some(elem) = CropRenderElement::from_element(elem, scale, uncropped()) else {
        return;
    };
    let elem = RescaleRenderElement::from_element(
        MonitorInnerRenderElement::from(elem),
        Point::default(),
        1.,
    );
    push(RelocateRenderElement::from_element(
        elem,
        Point::default(),
        Relocate::Relative,
    ));
}

#[cfg(test)]
mod row_tests {
    use super::fit_single_row;

    /// The view, a 16:9 workspace zoomed to fit, and a gap — one plausible set of
    /// inputs to sweep the interesting parameters around.
    const VIEW: f64 = 1920.;

    fn single_positions(ws_w: f64, gap: f64, render_idx: f64, n: usize) -> Vec<f64> {
        let (x1, pitch) = fit_single_row(VIEW, ws_w, gap, render_idx);
        (0..n).map(|i| x1 + i as f64 * pitch).collect()
    }

    /// The whole point of fit-single: whichever workspace is active is the one
    /// centered in the view, at every integer index and for every row length.
    #[test]
    fn fit_single_centers_the_active_workspace() {
        for ws_w in [1920., 1400., 960.] {
            for gap in [0., 32., 100.] {
                for n in 1..8usize {
                    for active in 0..n {
                        // The row scrolled to `active` must put *that* workspace's
                        // center on the view's center.
                        let xs = single_positions(ws_w, gap, active as f64, n);
                        let center = xs[active] + ws_w / 2.;
                        assert!(
                            (center - VIEW / 2.).abs() < 1e-9,
                            "ws {active} of {n} off center at {center} \
                             (ws_w={ws_w}, gap={gap})"
                        );
                    }
                }
            }
        }
    }

    /// A fractional `render_idx` — mid workspace-switch — slides the row by that
    /// fraction of the pitch and nothing else. The pitch is index-independent, so
    /// the row is rigid: it translates, it never stretches.
    #[test]
    fn fit_single_is_a_rigid_translation() {
        let (ws_w, gap) = (1400., 32.);
        let (base, pitch) = fit_single_row(VIEW, ws_w, gap, 0.);
        for step in 0..=20 {
            let idx = f64::from(step) / 10.;
            let (x1, p) = fit_single_row(VIEW, ws_w, gap, idx);
            assert!((p - pitch).abs() < 1e-9, "pitch moved at render_idx={idx}");
            assert!(
                (x1 - (base - idx * pitch)).abs() < 1e-9,
                "row not rigid at render_idx={idx}"
            );
        }
    }
}

#[cfg(test)]
mod crop_tests {
    use super::*;

    /// A 1920x1080 workspace drawn into a 480x270 slot — a quarter scale, which keeps the
    /// workspace-coordinate arithmetic readable.
    const SCALE: f64 = 0.25;

    fn view() -> Size<f64, Logical> {
        Size::from((1920., 1080.))
    }

    fn band() -> Rectangle<f64, Logical> {
        Rectangle::new(Point::from((0., 40.)), Size::from((1920., 270.)))
    }

    fn thumb_at(y: f64) -> Rectangle<f64, Logical> {
        Rectangle::new(Point::from((100., y)), Size::from((480., 270.)))
    }

    /// The strip slides in from above the top of the screen, so on the way it crosses the panel —
    /// which is transparent while the overview is up. A thumbnail carries its own unblurred
    /// wallpaper, so one still crossing the panel has to be cropped to the work area or the
    /// picture shows straight through the panel.
    #[test]
    fn a_thumbnail_crossing_the_panel_is_cropped_to_the_work_area() {
        let work_top = 32.;
        let thumb = thumb_at(12.);

        let crop = thumbnail_crop(band(), thumb, SCALE, view(), work_top)
            .expect("most of the thumbnail is below the panel, so it still draws");

        // The crop is in workspace coordinates, so it scales back by SCALE to output ones.
        let visible_top = thumb.loc.y + crop.loc.y * SCALE;
        assert!(
            (visible_top - work_top).abs() < 1e-9,
            "the visible top must land exactly on the work area, got {visible_top}"
        );
    }

    #[test]
    fn a_thumbnail_clear_of_the_panel_keeps_its_full_height() {
        let crop = thumbnail_crop(band(), thumb_at(40.), SCALE, view(), 32.).unwrap();
        assert_eq!(crop.loc.y, 0., "there is nothing above it to clip against");
        assert_eq!(crop.size.h, view().h);
    }

    /// Fully above the work area — 270px at quarter scale is the whole 1080px workspace, so a
    /// thumbnail this far up has nothing left below the panel.
    #[test]
    fn a_thumbnail_still_entirely_above_the_work_area_draws_nothing() {
        assert!(thumbnail_crop(band(), thumb_at(-240.), SCALE, view(), 32.).is_none());
    }

    /// The horizontal half of the clip, unchanged: a thumbnail scrolled off the end of the band
    /// draws nothing either.
    #[test]
    fn a_thumbnail_scrolled_out_of_the_band_draws_nothing() {
        let thumb = Rectangle::new(Point::from((2400., 40.)), Size::from((480., 270.)));
        assert!(thumbnail_crop(band(), thumb, SCALE, view(), 32.).is_none());
    }
}
