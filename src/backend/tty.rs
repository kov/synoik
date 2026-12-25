// SPDX-License-Identifier: GPL-3.0-only
//
// Based on niri, copyright Ivan Molodetskikh and the niri contributors,
// distributed under the GNU General Public License version 3 or later.
// Modified for synoik in 2026.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::iter::zip;
use std::num::NonZeroU64;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use std::{io, mem};

use anyhow::{anyhow, bail, ensure, Context};
use bytemuck::cast_slice_mut;
use drm_ffi::drm_mode_modeinfo;
use libc::dev_t;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::allocator::{Format, Fourcc};
use smithay::backend::drm::compositor::{DrmCompositor, FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::{
    DrmDevice, DrmDeviceFd, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, NodeType, VrrSupport,
};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::element::RenderElementStates;
use smithay::backend::renderer::{DebugFlags, ImportDma};
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{self, UdevBackend, UdevEvent};
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::output::{Mode, Output, OutputModeSource, PhysicalProperties, Scale};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{
    Dispatcher, Interest, LoopHandle, Mode as CalloopMode, PostAction, RegistrationToken,
};
use smithay::reexports::drm::control::atomic::AtomicModeReq;
use smithay::reexports::drm::control::dumbbuffer::DumbBuffer;
use smithay::reexports::drm::control::{
    self, connector, crtc, plane, property, AtomicCommitFlags, Device, Mode as DrmMode, ModeFlags,
    ModeTypeFlags, PlaneType, ResourceHandle,
};
use smithay::reexports::gbm::Modifier;
use smithay::reexports::input::Libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_protocols;
use smithay::utils::{DeviceFd, Rectangle, Transform};
use smithay::wayland::dmabuf::{DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal};
use smithay::wayland::drm_lease::{
    DrmLease, DrmLeaseBuilder, DrmLeaseRequest, DrmLeaseState, LeaseRejected,
};
use smithay::wayland::drm_syncobj::{supports_syncobj_eventfd, DrmSyncobjState};
use smithay::wayland::presentation::Refresh;
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use synoik_config::output::{MaxBpc, Modeline};
use synoik_config::{Config, OutputName};
use synoik_ipc::{HSyncPolarity, VSyncPolarity};
use wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
use wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;

use super::{IpcOutputMap, RenderResult};
use crate::backend::backlight::{BacklightMonitor, Backlights};
use crate::backend::vulkan_scanout::{
    PrimeFramebufferExporter, VulkanScanoutAllocator, VulkanScanoutBuffer,
};
use crate::backend::OutputId;
use crate::frame_clock::FrameClock;
use crate::frame_log::Phase;
use crate::monitors_xml::{MonitorsConfig, SavedMode};
use crate::render_helpers::debug::{draw_damage, tint_damage};
use crate::render_helpers::vulkan::{matches_render_order, VulkanRenderer};
use crate::render_helpers::{RenderCtx, RenderTarget};
use crate::synoik::{RedrawState, ScanoutTally, State, Synoik};
use crate::utils::{get_monotonic_time, is_laptop_panel, logical_output, PanelOrientation};

const SUPPORTED_COLOR_FORMATS: [Fourcc; 8] = [
    Fourcc::Xrgb2101010,
    Fourcc::Xbgr2101010,
    Fourcc::Argb2101010,
    Fourcc::Abgr2101010,
    Fourcc::Xrgb8888,
    Fourcc::Xbgr8888,
    Fourcc::Argb8888,
    Fourcc::Abgr8888,
];

pub struct Tty {
    config: Rc<RefCell<Config>>,
    session: LibSeatSession,
    udev_dispatcher: Dispatcher<'static, UdevBackend, State>,
    libinput: Libinput,
    // DRM node corresponding to the primary GPU. May or may not be the same as
    // primary_render_node.
    primary_node: DrmNode,
    // DRM render node corresponding to the primary GPU.
    primary_render_node: DrmNode,
    // Ignored DRM nodes.
    ignored_nodes: HashSet<DrmNode>,
    // Devices indexed by DRM node (not necessarily the render node).
    devices: HashMap<DrmNode, OutputDevice>,
    // The dma-buf global corresponds to the output device (the primary GPU). It is only `Some()`
    // if we have a device corresponding to the primary GPU.
    dmabuf_global: Option<DmabufGlobal>,
    // The output config had changed, but the session is paused, so we need to update it on resume.
    update_output_config_on_resume: bool,
    // Whether the debug tinting is enabled.
    debug_tint: bool,
    ipc_outputs: Arc<Mutex<IpcOutputMap>>,
    // The owned Vulkan renderer: the only renderer. `render()` composites and scans out through
    // it, feeding `DrmCompositor`. Built in `Tty::new`, so this is always `Some` -- it stays an
    // Option only because the field is moved through by `with_vulkan_renderer`.
    vulkan_renderer: Option<crate::render_helpers::vulkan::VulkanRenderer>,
    // Per-output display backlights, matched from the udev `backlight` subsystem. Only the TTY
    // backend has any (mutter's MetaBacklight is native-backend-only too).
    pub backlights: Backlights,
}

/// The scanout pipeline: buffers allocated on the renderer's own Vulkan device, framebuffers made
/// by PRIME-importing them onto the KMS fd. Neither end goes through gbm — see
/// [`crate::backend::vulkan_scanout`] for why.
type ScanoutDrmCompositor = DrmCompositor<
    VulkanScanoutAllocator,
    PrimeFramebufferExporter,
    (OutputPresentationFeedback, Duration),
    DrmDeviceFd,
>;

pub struct OutputDevice {
    token: RegistrationToken,
    // Can be None for display-only devices such as DisplayLink.
    render_node: Option<DrmNode>,
    drm_scanner: DrmScanner,
    surfaces: HashMap<crtc::Handle, Surface>,
    known_crtcs: HashMap<crtc::Handle, CrtcInfo>,
    // SAFETY: drop after all the objects used with them are dropped.
    // See https://github.com/Smithay/smithay/issues/1102.
    drm: DrmDevice,
    // Optional: this is the *cursor*-plane allocator, plus the buffer source for
    // screencasts. gbm needs a gallium driver for the node, which a Vulkan-only host
    // renderer does not provide, and neither of those must cost us the display.
    gbm: Option<GbmDevice<DrmDeviceFd>>,
    // Allocates this device's scanout buffers on the renderer's Vulkan device. Display-only
    // devices share it: there is one render device, and its buffers are what KMS displays.
    allocator: VulkanScanoutAllocator,

    pub drm_lease_state: Option<DrmLeaseState>,
    non_desktop_connectors: HashSet<(connector::Handle, crtc::Handle)>,
    active_leases: Vec<DrmLease>,
}

// A connected, but not necessarily enabled, crtc.
#[derive(Debug, Clone)]
pub struct CrtcInfo {
    id: OutputId,
    name: OutputName,
}

impl OutputDevice {
    pub fn lease_request(
        &self,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let mut builder = DrmLeaseBuilder::new(&self.drm);
        for connector in request.connectors {
            let (_, crtc) = self
                .non_desktop_connectors
                .iter()
                .find(|(conn, _)| connector == *conn)
                .ok_or_else(|| {
                    warn!("Attempted to lease connector that is not non-desktop");
                    LeaseRejected::default()
                })?;
            builder.add_connector(connector);
            builder.add_crtc(*crtc);
            let planes = self.drm.planes(crtc).map_err(LeaseRejected::with_cause)?;
            let (primary_plane, primary_plane_claim) = planes
                .primary
                .iter()
                .find_map(|plane| {
                    self.drm
                        .claim_plane(plane.handle, *crtc)
                        .map(|claim| (plane, claim))
                })
                .ok_or_else(LeaseRejected::default)?;
            builder.add_plane(primary_plane.handle, primary_plane_claim);
        }
        Ok(builder)
    }

    pub fn new_lease(&mut self, lease: DrmLease) {
        self.active_leases.push(lease);
    }

    pub fn remove_lease(&mut self, lease_id: u32) {
        self.active_leases.retain(|l| l.id() != lease_id);
    }

    pub fn known_crtc_name(
        &self,
        crtc: &crtc::Handle,
        conn: &connector::Info,
        disable_monitor_names: bool,
    ) -> OutputName {
        if disable_monitor_names {
            let conn_name = format_connector_name(conn);
            return OutputName {
                connector: conn_name,
                ..Default::default()
            };
        }

        let Some(info) = self.known_crtcs.get(crtc) else {
            let conn_name = format_connector_name(conn);
            error!("crtc for connector {conn_name} missing from known");
            return OutputName {
                connector: conn_name,
                ..Default::default()
            };
        };
        info.name.clone()
    }

    fn cleanup_mismatching_resources(
        &self,
        should_be_off: &dyn Fn(crtc::Handle, &connector::Info) -> bool,
    ) -> anyhow::Result<()> {
        let _span = tracy_client::span!("OutputDevice::cleanup_disconnected_resources");

        let res_handles = self
            .drm
            .resource_handles()
            .context("error getting plane handles")?;
        let plane_handles = self
            .drm
            .plane_handles()
            .context("error getting plane handles")?;

        let mut req = AtomicModeReq::new();

        // We want to disable all CRTCs that do not correspond to a connector we're using.
        let mut cleanup = HashSet::<crtc::Handle>::new();
        cleanup.extend(res_handles.crtcs());

        for (conn, info) in self.drm_scanner.connectors() {
            // We only keep the connector if it has a CRTC and the output isn't off in synoik.
            if let Some(crtc) = self.drm_scanner.crtc_for_connector(conn) {
                // Verify that the connector's current CRTC matches the CRTC we expect. If not,
                // clear the CRTC and the connector so that all connectors can get the expected
                // CRTCs afterwards. (We do this because we do not handle CRTC rotations across TTY
                // switches.)
                let mut has_different_crtc = false;
                if let Some(enc) = info.current_encoder() {
                    match self.drm.get_encoder(enc) {
                        Ok(enc) => {
                            if let Some(current_crtc) = enc.crtc() {
                                if current_crtc != crtc {
                                    has_different_crtc = true;
                                }
                            }
                        }
                        Err(err) => {
                            debug!("couldn't get encoder: {err:?}");
                            // Err on the safe side.
                            has_different_crtc = true;
                        }
                    }
                }

                if !has_different_crtc && !should_be_off(crtc, info) {
                    // Keep the corresponding CRTC.
                    cleanup.remove(&crtc);
                    continue;
                }
            }

            // Clear the connector.
            let Some((crtc_id, _, _)) = find_drm_property(&self.drm, *conn, "CRTC_ID") else {
                debug!("couldn't find connector CRTC_ID property");
                continue;
            };

            req.add_property(*conn, crtc_id, property::Value::CRTC(None));
        }

        // Legacy fallback.
        if !self.drm.is_atomic() {
            for crtc in res_handles.crtcs() {
                #[allow(deprecated)]
                let _ = self.drm.set_cursor(*crtc, Option::<&DumbBuffer>::None);
            }
            for crtc in cleanup {
                let _ = self.drm.set_crtc(crtc, None, (0, 0), &[], None);
            }
            return Ok(());
        }

        // Disable non-primary planes, and planes belonging to disabled CRTCs.
        let is_primary = |plane: plane::Handle| {
            if let Some((_, info, value)) = find_drm_property(&self.drm, plane, "type") {
                match info.value_type().convert_value(value) {
                    property::Value::Enum(Some(val)) => val.value() == PlaneType::Primary as u64,
                    _ => false,
                }
            } else {
                debug!("couldn't find plane type property");
                false
            }
        };

        for plane in plane_handles {
            let info = match self.drm.get_plane(plane) {
                Ok(x) => x,
                Err(err) => {
                    debug!("error getting plane: {err:?}");
                    continue;
                }
            };

            let Some(crtc) = info.crtc() else {
                continue;
            };

            if !cleanup.contains(&crtc) && is_primary(plane) {
                continue;
            }

            let Some((crtc_id, _, _)) = find_drm_property(&self.drm, plane, "CRTC_ID") else {
                debug!("couldn't find plane CRTC_ID property");
                continue;
            };

            let Some((fb_id, _, _)) = find_drm_property(&self.drm, plane, "FB_ID") else {
                debug!("couldn't find plane FB_ID property");
                continue;
            };

            req.add_property(plane, crtc_id, property::Value::CRTC(None));
            req.add_property(plane, fb_id, property::Value::Framebuffer(None));
        }

        // Disable the CRTCs.
        for crtc in cleanup {
            let Some((mode_id, _, _)) = find_drm_property(&self.drm, crtc, "MODE_ID") else {
                debug!("couldn't find CRTC MODE_ID property");
                continue;
            };

            let Some((active, _, _)) = find_drm_property(&self.drm, crtc, "ACTIVE") else {
                debug!("couldn't find CRTC ACTIVE property");
                continue;
            };

            req.add_property(crtc, mode_id, property::Value::Unknown(0));
            req.add_property(crtc, active, property::Value::Boolean(false));
        }

        self.drm
            .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
            .context("error doing atomic commit")?;

        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct TtyOutputState {
    node: DrmNode,
    crtc: crtc::Handle,
}

struct Surface {
    name: OutputName,
    compositor: ScanoutDrmCompositor,
    connector: connector::Handle,
    dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    gamma_props: Option<GammaProps>,
    /// Gamma change to apply upon session resume.
    pending_gamma_change: Option<Option<Vec<u16>>>,
    /// Tracy frame that goes from vblank to vblank.
    vblank_frame: Option<tracy_client::Frame>,
    /// Frame name for the VBlank frame.
    vblank_frame_name: tracy_client::FrameName,
    /// Plot name for the time since presentation plot.
    time_since_presentation_plot_name: tracy_client::PlotName,
    /// Plot name for the presentation misprediction plot.
    presentation_misprediction_plot_name: tracy_client::PlotName,
    sequence_delta_plot_name: tracy_client::PlotName,
}

pub struct SurfaceDmabufFeedback {
    pub render: DmabufFeedback,
    pub scanout: DmabufFeedback,
}

struct GammaProps {
    crtc: crtc::Handle,
    gamma_lut: property::Handle,
    gamma_lut_size: property::Handle,
    previous_blob: Option<NonZeroU64>,
}

struct ConnectorProperties<'a> {
    device: &'a DrmDevice,
    connector: connector::Handle,
    properties: Vec<(property::Info, property::RawValue)>,
    has_change: bool,
    requests: AtomicModeReq,
}

impl Tty {
    pub fn new(
        config: Rc<RefCell<Config>>,
        event_loop: LoopHandle<'static, State>,
    ) -> anyhow::Result<Self> {
        let _span = tracy_client::span!("Tty::new");

        let (session, notifier) = LibSeatSession::new().context(
            "Error creating a session. This might mean that you're trying to run synoik on a TTY \
             that is already busy, for example if you're running this inside tmux that had been \
             originally started on a different TTY",
        )?;
        let seat_name = session.seat();

        let udev_backend =
            UdevBackend::new(session.seat()).context("error creating a udev backend")?;
        let udev_dispatcher = Dispatcher::new(udev_backend, move |event, _, state: &mut State| {
            state.backend.tty().on_udev_event(&mut state.synoik, event);
        });
        event_loop
            .register_dispatcher(udev_dispatcher.clone())
            .unwrap();

        let mut libinput = Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
        // SAFETY: the seat is assigned below, and until then libinput has no devices.
        unsafe { init_libinput_plugin_system(&libinput) };
        {
            let _span = tracy_client::span!("Libinput::udev_assign_seat");
            libinput.udev_assign_seat(&seat_name)
        }
        .map_err(|()| anyhow!("error assigning the seat to libinput"))?;

        // If the session is not active at startup (e.g. synoik was launched from a different TTY),
        // suspend libinput now so that when ActivateSession fires, libinput.resume() performs a
        // full re-enumeration of input devices instead of being a no-op.
        if !session.is_active() {
            debug!("session is not active, starting libinput in paused state");
            libinput.suspend();
        }

        let input_backend = LibinputInputBackend::new(libinput.clone());
        event_loop
            .insert_source(input_backend, |mut event, _, state| {
                state.process_libinput_event(&mut event);
                state.process_input_event(event);
            })
            .unwrap();

        event_loop
            .insert_source(notifier, move |event, _, state| {
                state
                    .backend
                    .tty()
                    .on_session_event(&mut state.synoik, event);
            })
            .unwrap();

        let (primary_node, primary_render_node) = primary_node_from_config(&config.borrow())
            .ok_or(())
            .or_else(|()| {
                let primary_gpu_path = udev::primary_gpu(&seat_name)
                    .context("error getting the primary GPU")?
                    .context("couldn't find a GPU")?;
                let primary_node = DrmNode::from_path(primary_gpu_path)
                    .context("error opening the primary GPU DRM node")?;
                let primary_render_node = primary_node
                    .node_with_type(NodeType::Render)
                    .and_then(Result::ok)
                    .unwrap_or_else(|| {
                        warn!(
                            "error getting the render node for the primary GPU; proceeding anyway"
                        );
                        primary_node
                    });

                Ok::<_, anyhow::Error>((primary_node, primary_render_node))
            })?;

        let mut node_path = String::new();
        if let Some(path) = primary_render_node.dev_path() {
            write!(node_path, "{path:?}").unwrap();
        } else {
            write!(node_path, "{primary_render_node}").unwrap();
        }
        info!("using as the render node: {node_path}");

        // Bring up the owned Vulkan renderer on the device backing the primary render node — the
        // same node we advertise to clients in dmabuf feedback, so their buffers are allocated for
        // the device we actually render on. (Picking by device-type rank instead, as this used to,
        // happens to agree on a single-GPU machine and silently disagrees on any other.) Its
        // device is also what allocates the scanout buffers (`backend::vulkan_scanout`), which are
        // then bound back into it via `Bind<Dmabuf>`.
        //
        // It is the only renderer, so failing to build it fails the backend rather than quietly
        // falling back.
        let vulkan_renderer = crate::render_helpers::vulkan::VulkanRenderer::for_drm_render_node(
            primary_render_node.major(),
            primary_render_node.minor(),
        )
        .context("error creating the Vulkan renderer")?;
        info!("using the owned Vulkan renderer for the TTY backend");
        let vulkan_renderer = Some(vulkan_renderer);

        // Display backlights sit on their own udev subsystem, which the DRM-only UdevBackend above
        // does not watch; mutter watches `{drm, backlight}` (`meta-udev.c:357-367`). External
        // changes (a firmware hotkey, another tool, or the echo of our own write) arrive here.
        let backlights = Backlights::new();
        match BacklightMonitor::new() {
            Ok(monitor) => {
                let source = Generic::new(monitor, Interest::READ, CalloopMode::Level);
                let res = event_loop.insert_source(source, |_, monitor, state: &mut State| {
                    for event in monitor.drain() {
                        state.on_backlight_uevent(&event);
                    }
                    Ok(PostAction::Continue)
                });
                if let Err(err) = res {
                    warn!("error inserting the backlight udev source: {err:?}");
                }
            }
            Err(err) => warn!("error watching the backlight udev subsystem: {err:?}"),
        }

        Ok(Self {
            config,
            session,
            udev_dispatcher,
            libinput,
            primary_node,
            primary_render_node,
            ignored_nodes: HashSet::new(),
            devices: HashMap::new(),
            dmabuf_global: None,
            update_output_config_on_resume: false,
            debug_tint: false,
            ipc_outputs: Arc::new(Mutex::new(HashMap::new())),
            vulkan_renderer,
            backlights,
        })
    }

    pub fn init(&mut self, synoik: &mut Synoik) {
        // If the session is inactive, skip initialization because we won't be able to do much with
        // the devices anyway. We'll get ActivateSession and add the devices there instead.
        //
        // This can happen when starting synoik while having a different TTY active (e.g. via tmux).
        if !self.session.is_active() {
            return;
        }

        // Initialize the ignored nodes.
        self.ignored_nodes = self.compute_ignored_nodes();

        let udev = self.udev_dispatcher.clone();
        let udev = udev.as_source_ref();

        // Initialize the primary node first as later nodes might depend on the primary render node
        // being available.
        if let Some((primary_device_id, primary_device_path)) = udev
            .device_list()
            .find(|&(device_id, _)| device_id == self.primary_node.dev_id())
        {
            if let Err(err) = self.device_added(primary_device_id, primary_device_path, synoik) {
                warn!(
                    "error adding primary node device, display-only devices may not work: {err:?}"
                );
            }
        } else {
            warn!("primary node is missing, display-only devices may not work");
        };

        for (device_id, path) in udev.device_list() {
            if device_id == self.primary_node.dev_id() {
                continue;
            }

            if let Err(err) = self.device_added(device_id, path, synoik) {
                warn!("error adding device: {err:?}");
            }
        }
    }

    fn on_udev_event(&mut self, synoik: &mut Synoik, event: UdevEvent) {
        let _span = tracy_client::span!("Tty::on_udev_event");

        match event {
            UdevEvent::Added { device_id, path } => {
                if !self.session.is_active() {
                    debug!("skipping UdevEvent::Added as session is inactive");
                    return;
                }

                // Recompute ignored nodes to resolve symlinks (like /dev/dri/by-path/...) to their
                // new underlying device IDs.
                self.ignored_nodes = self.compute_ignored_nodes();

                if let Err(err) = self.device_added(device_id, &path, synoik) {
                    warn!("error adding device: {err:?}");
                }
            }
            UdevEvent::Changed { device_id } => {
                if !self.session.is_active() {
                    debug!("skipping UdevEvent::Changed as session is inactive");
                    return;
                }

                self.device_changed(device_id, synoik, false)
            }
            UdevEvent::Removed { device_id } => {
                if !self.session.is_active() {
                    debug!("skipping UdevEvent::Removed as session is inactive");
                    return;
                }

                self.device_removed(device_id, synoik)
            }
        }
    }

    fn on_session_event(&mut self, synoik: &mut Synoik, event: SessionEvent) {
        let _span = tracy_client::span!("Tty::on_session_event");

        match event {
            SessionEvent::PauseSession => {
                debug!("pausing session");
                synoik.session_paused();

                self.libinput.suspend();

                for device in self.devices.values_mut() {
                    device.drm.pause();

                    if let Some(lease_state) = &mut device.drm_lease_state {
                        lease_state.suspend();
                    }
                }
            }
            SessionEvent::ActivateSession => {
                debug!("resuming session");

                if self.libinput.resume().is_err() {
                    warn!("error resuming libinput");
                }

                // While the session was suspended, GPUs could have been added, so
                // /dev/dri/by-path/... symlinks need to be re-resolved.
                self.ignored_nodes = self.compute_ignored_nodes();

                let mut device_list = self
                    .udev_dispatcher
                    .as_source_ref()
                    .device_list()
                    .map(|(device_id, path)| (device_id, path.to_owned()))
                    .collect::<HashMap<_, _>>();

                let removed_devices = self
                    .devices
                    .keys()
                    .filter(|node| {
                        !device_list.contains_key(&node.dev_id())
                            || self.ignored_nodes.contains(node)
                    })
                    .copied()
                    .collect::<Vec<_>>();

                let remained_devices = self
                    .devices
                    .keys()
                    .filter(|node| {
                        device_list.contains_key(&node.dev_id())
                            && !self.ignored_nodes.contains(node)
                    })
                    .copied()
                    .collect::<Vec<_>>();

                // Remove removed devices.
                for node in removed_devices {
                    device_list.remove(&node.dev_id());
                    self.device_removed(node.dev_id(), synoik);
                }

                // Update remained devices.
                for node in remained_devices {
                    device_list.remove(&node.dev_id());

                    // It hasn't been removed, update its state as usual.
                    let device = self.devices.get_mut(&node).unwrap();

                    // Someone on an old device hit what seems to be a driver bug without this:
                    // https://github.com/niri-wm/niri/issues/3048
                    let force_disable = self
                        .config
                        .borrow()
                        .debug
                        .force_disable_connectors_on_resume;

                    if let Err(err) = device.drm.activate(force_disable) {
                        warn!("error activating DRM device: {err:?}");
                    }
                    if let Some(lease_state) = &mut device.drm_lease_state {
                        lease_state.resume::<State>();
                    }

                    // Refresh the connectors.
                    self.device_changed(node.dev_id(), synoik, true);

                    // Apply pending gamma changes and restore our existing gamma.
                    let device = self.devices.get_mut(&node).unwrap();
                    for (crtc, surface) in device.surfaces.iter_mut() {
                        if let Ok(mut props) =
                            ConnectorProperties::try_new(&device.drm, surface.connector)
                        {
                            let max_bpc = self
                                .config
                                .borrow()
                                .outputs
                                .find(&surface.name)
                                .and_then(|o| o.max_bpc);
                            set_connector_properties(&mut props, max_bpc, true);
                        } else {
                            warn!("failed to get connector properties");
                        }

                        if let Some(ramp) = surface.pending_gamma_change.take() {
                            let ramp = ramp.as_deref();
                            let res = if let Some(gamma_props) = &mut surface.gamma_props {
                                gamma_props.set_gamma(&device.drm, ramp)
                            } else {
                                set_gamma_for_crtc(&device.drm, *crtc, ramp)
                            };
                            if let Err(err) = res {
                                warn!("error applying pending gamma change: {err:?}");
                            }
                        } else if let Some(gamma_props) = &surface.gamma_props {
                            if let Err(err) = gamma_props.restore_gamma(&device.drm) {
                                warn!("error restoring gamma: {err:?}");
                            }
                        }
                    }
                }

                // Add new devices.
                //
                // Add the primary node first as later nodes might depend on the primary render
                // node being available.
                let primary_device_id = self.primary_node.dev_id();
                let primary_device_path = device_list.remove(&primary_device_id);
                let primary = primary_device_path.map(|path| (primary_device_id, path));

                for (device_id, path) in primary.into_iter().chain(device_list) {
                    if let Err(err) = self.device_added(device_id, &path, synoik) {
                        warn!("error adding device: {err:?}");
                    }
                }

                if self.update_output_config_on_resume {
                    self.on_output_config_changed(synoik);
                }

                self.refresh_ipc_outputs(synoik);

                synoik.notify_activity();
                synoik.monitors_active = true;
                self.set_monitors_active(true);
                synoik.publish_power_save_mode();
                synoik.queue_redraw_all();
            }
        }
    }

    fn device_added(
        &mut self,
        device_id: dev_t,
        path: &Path,
        synoik: &mut Synoik,
    ) -> anyhow::Result<()> {
        debug!("adding device: {device_id} {path:?}");

        let node = DrmNode::from_dev_id(device_id)?;

        if node == self.primary_node {
            debug!("this is the primary node");
        }

        // Only consider primary node on udev event
        // https://gitlab.freedesktop.org/wlroots/wlroots/-/commit/768fbaad54027f8dd027e7e015e8eeb93cb38c52
        if node.ty() != NodeType::Primary {
            debug!("not a primary node, skipping");
            return Ok(());
        }

        if self.ignored_nodes.contains(&node) {
            debug!("node is ignored, skipping");
            return Ok(());
        }

        let _span = tracy_client::span!("Tty::device_added");

        let open_flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK;
        let fd = {
            let _span = tracy_client::span!("LibSeatSession::open");
            self.session.open(path, open_flags)
        }?;
        let device_fd = DrmDeviceFd::new(DeviceFd::from(fd));

        let (drm, drm_notifier) = {
            let _span = tracy_client::span!("DrmDevice::new");
            DrmDevice::new(device_fd.clone(), false)
        }?;
        // Never scanout -- that is allocated on the renderer's Vulkan device and PRIME-imported,
        // so a node with no gallium driver behind it still displays. Without a cursor allocator
        // `DrmCompositor` refuses the cursor plane and the cursor element falls through to the
        // primary plane, so *we* draw it: a visible pointer, at the cost of a full frame per
        // motion instead of a plane flip. Screencasting has no such fallback -- `prepare_pw_cast`
        // takes this device and `pw_utils` allocates every cast buffer on it with
        // `GbmBufferFlags::RENDERING`, the very gallium-backed op that is missing, so casts fail
        // outright until they move to a Vulkan allocator like `VulkanScanoutAllocator`.
        let gbm = {
            let _span = tracy_client::span!("GbmDevice::new");
            GbmDevice::new(device_fd)
        }
        .map_err(|err| {
            warn!(
                "no gbm device for {node}: the cursor moves to the primary plane and \
                 screencasting is unavailable: {err:?}"
            )
        })
        .ok();

        // Ask DRM for this device's render node, the same way `Tty::new` derives the primary one.
        // This used to go through an EGL probe (`EGLDevice::device_for_display`), which also
        // rejected *software* renderers -- llvmpipe and friends, which reportedly segfault
        // importing dmabufs from other renderers. DRM cannot tell us a node is software, so that
        // skip is gone: a software DRM device is now accepted rather than passed over. Nothing in
        // the fork renders through EGL any more, and the owned Vulkan renderer's dmabuf import is
        // its own code path, so the original hazard may not even apply -- but it is a real
        // behaviour change on any machine that has such a device.
        let render_node = node
            .node_with_type(NodeType::Render)
            .and_then(Result::ok)
            .or_else(|| {
                debug!("no render node for {node}, falling back to the primary gpu");
                None
            });
        if let Some(render_node) = render_node {
            debug!("got render node: {render_node}");
        }

        if render_node == Some(self.primary_render_node) && self.dmabuf_global.is_none() {
            let render_node = self.primary_render_node;
            debug!("initializing the primary renderer");

            // The legacy EGL `wl_drm` global is deliberately never bound: a `wl_drm` buffer is
            // importable only through EGL, and the owned Vulkan renderer cannot sample one.
            // Advertising it would offer clients a buffer type we then cannot display, so a legacy
            // client would render *invisible*; without it they fall back to shm or linux-dmabuf,
            // which work.

            // Compile the custom animation shaders into the owned renderer, so the wired custom
            // animation paths (`render_custom_{resize,anim}`) have pipelines to draw with.
            let config = self.config.borrow();
            let resize_shader = config.animations.window_resize.custom_shader.as_deref();
            let close_shader = config.animations.window_close.custom_shader.as_deref();
            let open_shader = config.animations.window_open.custom_shader.as_deref();
            if let Some(vk) = self.vulkan_renderer.as_mut() {
                vk.set_custom_resize_shader(resize_shader);
                vk.set_custom_close_shader(close_shader);
                vk.set_custom_open_shader(open_shader);
            }
            drop(config);

            synoik.update_shaders();

            // Create the dmabuf global advertising the owned renderer's importable formats
            // (LINEAR 8888), so clients allocate buffers the Vulkan renderer can actually import.
            let primary_formats = owned_vulkan_dmabuf_formats();
            let default_feedback =
                DmabufFeedbackBuilder::new(render_node.dev_id(), primary_formats.clone())
                    .build()
                    .context("error building default dmabuf feedback")?;
            let dmabuf_global = synoik
                .dmabuf_state
                .create_global_with_default_feedback::<State>(
                    &synoik.display_handle,
                    &default_feedback,
                );
            assert!(self.dmabuf_global.replace(dmabuf_global).is_none());

            // Expose linux-drm-syncobj-v1 (explicit sync) if the primary GPU supports syncobj
            // eventfd. This is renderer-agnostic — it benefits both the GLES and owned-Vulkan
            // paths. Acquire timeline points become commit-time blockers (in the dmabuf
            // pre-commit hooks, alongside the implicit-fence path); release points are signaled
            // CPU-side when the buffer's last reference drops, so no renderer completion fence is
            // needed while `VulkanFrame::finish()` stays synchronous. See
            // docs/fork/explicit-sync.md.
            if synoik.drm_syncobj_state.is_none() {
                let device_fd = drm.device_fd().clone();
                if supports_syncobj_eventfd(&device_fd) {
                    debug!("exposing linux-drm-syncobj-v1 (explicit sync)");
                    synoik.drm_syncobj_state = Some(DrmSyncobjState::new::<State>(
                        &synoik.display_handle,
                        device_fd,
                    ));
                } else {
                    debug!("primary GPU lacks syncobj eventfd; explicit sync not advertised");
                }
            }

            // Update the dmabuf feedbacks for all surfaces.
            for (node, device) in self.devices.iter_mut() {
                for surface in device.surfaces.values_mut() {
                    match surface_dmabuf_feedback(
                        &surface.compositor,
                        primary_formats.clone(),
                        self.primary_render_node,
                        device.render_node,
                        *node,
                    ) {
                        Ok(feedback) => {
                            surface.dmabuf_feedback = Some(feedback);
                        }
                        Err(err) => {
                            warn!("error building dmabuf feedback: {err:?}");
                        }
                    }
                }
            }
        }

        // Scanout buffers come from the renderer's device, not from this DRM device's gbm. That
        // makes the display-only case fall out for free — there was never more than one device
        // rendering, and a buffer this one merely displays is still allocated where it is drawn.
        let renderer_gpu = self
            .vulkan_renderer
            .as_ref()
            .map(|vk| vk.gpu().clone())
            .context("no Vulkan renderer to allocate scanout buffers on")?;
        let allocator = VulkanScanoutAllocator::new(renderer_gpu, Some(self.primary_render_node))?;

        let token = synoik
            .event_loop
            .insert_source(drm_notifier, move |event, meta, state| {
                let tty = state.backend.tty();
                match event {
                    DrmEvent::VBlank(crtc) => {
                        let meta = meta.expect("VBlank events must have metadata");
                        tty.on_vblank(&mut state.synoik, node, crtc, meta);
                    }
                    DrmEvent::Error(error) => warn!("DRM error: {error}"),
                };
            })
            .unwrap();

        let drm_lease_state = DrmLeaseState::new::<State>(&synoik.display_handle, &node)
            .map_err(|err| warn!("error initializing DRM leasing for {node}: {err:?}"))
            .ok();

        let device = OutputDevice {
            token,
            render_node,
            drm,
            gbm,
            allocator,
            drm_scanner: DrmScanner::new(),
            surfaces: HashMap::new(),
            known_crtcs: HashMap::new(),
            drm_lease_state,
            active_leases: Vec::new(),
            non_desktop_connectors: HashSet::new(),
        };
        assert!(self.devices.insert(node, device).is_none());

        self.device_changed(device_id, synoik, true);

        Ok(())
    }

    fn device_changed(&mut self, device_id: dev_t, synoik: &mut Synoik, cleanup: bool) {
        debug!("device changed: {device_id}");

        let Ok(node) = DrmNode::from_dev_id(device_id) else {
            warn!("error creating DrmNode");
            return;
        };

        if node.ty() != NodeType::Primary {
            debug!("not a primary node, skipping");
            return;
        }

        if self.ignored_nodes.contains(&node) {
            debug!("node is ignored, skipping");
            return;
        }

        let Some(device) = self.devices.get_mut(&node) else {
            if let Some(path) = node.dev_path() {
                warn!("unknown device; trying to add");

                if let Err(err) = self.device_added(device_id, &path, synoik) {
                    warn!("error adding device: {err:?}");
                }
            } else {
                warn!("unknown device");
            }

            return;
        };

        // DrmScanner will preserve any existing connector-CRTC mapping.
        let scan_result = match device.drm_scanner.scan_connectors(&device.drm) {
            Ok(x) => x,
            Err(err) => {
                warn!("error scanning connectors: {err:?}");
                return;
            }
        };

        let mut added = Vec::new();
        let mut removed = Vec::new();
        for event in scan_result {
            match event {
                DrmScanEvent::Connected {
                    connector,
                    crtc: Some(crtc),
                } => {
                    let connector_name = format_connector_name(&connector);
                    let name = make_output_name(&device.drm, connector.handle(), connector_name);
                    debug!(
                        "new connector: {} \"{}\"",
                        &name.connector,
                        name.format_make_model_serial(),
                    );

                    // Assign an id to this crtc.
                    let id = OutputId::next();
                    added.push((crtc, CrtcInfo { id, name }));
                }
                DrmScanEvent::Disconnected {
                    crtc: Some(crtc), ..
                } => {
                    removed.push(crtc);
                }
                // Emitted when the list of connector modes changes at runtime.
                //
                // Some devices, notably USB-C docks with DP-MST/alt-mode, report Connected before
                // the EDID has been read, with an empty mode list. Then, at a later point, the
                // modes will be populated, at which point we'll get this Changed event.
                DrmScanEvent::Changed {
                    connector,
                    crtc: Some(crtc),
                } => {
                    let connector_name = format_connector_name(&connector);
                    let name = make_output_name(&device.drm, connector.handle(), connector_name);
                    debug!(
                        "connector changed: {} \"{}\"",
                        &name.connector,
                        name.format_make_model_serial(),
                    );

                    if !device.known_crtcs.contains_key(&crtc) {
                        // I guess this can happen if the connector initially wasn't mapped to a
                        // CRTC but then got mapped before being changed.
                        warn!("changed connector missing from known crtcs");
                    }

                    // Nothing to do per-event: on_output_config_changed() picks a new mode if
                    // needed, and refresh_changed_identities() re-plugs the connector if the EDID
                    // now describes a different display (which is checked for every connected
                    // connector, since an in-place EDID swap need not change the mode list at all).
                }
                _ => (),
            }
        }

        for crtc in &removed {
            self.connector_disconnected(synoik, node, *crtc);
        }

        let Some(device) = self.devices.get_mut(&node) else {
            error!("device disappeared");
            return;
        };

        for crtc in removed {
            if device.known_crtcs.remove(&crtc).is_none() {
                error!("output ID missing for disconnected crtc: {crtc:?}");
            }
        }

        for (crtc, mut info) in added {
            self.unname_if_duplicate(&mut info.name, None);

            // Insert it right away so next added connector will check against this one too.
            let device = self.devices.get_mut(&node).unwrap();
            device.known_crtcs.insert(crtc, info);
        }

        // If the device was just added or resumed, we need to cleanup any disconnected connectors
        // and planes.
        if cleanup {
            let device = self.devices.get(&node).unwrap();

            // Follow the logic in on_output_config_changed().
            let disable_laptop_panels = self.should_disable_laptop_panels(synoik.is_lid_closed);
            let should_disable = |conn: &str| disable_laptop_panels && is_laptop_panel(conn);

            let config = self.config.borrow();
            let disable_monitor_names = config.debug.disable_monitor_names;

            let should_be_off = |crtc, conn: &connector::Info| {
                let output_name = device.known_crtc_name(&crtc, conn, disable_monitor_names);

                let config = config
                    .outputs
                    .find(&output_name)
                    .cloned()
                    .unwrap_or_default();

                config.off || should_disable(&output_name.connector)
            };

            if let Err(err) = device.cleanup_mismatching_resources(&should_be_off) {
                warn!("error cleaning up connectors: {err:?}");
            }

            let device = self.devices.get_mut(&node).unwrap();
            for surface in device.surfaces.values_mut() {
                // We aren't force-clearing the CRTCs, so we need to make the surfaces read the
                // updated state after a session resume. This also causes a full damage for the
                // next redraw.
                if let Err(err) = surface.compositor.reset_state() {
                    warn!("error resetting DrmCompositor state: {err:?}");
                }
                surface.compositor.reset_buffers();
            }
        }

        // A connector that stayed connected can still be a different physical display now.
        self.refresh_changed_identities(synoik, node);

        // This will connect any new connectors if needed, and apply other changes, such as
        // connecting back the internal laptop monitor once it becomes the only monitor left.
        //
        // It will also call refresh_ipc_outputs(), which will catch the disconnected connectors
        // above.
        self.on_output_config_changed(synoik);
    }

    /// Unnames `name` if another known CRTC already carries the same make/model/serial.
    ///
    /// Make/model/serial can match exactly between different physical monitors. This doesn't happen
    /// often, but our Layout does not support such duplicates and will panic. As a workaround,
    /// search for duplicates and unname the newcomer — connector names are always unique. `skip` is
    /// the CRTC whose own entry must not count as a duplicate of itself (it still holds the name
    /// we are replacing).
    fn unname_if_duplicate(&self, name: &mut OutputName, skip: Option<(DrmNode, crtc::Handle)>) {
        let formatted = name.format_make_model_serial_or_connector();
        for (other_crtc, info) in self.devices.iter().flat_map(|(node, d)| {
            d.known_crtcs
                .iter()
                .map(move |(crtc, info)| ((*node, *crtc), info))
        }) {
            if Some(other_crtc) == skip || !info.name.matches(&formatted) {
                continue;
            }

            let connector = mem::take(&mut name.connector);
            warn!(
                "new connector {connector} duplicates make/model/serial \
                 of existing connector {}, unnaming",
                info.name.connector,
            );
            *name = OutputName {
                connector,
                ..Default::default()
            };
            return;
        }
    }

    /// Re-reads the EDID of every connected connector and re-plugs the ones whose identity changed.
    ///
    /// mutter re-derives every output from its EDID on each hotplug
    /// (`meta_monitor_manager_reload` → `ensure_configured`), and nothing weaker suffices here: a
    /// virtual connector whose EDID is swapped in place never disconnects, and its mode list may
    /// not change either, so neither a `Connected` nor a `Changed` scan event announces that
    /// this is now a *different physical display*. The identity is what the `monitors.xml`
    /// store keys on, so a stale one silently files the user's next save under the previous
    /// monitor.
    ///
    /// A changed identity is handled as the re-plug it really is: tear the output down, take the
    /// new name and a fresh [`OutputId`], and let `on_output_config_changed` build it back —
    /// which runs the whole configuration chain (store → KDL → DPI guess) for the display that
    /// is actually there. The live-applied config goes too, for the same reason
    /// [`Self::forget_inapplicable_applied_config`] drops one whose mode is gone: it was a
    /// judgement about the old display.
    fn refresh_changed_identities(&mut self, synoik: &mut Synoik, node: DrmNode) {
        // On an inactive VT we cannot rebuild what we tear down: `on_output_config_changed` bails
        // early and only sets `update_output_config_on_resume`, so the output would stay gone —
        // and its windows parked — until the seat comes back. Session resume re-runs
        // `device_changed` for every device, which re-runs this, so deferring loses nothing.
        if !self.session.is_active() {
            return;
        }

        let Some(device) = self.devices.get(&node) else {
            return;
        };

        let mut fresh_names = vec![];
        for (connector, crtc) in device.drm_scanner.crtcs() {
            if connector.state() != connector::State::Connected {
                continue;
            }
            if !device.known_crtcs.contains_key(&crtc) {
                continue;
            }
            let connector_name = format_connector_name(connector);
            fresh_names.push((
                crtc,
                make_output_name(&device.drm, connector.handle(), connector_name),
            ));
        }

        let mut changed = vec![];
        for (crtc, mut name) in fresh_names {
            // Run the newcomer through the same duplicate check `Connected` does, so an identity
            // that was unnamed for colliding with another monitor stays unnamed instead of reading
            // as a change on every udev event.
            self.unname_if_duplicate(&mut name, Some((node, crtc)));

            let device = self.devices.get(&node).expect("device we just borrowed");
            let known = &device.known_crtcs[&crtc].name;
            let identity = |n: &OutputName| (n.make.clone(), n.model.clone(), n.serial.clone());
            let nameless = |n: &OutputName| identity(n) == (None, None, None);
            if nameless(&name) && !nameless(known) {
                // A failed EDID read (or the duplicate-unnaming above) is an absence of
                // information, not evidence of a different display: re-plugging on it would churn
                // the output on every udev event.
                continue;
            }
            if identity(known) != identity(&name) {
                debug!(
                    "connector {} is a different display now: \"{}\" was \"{}\"",
                    name.connector,
                    name.format_make_model_serial(),
                    known.format_make_model_serial(),
                );
                changed.push((crtc, name));
            }
        }

        for (crtc, name) in changed {
            let old_name = self.devices[&node].known_crtcs[&crtc].name.clone();
            self.forget_applied_config(synoik, &old_name, "the display it was applied to is gone");
            self.connector_disconnected(synoik, node, crtc);

            let device = self
                .devices
                .get_mut(&node)
                .expect("device we just borrowed");
            if let Some(info) = device.known_crtcs.get_mut(&crtc) {
                info.name = name;
                // A different display is a different output, not the same one renamed.
                info.id = OutputId::next();
            }
        }
    }

    fn device_removed(&mut self, device_id: dev_t, synoik: &mut Synoik) {
        debug!("removing device: {device_id}");

        let Ok(node) = DrmNode::from_dev_id(device_id) else {
            warn!("error creating DrmNode");
            return;
        };

        if node.ty() != NodeType::Primary {
            debug!("not a primary node, skipping");
            return;
        }

        let Some(device) = self.devices.get_mut(&node) else {
            warn!("unknown device");
            return;
        };

        let crtcs: Vec<_> = device
            .drm_scanner
            .crtcs()
            .map(|(_info, crtc)| crtc)
            .collect();

        for crtc in crtcs {
            self.connector_disconnected(synoik, node, crtc);
        }

        let mut device = self.devices.remove(&node).unwrap();
        let device_fd = device.drm.device_fd().device_fd();

        if let Some(lease_state) = &mut device.drm_lease_state {
            lease_state.disable_global::<State>();
        }

        if let Some(render_node) = device.render_node {
            // Sometimes (Asahi DisplayLink), multiple primary nodes will correspond to the same
            // render node. In this case, we want to keep the render node active until the last
            // primary node that uses it is gone.
            let was_last = !self
                .devices
                .values()
                .any(|device| device.render_node == Some(render_node));

            if was_last && render_node == self.primary_render_node {
                debug!("destroying the primary renderer");

                // Disable and destroy the dmabuf global.
                if let Some(global) = self.dmabuf_global.take() {
                    synoik
                        .dmabuf_state
                        .disable_global::<State>(&synoik.display_handle, &global);
                    synoik.timer_after(Duration::from_secs(10), move |state| {
                        state
                            .synoik
                            .dmabuf_state
                            .destroy_global::<State>(&state.synoik.display_handle, global);
                        None
                    });

                    // Clear the dmabuf feedbacks for all surfaces.
                    for device in self.devices.values_mut() {
                        for surface in device.surfaces.values_mut() {
                            surface.dmabuf_feedback = None;
                        }
                    }
                } else {
                    error!("dmabuf global was already missing");
                }

                // Tear down the explicit-sync (linux-drm-syncobj-v1) global that was created
                // against this primary device's fd. This drops the `DrmSyncobjState`'s clone of
                // the `DrmDeviceFd`, without which the refcounted fd close below would fail
                // ("fd has unexpected references") and leak the seat fd; it also lets a re-added
                // primary rebuild the global against the fresh fd (the `is_none()` guard in
                // `device_added`). Mirrors the dmabuf-global teardown above.
                if let Some(syncobj_state) = synoik.drm_syncobj_state.take() {
                    let global = syncobj_state.into_global();
                    synoik
                        .display_handle
                        .disable_global::<State>(global.clone());
                    synoik.timer_after(Duration::from_secs(10), move |state| {
                        state
                            .synoik
                            .display_handle
                            .remove_global::<State>(global.clone());
                        None
                    });
                }
            }
        }

        synoik.event_loop.remove(device.token);

        self.refresh_ipc_outputs(synoik);

        drop(device);

        match TryInto::<OwnedFd>::try_into(device_fd) {
            Ok(fd) => {
                if let Err(err) = self.session.close(fd) {
                    warn!("error closing DRM device fd: {err:?}");
                }
            }
            Err(_) => {
                error!("unable to close DRM device cleanly: fd has unexpected references");
            }
        }
    }

    fn connector_connected(
        &mut self,
        synoik: &mut Synoik,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) -> anyhow::Result<()> {
        let connector_name = format_connector_name(&connector);
        debug!("connecting connector: {connector_name}");

        let device = self.devices.get_mut(&node).context("missing device")?;

        let disable_monitor_names = self.config.borrow().debug.disable_monitor_names;
        let output_name = device.known_crtc_name(&crtc, &connector, disable_monitor_names);

        let non_desktop = find_drm_property(&device.drm, connector.handle(), "non-desktop")
            .and_then(|(_, info, value)| info.value_type().convert_value(value).as_boolean())
            .unwrap_or(false);

        if non_desktop {
            debug!("output is non desktop");
            let description = output_name.format_description();
            if let Some(lease_state) = &mut device.drm_lease_state {
                lease_state.add_connector::<State>(connector.handle(), connector_name, description);
            }
            device
                .non_desktop_connectors
                .insert((connector.handle(), crtc));
            return Ok(());
        }

        let config = self
            .config
            .borrow()
            .outputs
            .find(&output_name)
            .cloned()
            .unwrap_or_default();

        for m in connector.modes() {
            trace!("{m:?}");
        }

        let mut mode = None;
        if let Some(modeline) = &config.modeline {
            match calculate_drm_mode_from_modeline(modeline) {
                Ok(x) => mode = Some(x),
                Err(err) => {
                    warn!("invalid custom modeline; falling back to advertised modes: {err:?}");
                }
            }
        }

        let target = target_mode(&connector, &output_name, &config);
        let (mode, fallback) = match mode {
            Some(x) => (x, false),
            None => pick_mode(&connector, target).ok_or_else(|| anyhow!("no mode"))?,
        };

        if fallback {
            let target = target.unwrap();
            warn!(
                "configured mode {}x{}{} could not be found, falling back to preferred",
                target.mode.width,
                target.mode.height,
                if let Some(refresh) = target.mode.refresh {
                    format!("@{refresh}")
                } else {
                    String::new()
                },
            );
        }

        debug!("picking mode: {mode:?}");

        let mut orientation = None;
        if let Ok(mut props) = ConnectorProperties::try_new(&device.drm, connector.handle()) {
            set_connector_properties(&mut props, config.max_bpc, true);

            match props.get_panel_orientation() {
                Ok(x) => orientation = Some(x),
                Err(err) => {
                    trace!("couldn't get panel orientation: {err:?}");
                }
            }
        } else {
            warn!("failed to get connector properties");
        }

        let mut gamma_props = GammaProps::new(&device.drm, crtc)
            .map_err(|err| debug!("couldn't get gamma properties: {err:?}"))
            .ok();

        // Reset gamma in case it was set before.
        let res = if let Some(gamma_props) = &mut gamma_props {
            gamma_props.set_gamma(&device.drm, None)
        } else {
            set_gamma_for_crtc(&device.drm, crtc, None)
        };
        if let Err(err) = res {
            debug!("couldn't reset gamma: {err:?}");
        }

        let surface = device
            .drm
            .create_surface(crtc, mode, &[connector.handle()])?;

        // Try to enable VRR if requested.
        match surface.vrr_supported(connector.handle()) {
            Ok(VrrSupport::Supported | VrrSupport::RequiresModeset) => {
                // Even if on-demand, we still disable it until later checks.
                let vrr = config.is_vrr_always_on();
                let word = if vrr { "enabling" } else { "disabling" };

                if let Err(err) = surface.use_vrr(vrr) {
                    warn!("error {} VRR: {err:?}", word);
                }
            }
            Ok(VrrSupport::NotSupported) => {
                if !config.is_vrr_always_off() {
                    warn!("cannot enable VRR because connector does not support it");
                }

                // Try to disable it anyway to work around a bug where resetting DRM state causes
                // vrr_capable to be reset to 0, potentially leaving VRR_ENABLED at 1.
                let _ = surface.use_vrr(false);
            }
            Err(err) => {
                warn!("error querying for VRR support: {err:?}");
            }
        }

        // Update the output mode.
        let (physical_width, physical_height) = connector.size().unwrap_or((0, 0));

        let output = Output::new(
            connector_name.clone(),
            PhysicalProperties {
                size: (physical_width as i32, physical_height as i32).into(),
                subpixel: connector.subpixel().into(),
                model: output_name.model.as_deref().unwrap_or("Unknown").to_owned(),
                make: output_name.make.as_deref().unwrap_or("Unknown").to_owned(),
                serial_number: output_name
                    .serial
                    .as_deref()
                    .unwrap_or("Unknown")
                    .to_owned(),
            },
        );

        let wl_mode = Mode::from(mode);
        output.change_current_state(Some(wl_mode), None, None, None);
        output.set_preferred(wl_mode);

        output
            .user_data()
            .insert_if_missing(|| TtyOutputState { node, crtc });
        output.user_data().insert_if_missing(|| output_name.clone());
        if let Some(x) = orientation {
            output.user_data().insert_if_missing(|| PanelOrientation(x));
        }

        // The owned Vulkan renderer's importable/scanout formats (LINEAR 8888 — all Venus exposes).
        // The renderer renders BGRA-order buffers (Argb/Xrgb, the usual KMS primary-plane order)
        // directly and RGBA-order ones (Abgr/Xbgr) via a present-blit. DrmCompositor intersects
        // these with the plane's formats and `SUPPORTED_COLOR_FORMATS` to pick the buffer format,
        // then allocates via `device.allocator` and binds each into the renderer.
        //
        // The GLES path used to filter CCS modifiers out of the EGL set here for bandwidth
        // reasons; LINEAR-only sidesteps that entirely.
        let render_formats = scanout_render_formats(owned_vulkan_dmabuf_formats());

        // Create the compositor. `gbm` here is only the *cursor*-plane allocator (CPU-written
        // CURSOR buffers that KMS reads and Vulkan never touches), which is why it survives the
        // move off gbm for scanout.
        let res = DrmCompositor::new(
            OutputModeSource::Auto(output.downgrade()),
            surface,
            None,
            device.allocator.clone(),
            PrimeFramebufferExporter::new(device.render_node),
            SUPPORTED_COLOR_FORMATS,
            // This is only used to pick a good internal format, so it can use the surface's render
            // formats, even though we only ever render on the primary GPU.
            render_formats.clone(),
            device.drm.cursor_size(),
            device.gbm.clone(),
        );

        // No retry-with-a-different-set fallback: the INVALID case a fallback would exist for is
        // already inside `scanout_render_formats`, and anything left is a genuine mismatch between
        // what the renderer can produce and what the plane can display. Surface the error instead.
        let mut compositor =
            res.context("error creating DRM compositor for the Vulkan renderer")?;

        if self.debug_tint {
            compositor.set_debug_flags(DebugFlags::TINT);
        }

        let mut dmabuf_feedback = None;
        {
            let primary_formats = owned_vulkan_dmabuf_formats();
            match surface_dmabuf_feedback(
                &compositor,
                primary_formats,
                self.primary_render_node,
                device.render_node,
                node,
            ) {
                Ok(feedback) => {
                    dmabuf_feedback = Some(feedback);
                }
                Err(err) => {
                    warn!("error building dmabuf feedback: {err:?}");
                }
            }
        }

        // Some buggy monitors replug upon powering off, so powering on here would prevent such
        // monitors from powering off. Therefore, we avoid unconditionally powering on.
        if !synoik.monitors_active {
            if let Err(err) = compositor.clear() {
                warn!("error clearing drm surface: {err:?}");
            }
        }

        let vrr_enabled = compositor.vrr_enabled();

        let vblank_frame_name =
            tracy_client::FrameName::new_leak(format!("vblank on {connector_name}"));
        let time_since_presentation_plot_name = tracy_client::PlotName::new_leak(format!(
            "{connector_name} time since presentation, ms"
        ));
        let presentation_misprediction_plot_name = tracy_client::PlotName::new_leak(format!(
            "{connector_name} presentation misprediction, ms"
        ));
        let sequence_delta_plot_name =
            tracy_client::PlotName::new_leak(format!("{connector_name} sequence delta"));

        let surface = Surface {
            name: output_name,
            connector: connector.handle(),
            compositor,
            dmabuf_feedback,
            gamma_props,
            pending_gamma_change: None,
            vblank_frame: None,
            vblank_frame_name,
            time_since_presentation_plot_name,
            presentation_misprediction_plot_name,
            sequence_delta_plot_name,
        };

        let res = device.surfaces.insert(crtc, surface);
        assert!(res.is_none(), "crtc must not have already existed");

        synoik.add_output(output.clone(), Some(refresh_interval(mode)), vrr_enabled);

        if synoik.monitors_active {
            // Redraw the new monitor.
            synoik.event_loop.insert_idle(move |state| {
                // Guard against output disconnecting before the idle has a chance to run.
                if state.synoik.output_state.contains_key(&output) {
                    state.synoik.queue_redraw(&output);
                }
            });
        }

        Ok(())
    }

    fn connector_disconnected(&mut self, synoik: &mut Synoik, node: DrmNode, crtc: crtc::Handle) {
        let Some(device) = self.devices.get_mut(&node) else {
            debug!("disconnecting connector for crtc: {crtc:?}");
            error!("missing device");
            return;
        };

        let Some(surface) = device.surfaces.remove(&crtc) else {
            debug!("disconnecting connector for crtc: {crtc:?}");

            if let Some((conn, _)) = device
                .non_desktop_connectors
                .iter()
                .find(|(_, crtc_)| *crtc_ == crtc)
            {
                debug!("withdrawing non-desktop connector from DRM leasing");

                let conn = *conn;
                device.non_desktop_connectors.remove(&(conn, crtc));

                if let Some(lease_state) = &mut device.drm_lease_state {
                    lease_state.withdraw_connector(conn);
                }
            } else {
                debug!("crtc wasn't enabled");
            }

            return;
        };

        debug!("disconnecting connector: {:?}", surface.name.connector);

        let output = synoik
            .global_space
            .outputs()
            .find(|output| {
                let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                tty_state.node == node && tty_state.crtc == crtc
            })
            .cloned();
        if let Some(output) = output {
            synoik.remove_output(&output);
        } else {
            error!("missing output for crtc {crtc:?}");
        };
    }

    fn on_vblank(
        &mut self,
        synoik: &mut Synoik,
        node: DrmNode,
        crtc: crtc::Handle,
        meta: DrmEventMetadata,
    ) {
        let span = tracy_client::span!("Tty::on_vblank");

        let now = get_monotonic_time();

        let Some(device) = self.devices.get_mut(&node) else {
            // I've seen it happen.
            error!("missing device in vblank callback for crtc {crtc:?}");
            return;
        };

        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            error!("missing surface in vblank callback for crtc {crtc:?}");
            return;
        };

        // Finish the Tracy frame, if any.
        drop(surface.vblank_frame.take());

        let name = &surface.name.connector;
        trace!("vblank on {name} {meta:?}");
        span.emit_text(name);

        let presentation_time = match meta.time {
            DrmEventTime::Monotonic(time) => time,
            DrmEventTime::Realtime(_) => {
                // Not supported.

                // This value will be ignored in the frame clock code.
                Duration::ZERO
            }
        };
        let presentation_time = if synoik.config.borrow().debug.emulate_zero_presentation_time {
            Duration::ZERO
        } else {
            presentation_time
        };

        let message = if presentation_time.is_zero() {
            format!("vblank on {name}, presentation time unknown")
        } else if presentation_time > now {
            let diff = presentation_time - now;
            tracy_client::Client::running().unwrap().plot(
                surface.time_since_presentation_plot_name,
                -diff.as_secs_f64() * 1000.,
            );
            format!("vblank on {name}, presentation is {diff:?} later")
        } else {
            let diff = now - presentation_time;
            tracy_client::Client::running().unwrap().plot(
                surface.time_since_presentation_plot_name,
                diff.as_secs_f64() * 1000.,
            );
            format!("vblank on {name}, presentation was {diff:?} ago")
        };
        tracy_client::Client::running()
            .unwrap()
            .message(&message, 0);

        let Some(output) = synoik
            .global_space
            .outputs()
            .find(|output| {
                let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                tty_state.node == node && tty_state.crtc == crtc
            })
            .cloned()
        else {
            error!("missing output in global space for {name}");
            return;
        };

        let Some(output_state) = synoik.output_state.get_mut(&output) else {
            error!("missing output state for {name}");
            return;
        };

        let refresh_interval = output_state.frame_clock.refresh_interval();

        let time = if presentation_time.is_zero() {
            now
        } else {
            presentation_time
        };

        if output_state
            .vblank_throttle
            .throttle(refresh_interval, time, move |state| {
                let meta = DrmEventMetadata {
                    sequence: meta.sequence,
                    time: DrmEventTime::Monotonic(Duration::ZERO),
                };

                let tty = state.backend.tty();
                tty.on_vblank(&mut state.synoik, node, crtc, meta);
            })
        {
            // Throttled.
            return;
        }

        let redraw_needed = match mem::replace(&mut output_state.redraw_state, RedrawState::Idle) {
            RedrawState::WaitingForVBlank { redraw_needed } => redraw_needed,
            state @ (RedrawState::Idle
            | RedrawState::Queued
            | RedrawState::ScheduledDispatch { .. }
            | RedrawState::WaitingForEstimatedVBlank(_)
            | RedrawState::WaitingForEstimatedVBlankAndQueued(_)) => {
                // This is an error!() because it shouldn't happen, but on some systems it somehow
                // does. Kernel sending rogue vblank events?
                //
                // https://github.com/niri-wm/niri/issues/556
                // https://github.com/niri-wm/niri/issues/615
                error!(
                    "unexpected redraw state for output {name} (should be WaitingForVBlank); \
                     can happen when resuming from sleep or powering on monitors: {state:?}"
                );
                true
            }
        };

        // Mark the last frame as submitted.
        let mut missed_deadline = None;
        match surface.compositor.frame_submitted() {
            Ok(Some((mut feedback, target_presentation_time))) => {
                let refresh = match refresh_interval {
                    Some(refresh) => {
                        if output_state.frame_clock.vrr() {
                            Refresh::Variable(refresh)
                        } else {
                            Refresh::Fixed(refresh)
                        }
                    }
                    None => Refresh::Unknown,
                };

                // FIXME: ideally should be monotonically increasing for a surface.
                let seq = meta.sequence as u64;
                let mut flags = wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwCompletion;

                if !presentation_time.is_zero() {
                    flags.insert(wp_presentation_feedback::Kind::HwClock);
                }

                feedback.presented::<_, smithay::utils::Monotonic>(time, refresh, seq, flags);

                if !presentation_time.is_zero() {
                    let misprediction_s =
                        presentation_time.as_secs_f64() - target_presentation_time.as_secs_f64();
                    tracy_client::Client::running().unwrap().plot(
                        surface.presentation_misprediction_plot_name,
                        misprediction_s * 1000.,
                    );
                }

                // How late this frame landed against the deadline it was built
                // for — the frame log's stutter signal.
                missed_deadline = Some((target_presentation_time, presentation_time));
            }
            Ok(None) => (),
            Err(err) => {
                warn!("error marking frame as submitted: {err}");
            }
        }

        if let Some(last_sequence) = output_state.last_drm_sequence {
            let delta = meta.sequence as f64 - last_sequence as f64;
            tracy_client::Client::running()
                .unwrap()
                .plot(surface.sequence_delta_plot_name, delta);
        }
        output_state.last_drm_sequence = Some(meta.sequence);

        output_state.frame_clock.presented(presentation_time);

        // If that flip was the one a pending suspend is waiting for, the shield is now on the
        // scanout buffer — which is the whole condition, since that buffer is what the machine
        // goes to sleep holding.
        let shield_frame_presented = mem::take(&mut output_state.shield_frame_queued);

        // Ends the `output_state` borrow so the frame log (which lives on `synoik`)
        // can be reached below.
        let unfinished_animations_remain = output_state.unfinished_animations_remain;
        let anim_causes = output_state.last_frame_anim_causes;

        if let Some((target, actual)) = missed_deadline {
            synoik
                .frame_log
                .presented(&output.name(), target, actual, refresh_interval);
        }

        if shield_frame_presented {
            synoik.note_shield_frame_presented(&output);
        }

        if redraw_needed || unfinished_animations_remain {
            let vblank_frame = tracy_client::Client::running()
                .unwrap()
                .non_continuous_frame(surface.vblank_frame_name);
            surface.vblank_frame = Some(vblank_frame);

            if unfinished_animations_remain {
                synoik
                    .queue_redraw_for(&output, crate::frame_log::Requester::Animation(anim_causes));
            } else {
                synoik.queue_deferred_redraw(&output);
            }
        } else {
            synoik.send_frame_callbacks(&output);
        }
    }

    fn on_estimated_vblank_timer(&self, synoik: &mut Synoik, output: Output) {
        let span = tracy_client::span!("Tty::on_estimated_vblank_timer");

        let name = output.name();
        span.emit_text(&name);

        let Some(output_state) = synoik.output_state.get_mut(&output) else {
            error!("missing output state for {name}");
            return;
        };

        // We waited for the timer, now we can send frame callbacks again.
        output_state.frame_callback_sequence = output_state.frame_callback_sequence.wrapping_add(1);

        match mem::replace(&mut output_state.redraw_state, RedrawState::Idle) {
            RedrawState::Idle => unreachable!(),
            RedrawState::Queued => unreachable!(),
            RedrawState::ScheduledDispatch { .. } => unreachable!(),
            RedrawState::WaitingForVBlank { .. } => unreachable!(),
            RedrawState::WaitingForEstimatedVBlank(_) => (),
            // The timer fired just in front of a redraw.
            RedrawState::WaitingForEstimatedVBlankAndQueued(_) => {
                output_state.redraw_state = RedrawState::Queued;
                return;
            }
        }

        if output_state.unfinished_animations_remain {
            let causes = output_state.last_frame_anim_causes;
            synoik.queue_redraw_for(&output, crate::frame_log::Requester::Animation(causes));
        } else {
            synoik.send_frame_callbacks(&output);
        }
    }

    pub fn seat_name(&self) -> String {
        self.session.seat()
    }

    /// Run `f` with the owned Vulkan renderer — the only renderer this Tty composites through.
    pub fn with_vulkan_renderer<T>(
        &mut self,
        f: impl FnOnce(&mut crate::render_helpers::vulkan::VulkanRenderer) -> T,
    ) -> Option<T> {
        self.vulkan_renderer.as_mut().map(f)
    }

    pub fn render(
        &mut self,
        synoik: &mut Synoik,
        output: &Output,
        target_presentation_time: Duration,
    ) -> RenderResult {
        let span = tracy_client::span!("Tty::render");

        let rv = RenderResult::Skipped;
        let config = self.config.clone();

        let tty_state: &TtyOutputState = output.user_data().get().unwrap();

        // Count the live scanout surfaces up front, before the mutable `device` borrow — the
        // partial-damage decision below needs it. See `renders_direct`.
        let single_scanout_surface = self
            .devices
            .values()
            .map(|d| d.surfaces.len())
            .sum::<usize>()
            == 1;

        let Some(device) = self.devices.get_mut(&tty_state.node) else {
            error!("missing output device");
            return rv;
        };

        let Some(surface) = device.surfaces.get_mut(&tty_state.crtc) else {
            error!("missing surface");
            return rv;
        };

        span.emit_text(&surface.name.connector);

        // Whether damage-preserving (partial-damage) rendering is safe for THIS surface, which
        // depends on which bind arm its scanout format takes — the same `matches_render_order` the
        // renderer will consult, so the two cannot drift:
        //
        // - **Direct** (`Argb8888`/`Xrgb8888`, i.e. every plane we have met): the renderer draws
        //   straight into this surface's own scanout buffers and preserves them across frames.
        //   Nothing is shared with another surface, so the number of outputs is irrelevant.
        // - **Present-blit** (a plane whose byte order differs): the target is a shadow shared
        //   Tty-wide and keyed by SIZE, so with two same-size outputs a partial frame for output B
        //   would LOAD-preserve output A's content. Fall back to a full redraw there.
        //
        // FIXME: a per-CRTC shadow would lift the second case to multi-output too. Unreachable on
        // any plane we have seen, so it stays a fallback rather than a project.
        let renders_direct = matches_render_order(surface.compositor.format());
        let force_full_damage =
            (!renders_direct && !single_scanout_surface) || full_damage_requested();

        if !device.drm.is_active() {
            // This branch hits any time we try to render while the user had switched to a
            // different VT, so don't print anything here.
            return rv;
        }

        // Composite and scan out through the owned Vulkan renderer, feeding `DrmCompositor`
        // (renderer-agnostic at the struct level; `render_frame` is generic over the renderer).
        let vk = self.vulkan_renderer.as_mut().expect("the Vulkan renderer");
        {
            // Hardware cursor, overlay, and primary-plane direct scanout all work with the owned
            // Vulkan renderer because those scanout paths bypass the renderer entirely: the cursor
            // goes into DrmCompositor's own gbm Argb8888/Linear buffer (CPU copy or its internal
            // pixman renderer), and overlay/primary scan a client's dmabuf straight to KMS.
            // `render_frame` only needs `Renderer + Bind<Dmabuf>` (the primary swapchain), which we
            // satisfy. A fullscreen client reaches the compositor as a bare
            // `WaylandSurfaceRenderElement` (no clip/border/rounding wrapper), whose
            // `underlying_storage` already yields the client `WlBuffer`, so primary scanout engages
            // for it. It's safe against our present-blit shadow / damage-preserving path: during a
            // scanout stretch no `VulkanFrame` runs and the damage tracker's timeline freezes, so
            // on resume the reported damage is computed against exactly the frame the
            // shadow holds (the age-1 superset invariant is preserved), and the present
            // blit is clipped to freshly-written pixels regardless. The BGRA-only
            // primary plane also guarantees colour safety: `PrimeFramebufferExporter`
            // only frames a client buffer whose format the plane lists (Argb/Xrgb8888),
            // so an RGBA-order client can't be misinterpreted (it falls back to
            // compositing). So mirror the GLES flags in full. Overlay stays behind
            // `debug.enable_overlay_planes` (off by default, same as GLES);
            // `debug.disable_direct_scanout` drops primary+overlay.
            let flags =
                compositor_frame_flags(&config, synoik, output, /* allow_primary */ true);
            render_surface_with(
                synoik,
                output,
                vk,
                surface,
                &config,
                flags,
                // Decided above, per surface: the renderer preserves the target across frames
                // (render-pass LOAD), so DrmCompositor's buffer-age damage is enough.
                force_full_damage,
                target_presentation_time,
            )
        }
    }

    pub fn change_vt(&mut self, vt: i32) {
        if let Err(err) = self.session.change_vt(vt) {
            warn!("error changing VT: {err}");
        }
    }

    pub fn suspend(&self) {
        if let Err(err) = suspend() {
            warn!("error suspending: {err:?}");
        }
    }

    pub fn toggle_debug_tint(&mut self) {
        self.debug_tint = !self.debug_tint;

        for device in self.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                let compositor = &mut surface.compositor;

                let mut flags = compositor.debug_flags();
                flags.set(DebugFlags::TINT, self.debug_tint);
                compositor.set_debug_flags(flags);
            }
        }
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        let primary_render_node = self.primary_render_node;

        // This is the `DmabufHandler` validation callback — the one site that actually *gates*
        // which client buffers are accepted. On the Vulkan path it must validate against
        // the owned renderer (which only imports single-plane LINEAR 8888), or a client
        // that ignores the dmabuf feedback could get a tiled/multiplanar buffer accepted
        // here and then fail at render (a blank window and per-frame error spam).
        let vk = self.vulkan_renderer.as_mut().expect("the Vulkan renderer");
        match ImportDma::import_dmabuf(vk, dmabuf, None) {
            Ok(_texture) => {
                dmabuf.set_node(Some(primary_render_node));
                true
            }
            Err(err) => {
                debug!("error importing dmabuf into the Vulkan renderer: {err:?}");
                false
            }
        }
    }

    pub fn get_gamma_size(&self, output: &Output) -> anyhow::Result<u32> {
        let tty_state = output.user_data().get::<TtyOutputState>().unwrap();
        let crtc = tty_state.crtc;

        let device = self
            .devices
            .get(&tty_state.node)
            .context("missing device")?;

        let surface = device.surfaces.get(&crtc).context("missing surface")?;
        if let Some(gamma_props) = &surface.gamma_props {
            gamma_props.gamma_size(&device.drm)
        } else {
            let info = device
                .drm
                .get_crtc(crtc)
                .context("error getting crtc info")?;
            Ok(info.gamma_length())
        }
    }

    pub fn set_gamma(&mut self, output: &Output, ramp: Option<Vec<u16>>) -> anyhow::Result<()> {
        let tty_state = output.user_data().get::<TtyOutputState>().unwrap();
        let crtc = tty_state.crtc;

        let device = self
            .devices
            .get_mut(&tty_state.node)
            .context("missing device")?;
        let surface = device.surfaces.get_mut(&crtc).context("missing surface")?;

        // Cannot change properties while the device is inactive.
        if !self.session.is_active() {
            surface.pending_gamma_change = Some(ramp);
            return Ok(());
        }

        let ramp = ramp.as_deref();
        if let Some(gamma_props) = &mut surface.gamma_props {
            gamma_props.set_gamma(&device.drm, ramp)
        } else {
            set_gamma_for_crtc(&device.drm, crtc, ramp)
        }
    }

    fn refresh_ipc_outputs(&self, synoik: &mut Synoik) {
        let _span = tracy_client::span!("Tty::refresh_ipc_outputs");

        let mut ipc_outputs = HashMap::new();
        let disable_monitor_names = self.config.borrow().debug.disable_monitor_names;

        for (node, device) in &self.devices {
            for (connector, crtc) in device.drm_scanner.crtcs() {
                let connector_name = format_connector_name(connector);
                let physical_size = connector.size();
                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);

                let surface = device.surfaces.get(&crtc);
                let current_crtc_mode = surface.map(|surface| surface.compositor.pending_mode());
                let mut current_mode = None;
                let mut is_custom_mode = false;

                let mut modes: Vec<synoik_ipc::Mode> = connector
                    .modes()
                    .iter()
                    .filter(|m| !m.flags().contains(ModeFlags::INTERLACE))
                    .enumerate()
                    .map(|(idx, m)| {
                        if Some(*m) == current_crtc_mode {
                            current_mode = Some(idx);
                        }

                        synoik_ipc::Mode {
                            width: m.size().0,
                            height: m.size().1,
                            refresh_rate: Mode::from(*m).refresh as u32,
                            is_preferred: m.mode_type().contains(ModeTypeFlags::PREFERRED),
                        }
                    })
                    .collect();

                if let Some(crtc_mode) = current_crtc_mode {
                    // Custom mode
                    if crtc_mode.mode_type().contains(ModeTypeFlags::USERDEF) {
                        modes.insert(
                            0,
                            synoik_ipc::Mode {
                                width: crtc_mode.size().0,
                                height: crtc_mode.size().1,
                                refresh_rate: Mode::from(crtc_mode).refresh as u32,
                                is_preferred: false,
                            },
                        );
                        current_mode = Some(0);
                        is_custom_mode = true;
                    }

                    if current_mode.is_none() {
                        if crtc_mode.flags().contains(ModeFlags::INTERLACE) {
                            warn!("connector mode list missing current mode (interlaced)");
                        } else {
                            error!("connector mode list missing current mode");
                        }
                    }
                }

                let vrr_supported = surface
                    .map(|surface| {
                        matches!(
                            surface.compositor.vrr_supported(connector.handle()),
                            Ok(VrrSupport::Supported | VrrSupport::RequiresModeset)
                        )
                    })
                    .unwrap_or_else(|| {
                        is_vrr_capable(&device.drm, connector.handle()) == Some(true)
                    });
                let vrr_enabled = surface.is_some_and(|surface| surface.compositor.vrr_enabled());

                let logical = synoik
                    .global_space
                    .outputs()
                    .find(|output| {
                        let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                        tty_state.node == *node && tty_state.crtc == crtc
                    })
                    .map(|output| {
                        logical_output(output, synoik.layout.primary_output() == Some(output))
                    });

                let id = device.known_crtcs.get(&crtc).map(|info| info.id);
                let id = id.unwrap_or_else(|| {
                    error!("crtc for connector {connector_name} missing from known");
                    OutputId::next()
                });

                let props = ConnectorProperties::try_new(&device.drm, connector.handle()).ok();
                let max_bpc = props.as_ref().and_then(|p| p.find(c"max bpc").ok());
                let max_bpc = max_bpc.and_then(|(info, value)| {
                    info.value_type()
                        .convert_value(*value)
                        .as_unsigned_range()
                        .map(|v| v as u8)
                });

                let ipc_output = synoik_ipc::Output {
                    name: connector_name,
                    make: output_name.make.unwrap_or_else(|| "Unknown".into()),
                    vendor: output_name.vendor,
                    model: output_name.model.unwrap_or_else(|| "Unknown".into()),
                    serial: output_name.serial,
                    physical_size,
                    modes,
                    current_mode,
                    is_custom_mode,
                    vrr_supported,
                    vrr_enabled,
                    logical,
                    max_bpc,
                };

                ipc_outputs.insert(id, ipc_output);
            }
        }

        let mut guard = self.ipc_outputs.lock().unwrap();
        *guard = ipc_outputs;
        synoik.ipc_outputs_changed = true;
    }

    pub fn ipc_outputs(&self) -> Arc<Mutex<IpcOutputMap>> {
        self.ipc_outputs.clone()
    }

    #[cfg(feature = "xdp-gnome-screencast")]
    pub fn primary_gbm_device(&self) -> Option<GbmDevice<DrmDeviceFd>> {
        // Try to find a device corresponding to the primary render node.
        let device = self
            .devices
            .values()
            .find(|d| d.render_node == Some(self.primary_render_node));
        // Otherwise, try to get the device corresponding to the primary node.
        let device = device.or_else(|| self.devices.get(&self.primary_node));

        device?.gbm.clone()
    }

    pub fn set_monitors_active(&mut self, active: bool) {
        // We only disable the CRTC here, this will also reset the
        // surface state so that the next call to `render_frame` will
        // always produce a new frame and `queue_frame` will change
        // the CRTC to active. This makes sure we always enable a CRTC
        // within an atomic operation.
        if active {
            return;
        }

        for device in self.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                if let Err(err) = surface.compositor.clear() {
                    warn!("error clearing drm surface: {err:?}");
                }
            }
        }
    }

    pub fn set_output_on_demand_vrr(
        &mut self,
        synoik: &mut Synoik,
        output: &Output,
        enable_vrr: bool,
    ) {
        let _span = tracy_client::span!("Tty::set_output_on_demand_vrr");

        let output_state = synoik.output_state.get_mut(output).unwrap();
        output_state.on_demand_vrr_enabled = enable_vrr;
        if output_state.frame_clock.vrr() == enable_vrr {
            return;
        }
        for (&node, device) in self.devices.iter_mut() {
            for (&crtc, surface) in device.surfaces.iter_mut() {
                let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                if tty_state.node == node && tty_state.crtc == crtc {
                    let word = if enable_vrr { "enabling" } else { "disabling" };
                    if let Err(err) = surface.compositor.use_vrr(enable_vrr) {
                        warn!(
                            "output {:?}: error {} VRR: {err:?}",
                            surface.name.connector, word
                        );
                    }
                    output_state
                        .frame_clock
                        .set_vrr(surface.compositor.vrr_enabled());

                    self.refresh_ipc_outputs(synoik);
                    return;
                }
            }
        }
    }

    fn compute_ignored_nodes(&self) -> HashSet<DrmNode> {
        let mut ignored_nodes = ignored_nodes_from_config(&self.config.borrow());
        if ignored_nodes.remove(&self.primary_node)
            || ignored_nodes.remove(&self.primary_render_node)
        {
            warn!("ignoring the primary node or render node is not allowed");
        }
        ignored_nodes
    }

    pub fn update_ignored_nodes_config(&mut self, synoik: &mut Synoik) {
        let _span = tracy_client::span!("Tty::update_ignored_nodes_config");

        // If we're inactive, we can't do anything, but we'll recompute in ActivateSession.
        if !self.session.is_active() {
            return;
        }

        let ignored_nodes = self.compute_ignored_nodes();
        if ignored_nodes == self.ignored_nodes {
            return;
        }
        self.ignored_nodes = ignored_nodes;

        let mut device_list = self
            .udev_dispatcher
            .as_source_ref()
            .device_list()
            .map(|(device_id, path)| (device_id, path.to_owned()))
            .collect::<HashMap<_, _>>();

        let removed_devices = self
            .devices
            .keys()
            .filter(|node| {
                self.ignored_nodes.contains(node) || !device_list.contains_key(&node.dev_id())
            })
            .copied()
            .collect::<Vec<_>>();

        for node in removed_devices {
            device_list.remove(&node.dev_id());
            self.device_removed(node.dev_id(), synoik);
        }

        for node in self.devices.keys() {
            device_list.remove(&node.dev_id());
        }

        for (device_id, path) in device_list {
            if let Err(err) = self.device_added(device_id, &path, synoik) {
                warn!("error adding device {path:?}: {err:?}");
            }
        }
    }

    fn should_disable_laptop_panels(&self, is_lid_closed: bool) -> bool {
        if !is_lid_closed {
            return false;
        }

        let config = self.config.borrow();
        if !config.debug.keep_laptop_panel_on_when_lid_is_closed {
            // Check if any external monitor is connected.
            for device in self.devices.values() {
                for (connector, _crtc) in device.drm_scanner.crtcs() {
                    if !is_laptop_panel(&format_connector_name(connector)) {
                        return true;
                    }
                }
            }
        }

        false
    }

    /// Drops a live-applied display config the hardware can no longer satisfy.
    ///
    /// A config applied this session (GNOME Settings' `ApplyMonitorsConfig`, `synoik msg output`,
    /// wlr-output-management) outranks everything, which is right while the display it was applied
    /// to is still there — and wrong the moment it isn't. Moving this VM's window from an external
    /// monitor to the laptop panel keeps the connector but changes the mode list, and the external
    /// display's scale would otherwise stick forever, on a resolution it never asked for.
    ///
    /// mutter takes exactly this test — a current config survives a hardware change only if
    /// `is_config_applicable` still accepts it (see [`applied_config_is_stale`]) — and falls back
    /// to the store, then to the computed default, when it fails. Ours lives in two places (the
    /// override plus the fields the apply wrote into the output config), so both go: the whole
    /// point is to leave nothing of the old display behind for the chain to pick up. Only outputs
    /// with a recorded override are touched, so a scale/mode a user wrote in their KDL config by
    /// hand is never cleared.
    fn forget_inapplicable_applied_config(&mut self, synoik: &mut Synoik) {
        let mut stale = vec![];
        for device in self.devices.values() {
            for surface in device.surfaces.values() {
                if !synoik
                    .applied_display_config
                    .contains_key(&surface.name.connector)
                {
                    continue;
                }
                let Some(connector) = device.drm_scanner.connectors().get(&surface.connector)
                else {
                    continue;
                };
                let config_mode = self
                    .config
                    .borrow()
                    .outputs
                    .find(&surface.name)
                    .and_then(|c| c.mode);
                if applied_config_is_stale(&AdvertisedMode::list(connector), config_mode) {
                    stale.push(surface.name.clone());
                }
            }
        }

        for name in stale {
            self.forget_applied_config(synoik, &name, "its mode is gone");
        }
    }

    fn forget_applied_config(&mut self, synoik: &mut Synoik, name: &OutputName, reason: &str) {
        forget_applied_config(synoik, name, reason);
    }

    pub fn on_output_config_changed(&mut self, synoik: &mut Synoik) {
        let _span = tracy_client::span!("Tty::on_output_config_changed");

        // If we're inactive, we can't do anything, so just set a flag for later.
        if !self.session.is_active() {
            self.update_output_config_on_resume = true;
            return;
        }
        self.update_output_config_on_resume = false;

        self.forget_inapplicable_applied_config(synoik);

        // Figure out if we should disable laptop panels.
        let disable_laptop_panels = self.should_disable_laptop_panels(synoik.is_lid_closed);
        let should_disable = |connector: &str| disable_laptop_panels && is_laptop_panel(connector);

        let mut to_disconnect = vec![];
        let mut to_connect = vec![];

        for (&node, device) in &mut self.devices {
            for (&crtc, surface) in device.surfaces.iter_mut() {
                let config = self
                    .config
                    .borrow()
                    .outputs
                    .find(&surface.name)
                    .cloned()
                    .unwrap_or_default();
                if config.off || should_disable(&surface.name.connector) {
                    to_disconnect.push((node, crtc));
                    continue;
                }

                // Check if we need to change the mode.
                let Some(connector) = device.drm_scanner.connectors().get(&surface.connector)
                else {
                    error!("missing enabled connector in drm_scanner");
                    continue;
                };

                let mut mode = None;
                if let Some(modeline) = &config.modeline {
                    match calculate_drm_mode_from_modeline(modeline) {
                        Ok(x) => mode = Some(x),
                        Err(err) => {
                            warn!(
                                "output {:?}: invalid custom modeline; \
                                 falling back to advertised modes: {err:?}",
                                surface.name.connector
                            );
                        }
                    }
                }

                let target = target_mode(connector, &surface.name, &config);
                let (mode, fallback) = match mode {
                    Some(x) => (x, false),
                    None => match pick_mode(connector, target) {
                        Some(result) => result,
                        None => {
                            warn!("couldn't pick mode for enabled connector");
                            continue;
                        }
                    },
                };

                if let Ok(mut props) = ConnectorProperties::try_new(&device.drm, surface.connector)
                {
                    set_connector_properties(&mut props, config.max_bpc, false);
                } else {
                    warn!("failed to get connector properties");
                }

                let change_mode = surface.compositor.pending_mode() != mode;

                let vrr_enabled = surface.compositor.vrr_enabled();
                let change_always_vrr = vrr_enabled != config.is_vrr_always_on();
                let is_on_demand_vrr = config.is_vrr_on_demand();

                if !change_mode && !change_always_vrr && !is_on_demand_vrr {
                    continue;
                }

                let output = synoik
                    .global_space
                    .outputs()
                    .find(|output| {
                        let tty_state: &TtyOutputState = output.user_data().get().unwrap();
                        tty_state.node == node && tty_state.crtc == crtc
                    })
                    .cloned();
                let Some(output) = output else {
                    error!("missing output for crtc: {crtc:?}");
                    continue;
                };
                let Some(output_state) = synoik.output_state.get_mut(&output) else {
                    error!("missing state for output {:?}", surface.name.connector);
                    continue;
                };

                if (is_on_demand_vrr && vrr_enabled != output_state.on_demand_vrr_enabled)
                    || (!is_on_demand_vrr && change_always_vrr)
                {
                    let vrr = !vrr_enabled;
                    let word = if vrr { "enabling" } else { "disabling" };
                    if let Err(err) = surface.compositor.use_vrr(vrr) {
                        warn!(
                            "output {:?}: error {} VRR: {err:?}",
                            surface.name.connector, word
                        );
                    }
                    output_state
                        .frame_clock
                        .set_vrr(surface.compositor.vrr_enabled());
                }

                if change_mode {
                    if fallback {
                        let target = target.unwrap();
                        warn!(
                            "output {:?}: configured mode {}x{}{} could not be found, \
                             falling back to preferred",
                            surface.name.connector,
                            target.mode.width,
                            target.mode.height,
                            if let Some(refresh) = target.mode.refresh {
                                format!("@{refresh}")
                            } else {
                                String::new()
                            },
                        );
                    }

                    debug!(
                        "output {:?}: picking mode: {mode:?}",
                        surface.name.connector
                    );
                    if let Err(err) = surface.compositor.use_mode(mode) {
                        warn!("error changing mode: {err:?}");
                        continue;
                    }

                    let wl_mode = Mode::from(mode);
                    output.change_current_state(Some(wl_mode), None, None, None);
                    output.set_preferred(wl_mode);
                    output_state.frame_clock = FrameClock::new(
                        Some(refresh_interval(mode)),
                        surface.compositor.vrr_enabled(),
                    );

                    // Re-derive scale and transform for the new mode: both the `monitors.xml`
                    // lookup and the DPI guess are keyed on the current mode, so keeping the
                    // previous values renders the new display at the old display's scale.
                    //
                    // (An override the new hardware invalidated is already gone — see
                    // `forget_inapplicable_applied_config`.)
                    let monitors_config = MonitorsConfig::load();
                    let (scale, transform) =
                        synoik.derive_output_scale_transform(&output, monitors_config.as_ref());
                    if output.current_scale().fractional_scale() != scale
                        || output.current_transform() != transform
                    {
                        debug!(
                            "output {:?}: mode change re-derived scale {scale} transform \
                             {transform:?}",
                            surface.name.connector
                        );
                        output.change_current_state(
                            None,
                            Some(transform),
                            Some(Scale::Fractional(scale)),
                            None,
                        );
                        synoik.ipc_outputs_changed = true;
                    }

                    synoik.output_resized(&output);
                }
            }

            let config = self.config.borrow();
            let disable_monitor_names = config.debug.disable_monitor_names;

            for (connector, crtc) in device.drm_scanner.crtcs() {
                // Check if connected.
                if connector.state() != connector::State::Connected {
                    continue;
                }

                // Check if already enabled.
                if device.surfaces.contains_key(&crtc)
                    || device
                        .non_desktop_connectors
                        .contains(&(connector.handle(), crtc))
                {
                    continue;
                }

                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);

                let config = config
                    .outputs
                    .find(&output_name)
                    .cloned()
                    .unwrap_or_default();

                if !(config.off || should_disable(&output_name.connector)) {
                    to_connect.push((node, connector.clone(), crtc, output_name));
                }
            }
        }

        for (node, crtc) in to_disconnect {
            self.connector_disconnected(synoik, node, crtc);
        }

        // Sort by output name to get more predictable first focused output at initial compositor
        // startup, when multiple connectors appear at once.
        to_connect.sort_unstable_by(|a, b| a.3.compare(&b.3));

        for (node, connector, crtc, _name) in to_connect {
            if let Err(err) = self.connector_connected(synoik, node, connector, crtc) {
                warn!("error connecting connector: {err:?}");
            }
        }

        self.refresh_ipc_outputs(synoik);
    }

    pub fn get_device_from_node(&mut self, node: DrmNode) -> Option<&mut OutputDevice> {
        self.devices.get_mut(&node)
    }

    pub fn disconnected_connector_name_by_name_match(&self, target: &str) -> Option<OutputName> {
        let disable_monitor_names = self.config.borrow().debug.disable_monitor_names;
        for device in self.devices.values() {
            for (connector, crtc) in device.drm_scanner.crtcs() {
                // Check if connected.
                if connector.state() != connector::State::Connected {
                    continue;
                }

                // Check if already enabled.
                if device.surfaces.contains_key(&crtc)
                    || device
                        .non_desktop_connectors
                        .contains(&(connector.handle(), crtc))
                {
                    continue;
                }

                let output_name = device.known_crtc_name(&crtc, connector, disable_monitor_names);
                if output_name.matches(target) {
                    return Some(output_name);
                }
            }
        }

        None
    }
}

impl GammaProps {
    fn new(device: &DrmDevice, crtc: crtc::Handle) -> anyhow::Result<Self> {
        let mut gamma_lut = None;
        let mut gamma_lut_size = None;

        let props = device
            .get_properties(crtc)
            .context("error getting properties")?;
        for (prop, _) in props {
            let Ok(info) = device.get_property(prop) else {
                continue;
            };

            let Ok(name) = info.name().to_str() else {
                continue;
            };

            match name {
                "GAMMA_LUT" => {
                    ensure!(
                        matches!(info.value_type(), property::ValueType::Blob),
                        "wrong GAMMA_LUT value type"
                    );
                    gamma_lut = Some(prop);
                }
                "GAMMA_LUT_SIZE" => {
                    ensure!(
                        matches!(info.value_type(), property::ValueType::UnsignedRange(_, _)),
                        "wrong GAMMA_LUT_SIZE value type"
                    );
                    gamma_lut_size = Some(prop);
                }
                _ => (),
            }
        }

        let gamma_lut = gamma_lut.context("missing GAMMA_LUT property")?;
        let gamma_lut_size = gamma_lut_size.context("missing GAMMA_LUT_SIZE property")?;

        Ok(Self {
            crtc,
            gamma_lut,
            gamma_lut_size,
            previous_blob: None,
        })
    }

    fn gamma_size(&self, device: &DrmDevice) -> anyhow::Result<u32> {
        let value = get_drm_property(device, self.crtc, self.gamma_lut_size)
            .context("missing GAMMA_LUT_SIZE property")?;
        Ok(value as u32)
    }

    fn set_gamma(&mut self, device: &DrmDevice, gamma: Option<&[u16]>) -> anyhow::Result<()> {
        let _span = tracy_client::span!("GammaProps::set_gamma");

        let blob = if let Some(gamma) = gamma {
            let gamma_size = self
                .gamma_size(device)
                .context("error getting gamma size")? as usize;

            ensure!(gamma.len() == gamma_size * 3, "wrong gamma length");

            #[allow(non_camel_case_types)]
            #[repr(C)]
            #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
            pub struct drm_color_lut {
                pub red: u16,
                pub green: u16,
                pub blue: u16,
                pub reserved: u16,
            }

            let (red, rest) = gamma.split_at(gamma_size);
            let (blue, green) = rest.split_at(gamma_size);
            let mut data = zip(zip(red, blue), green)
                .map(|((&red, &green), &blue)| drm_color_lut {
                    red,
                    green,
                    blue,
                    reserved: 0,
                })
                .collect::<Vec<_>>();
            let data = cast_slice_mut(&mut data);

            let blob = drm_ffi::mode::create_property_blob(device.as_fd(), data)
                .context("error creating property blob")?;
            NonZeroU64::new(u64::from(blob.blob_id))
        } else {
            None
        };

        {
            let _span = tracy_client::span!("set_property");

            let blob = blob.map(NonZeroU64::get).unwrap_or(0);
            device
                .set_property(
                    self.crtc,
                    self.gamma_lut,
                    property::Value::Blob(blob).into(),
                )
                .context("error setting GAMMA_LUT")
                .inspect_err(|_| {
                    if blob != 0 {
                        // Destroy the blob we just allocated.
                        if let Err(err) = device.destroy_property_blob(blob) {
                            warn!("error destroying GAMMA_LUT property blob: {err:?}");
                        }
                    }
                })?;
        }

        if let Some(blob) = mem::replace(&mut self.previous_blob, blob) {
            if let Err(err) = device.destroy_property_blob(blob.get()) {
                warn!("error destroying previous GAMMA_LUT blob: {err:?}");
            }
        }

        Ok(())
    }

    fn restore_gamma(&self, device: &DrmDevice) -> anyhow::Result<()> {
        let _span = tracy_client::span!("GammaProps::restore_gamma");

        let blob = self.previous_blob.map(NonZeroU64::get).unwrap_or(0);
        device
            .set_property(
                self.crtc,
                self.gamma_lut,
                property::Value::Blob(blob).into(),
            )
            .context("error setting GAMMA_LUT")?;

        Ok(())
    }
}

fn primary_node_from_render_node(path: &Path) -> Option<(DrmNode, DrmNode)> {
    match DrmNode::from_path(path) {
        Ok(node) => {
            if node.ty() == NodeType::Render {
                match node.node_with_type(NodeType::Primary) {
                    Some(Ok(primary_node)) => {
                        return Some((primary_node, node));
                    }
                    Some(Err(err)) => {
                        warn!("error opening primary node for render node {path:?}: {err:?}");
                    }
                    None => {
                        warn!("error opening primary node for render node {path:?}");
                    }
                }
            } else {
                warn!("DRM node {path:?} is not a render node");

                // Gracefully handle misconfiguration on regular desktop systems.
                if let Some(Ok(render_node)) = node.node_with_type(NodeType::Render) {
                    return Some((node, render_node));
                }

                warn!("could not get render node for DRM node {path:?}; proceeding anyway");
                return Some((node, node));
            }
        }
        Err(err) => {
            warn!("error opening {path:?} as DRM node: {err:?}");
        }
    }

    None
}

fn primary_node_from_config(config: &Config) -> Option<(DrmNode, DrmNode)> {
    let path = config.debug.render_drm_device.as_ref()?;
    debug!("attempting to use render node from config: {path:?}");

    primary_node_from_render_node(path)
}

fn ignored_nodes_from_config(config: &Config) -> HashSet<DrmNode> {
    let mut disabled_nodes = HashSet::new();

    for path in &config.debug.ignored_drm_devices {
        if let Some((primary_node, render_node)) = primary_node_from_render_node(path) {
            disabled_nodes.insert(primary_node);
            disabled_nodes.insert(render_node);
        }
    }

    disabled_nodes
}

/// The DRM formats to advertise to clients (dmabuf feedback) and feed the DrmCompositor: the
/// owned Vulkan renderer's own importable set (single source of truth —
/// [`crate::render_helpers::vulkan::dmabuf_formats`]).
fn owned_vulkan_dmabuf_formats() -> FormatSet {
    crate::render_helpers::vulkan::dmabuf_formats()
}

/// The renderer's formats, widened with an INVALID-modifier twin of every LINEAR entry, for the
/// `DrmCompositor` scanout-format negotiation *only*.
///
/// A KMS plane that publishes no `IN_FORMATS` blob (no `DRM_CAP_ADDFB2_MODIFIERS`) advertises its
/// fourccs with the implicit/INVALID modifier, so a plain intersection against a LINEAR-only
/// renderer set is empty and the compositor fails to start with "No supported plane buffer format
/// found" — the fourcc matched, only the modifier did not. Stock virtio-gpu is exactly that plane,
/// and on this stack it is the *only* plane.
///
/// Accepting INVALID here is safe **because of what this plane is**, and must not be generalised:
/// virtio-gpu has no tiling, so its buffers are linear by construction, and our scanout buffers are
/// created by the host through venus, so the host already knows their exact layout — nothing
/// downstream infers a layout from the modifier. On real hardware INVALID genuinely means "unknown,
/// ask the allocator" and refusing it stays correct.
///
/// Allocation is unaffected: [`VulkanScanoutAllocator`] still names LINEAR to Vulkan when asked
/// with INVALID (see its `create_buffer`), so nothing is ever guessed.
///
/// This deliberately does not widen [`owned_vulkan_dmabuf_formats`] itself: that set is also what
/// we advertise to clients, and client-facing formats stay explicit.
fn scanout_render_formats(formats: FormatSet) -> FormatSet {
    let invalid_twins = formats
        .iter()
        .filter(|f| f.modifier == Modifier::Linear)
        .map(|f| Format {
            code: f.code,
            modifier: Modifier::Invalid,
        })
        .collect::<Vec<_>>();
    formats.into_iter().chain(invalid_twins).collect()
}

fn surface_dmabuf_feedback(
    compositor: &ScanoutDrmCompositor,
    primary_formats: FormatSet,
    primary_render_node: DrmNode,
    surface_render_node: Option<DrmNode>,
    surface_scanout_node: DrmNode,
) -> Result<SurfaceDmabufFeedback, io::Error> {
    let surface = compositor.surface();
    let planes = surface.planes();

    let primary_plane_formats = surface.plane_info().formats.clone();
    let primary_or_overlay_plane_formats = primary_plane_formats
        .iter()
        .chain(planes.overlay.iter().flat_map(|p| p.formats.iter()))
        .copied()
        .collect::<FormatSet>();

    // We limit the scan-out trache to formats we can also render from so that there is always a
    // fallback render path available in case the supplied buffer can not be scanned out directly.
    let mut primary_scanout_formats = primary_plane_formats
        .intersection(&primary_formats)
        .copied()
        .collect::<Vec<_>>();
    let mut primary_or_overlay_scanout_formats = primary_or_overlay_plane_formats
        .intersection(&primary_formats)
        .copied()
        .collect::<Vec<_>>();

    // HACK: AMD iGPU + dGPU systems share some modifiers between the two, and yet cross-device
    // buffers produce a glitched scanout if the modifier is not Linear...
    //
    // Also limit scan-out formats to Linear if we have a device without a render node (i.e.
    // we're rendering on a different device).
    if surface_render_node != Some(primary_render_node) {
        primary_scanout_formats.retain(|f| f.modifier == Modifier::Linear);
        primary_or_overlay_scanout_formats.retain(|f| f.modifier == Modifier::Linear);
    }

    let builder = DmabufFeedbackBuilder::new(primary_render_node.dev_id(), primary_formats);

    trace!(
        "primary scanout formats: {}, overlay adds: {}",
        primary_scanout_formats.len(),
        primary_or_overlay_scanout_formats.len() - primary_scanout_formats.len(),
    );

    // Prefer the primary-plane-only formats, then primary-or-overlay-plane formats. This will
    // increase the chance of scanning out a client even with our disabled-by-default overlay
    // planes.
    let scanout = builder
        .clone()
        .add_preference_tranche(
            surface_scanout_node.dev_id(),
            Some(TrancheFlags::Scanout),
            primary_scanout_formats,
        )
        .add_preference_tranche(
            surface_scanout_node.dev_id(),
            Some(TrancheFlags::Scanout),
            primary_or_overlay_scanout_formats,
        )
        .build()?;

    // If this is the primary node surface, send scanout formats in both tranches to avoid
    // duplication.
    let render = if surface_render_node == Some(primary_render_node) {
        scanout.clone()
    } else {
        builder.build()?
    };

    Ok(SurfaceDmabufFeedback { render, scanout })
}

fn find_drm_property(
    drm: &DrmDevice,
    resource: impl ResourceHandle,
    name: &str,
) -> Option<(property::Handle, property::Info, property::RawValue)> {
    let props = match drm.get_properties(resource) {
        Ok(props) => props,
        Err(err) => {
            warn!("error getting properties: {err:?}");
            return None;
        }
    };

    props.into_iter().find_map(|(handle, value)| {
        let info = drm.get_property(handle).ok()?;
        let n = info.name().to_str().ok()?;

        (n == name).then_some((handle, info, value))
    })
}

fn get_drm_property(
    drm: &DrmDevice,
    resource: impl ResourceHandle,
    prop: property::Handle,
) -> Option<property::RawValue> {
    let props = match drm.get_properties(resource) {
        Ok(props) => props,
        Err(err) => {
            warn!("error getting properties: {err:?}");
            return None;
        }
    };

    props
        .into_iter()
        .find_map(|(handle, value)| (handle == prop).then_some(value))
}

pub(crate) fn refresh_interval(mode: DrmMode) -> Duration {
    let clock = mode.clock() as u64;
    let htotal = mode.hsync().2 as u64;
    let vtotal = mode.vsync().2 as u64;

    let mut numerator = htotal * vtotal * 1_000_000;
    let mut denominator = clock;

    if mode.flags().contains(ModeFlags::INTERLACE) {
        denominator *= 2;
    }

    if mode.flags().contains(ModeFlags::DBLSCAN) {
        numerator *= 2;
    }

    if mode.vscan() > 1 {
        numerator *= mode.vscan() as u64;
    }

    let refresh_interval = (numerator + denominator / 2) / denominator;
    Duration::from_nanos(refresh_interval)
}

fn suspend() -> anyhow::Result<()> {
    let conn = zbus::blocking::Connection::system().context("error connecting to system bus")?;

    conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "Suspend",
        &(true),
    )
    .context("error suspending")?;

    Ok(())
}

/// Write the **client's** scanned-out buffer to a PNG, when the plane is showing one directly.
///
/// This is the artifact that cannot be argued with. During pass-through scan-out we render
/// nothing: the client writes those bytes, the host displays them, and synoik's only involvement
/// is pointing the plane at the buffer. So if this comes back clean while the screen shows
/// artifacts, correct pixels were sitting in a buffer the host displayed wrongly, in memory no
/// code of ours ever touched.
fn dump_client_scanout_png<E>(renderer: &mut VulkanRenderer, element: &E, output: &str)
where
    E: smithay::backend::renderer::element::RenderElement<VulkanRenderer>,
{
    use smithay::backend::renderer::element::UnderlyingStorage;
    use smithay::backend::renderer::{ExportMem as _, ImportDma as _, Texture as _};

    let Some(UnderlyingStorage::Wayland(buffer)) = element.underlying_storage(renderer) else {
        warn!("debug-dump-scanout: the scanned-out element has no wayland buffer behind it");
        return;
    };
    let dmabuf = match smithay::wayland::dmabuf::get_dmabuf(buffer) {
        Ok(dmabuf) => dmabuf.clone(),
        Err(err) => {
            warn!("debug-dump-scanout: the scanned-out buffer is not a dmabuf: {err:?}");
            return;
        }
    };
    let texture = match renderer.import_dmabuf(&dmabuf, None) {
        Ok(texture) => texture,
        Err(err) => {
            warn!("debug-dump-scanout: importing the client's scanout buffer failed: {err:?}");
            return;
        }
    };
    let size = texture.size();
    let region = Rectangle::from_size(size);
    // Ask for RGBA so the GPU reorders on the way out and the bytes need no CPU pass.
    let mapping = match renderer.copy_texture(&texture, region, Fourcc::Abgr8888) {
        Ok(mapping) => mapping,
        Err(err) => {
            warn!("debug-dump-scanout: reading the client's scanout buffer failed: {err:?}");
            return;
        }
    };
    let pixels = match renderer.map_texture(&mapping) {
        Ok(pixels) => pixels.to_vec(),
        Err(err) => {
            warn!("debug-dump-scanout: mapping the client readback failed: {err:?}");
            return;
        }
    };
    write_scanout_png(size.w as u32, size.h as u32, pixels, output, "client");
}

/// Write the framebuffer we are scanning out to `~/.local/state/synoik/scanout-<output>-<n>.png`.
///
/// The point of this is to be believed when a screenshot is not: `screenshot-screen` re-renders
/// the scene into a fresh image, so it comes out clean even when the plane is showing black. This
/// is the actual presented image, copied back off the GPU.
fn dump_scanout_png(buffer: &VulkanScanoutBuffer, output: &str) {
    let (width, height, mut pixels) = match buffer.read_back() {
        Ok(read) => read,
        Err(err) => {
            warn!("debug-dump-scanout: reading the scanout image back failed: {err:?}");
            return;
        }
    };

    // Our scanout format is Xrgb8888/Argb8888 — BGRA bytes in memory — and this path reads them
    // raw, so reorder here. (The client path asks the GPU for RGBA and needs no pass.)
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    write_scanout_png(width, height, pixels, output, "ours");
}

/// Write one readback to `~/.local/state/synoik/scanout-<output>-<who>-<n>.png`.
///
/// `who` says whose bytes these are — `ours` for a buffer we composited into, `client` for a
/// client's own buffer taken straight off the plane — because the two answer different questions
/// and confusing them would waste an entire reproduction.
fn write_scanout_png(width: u32, height: u32, mut pixels: Vec<u8>, output: &str, who: &str) {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    // Alpha is undefined in an X format, and a PNG that decodes fully transparent looks exactly
    // like the black screen we are chasing. Force it opaque so the image cannot lie about that.
    for px in pixels.as_chunks_mut::<4>().0 {
        px[3] = 0xff;
    }

    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Same directory the frame-log dumps go to, so a wedge's evidence lands in one place.
    let dir = std::path::PathBuf::from(crate::frame_log::dump_dir());
    if let Err(err) = std::fs::create_dir_all(&dir) {
        warn!("debug-dump-scanout: creating {}: {err:?}", dir.display());
        return;
    }
    let path = dir.join(format!("scanout-{output}-{who}-{n}.png"));
    match image::RgbaImage::from_raw(width, height, pixels) {
        Some(img) => match img.save(&path) {
            Ok(()) => warn!("debug-dump-scanout: wrote {}", path.display()),
            Err(err) => warn!("debug-dump-scanout: writing {}: {err:?}", path.display()),
        },
        None => warn!("debug-dump-scanout: {width}x{height} does not match the bytes read back"),
    }
}

/// Count how `states` presented this frame's elements: zero-copy scan-out, or rendered and why.
///
/// smithay records this per element, and it is the only authoritative source — "is direct scan-out
/// engaging" cannot be read off the DRM debugfs framebuffer dump, whose `imported=` field reports
/// `no` even for our own PRIME-imported scanout buffers.
fn tally_scanout(states: &RenderElementStates) -> ScanoutTally {
    use smithay::backend::renderer::element::{RenderElementPresentationState, RenderingReason};

    let mut tally = ScanoutTally::default();
    for state in states.states.values() {
        match state.presentation_state {
            RenderElementPresentationState::ZeroCopy => tally.zero_copy += 1,
            RenderElementPresentationState::Skipped => tally.skipped += 1,
            RenderElementPresentationState::Rendering { reason } => match reason {
                Some(RenderingReason::FormatUnsupported) => tally.format_unsupported += 1,
                Some(RenderingReason::ScanoutFailed) => tally.scanout_failed += 1,
                None => tally.rendered += 1,
            },
        }
    }
    tally
}

/// Whether the session asked every scanout frame to be a full redraw, via
/// `SYNOIK_VK_FULL_DAMAGE=1`. Read once — it must answer the same way for the whole process.
///
/// Partial damage rests on "these bytes survive until I overwrite them", of the scanout target
/// itself and of anything between it and glass. Nothing inside the compositor can check that, and
/// the symptom when it stops being true is not a crash or a log line — it is the screen decaying
/// into stale content everywhere the scene has stopped repainting, while every screenshot (a full
/// redraw) comes out clean. Turning the chain off in one env var is what lets that be attributed on
/// a live seat without a rebuild; it is also a usable stopgap, at the cost of a full redraw per
/// frame. It earned its keep on 2026-08-05 — see `docs/fork/foundation.md`.
fn full_damage_requested() -> bool {
    static REQUESTED: OnceLock<bool> = OnceLock::new();
    *REQUESTED.get_or_init(|| {
        std::env::var("SYNOIK_VK_FULL_DAMAGE")
            .is_ok_and(|v| matches!(v.trim(), "1" | "on" | "true"))
    })
}

/// Composite `output`'s render elements through `renderer` and hand the frame to `surface`'s
/// `DrmCompositor` for scanout. This was generic so the GLES `MultiRenderer` and the owned
/// `VulkanRenderer` could share one present path; only the latter is left. `DrmCompositor` stays
/// renderer-agnostic at the struct level and its `render_frame` is generic over
/// `R: Renderer + Bind<Dmabuf>`, which `VulkanRenderer` satisfies.
#[allow(clippy::too_many_arguments)]
fn render_surface_with(
    synoik: &mut Synoik,
    output: &Output,
    renderer: &mut VulkanRenderer,
    surface: &mut Surface,
    config: &Rc<RefCell<Config>>,
    flags: FrameFlags,
    force_full_damage: bool,
    target_presentation_time: Duration,
) -> RenderResult {
    let mut rv = RenderResult::Skipped;

    // Render the elements.
    let ctx = RenderCtx {
        renderer: &mut *renderer,
        target: RenderTarget::Output,
        appearance: Some(synoik.appearance()),
    };
    synoik.frame_log.phase(Phase::Collect);
    let mut elements = synoik.render_to_vec(ctx, output, true);

    // Attribute the frame's damage inputs *before* any debug overlay is spliced in: the overlay
    // z-shifts everything below it, and an instrument that reads its own presence is worse than
    // none.
    crate::frame_log::log_damage_attribution(
        &output.name(),
        &elements,
        output.current_scale().fractional_scale().into(),
        smithay::utils::Rectangle::from_size(
            output
                .current_mode()
                .map_or_else(Default::default, |m| m.size),
        ),
    );

    // Visualize the damage, if enabled. What is tinted is the *previous* frame's composed damage
    // (see `OutputState::debug_damage_shown`); this frame's is taken from the frame result below.
    let mut tinted_now = Vec::new();
    if synoik.debug_draw_damage {
        let output_state = synoik.output_state.get_mut(output).unwrap();
        if let Ok((_, scale, _)) = output_state.debug_damage_tracker.mode().try_into() {
            tinted_now.clone_from(&output_state.debug_damage_shown);
            draw_damage(
                &mut output_state.debug_damage_ids,
                &tinted_now,
                scale,
                &mut elements,
            );
        }
    }

    // Give the compositor the current cursor hotspot before it assigns the cursor plane. On
    // para-virtualized drivers (virtio-gpu) this drives the plane's HOTSPOT_X/Y so the host treats
    // our cursor plane as its pointer and stops drawing a second host cursor; a no-op elsewhere.
    let cursor_hotspot = synoik.cursor_plane_hotspot(output);

    // Hand them over to the DRM.
    let drm_compositor = &mut surface.compositor;
    drm_compositor.set_cursor_hotspot(cursor_hotspot);
    // Age 0 on every slot means "contents unknown", which is how you ask `DrmCompositor` for a full
    // redraw. Only the two cases `force_full_damage` names reach here (see where it is computed):
    // the `SYNOIK_VK_FULL_DAMAGE` debugging knob, and a present-blit surface sharing its shadow
    // with another output of the same size.
    //
    // This is NOT the old "the render pass discards prior contents" fallback — `f3f2f076` gave the
    // scanout pass a LOAD arm keyed on the target's image layout, so the direct-render path
    // preserves undamaged regions and never comes through here at all.
    //
    // Resetting every frame is only sane because `Swapchain::reset_buffer_ages` *keeps* its
    // buffers. The version we inherited replaced any slot it could not take `&mut` to — which is
    // every slot with a frame in flight — throwing away the buffer and the userdata where the
    // exported `Dmabuf` is cached. That made this line reallocate and re-export the whole swapchain
    // once per frame: at 4K over venus, ~3.9 GB/s of allocation into the host, which took the VM's
    // memory from 10 GB to 50 GB in a minute and got it OOM-killed by the host on 2026-08-06. Fixed
    // in our smithay fork; pinned by `tests::swapchain_ages`, which is where to look before
    // touching this.
    if force_full_damage {
        drm_compositor.reset_buffer_ages();
    }

    if let Some(state) = synoik.output_state.get_mut(output) {
        state.last_frame_elements = elements.len();
        state.last_frame_full_damage = force_full_damage;
    }
    crate::frame_log::log_scene_breakdown(
        &elements,
        output.current_scale().fractional_scale().into(),
        Rectangle::from_size(
            output
                .current_mode()
                .map_or_else(Default::default, |m| m.size),
        ),
    );

    // Which element dropped an instance, when `SYNOIK_DEBUG_INSTANCES` asks. It is checked here,
    // over the list as composed, because the tracker's under-report is decided by what the frame
    // *contains* — the rects that go missing are never asked for, so no damage log can show them.
    if crate::frame_log::instance_watch_enabled() {
        let now = crate::frame_log::instances_of(
            &elements,
            output.current_scale().fractional_scale().into(),
        );
        let name = output.name();
        let geometry = Rectangle::from_size(
            output
                .current_mode()
                .map_or_else(Default::default, |m| m.size),
        );
        if let Some(state) = synoik.output_state.get_mut(output) {
            if let Some(before) = state.last_frame_instances.replace(now) {
                let after = state
                    .last_frame_instances
                    .as_ref()
                    .expect("the frame's instances were just stored");
                crate::frame_log::log_instance_shrinks(&name, geometry, &before, after);
            }
        }
    }

    synoik.frame_log.phase(Phase::Submit);
    // This is the one frame whose completion has somewhere to go: `DrmCompositor` puts the sync
    // point on the primary plane and the atomic commit takes it as `IN_FENCE_FD`, so the renderer
    // may leave the submit in flight rather than parking the compositor thread on it. Every other
    // render through the same renderer — screencopy, screencast, a widget bake — hands its buffer
    // straight to a consumer and must still be finished when it returns. Cleared right after, so
    // the permission cannot leak to the next caller.
    renderer.set_finish_may_defer(true);
    let rendered = drm_compositor.render_frame::<_, _>(renderer, &elements, [0.; 4], flags);
    renderer.set_finish_may_defer(false);
    match rendered {
        Ok(res) => {
            let needs_sync = res.needs_sync()
                || config
                    .borrow()
                    .debug
                    .wait_for_frame_completion_before_queueing;
            if needs_sync {
                if let PrimaryPlaneElement::Swapchain(element) = &res.primary_element {
                    let _span = tracy_client::span!("wait for completion");
                    if let Err(err) = element.sync.wait() {
                        warn!("error waiting for frame completion: {err:?}");
                    }
                }
            }

            // Take the `debug-dump-scanout` one-shot now: the frame is rendered and, on a
            // successful submit, the scanout image is at rest in TRANSFER_SRC_OPTIMAL. This is a
            // blocking readback that costs a submit and a wait — debug-only, never per frame.
            if synoik.dump_scanout_pending.remove(&output.name()) {
                match &res.primary_element {
                    PrimaryPlaneElement::Swapchain(element) => {
                        dump_scanout_png(element.buffer(), &output.name());
                    }
                    // The plane is showing a client's own buffer. Read *that* back — it is the
                    // stronger artifact of the two, because we never write those bytes.
                    PrimaryPlaneElement::Element(element) => {
                        dump_client_scanout_png(renderer, *element, &output.name());
                    }
                }
            }

            // Feed the damage overlay from the frame result too, for the same reason: this is the
            // ask the screen was given, planes included, at the age the overlay was asked for.
            // The tint's own contribution comes back off before it is shown, or the overlay reads
            // its own churn as damage and never drains.
            if synoik.debug_draw_damage {
                if let Some(state) = synoik.output_state.get_mut(output) {
                    let age = state.debug_damage_age;
                    let composed = res
                        .damage_from_age(&mut state.debug_damage_tracker, age, [])
                        .ok()
                        .and_then(|(damage, _)| damage.cloned())
                        .unwrap_or_default();
                    let mine = tint_damage(&state.debug_damage_tinted, &tinted_now);
                    let mut shown = Rectangle::subtract_rects_many(composed, mine);
                    // The pool assigns ids by index, so an unstable order would read as movement.
                    shown.sort_by_key(|r| (r.loc.y, r.loc.x, r.size.h, r.size.w));
                    state.debug_damage_tinted = tinted_now;
                    // Nothing left after the subtraction means nothing but the tint changed, so
                    // the tint stays where it is and the frame after it draws no damage at all.
                    // Clearing it instead is a limit cycle, not a convergence: dropping the tint
                    // damages what it covered, that damage is tinted next frame, and the pair
                    // alternate for as long as the overlay is on. The overlay therefore holds the
                    // last region that really changed until something really changes again, which
                    // is what a locator should do on a still screen anyway.
                    if !shown.is_empty() {
                        state.debug_damage_shown = shown;
                    }
                }
            }

            // What the screen was told to repaint, when `SYNOIK_DEBUG_DAMAGE` asks. Taken from the
            // frame result rather than from a tracker of our own, so it is the composed frame's
            // damage — planes included — and not a shadow of it.
            if let Some(trackers) = synoik
                .output_state
                .get_mut(output)
                .and_then(|state| state.damage_log_trackers.as_mut())
            {
                let [first, second] = &mut **trackers;
                let a = res
                    .damage_from_age(first, 1, [])
                    .ok()
                    .and_then(|(damage, _)| damage.cloned())
                    .unwrap_or_default();
                let b = res
                    .damage_from_age(second, 2, [])
                    .ok()
                    .and_then(|(damage, _)| damage.cloned())
                    .unwrap_or_default();
                let plane = match &res.primary_element {
                    PrimaryPlaneElement::Swapchain(_) => "swapchain",
                    PrimaryPlaneElement::Element(_) => "direct-scanout",
                };
                crate::frame_log::log_frame_damage(
                    &output.name(),
                    plane,
                    elements.len(),
                    [(1, &a), (2, &b)],
                );
            }

            synoik.update_primary_scanout_output(output, &res.states);
            if let Some(state) = synoik.output_state.get_mut(output) {
                state.last_frame_scanout = tally_scanout(&res.states);
            }
            if let Some(dmabuf_feedback) = surface.dmabuf_feedback.as_ref() {
                synoik.send_dmabuf_feedbacks(output, dmabuf_feedback, &res.states);
            }

            if !res.is_empty {
                let presentation_feedbacks =
                    synoik.take_presentation_feedbacks(output, &res.states);
                let data = (presentation_feedbacks, target_presentation_time);

                synoik.frame_log.phase(Phase::Queue);
                match drm_compositor.queue_frame(data) {
                    Ok(()) => {
                        synoik.frame_log.queued(
                            &output.name(),
                            target_presentation_time,
                            get_monotonic_time(),
                        );

                        let output_state = synoik.output_state.get_mut(output).unwrap();
                        let new_state = RedrawState::WaitingForVBlank {
                            redraw_needed: false,
                        };
                        match mem::replace(&mut output_state.redraw_state, new_state) {
                            RedrawState::Idle => unreachable!(),
                            RedrawState::Queued => (),
                            RedrawState::ScheduledDispatch { .. } => unreachable!(),
                            RedrawState::WaitingForVBlank { .. } => unreachable!(),
                            RedrawState::WaitingForEstimatedVBlank(_) => unreachable!(),
                            RedrawState::WaitingForEstimatedVBlankAndQueued(token) => {
                                synoik.cancel_timer(token);
                            }
                        };

                        let output_state = synoik.output_state.get_mut(output).unwrap();

                        // We queued this frame successfully, so the current client buffers were
                        // latched. We can send frame callbacks now, since a new client commit
                        // will no longer overwrite this frame and will wait for a VBlank.
                        output_state.frame_callback_sequence =
                            output_state.frame_callback_sequence.wrapping_add(1);

                        return RenderResult::Submitted;
                    }
                    Err(err) => {
                        warn!("error queueing frame: {err}");
                    }
                }
            } else {
                rv = RenderResult::NoDamage;
            }
        }
        Err(err) => {
            // Can fail if we switched to a different TTY.
            warn!("error rendering frame: {err}");
        }
    }

    // We're not expecting a vblank right after this.
    drop(surface.vblank_frame.take());

    // Queue a timer to fire at the predicted vblank time. Deliberately not
    // `target_presentation_time`: that one may have been advanced past a vblank the frame could
    // not have reached, and this timer stands in for the vblank itself.
    queue_estimated_vblank_timer(synoik, output.clone());

    rv
}

/// The `DrmCompositor` scanout flags derived from the debug config. Cursor-plane scanout is on by
/// default (honoring `debug.disable_cursor_plane`); overlay-plane scanout stays behind
/// `debug.enable_overlay_planes` (off by default — overlay planes cause performance issues on some
/// systems). `allow_primary` gates primary-plane direct scanout; the one caller passes `true`, for
/// the reasons spelled out at that call site in `Tty::render`.
fn compositor_frame_flags(
    config: &Rc<RefCell<Config>>,
    synoik: &Synoik,
    output: &Output,
    allow_primary: bool,
) -> FrameFlags {
    let debug = &config.borrow().debug;

    let primary_scanout_flag = if debug.restrict_primary_scanout_to_matching_format {
        FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
    } else {
        FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
    };
    let mut flags = FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT;
    if allow_primary {
        flags.insert(primary_scanout_flag);
    }

    if debug.enable_overlay_planes {
        flags.insert(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
    }
    if debug.disable_direct_scanout {
        // No-op for the primary flag when `!allow_primary` (it was never inserted).
        flags.remove(primary_scanout_flag);
        flags.remove(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
    }
    if debug.disable_cursor_plane {
        flags.remove(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
    }
    if debug.skip_cursor_only_updates_during_vrr {
        let output_state = synoik.output_state.get(output).unwrap();
        if output_state.frame_clock.vrr() {
            flags.insert(FrameFlags::SKIP_CURSOR_ONLY_UPDATES);
        }
    }

    flags
}

fn queue_estimated_vblank_timer(synoik: &mut Synoik, output: Output) {
    let output_state = synoik.output_state.get_mut(&output).unwrap();
    match mem::take(&mut output_state.redraw_state) {
        RedrawState::Idle => unreachable!(),
        RedrawState::Queued => (),
        RedrawState::ScheduledDispatch { .. } => unreachable!(),
        RedrawState::WaitingForVBlank { .. } => unreachable!(),
        RedrawState::WaitingForEstimatedVBlank(token)
        | RedrawState::WaitingForEstimatedVBlankAndQueued(token) => {
            output_state.redraw_state = RedrawState::WaitingForEstimatedVBlank(token);
            return;
        }
    }

    // Real time, not `synoik.clock`: this runs inside `redraw`, which has pinned the compositor
    // clock at the very vblank being estimated. The deadline itself still goes on the wheel.
    let now = get_monotonic_time();
    let deadline = output_state.frame_clock.estimated_vblank_deadline(now);

    trace!(
        "queueing estimated vblank timer to fire in {:?}",
        deadline - now
    );

    let timer_output = output.clone();
    let token = synoik.timer_at(deadline, move |state| {
        state
            .backend
            .tty()
            .on_estimated_vblank_timer(&mut state.synoik, timer_output.clone());
        None
    });
    let output_state = synoik.output_state.get_mut(&output).unwrap();
    output_state.redraw_state = RedrawState::WaitingForEstimatedVBlank(token);
}

pub fn calculate_drm_mode_from_modeline(modeline: &Modeline) -> anyhow::Result<DrmMode> {
    ensure!(
        modeline.hdisplay < modeline.hsync_start,
        "hdisplay {} must be < hsync_start {}",
        modeline.hdisplay,
        modeline.hsync_start
    );
    ensure!(
        modeline.hsync_start < modeline.hsync_end,
        "hsync_start {} must be < hsync_end {}",
        modeline.hsync_start,
        modeline.hsync_end
    );
    ensure!(
        modeline.hsync_end < modeline.htotal,
        "hsync_end {} must be < htotal {}",
        modeline.hsync_end,
        modeline.htotal
    );
    ensure!(
        modeline.vdisplay < modeline.vsync_start,
        "vdisplay {} must be < vsync_start {}",
        modeline.vdisplay,
        modeline.vsync_start
    );
    ensure!(
        modeline.vsync_start < modeline.vsync_end,
        "vsync_start {} must be < vsync_end {}",
        modeline.vsync_start,
        modeline.vsync_end
    );
    ensure!(
        modeline.vsync_end < modeline.vtotal,
        "vsync_end {} must be < vtotal {}",
        modeline.vsync_end,
        modeline.vtotal
    );

    let pixel_clock_kilo_hertz = modeline.clock * 1000.0;
    // Calculated as documented in the CVT 1.2 standard:
    // https://app.box.com/s/vcocw3z73ta09txiskj7cnk6289j356b/file/93518784646
    let vrefresh_hertz = (pixel_clock_kilo_hertz * 1000.0)
        / (modeline.htotal as u64 * modeline.vtotal as u64) as f64;
    ensure!(
        vrefresh_hertz.is_finite(),
        "calculated refresh rate is not finite"
    );
    let vrefresh_rounded = vrefresh_hertz.round() as u32;

    let flags = match modeline.hsync_polarity {
        HSyncPolarity::PHSync => ModeFlags::PHSYNC,
        HSyncPolarity::NHSync => ModeFlags::NHSYNC,
    } | match modeline.vsync_polarity {
        VSyncPolarity::PVSync => ModeFlags::PVSYNC,
        VSyncPolarity::NVSync => ModeFlags::NVSYNC,
    };

    let mode_name = format!(
        "{}x{}@{:.2}",
        modeline.hdisplay, modeline.vdisplay, vrefresh_hertz
    );
    let name = modeinfo_name_slice_from_string(&mode_name);

    // https://www.kernel.org/doc/html/v6.17/gpu/drm-uapi.html#c.drm_mode_modeinfo
    Ok(DrmMode::from(drm_mode_modeinfo {
        clock: pixel_clock_kilo_hertz.round() as u32,
        hdisplay: modeline.hdisplay,
        hsync_start: modeline.hsync_start,
        hsync_end: modeline.hsync_end,
        htotal: modeline.htotal,
        vdisplay: modeline.vdisplay,
        vsync_start: modeline.vsync_start,
        vsync_end: modeline.vsync_end,
        vtotal: modeline.vtotal,
        vrefresh: vrefresh_rounded,
        flags: flags.bits(),
        name,
        // Defaults
        type_: drm_ffi::DRM_MODE_TYPE_USERDEF,
        hskew: 0,
        vscan: 0,
    }))
}

pub fn calculate_mode_cvt(width: u16, height: u16, refresh: f64) -> DrmMode {
    // Cross-checked with sway's implementation:
    // https://gitlab.freedesktop.org/wlroots/wlroots/-/blob/22528542970687720556035790212df8d9bb30bb/backend/drm/util.c#L251

    let options = libdisplay_info::cvt::Options {
        red_blank_ver: libdisplay_info::cvt::ReducedBlankingVersion::None,
        h_pixels: width as i32,
        v_lines: height as i32,
        ip_freq_rqd: refresh,

        // Defaults
        video_opt: false,
        vblank: 0f64,
        additional_hblank: 0,
        early_vsync_rqd: false,
        int_rqd: false,
        margins_rqd: false,
    };
    let cvt_timing = libdisplay_info::cvt::Timing::compute(options);

    let hsync_start = width + cvt_timing.h_front_porch as u16;
    let vsync_start = (cvt_timing.v_lines_rnd + cvt_timing.v_front_porch) as u16;
    let hsync_end = hsync_start + cvt_timing.h_sync as u16;
    let vsync_end = vsync_start + cvt_timing.v_sync as u16;

    let htotal = hsync_end + cvt_timing.h_back_porch as u16;
    let vtotal = vsync_end + cvt_timing.v_back_porch as u16;

    let clock = f64::round(cvt_timing.act_pixel_freq * 1000f64) as u32;
    let vrefresh = f64::round(cvt_timing.act_frame_rate) as u32;

    let flags = drm_ffi::DRM_MODE_FLAG_NHSYNC | drm_ffi::DRM_MODE_FLAG_PVSYNC;

    let mode_name = format!("{width}x{height}@{:.2}", cvt_timing.act_frame_rate);
    let name = modeinfo_name_slice_from_string(&mode_name);

    let drm_ffi_mode = drm_ffi::drm_sys::drm_mode_modeinfo {
        clock,

        hdisplay: width,
        hsync_start,
        hsync_end,
        htotal,

        vdisplay: height,
        vsync_start,
        vsync_end,
        vtotal,

        vrefresh,

        flags,
        type_: drm_ffi::DRM_MODE_TYPE_USERDEF,
        name,

        // Defaults
        hskew: 0,
        vscan: 0,
    };

    DrmMode::from(drm_ffi_mode)
}

// Returns a c-string of maximally 31 Rust string chars + null terminator. Excess characters are
// dropped.
fn modeinfo_name_slice_from_string(mode_name: &str) -> [core::ffi::c_char; 32] {
    let mut name: [core::ffi::c_char; 32] = [0; 32];

    for (a, b) in zip(&mut name[..31], mode_name.as_bytes()) {
        // Can be u8 on aarch64 and i8 on x86_64.
        *a = *b as _;
    }

    name
}

/// Drops the live-applied config for one output: the override plus the fields the apply wrote into
/// the output config, so nothing of the old display is left for the configuration chain to pick up.
/// A no-op when there is no override, so a scale/mode the user wrote in their KDL config by hand is
/// never cleared.
pub(crate) fn forget_applied_config(synoik: &mut Synoik, name: &OutputName, reason: &str) {
    if synoik
        .applied_display_config
        .remove(&name.connector)
        .is_none()
    {
        return;
    }

    debug!(
        "output {:?}: dropping the applied display config, {reason}",
        name.connector
    );
    let mut config = synoik.config.borrow_mut();
    if let Some(output) = config.outputs.find_mut(name) {
        output.mode = None;
        output.scale = None;
        output.transform = synoik_ipc::Transform::Normal;
    }
}

/// One mode a connector advertises, reduced to what mode selection cares about.
///
/// Selection is expressed over this rather than over `drm::control::Mode` so it can be tested
/// without a DRM device: the plumbing around it (scanning connectors, setting the mode) needs
/// real hardware, but the *decisions* do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdvertisedMode {
    pub width: u16,
    pub height: u16,
    /// Refresh in mHz, as `smithay::output::Mode` counts it.
    pub refresh: i32,
}

impl AdvertisedMode {
    fn list(connector: &connector::Info) -> Vec<Self> {
        connector
            .modes()
            .iter()
            // Interlaced modes don't appear to work (same filter as `pick_mode`).
            .filter(|m| !m.flags().contains(ModeFlags::INTERLACE))
            .map(|m| {
                let (width, height) = m.size();
                Self {
                    width,
                    height,
                    refresh: Mode::from(*m).refresh,
                }
            })
            .collect()
    }
}

/// Whether `mode` can be assigned on a connector advertising `advertised`, by `pick_mode`'s rules:
/// the size must be advertised, and a mode that names a refresh rate needs that rate exactly (with
/// no rate, `pick_mode` takes the highest of that size).
fn mode_is_available(advertised: &[AdvertisedMode], mode: synoik_config::output::Mode) -> bool {
    // A custom modeline is generated, not chosen from the advertised list.
    if mode.custom {
        return true;
    }
    let refresh = mode.mode.refresh.map(|r| (r * 1000.).round() as i32);
    advertised.iter().any(|m| {
        (m.width, m.height) == (mode.mode.width, mode.mode.height)
            && refresh.is_none_or(|r| m.refresh == r)
    })
}

/// Whether a live-applied display config has been invalidated by the hardware.
///
/// mutter reuses its current config across a hardware change only if it is still *applicable* —
/// every monitor's mode must be assignable (`meta-monitor-manager.c`
/// `meta_monitor_manager_ensure_configured` → `meta_monitor_manager_is_config_complete` →
/// `is_config_applicable`); otherwise it is discarded and the chain re-runs from the store. This
/// is that test: the connector no longer offers the mode the apply asked for, so this is a
/// different display and the scale that came with it means nothing here.
pub(crate) fn applied_config_is_stale(
    advertised: &[AdvertisedMode],
    config_mode: Option<synoik_config::output::Mode>,
) -> bool {
    config_mode.is_some_and(|mode| !mode_is_available(advertised, mode))
}

/// The mode to drive an output at: the config's mode when the hardware can still deliver it (the
/// KDL `output {}` mode, and a live apply lands there too), else the mode GNOME's `monitors.xml`
/// store saved for this monitor, else `None` for the preferred mode.
///
/// Restoring the stored mode is what makes a stored *scale* come back at all: the scale lookup is
/// gated on the mode its setting was saved for, so a monitor lighting up at its preferred mode
/// would reject the entry and fall through to the DPI guess (see
/// [`MonitorsConfig::saved_modes_for`]). mutter restores the two together.
///
/// Everything returned is either a custom modeline or a mode the connector advertises, so this can
/// never trip `pick_mode`'s "configured mode could not be found" fallback.
pub(crate) fn choose_target_mode(
    advertised: &[AdvertisedMode],
    config_mode: Option<synoik_config::output::Mode>,
    saved: &[SavedMode],
) -> Option<synoik_config::output::Mode> {
    if let Some(mode) = config_mode {
        if mode_is_available(advertised, mode) {
            return Some(mode);
        }
    }

    saved.iter().find_map(|saved| {
        let same_size =
            |m: &&AdvertisedMode| (m.width, m.height) == (saved.width as u16, saved.height as u16);
        // The rate only narrows the choice when the hardware advertises it exactly; mutter
        // compares rates with a tolerance, and a saved rate we can't match must not cost us the
        // resolution.
        let rate = (saved.rate * 1000.).round() as i32;
        let refresh = advertised
            .iter()
            .filter(same_size)
            .any(|m| m.refresh == rate)
            .then_some(saved.rate);

        advertised
            .iter()
            .any(|m| same_size(&m))
            .then_some(synoik_config::output::Mode {
                custom: false,
                mode: synoik_ipc::ConfiguredMode {
                    width: saved.width as u16,
                    height: saved.height as u16,
                    refresh,
                },
            })
    })
}

/// [`choose_target_mode`] against a real connector, loading the store on the spot.
fn target_mode(
    connector: &connector::Info,
    name: &OutputName,
    config: &synoik_config::Output,
) -> Option<synoik_config::output::Mode> {
    let saved: Vec<_> = MonitorsConfig::load()
        .map(|store| store.saved_modes_for(name).collect())
        .unwrap_or_default();

    let chosen = choose_target_mode(&AdvertisedMode::list(connector), config.mode, &saved);
    if chosen != config.mode {
        debug!(
            "output {:?}: driving saved mode {chosen:?} (config asked for {:?})",
            name.connector, config.mode
        );
    }
    chosen
}

fn pick_mode(
    connector: &connector::Info,
    target: Option<synoik_config::output::Mode>,
) -> Option<(control::Mode, bool)> {
    let mut mode = None;
    let mut fallback = false;

    if let Some(target) = target {
        let target_mode = target.mode;

        if target.custom {
            if let Some(refresh) = target_mode.refresh {
                let custom_mode =
                    calculate_mode_cvt(target_mode.width, target_mode.height, refresh);
                return Some((custom_mode, false));
            } else {
                warn!("ignoring custom mode without refresh rate");
            }
        }

        let refresh = target_mode.refresh.map(|r| (r * 1000.).round() as i32);
        for m in connector.modes() {
            if m.size() != (target.mode.width, target.mode.height) {
                continue;
            }

            // Interlaced modes don't appear to work.
            if m.flags().contains(ModeFlags::INTERLACE) {
                continue;
            }

            if let Some(refresh) = refresh {
                // If refresh is set, only pick modes with matching refresh.
                let wl_mode = Mode::from(*m);
                if wl_mode.refresh == refresh {
                    mode = Some(m);
                }
            } else if let Some(curr) = mode {
                // If refresh isn't set, pick the mode with the highest refresh.
                if curr.vrefresh() < m.vrefresh() {
                    mode = Some(m);
                }
            } else {
                mode = Some(m);
            }
        }

        if mode.is_none() {
            fallback = true;
        }
    }

    if mode.is_none() {
        // Pick a preferred mode.
        for m in connector.modes() {
            if !m.mode_type().contains(ModeTypeFlags::PREFERRED) {
                continue;
            }

            if let Some(curr) = mode {
                if curr.vrefresh() < m.vrefresh() {
                    mode = Some(m);
                }
            } else {
                mode = Some(m);
            }
        }
    }

    if mode.is_none() {
        // Last attempt.
        mode = connector.modes().first();
    }

    mode.map(|m| (*m, fallback))
}

/// The raw EDID bytes of `connector`, as the kernel exposes them.
pub(crate) fn edid_blob(
    device: &DrmDevice,
    connector: connector::Handle,
) -> anyhow::Result<Vec<u8>> {
    let (_, info, value) =
        find_drm_property(device, connector, "EDID").context("no EDID property")?;
    let blob = info
        .value_type()
        .convert_value(value)
        .as_blob()
        .context("EDID was not blob type")?;
    device
        .get_property_blob(blob)
        .context("error getting EDID blob value")
}

impl<'a> ConnectorProperties<'a> {
    fn try_new(device: &'a DrmDevice, connector: connector::Handle) -> anyhow::Result<Self> {
        let prop_vals = device
            .get_properties(connector)
            .context("error getting properties")?;

        let mut properties = Vec::new();

        for (prop, value) in prop_vals {
            let info = device
                .get_property(prop)
                .context("error getting property")?;

            properties.push((info, value));
        }

        Ok(Self {
            device,
            connector,
            properties,
            has_change: false,
            requests: AtomicModeReq::new(),
        })
    }

    fn find(&self, name: &std::ffi::CStr) -> anyhow::Result<&(property::Info, property::RawValue)> {
        for prop in &self.properties {
            if prop.0.name() == name {
                return Ok(prop);
            }
        }

        Err(anyhow!("couldn't find property: {name:?}"))
    }

    fn get_panel_orientation(&self) -> anyhow::Result<Transform> {
        let (info, value) = self.find(c"panel orientation")?;
        match info.value_type().convert_value(*value) {
            property::Value::Enum(Some(val)) => match val.value() {
                // "Normal"
                0 => Ok(Transform::Normal),
                // "Upside Down"
                1 => Ok(Transform::_180),
                // "Left Side Up"
                2 => Ok(Transform::_90),
                // "Right Side Up"
                3 => Ok(Transform::_270),
                _ => bail!("panel orientation has invalid value: {:?}", val),
            },
            _ => bail!("panel orientation has wrong value type"),
        }
    }

    fn reset_hdr(&mut self) -> anyhow::Result<()> {
        const DRM_MODE_COLORIMETRY_DEFAULT: u64 = 0;

        let (info, value) = self.find(c"HDR_OUTPUT_METADATA")?;

        let property::ValueType::Blob = info.value_type() else {
            bail!("wrong property type")
        };
        if *value != 0 {
            self.requests
                .add_raw_property(self.connector.into(), info.handle(), 0);
            self.has_change = true;
        }

        let (info, value) = self.find(c"Colorspace")?;
        let property::ValueType::Enum(_) = info.value_type() else {
            bail!("wrong property type")
        };
        if *value != DRM_MODE_COLORIMETRY_DEFAULT {
            self.requests.add_raw_property(
                self.connector.into(),
                info.handle(),
                DRM_MODE_COLORIMETRY_DEFAULT,
            );
            self.has_change = true;
        }

        Ok(())
    }

    fn set_max_bpc(&mut self, max_bpc: MaxBpc) -> anyhow::Result<u64> {
        let (info, value) = self.find(c"max bpc")?;

        let property::ValueType::UnsignedRange(min, max) = info.value_type() else {
            bail!("wrong property type")
        };

        let max_bpc = max_bpc.0 as u64;
        if !(min..=max).contains(&max_bpc) {
            bail!("max-bpc {max_bpc} outside valid range of [{min}, {max}]");
        }

        let property::Value::UnsignedRange(value) = info.value_type().convert_value(*value) else {
            bail!("wrong property type")
        };

        if value != max_bpc {
            self.requests.add_raw_property(
                self.connector.into(),
                info.handle(),
                property::Value::UnsignedRange(max_bpc).into(),
            );
            self.has_change = true;
        }

        Ok(max_bpc)
    }

    fn commit(&mut self) -> anyhow::Result<()> {
        if self.has_change {
            self.device.atomic_commit(
                AtomicCommitFlags::ALLOW_MODESET,
                std::mem::take(&mut self.requests),
            )?;
        }

        Ok(())
    }
}

fn set_connector_properties(
    props: &mut ConnectorProperties,
    max_bpc: Option<MaxBpc>,
    reset_hdr: bool,
) {
    if let Some(max_bpc) = max_bpc {
        if let Err(err) = props.set_max_bpc(max_bpc) {
            debug!("failed to set `max bpc` property: {err}");
        }
    }

    if reset_hdr {
        if let Err(err) = props.reset_hdr() {
            debug!("failed to set HDR properties: {err}");
        }
    }

    if let Err(err) = props.commit() {
        warn!("failed to atomically commit properties: {err}");
    }
}

fn is_vrr_capable(device: &DrmDevice, connector: connector::Handle) -> Option<bool> {
    let (_, info, value) = find_drm_property(device, connector, "vrr_capable")?;
    info.value_type().convert_value(value).as_boolean()
}

pub fn set_gamma_for_crtc(
    device: &DrmDevice,
    crtc: crtc::Handle,
    ramp: Option<&[u16]>,
) -> anyhow::Result<()> {
    let _span = tracy_client::span!("set_gamma_for_crtc");

    let info = device.get_crtc(crtc).context("error getting crtc info")?;
    let gamma_length = info.gamma_length() as usize;

    ensure!(gamma_length != 0, "setting gamma is not supported");

    let mut temp;
    let ramp = if let Some(ramp) = ramp {
        ensure!(ramp.len() == gamma_length * 3, "wrong gamma length");
        ramp
    } else {
        let _span = tracy_client::span!("generate linear gamma");

        // The legacy API provides no way to reset the gamma, so set a linear one manually.
        temp = vec![0u16; gamma_length * 3];

        let (red, rest) = temp.split_at_mut(gamma_length);
        let (green, blue) = rest.split_at_mut(gamma_length);
        let denom = gamma_length as u64 - 1;
        for (i, ((r, g), b)) in zip(zip(red, green), blue).enumerate() {
            let value = (0xFFFFu64 * i as u64 / denom) as u16;
            *r = value;
            *g = value;
            *b = value;
        }

        &temp
    };

    let (red, ramp) = ramp.split_at(gamma_length);
    let (green, blue) = ramp.split_at(gamma_length);

    device
        .set_gamma(crtc, red, green, blue)
        .context("error setting gamma")?;

    Ok(())
}

pub(crate) fn format_connector_name(connector: &connector::Info) -> String {
    format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id(),
    )
}

fn make_output_name(
    device: &DrmDevice,
    connector: connector::Handle,
    connector_name: String,
) -> OutputName {
    let edid = edid_blob(device, connector)
        .map_err(|err| warn!("error getting EDID for {connector_name}: {err:?}"))
        .ok();
    output_name_from_edid(connector_name, edid.as_deref())
}

/// Name a display from its connector and EDID, mutter's way. Shared with the nested backend, which
/// gets the EDID over the wire from the system compositor and has to name the display exactly as
/// this backend would, or `monitors.xml` reads it as a different monitor.
pub(crate) fn output_name_from_edid(connector_name: String, edid: Option<&[u8]>) -> OutputName {
    let info = edid.and_then(|data| {
        libdisplay_info::info::Info::parse_edid(data)
            .map_err(|err| warn!("error parsing the EDID of {connector_name}: {err:?}"))
            .ok()
    });
    let spec = info.as_ref().and_then(monitor_spec_from_edid);
    OutputName {
        connector: connector_name,
        // The *decoded* manufacturer ("Dell Inc."), which is what a display name wants; the raw
        // code lives in `vendor` because that is what identifies the monitor to a store.
        //
        // libdisplay-info renders a PNP id it has no name for as `PNP(LMN)`; mutter, whose lookup
        // returns nothing for the same id, falls back to the bare code
        // (`meta_monitor_make_display_name`, meta-monitor.c:301-307). Show what GNOME shows.
        make: info.as_ref().and_then(|info| info.make()).map(|make| {
            match make.strip_prefix("PNP(").and_then(|m| m.strip_suffix(')')) {
                Some(code) => code.to_owned(),
                None => make,
            }
        }),
        vendor: spec.as_ref().and_then(|s| s.vendor.clone()),
        model: spec.as_ref().map(|s| s.product.clone()),
        serial: spec.as_ref().map(|s| s.serial.clone()),
    }
}

/// The `{vendor, product, serial}` a monitor is identified by, read mutter's way.
struct MonitorSpec {
    vendor: Option<String>,
    product: String,
    serial: String,
}

/// Derive a monitor's identity from its EDID exactly as mutter does
/// (`set_output_details_from_edid`, meta-output.c:314): the vendor is the raw three-letter
/// manufacturer code (`LMN`, *not* the decoded name), the product is the display-product-name
/// descriptor falling back to `0x%04x` of the product code, and the serial is the
/// display-product-serial descriptor falling back to `0x%08x` of the EDID serial number —
/// lowercase.
///
/// This matters beyond aesthetics: these three strings are what `monitors.xml` keys on, so a
/// display configured under mutter and one configured under us must render to the same bytes, or
/// each compositor sees the other's stanzas as belonging to some other monitor.
fn monitor_spec_from_edid(info: &libdisplay_info::info::Info) -> Option<MonitorSpec> {
    use libdisplay_info::edid::DisplayDescriptorTag;

    let edid = info.edid()?;
    let vendor_product = edid.vendor_product();

    let descriptor = |tag: DisplayDescriptorTag| {
        edid.display_descriptors()
            .iter()
            .find(|d| d.tag() == tag)
            .and_then(|d| d.string())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };

    let vendor: String = vendor_product.manufacturer.iter().collect();
    Some(MonitorSpec {
        vendor: (!vendor.trim().is_empty()).then_some(vendor),
        product: descriptor(DisplayDescriptorTag::ProductName)
            .unwrap_or_else(|| format!("0x{:04x}", vendor_product.product)),
        serial: descriptor(DisplayDescriptorTag::ProductSerial)
            .unwrap_or_else(|| format!("0x{:08x}", vendor_product.serial.unwrap_or(0))),
    })
}

/// Initializes the libinput plugin system.
///
/// # Safety
///
/// This function must be called before libinput iterates through the devices, i.e. before
/// libinput_udev_assign_seat() or the first call to libinput_path_add_device().
unsafe fn init_libinput_plugin_system(libinput: &Libinput) {
    // SAFETY: the caller has not let libinput go through its devices yet. The context is live, the
    // declarations match `libinput.h` for the version that build.rs found, and libinput copies the
    // path.
    #[cfg(have_libinput_plugin_system)]
    unsafe {
        use std::ffi::{c_char, c_int, CString};
        use std::os::unix::ffi::OsStringExt;

        use directories::BaseDirs;
        use input::ffi::libinput;
        use input::AsRaw as _;

        extern "C" {
            fn libinput_plugin_system_append_path(libinput: *const libinput, path: *const c_char);
            fn libinput_plugin_system_append_default_paths(libinput: *const libinput);
            fn libinput_plugin_system_load_plugins(
                libinput: *const libinput,
                flags: c_int,
            ) -> c_int;
        }
        const LIBINPUT_PLUGIN_SYSTEM_FLAG_NONE: c_int = 0;
        let libinput = libinput.as_raw();

        // Also load plugins from $XDG_CONFIG_HOME/libinput/plugins.
        if let Some(dirs) = BaseDirs::new() {
            let mut plugins_dir = dirs.config_dir().to_path_buf();
            plugins_dir.push("libinput");
            plugins_dir.push("plugins");
            if let Ok(plugins_dir) = CString::new(plugins_dir.into_os_string().into_vec()) {
                libinput_plugin_system_append_path(libinput, plugins_dir.as_ptr());
            }
        }

        libinput_plugin_system_append_default_paths(libinput);
        libinput_plugin_system_load_plugins(libinput, LIBINPUT_PLUGIN_SYSTEM_FLAG_NONE);
    }
    #[cfg(not(have_libinput_plugin_system))]
    let _ = libinput;
}

#[cfg(test)]
mod tests {
    use insta::assert_debug_snapshot;
    use synoik_config::output::Modeline;
    use synoik_ipc::{HSyncPolarity, VSyncPolarity};

    use crate::backend::tty::{
        calculate_drm_mode_from_modeline, calculate_mode_cvt, monitor_spec_from_edid,
        owned_vulkan_dmabuf_formats, scanout_render_formats, Modifier,
    };

    /// A minimal but valid EDID 1.4 block for `DEL`, product `0x4321`, serial `0x12345678`, with an
    /// optional display-product-name descriptor.
    fn edid_blob(product_name: Option<&str>) -> Vec<u8> {
        let mut e = vec![0u8; 128];
        e[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        // "DEL" packed as three 5-bit letters, big-endian.
        let id: u16 = (4 << 10) | (5 << 5) | 12;
        e[8..10].copy_from_slice(&id.to_be_bytes());
        e[10..12].copy_from_slice(&0x4321u16.to_le_bytes());
        e[12..16].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        e[16] = 10; // manufacture week
        e[17] = 35; // year 2025
        e[18] = 1; // EDID 1.4
        e[19] = 4;
        e[20] = 0x80; // digital input
        e[21] = 59; // 59 x 33 cm
        e[22] = 33;
        if let Some(name) = product_name {
            let d = &mut e[54..72];
            d[3] = 0xFC;
            for (i, b) in name.bytes().take(13).enumerate() {
                d[5 + i] = b;
            }
            if name.len() < 13 {
                d[5 + name.len()] = b'\n';
            }
        }
        let sum: u8 = e[..127].iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
        e[127] = 0u8.wrapping_sub(sum);
        e
    }

    /// The identity a store keys on is rendered exactly as mutter renders it: the raw manufacturer
    /// code, the product-name descriptor, and lowercase hex fallbacks. A `monitors.xml` written by
    /// either compositor has to describe this display with the same bytes.
    #[test]
    fn a_monitors_identity_is_rendered_mutters_way() {
        let named = libdisplay_info::info::Info::parse_edid(&edid_blob(Some("DELL P2723QE")))
            .expect("valid EDID");
        let spec = monitor_spec_from_edid(&named).expect("spec from EDID");
        assert_eq!(spec.vendor.as_deref(), Some("DEL"));
        assert_eq!(spec.product, "DELL P2723QE");
        assert_eq!(spec.serial, "0x12345678");

        // No descriptors: mutter falls back to `0x%04x` of the product code and `0x%08x` of the
        // serial number, lowercase — not the uppercase form libdisplay-info's own helpers produce.
        let bare =
            libdisplay_info::info::Info::parse_edid(&edid_blob(None)).expect("valid bare EDID");
        let spec = monitor_spec_from_edid(&bare).expect("spec from bare EDID");
        assert_eq!(spec.product, "0x4321");
        assert_eq!(spec.serial, "0x12345678");
    }

    #[test]
    fn client_formats_stay_explicit() {
        for format in owned_vulkan_dmabuf_formats() {
            assert_ne!(format.modifier, Modifier::Invalid, "{format:?}");
        }
    }

    /// A plane with no `IN_FORMATS` blob advertises its fourccs with INVALID; without a twin per
    /// LINEAR entry the scanout intersection is empty and the compositor never starts.
    #[test]
    fn scanout_formats_gain_an_invalid_twin_per_linear() {
        let base = owned_vulkan_dmabuf_formats();
        let widened = scanout_render_formats(base.clone());

        // Nothing is lost.
        for format in base.iter() {
            assert!(widened.contains(format), "{format:?} dropped");
        }

        for format in base.iter() {
            assert_eq!(format.modifier, Modifier::Linear, "{format:?}");
            let implicit = crate::backend::tty::Format {
                code: format.code,
                modifier: Modifier::Invalid,
            };
            assert!(
                widened.contains(&implicit),
                "no implicit twin for {format:?}"
            );
        }

        // And exactly one twin each, nothing invented.
        assert_eq!(widened.iter().count(), base.iter().count() * 2);
    }

    #[test]
    fn test_calculate_drmmode_from_modeline() {
        let modeline1 = Modeline {
            clock: 173.0,
            hdisplay: 1920,
            vdisplay: 1080,
            hsync_start: 2048,
            hsync_end: 2248,
            htotal: 2576,
            vsync_start: 1083,
            vsync_end: 1088,
            vtotal: 1120,
            hsync_polarity: HSyncPolarity::NHSync,
            vsync_polarity: VSyncPolarity::PVSync,
        };
        assert_debug_snapshot!(calculate_drm_mode_from_modeline(&modeline1).unwrap(), @r#"
        Mode {
            name: "1920x1080@59.96",
            clock: 173000,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2048,
                2248,
                2576,
            ),
            vsync: (
                1083,
                1088,
                1120,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 60,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
        let modeline2 = Modeline {
            clock: 452.5,
            hdisplay: 1920,
            vdisplay: 1080,
            hsync_start: 2088,
            hsync_end: 2296,
            htotal: 2672,
            vsync_start: 1083,
            vsync_end: 1088,
            vtotal: 1177,
            hsync_polarity: HSyncPolarity::NHSync,
            vsync_polarity: VSyncPolarity::PVSync,
        };
        assert_debug_snapshot!(calculate_drm_mode_from_modeline(&modeline2).unwrap(), @r#"
        Mode {
            name: "1920x1080@143.88",
            clock: 452500,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2088,
                2296,
                2672,
            ),
            vsync: (
                1083,
                1088,
                1177,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 144,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
    }

    #[test]
    fn test_calc_cvt() {
        // Crosschecked with other calculators like the cvt commandline utility.
        assert_debug_snapshot!(calculate_mode_cvt(1920, 1080, 60.0), @r#"
        Mode {
            name: "1920x1080@59.96",
            clock: 173000,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2048,
                2248,
                2576,
            ),
            vsync: (
                1083,
                1088,
                1120,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 60,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
        assert_debug_snapshot!(calculate_mode_cvt(1920, 1080, 144.0), @r#"
        Mode {
            name: "1920x1080@143.88",
            clock: 452500,
            size: (
                1920,
                1080,
            ),
            hsync: (
                2088,
                2296,
                2672,
            ),
            vsync: (
                1083,
                1088,
                1177,
            ),
            hskew: 0,
            vscan: 0,
            vrefresh: 144,
            mode_type: ModeTypeFlags(
                USERDEF,
            ),
        }
        "#);
    }
}

/// Mode selection across a display change.
///
/// The DRM plumbing around this (scanning connectors, switching the mode, re-deriving the scale)
/// needs real hardware — a VKMS device, at least — but the decisions do not, and the decisions are
/// where both display-swap bugs lived. `advertised` is what a connector offers, which is the only
/// thing that changes when this VM's window moves between the laptop panel and an external screen.
#[cfg(test)]
mod mode_selection_tests {
    use super::*;

    fn adv(list: &[(u16, u16, i32)]) -> Vec<AdvertisedMode> {
        list.iter()
            .map(|&(width, height, refresh)| AdvertisedMode {
                width,
                height,
                refresh,
            })
            .collect()
    }

    fn cfg(width: u16, height: u16, refresh: Option<f64>) -> Option<synoik_config::output::Mode> {
        Some(synoik_config::output::Mode {
            custom: false,
            mode: synoik_ipc::ConfiguredMode {
                width,
                height,
                refresh,
            },
        })
    }

    fn saved(width: i32, height: i32, rate: f64) -> SavedMode {
        SavedMode {
            width,
            height,
            rate,
        }
    }

    /// The internal panel and an external monitor, as this VM sees them: one connector, two mode
    /// lists, and only the internal offers 2048x1330.
    const INTERNAL: &[(u16, u16, i32)] = &[(2048, 1330, 59988), (1920, 1200, 59885)];
    const EXTERNAL: &[(u16, u16, i32)] = &[(3840, 2160, 59996), (1920, 1080, 60000)];

    #[test]
    fn a_saved_mode_is_restored_when_the_config_asks_for_nothing() {
        let chosen = choose_target_mode(&adv(INTERNAL), None, &[saved(1920, 1200, 59.885)]);
        assert_eq!(chosen, cfg(1920, 1200, Some(59.885)));

        // A saved rate the hardware doesn't advertise must not cost us the resolution: mutter
        // compares rates with a tolerance, and dropping the rate lets `pick_mode` take the best
        // of that size.
        let chosen = choose_target_mode(&adv(INTERNAL), None, &[saved(1920, 1200, 74.9)]);
        assert_eq!(chosen, cfg(1920, 1200, None));

        // Nothing saved for a size this display has, so the preferred mode stands.
        assert_eq!(
            choose_target_mode(&adv(INTERNAL), None, &[saved(3840, 2160, 59.996)]),
            None
        );
    }

    #[test]
    fn the_config_wins_until_the_hardware_stops_offering_its_mode() {
        let want = cfg(1920, 1200, Some(59.885));
        assert_eq!(choose_target_mode(&adv(INTERNAL), want, &[]), want);

        // Gustavo's second report: set up on the external monitor, then move to the internal one.
        // The external's mode is gone, so it must not be driven — nor may it drag its scale along
        // (that is `applied_config_is_stale`), which is how the session ended up at the internal
        // panel's preferred resolution wearing the external monitor's 200%.
        let external = cfg(3840, 2160, Some(59.996));
        assert!(!applied_config_is_stale(&adv(EXTERNAL), external));
        assert!(applied_config_is_stale(&adv(INTERNAL), external));
        assert_eq!(
            choose_target_mode(&adv(INTERNAL), external, &[saved(1920, 1200, 59.885)]),
            cfg(1920, 1200, Some(59.885)),
            "with the applied config invalidated, the store gets its say again"
        );

        // A config with no mode at all can't be invalidated, and neither can a custom modeline
        // (it is generated, not chosen from the list).
        assert!(!applied_config_is_stale(&adv(INTERNAL), None));
        let mut modeline = external.unwrap();
        modeline.custom = true;
        assert!(!applied_config_is_stale(&adv(INTERNAL), Some(modeline)));
    }

    #[test]
    fn a_named_refresh_rate_has_to_be_there_too() {
        // 1920x1200 exists on the internal panel, but not at 120 Hz.
        assert!(mode_is_available(
            &adv(INTERNAL),
            cfg(1920, 1200, None).unwrap()
        ));
        assert!(mode_is_available(
            &adv(INTERNAL),
            cfg(1920, 1200, Some(59.885)).unwrap()
        ));
        assert!(!mode_is_available(
            &adv(INTERNAL),
            cfg(1920, 1200, Some(120.)).unwrap()
        ));
    }
}
