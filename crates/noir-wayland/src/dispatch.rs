//! Wayland protocol request dispatcher split out from `server.rs`.
//! Fixes:
//! - Clears `sf.toplevel_id` / `sf.xdg_surface_id` on destroy (prevents fatal protocol errors in
//!   multiplexed clients like `xwayland-satellite` when closing one X11 window!)
//! - Sends `cancelled` when any client replaces the clipboard/primary selection (fixes Chrome/X11
//!   retaining stale screenshot images!)
//! - Sends `wl_pointer::leave` on `start_drag` & proactive DnD action negotiation (fixes Discord DnD)
//! - Tracks `wl_surface::set_buffer_scale` and passes proper `primary` flag for data-control offers

use super::generated::{
    BoundObject, GeneratedDispatcher, ObjectKind, ObjectTable, PROTOCOL_GLOBALS,
    object_kind_from_interface,
};
use super::protocols::{
    ExtDataControlProtocol, ExtForeignToplevelProtocol, PrimarySelectionProtocol,
    WaylandDataProtocol, WlrDataControlProtocol, WlrForeignToplevelProtocol, announce_toplevel,
    push_selection_for_device,
};
use super::server::{
    CompositorWaylandEvent, DispatchCtx, PointerConstraintState, SUPPORTED_DMABUF_FORMATS,
    SyncobjGuard, WindowKey, apply_commit_tree, is_effectively_synced, send_dmabuf_feedback,
    unmap_child_popups,
};
use super::state::{
    BufferData, ClipboardOwner, DmaBufPlane, DragSession, GlobalClipboard, LayerLevel,
    LayerSurfaceState, PendingCommit, PopupState, PositionerState, SourceKind, SubsurfaceState,
    SurfaceRole, SurfaceState,
};
use super::syncobj::{SyncobjPoint, SyncobjTimeline};
use super::wire::ClientConnection;
use super::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_XBGR8888, WL_SHM_FORMAT_ARGB8888, WL_SHM_FORMAT_XRGB8888,
};
use noir_core::fsm::SurfaceCommitEvent;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

impl DispatchCtx<'_> {
    fn queue_screencopy(
        &mut self,
        conn: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        frame_id: u32,
        buf_id: u32,
    ) {
        let region = self
            .shared
            .screencopy_regions
            .remove(&(cid, frame_id))
            .flatten();
        if let Some(BufferData::Shm {
            file_descriptor,
            offset,
            width,
            height,
            stride,
            format,
        }) = self.data.buffers.get(&buf_id)
        {
            self.shared
                .pending_screencopy
                .push(super::server::ScreencopyRequest {
                    client_id: cid,
                    frame_id,
                    fd: Arc::clone(file_descriptor),
                    offset: *offset,
                    width: (*width).max(1) as u32,
                    height: (*height).max(1) as u32,
                    stride: (*stride).max(1) as u32,
                    format: *format,
                    region,
                });
            return;
        }
        conn.send_zwlr_screencopy_frame_v1_failed(frame_id);
        t.remove_object(frame_id);
    }

    fn set_selection(&mut self, cid: u32, src: Option<u32>, kind: SourceKind, primary: bool) {
        let new_sel = src.map(|id| GlobalClipboard {
            owner: ClipboardOwner::Client {
                client_id: cid,
                source_id: id,
                kind,
            },
            mime_types: self.data.data_sources.get(&id).cloned().unwrap_or_default(),
        });
        let prev = if primary {
            std::mem::replace(&mut self.shared.primary, new_sel)
        } else {
            std::mem::replace(&mut self.shared.clipboard, new_sel)
        };
        // Always cancel the replaced client source so `xwayland-satellite` / X11 drops ownership
        // immediately instead of serving a stale cached image on future pastes.
        if let Some(GlobalClipboard {
            owner:
                ClipboardOwner::Client {
                    client_id: prev_cid,
                    source_id: prev_sid,
                    kind: prev_kind,
                },
            ..
        }) = prev
            && (prev_cid != cid || Some(prev_sid) != src)
        {
            self.shared
                .pending_cancelled_sources
                .push((prev_cid, prev_sid, prev_kind));
        }
        if primary {
            self.shared.primary_dirty = true;
        } else {
            self.shared.clipboard_dirty = true;
        }
    }

    fn queue_receive(&mut self, oid: u32, mime: &str, fd: OwnedFd, primary: bool) {
        let map = if primary {
            &self.data.primary_offers
        } else {
            &self.data.data_offers
        };
        if let Some(owner) = map.get(&oid).cloned() {
            self.shared
                .pending_transfers
                .push((owner, mime.to_string(), fd));
        } else if let Some(owner) = self.data.data_offers.get(&oid).cloned() {
            self.shared
                .pending_transfers
                .push((owner, mime.to_string(), fd));
        }
    }

    fn set_window_cursor_hidden(&mut self, key: WindowKey, hidden: bool) {
        if hidden && !self.shared.user_activated.contains(&key) {
            debug!(?key, "Ignored cursor hide before user activation");
            return;
        }
        self.shared.window_cursor_hidden.insert(key, hidden);
        if self.shared.focused_ptr == Some(key) {
            self.shared.sync_cursor_visibility();
        }
    }
}

fn negotiate_dnd_action(source_actions: u32, dnd_actions: u32, preferred: u32) -> u32 {
    let effective_src = if source_actions == 0 {
        1 | 2
    } else {
        source_actions
    };
    let common = effective_src & dnd_actions;
    if common == 0 {
        return 0;
    }
    if preferred != 0 && (common & preferred) != 0 {
        preferred
    } else if common & 1 != 0 {
        1
    } else if common & 2 != 0 {
        2
    } else if common & 4 != 0 {
        4
    } else {
        0
    }
}

impl GeneratedDispatcher for DispatchCtx<'_> {
    fn on_wl_display_sync(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        cb: u32,
    ) {
        c.send_wl_callback_done(cb, self.shared.next_serial());
        t.remove_object(cb);
    }

    fn on_wl_display_get_registry(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        reg: u32,
    ) {
        let (has_dmabuf, has_drm) = (
            self.shared.dmabuf_mods.values().any(|m| !m.is_empty()),
            self.shared.drm_dev.is_some(),
        );
        for (i, &(name, ver)) in PROTOCOL_GLOBALS.iter().enumerate() {
            if (name == "zwp_linux_dmabuf_v1" && !has_dmabuf)
                || (name == "wp_linux_drm_syncobj_manager_v1" && !has_drm)
            {
                continue;
            }
            c.send_wl_registry_global(reg, (i + 1) as u32, name, ver);
        }
    }

    fn on_wl_registry_bind(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        iface: &str,
        ver: u32,
        id: u32,
    ) {
        let Some(kind) = object_kind_from_interface(iface) else {
            debug!(iface, "Client bound unknown global");
            return;
        };
        t.insert_object(id, kind, ver);
        match kind {
            ObjectKind::XdgWmBase => {
                self.data.wm_base_id = Some(id);
            }
            ObjectKind::WlShm => {
                for f in [
                    WL_SHM_FORMAT_ARGB8888,
                    WL_SHM_FORMAT_XRGB8888,
                    DRM_FORMAT_ABGR8888,
                    DRM_FORMAT_XBGR8888,
                ] {
                    c.send_wl_shm_format(id, f);
                }
            }
            ObjectKind::WlSeat => {
                c.send_wl_seat_capabilities(id, 3);
                if ver >= 2 {
                    c.send_wl_seat_name(id, "seat0");
                }
            }
            ObjectKind::WlOutput => {
                let o = &self.shared.output;
                c.send_wl_output_geometry(
                    id,
                    0,
                    0,
                    o.physical_width_mm,
                    o.physical_height_mm,
                    0,
                    &o.make,
                    &o.model,
                    0,
                );
                if o.modes.is_empty() {
                    c.send_wl_output_mode(id, 3, o.width, o.height, o.refresh_millihertz);
                } else {
                    for m in &o.modes {
                        c.send_wl_output_mode(
                            id,
                            u32::from(m.is_current) | (u32::from(m.is_preferred) << 1),
                            m.width,
                            m.height,
                            m.refresh_millihertz,
                        );
                    }
                }
                if ver >= 2 {
                    c.send_wl_output_scale(id, o.scale);
                }
                if ver >= 4 {
                    c.send_wl_output_name(id, &o.name);
                    c.send_wl_output_description(id, &o.description);
                }
                if ver >= 2 {
                    c.send_wl_output_done(id);
                }
                for (&raw_key, &hid) in &self.data.wlr_foreign_toplevels {
                    if self
                        .shared
                        .toplevels
                        .get(&WindowKey(raw_key))
                        .is_some_and(|s| s.on_active_workspace)
                    {
                        c.send_zwlr_foreign_toplevel_handle_v1_output_enter(hid, id);
                        c.send_zwlr_foreign_toplevel_handle_v1_done(hid);
                    }
                }
            }
            ObjectKind::OrgKdeKwinServerDecorationManager => {
                c.send_org_kde_kwin_server_decoration_manager_default_mode(id, 2)
            }
            ObjectKind::ZwpLinuxDmabufV1 => {
                for f in SUPPORTED_DMABUF_FORMATS {
                    if ver <= 3 {
                        c.send_zwp_linux_dmabuf_v1_format(id, f);
                    }
                    if (3..=4).contains(&ver)
                        && let Some(mods) = self.shared.dmabuf_mods.get(&f)
                    {
                        for &m in mods {
                            c.send_zwp_linux_dmabuf_v1_modifier(id, f, (m >> 32) as u32, m as u32);
                        }
                    }
                }
            }
            ObjectKind::WpPresentation => c.send_wp_presentation_clock_id(id, 1),
            ObjectKind::ZwlrForeignToplevelManagerV1 => {
                for s in self.shared.toplevels.values() {
                    announce_toplevel::<WlrForeignToplevelProtocol>(
                        c,
                        t,
                        self.data,
                        BoundObject { id, version: ver },
                        s,
                    );
                }
            }
            ObjectKind::ExtForeignToplevelListV1 => {
                for s in self.shared.toplevels.values() {
                    announce_toplevel::<ExtForeignToplevelProtocol>(
                        c,
                        t,
                        self.data,
                        BoundObject { id, version: ver },
                        s,
                    );
                }
            }
            ObjectKind::ExtWorkspaceManagerV1 => {
                let gid = t.allocate_server_id();
                t.insert_object(gid, ObjectKind::ExtWorkspaceGroupHandleV1, ver);
                c.send_ext_workspace_manager_v1_workspace_group(id, gid);
                c.send_ext_workspace_group_handle_v1_capabilities(gid, 0);
                if let Some(out) = t.outputs.first() {
                    c.send_ext_workspace_group_handle_v1_output_enter(gid, out.id);
                }
                for ws in 1..=5u8 {
                    let hid = t.allocate_server_id();
                    t.insert_object(hid, ObjectKind::ExtWorkspaceHandleV1, ver);
                    self.data.ext_workspaces.insert(ws, hid);
                    c.send_ext_workspace_manager_v1_workspace(id, hid);
                    c.send_ext_workspace_handle_v1_id(hid, &ws.to_string());
                    c.send_ext_workspace_handle_v1_name(hid, &ws.to_string());
                    c.send_ext_workspace_handle_v1_coordinates(
                        hid,
                        &(u32::from(ws) - 1).to_ne_bytes(),
                    );
                    c.send_ext_workspace_handle_v1_capabilities(hid, 1);
                    c.send_ext_workspace_handle_v1_state(
                        hid,
                        u32::from(ws == self.shared.active_workspace),
                    );
                    c.send_ext_workspace_group_handle_v1_workspace_enter(gid, hid);
                }
                c.send_ext_workspace_manager_v1_done(id);
            }
            _ => {}
        }
    }

    fn on_xdg_wm_base_pong(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        serial: u32,
    ) {
        if let Some((expected, _)) = self.data.pending_ping
            && expected == serial
        {
            self.data.pending_ping = None;
            if self.data.unresponsive {
                self.data.unresponsive = false;
                let title = self
                    .data
                    .primary_mapped_toplevel()
                    .map_or_else(|| format!("Client #{cid}"), |(t, _)| t);
                self.shared
                    .pending_events
                    .push(CompositorWaylandEvent::ClientResponsive {
                        client_id: cid,
                        title,
                    });
            }
        }
    }

    fn on_hyprland_global_shortcuts_manager_v1_register_shortcut(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        shortcut: u32,
        id: &str,
        app_id: &str,
        description: &str,
        trigger_description: &str,
    ) {
        match self.shared.global_shortcuts.register(
            cid,
            shortcut,
            app_id.to_string(),
            id.to_string(),
            description.to_string(),
            trigger_description.to_string(),
            &self.shared.shortcut_rules,
        ) {
            Ok(Some(chord)) => {
                info!(%app_id, %id, %trigger_description, parsed = %chord.format(), "Registered global shortcut");
            }
            Ok(None) => {
                warn!(%app_id, %id, %trigger_description, "Registered global shortcut with unparsed trigger");
            }
            Err(err) => c.send_wl_display_error(1, oid, 0, err),
        }
    }

    fn on_hyprland_global_shortcut_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        self.shared.global_shortcuts.unregister(cid, oid);
    }

    fn on_zwlr_layer_shell_v1_get_layer_surface(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
        _output: Option<u32>,
        layer: u32,
        namespace: &str,
    ) {
        self.data.layer_to_surface.insert(id, sid);
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            let mut ls = LayerSurfaceState {
                layer_surface_id: id,
                layer: LayerLevel::from_wl(layer),
                ..Default::default()
            };
            ls.set_namespace(namespace);
            sf.role = SurfaceRole::Layer;
            sf.layer_state = Some(ls);
            sf.fifo_barrier_active = false;
            sf.fifo_set_at = None;
            sf.commit_queue.clear();
            sf.synchronized_cached_commits.clear();
        }
    }

    fn on_zwlr_layer_surface_v1_set_size(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        w: u32,
        h: u32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.desired_size = [w, h];
        }
    }

    fn on_zwlr_layer_surface_v1_set_anchor(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        anchor: u32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.anchor = anchor;
        }
    }

    fn on_zwlr_layer_surface_v1_set_exclusive_zone(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        zone: i32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.exclusive_zone = zone;
        }
    }

    fn on_zwlr_layer_surface_v1_set_exclusive_edge(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        edge: u32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.exclusive_edge = edge;
        }
    }

    fn on_zwlr_layer_surface_v1_set_margin(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        t: i32,
        r: i32,
        b: i32,
        l: i32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.margin = [t, r, b, l];
        }
    }

    fn on_zwlr_layer_surface_v1_set_keyboard_interactivity(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        mode: u32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.keyboard_interactivity = mode;
        }
    }

    fn on_zwlr_layer_surface_v1_set_layer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        layer: u32,
    ) {
        if let Some(&sid) = self.data.layer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut ls) = sf.layer_state
        {
            ls.layer = LayerLevel::from_wl(layer);
        }
    }

    fn on_zwlr_layer_surface_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.layer_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            let key = WindowKey::from_parts(cid, sid);
            sf.layer_state = None;
            sf.fifo_barrier_active = false;
            sf.fifo_set_at = None;
            sf.commit_queue.clear();
            sf.synchronized_cached_commits.clear();
            sf.attached_buffer = None;
            sf.pending_buffer = None;
            let _ = sf
                .commit_machine
                .transition(SurfaceCommitEvent::NullBufferCommitted, &SyncobjGuard(true));
            if sf.mapped {
                sf.mapped = false;
                self.shared
                    .pending_events
                    .push(CompositorWaylandEvent::LayerUnmapped(key));
            }
        }
    }

    fn on_wl_compositor_create_surface(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.surfaces.insert(
            id,
            SurfaceState {
                buffer_scale: 1,
                ..Default::default()
            },
        );
    }

    fn on_wl_compositor_create_region(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.regions.insert(id, Vec::new());
    }

    fn on_wl_region_add(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if w > 0
            && h > 0
            && let Some(r) = self.data.regions.get_mut(&oid)
        {
            r.push([x, y, w, h]);
        }
    }

    fn on_wl_region_subtract(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if let Some(r) = self.data.regions.get_mut(&oid) {
            r.retain(|&[rx, ry, rw, rh]| {
                !(rx >= x && ry >= y && rx + rw <= x + w && ry + rh <= y + h)
            });
        }
    }

    fn on_wl_region_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.regions.remove(&oid);
    }

    fn on_wl_surface_set_buffer_scale(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        scale: i32,
    ) {
        if let Some(sf) = self.data.surfaces.get_mut(&oid) {
            sf.buffer_scale = scale.max(1);
        }
    }

    fn on_wl_surface_damage(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if w > 0
            && h > 0
            && let Some(sf) = self.data.surfaces.get_mut(&oid)
        {
            sf.pending_damage.push([x, y, w, h]);
        }
    }

    fn on_wl_surface_damage_buffer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if w > 0
            && h > 0
            && let Some(sf) = self.data.surfaces.get_mut(&oid)
        {
            sf.pending_damage.push([x, y, w, h]);
        }
    }

    fn on_wl_surface_set_input_region(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        region: Option<u32>,
    ) {
        let resolved = region.map(|rid| self.data.regions.get(&rid).cloned().unwrap_or_default());
        if let Some(sf) = self.data.surfaces.get_mut(&oid) {
            sf.pending_input_region = Some(resolved);
        }
    }

    fn on_wl_surface_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        unmap_child_popups(cid, &mut self.data.surfaces, oid, self.shared);
        let key = WindowKey::from_parts(cid, oid);
        self.shared.window_cursor_hidden.remove(&key);
        self.shared.user_activated.remove(&key);
        self.shared.pending_locks.remove(&key);
        self.data.toplevel_to_surface.retain(|_, &mut s| s != oid);
        self.data
            .xdg_surface_to_surface
            .retain(|_, &mut s| s != oid);
        self.data.popup_to_surface.retain(|_, &mut s| s != oid);
        self.data.layer_to_surface.retain(|_, &mut s| s != oid);
        if self.shared.focused_kbd == Some(key) {
            self.shared.focused_kbd = None;
        }
        if self.shared.focused_ptr == Some(key) {
            self.shared.focused_ptr = None;
            self.shared.pointer_constraint = PointerConstraintState::None;
            self.shared.sync_cursor_visibility();
        }
        if self.shared.active_cursor_surface == Some(key) {
            self.shared.active_cursor_surface = None;
            self.shared.sync_cursor_visibility();
        }
        if let Some(mut sf) = self.data.surfaces.remove(&oid) {
            let _ = sf
                .commit_machine
                .transition(SurfaceCommitEvent::SurfaceDestroyed, &SyncobjGuard(true));
            self.shared.positions.remove(&key);
            for fb in sf.presentation_feedbacks.drain(..) {
                self.shared.discarded_feedbacks.push((cid, fb));
            }
            if let Some(rel) = sf.active_release_point.take() {
                self.shared.active_release_points.push(rel);
            }
            if sf.mapped {
                self.shared.pending_events.push(match sf.role {
                    SurfaceRole::Popup => CompositorWaylandEvent::PopupUnmapped(key),
                    SurfaceRole::Subsurface => CompositorWaylandEvent::SubsurfaceUnmapped(key),
                    SurfaceRole::Layer => CompositorWaylandEvent::LayerUnmapped(key),
                    _ => CompositorWaylandEvent::WindowUnmapped(key),
                });
            }
        }
    }

    fn on_wl_surface_attach(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        buf: Option<u32>,
        _: i32,
        _: i32,
    ) {
        if let Some(sf) = self.data.surfaces.get_mut(&oid) {
            sf.pending_buffer = Some(buf);
        }
    }

    fn on_wl_surface_frame(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        cb: u32,
    ) {
        if let Some(sf) = self.data.surfaces.get_mut(&oid) {
            sf.frame_callbacks.push(cb);
        }
    }

    fn on_wl_surface_commit(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        let out_id = t.outputs.first().map(|o| o.id);
        let synced = is_effectively_synced(&self.data.surfaces, oid);
        let Some(sf) = self.data.surfaces.get_mut(&oid) else {
            return;
        };
        let commit = PendingCommit {
            attached_buffer: sf.pending_buffer.take(),
            window_geometry: sf.pending_geometry.take(),
            viewport_source: sf.pending_viewport_source.take(),
            viewport_destination: sf.pending_viewport_destination.take(),
            input_region: sf.pending_input_region.take(),
            damage: std::mem::take(&mut sf.pending_damage),
            frame_callbacks: std::mem::take(&mut sf.frame_callbacks),
            presentation_feedbacks: std::mem::take(&mut sf.presentation_feedbacks),
            acquire_point: sf.pending_acquire_point.take(),
            release_point: sf.pending_release_point.take(),
            set_fifo_barrier: std::mem::take(&mut sf.pending_set_fifo_barrier),
            wait_fifo_barrier: std::mem::take(&mut sf.pending_wait_fifo_barrier),
            target_presentation_time: sf.pending_target_time.take(),
        };
        if synced {
            let _ = sf
                .commit_machine
                .transition(SurfaceCommitEvent::AttachSynchronized, &SyncobjGuard(false));
            sf.synchronized_cached_commits.push_back(commit);
            return;
        }
        let unsignaled = commit
            .acquire_point
            .as_ref()
            .is_some_and(|p| !p.is_signaled());
        if sf.commit_machine.is_deferred(SurfaceCommitEvent::Commit)
            || !sf.commit_queue.is_empty()
            || (commit.wait_fifo_barrier && sf.fifo_barrier_active)
            || commit
                .target_presentation_time
                .is_some_and(|ts| Instant::now() < ts)
            || unsignaled
        {
            if unsignaled
                && let Some(ref acq) = commit.acquire_point
                && let Ok(efd) = acq.register_eventfd()
            {
                let _ = sf
                    .commit_machine
                    .transition(SurfaceCommitEvent::AcquireFencePending, &SyncobjGuard(true));
                self.shared
                    .pending_syncobj_waits
                    .push((WindowKey::from_parts(cid, oid), efd));
            }
            sf.commit_queue.push_back(commit);
        } else {
            apply_commit_tree(cid, oid, commit, self.data, self.shared, c, out_id);
        }
    }

    fn on_wl_subcompositor_get_subsurface(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
        parent: u32,
    ) {
        self.data.subsurface_to_surface.insert(id, sid);
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            sf.role = SurfaceRole::Subsurface;
            sf.subsurface = Some(SubsurfaceState {
                parent_surface_id: parent,
                position: [0, 0],
                pending_position: None,
                synchronized: true,
            });
        }
    }

    fn on_wl_subsurface_set_position(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
    ) {
        if let Some(&sid) = self.data.subsurface_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut s) = sf.subsurface
        {
            s.pending_position = Some([x, y]);
        }
    }

    fn on_wl_subsurface_set_sync(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.subsurface_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut s) = sf.subsurface
        {
            s.synchronized = true;
            let _ = sf
                .commit_machine
                .transition(SurfaceCommitEvent::AttachSynchronized, &SyncobjGuard(false));
        }
    }

    fn on_wl_subsurface_set_desync(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        let Some(&sid) = self.data.subsurface_to_surface.get(&oid) else {
            return;
        };
        if let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut s) = sf.subsurface
        {
            s.synchronized = false;
        }
        let no_sync = !is_effectively_synced(&self.data.surfaces, sid);
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            let _ = sf.commit_machine.transition(
                SurfaceCommitEvent::SwitchDesynchronized,
                &SyncobjGuard(no_sync),
            );
        }
        if no_sync {
            let out = t.outputs.first().map(|o| o.id);
            let cached: Vec<_> = self
                .data
                .surfaces
                .get_mut(&sid)
                .map(|sf| sf.synchronized_cached_commits.drain(..).collect())
                .unwrap_or_default();
            for cm in cached {
                apply_commit_tree(cid, sid, cm, self.data, self.shared, c, out);
            }
        }
    }

    fn on_wl_subsurface_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.subsurface_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.subsurface = None;
            sf.synchronized_cached_commits.clear();
            if sf.mapped {
                sf.mapped = false;
                self.shared
                    .pending_events
                    .push(CompositorWaylandEvent::SubsurfaceUnmapped(
                        WindowKey::from_parts(cid, sid),
                    ));
            }
        }
    }

    fn on_wl_shm_create_pool(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        fd: OwnedFd,
        size: i32,
    ) {
        self.data.buffer_gens.remove(&id);
        self.data.buffers.insert(
            id,
            BufferData::ShmPool {
                file_descriptor: Arc::new(fd),
                size,
            },
        );
    }

    fn on_wl_shm_pool_create_buffer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        id: u32,
        off: i32,
        w: i32,
        h: i32,
        stride: i32,
        fmt: u32,
    ) {
        if let Some(BufferData::ShmPool {
            file_descriptor, ..
        }) = self.data.buffers.get(&oid)
        {
            let fd_clone = Arc::clone(file_descriptor);
            self.data.alloc_buffer_gen(id);
            self.data.buffers.insert(
                id,
                BufferData::Shm {
                    file_descriptor: fd_clone,
                    offset: off,
                    width: w,
                    height: h,
                    stride,
                    format: fmt,
                },
            );
        }
    }

    fn on_wl_shm_pool_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if matches!(
            self.data.buffers.get(&oid),
            Some(BufferData::ShmPool { .. })
        ) {
            self.data.buffers.remove(&oid);
        }
    }

    fn on_wl_buffer_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        let buffer_gen = self.data.buffer_gens.remove(&oid).unwrap_or(0);
        self.data.buffers.remove(&oid);
        self.shared
            .pending_events
            .push(CompositorWaylandEvent::BufferDestroyed {
                client_id: cid,
                buffer_id: oid,
                buffer_gen,
            });
    }

    fn on_wl_seat_get_keyboard(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        ver: u32,
        id: u32,
    ) {
        if let Some((file, len)) = self.shared.ensure_keymap() {
            c.send_wl_keyboard_keymap(id, 1, file.as_fd(), len);
        }
        if ver >= 4 {
            c.send_wl_keyboard_repeat_info(id, 30, 350);
        }
        if let Some(f) = self.shared.focused_kbd
            && f.parts().0 == cid
            && self.data.surfaces.contains_key(&f.parts().1)
        {
            let serial = self.shared.next_serial();
            let m = self.shared.mods;
            c.send_wl_keyboard_enter(id, serial, f.parts().1, &[]);
            c.send_wl_keyboard_modifiers(id, serial, m.depressed, m.latched, m.locked, m.group);
        }
    }

    fn on_wl_pointer_set_cursor(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        _: u32,
        surf: Option<u32>,
        _: i32,
        _: i32,
    ) {
        let focused = self.shared.focused_ptr.filter(|k| k.parts().0 == cid);
        if let Some(sid) = surf {
            let has_null_attached = self
                .data
                .surfaces
                .get(&sid)
                .is_some_and(|sf| sf.mapped && sf.attached_buffer.is_none());
            if let Some(sf) = self.data.surfaces.get_mut(&sid) {
                sf.role = SurfaceRole::Cursor;
            }
            if let Some(key) = focused {
                self.shared.active_cursor_surface = Some(WindowKey::from_parts(cid, sid));
                self.set_window_cursor_hidden(key, has_null_attached);
            }
        } else if let Some(key) = focused {
            self.shared.active_cursor_surface = None;
            self.set_window_cursor_hidden(key, true);
        }
    }

    fn on_wp_cursor_shape_device_v1_set_shape(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
    ) {
        if let Some(key) = self.shared.focused_ptr.filter(|k| k.parts().0 == cid) {
            self.shared.active_cursor_surface = None;
            self.set_window_cursor_hidden(key, false);
        }
    }

    fn on_xdg_wm_base_create_positioner(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.positioners.insert(id, PositionerState::default());
    }

    fn on_xdg_positioner_set_size(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        w: i32,
        h: i32,
    ) {
        if let Some(p) = self.data.positioners.get_mut(&oid) {
            p.width = w;
            p.height = h;
        }
    }

    fn on_xdg_positioner_set_anchor_rect(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if let Some(p) = self.data.positioners.get_mut(&oid) {
            p.anchor_rect = [x, y, w, h];
        }
    }

    fn on_xdg_positioner_set_anchor(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        a: u32,
    ) {
        if let Some(p) = self.data.positioners.get_mut(&oid) {
            p.anchor = a;
        }
    }

    fn on_xdg_positioner_set_gravity(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        g: u32,
    ) {
        if let Some(p) = self.data.positioners.get_mut(&oid) {
            p.gravity = g;
        }
    }

    fn on_xdg_positioner_set_constraint_adjustment(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        adj: u32,
    ) {
        if let Some(p) = self.data.positioners.get_mut(&oid) {
            p.constraint = adj;
        }
    }

    fn on_xdg_positioner_set_offset(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
    ) {
        if let Some(p) = self.data.positioners.get_mut(&oid) {
            p.offset = [x, y];
        }
    }

    fn on_xdg_positioner_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.positioners.remove(&oid);
    }

    fn on_xdg_wm_base_get_xdg_surface(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
    ) {
        self.data.xdg_surface_to_surface.insert(id, sid);
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            sf.xdg_surface_id = Some(id);
        }
    }

    fn on_xdg_surface_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.xdg_surface_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && sf.xdg_surface_id == Some(oid)
        {
            sf.xdg_surface_id = None;
        }
    }

    fn on_xdg_surface_set_window_geometry(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if w > 0
            && h > 0
            && let Some(&sid) = self.data.xdg_surface_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_geometry = Some([x, y, w, h]);
        }
    }

    fn on_xdg_surface_get_toplevel(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        ver: u32,
        id: u32,
    ) {
        if let Some(&sid) = self.data.xdg_surface_to_surface.get(&oid) {
            self.data.toplevel_to_surface.insert(id, sid);
            if let Some(sf) = self.data.surfaces.get_mut(&sid) {
                sf.role = SurfaceRole::Toplevel;
                sf.toplevel_id = Some(id);
            }
        }
        let serial = self.shared.next_serial();
        if ver >= 5 {
            c.send_xdg_toplevel_wm_capabilities(id, &2u32.to_ne_bytes());
            c.send_xdg_toplevel_configure_bounds(
                id,
                self.shared.output.width,
                self.shared.output.height,
            );
        }
        c.send_xdg_toplevel_configure(id, 0, 0, &4u32.to_ne_bytes());
        c.send_xdg_surface_configure(oid, serial);
    }

    fn on_xdg_surface_get_popup(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        id: u32,
        parent: Option<u32>,
        pos_id: u32,
    ) {
        let Some(&sid) = self.data.xdg_surface_to_surface.get(&oid) else {
            return;
        };
        let parent_sid = parent
            .and_then(|p| self.data.xdg_surface_to_surface.get(&p).copied())
            .or_else(|| {
                self.shared
                    .focused_kbd
                    .filter(|k| k.parts().0 == cid)
                    .map(|k| k.parts().1)
            })
            .unwrap_or(sid);
        let ppos = self
            .shared
            .positions
            .get(&WindowKey::from_parts(cid, parent_sid))
            .copied()
            .unwrap_or([0, 0]);
        let rect = self
            .data
            .positioners
            .get(&pos_id)
            .copied()
            .map(|p| p.resolve(ppos, [self.shared.output.width, self.shared.output.height]))
            .unwrap_or([0, 0, 300, 200]);
        self.shared.positions.insert(
            WindowKey::from_parts(cid, sid),
            [ppos[0] + rect[0], ppos[1] + rect[1]],
        );
        self.data.popup_to_surface.insert(id, sid);
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            sf.role = SurfaceRole::Popup;
            sf.popup = Some(PopupState {
                xdg_popup_id: id,
                parent_surface_id: parent_sid,
                rectangle: rect,
                grabbed: false,
            });
        }
        let serial = self.shared.next_serial();
        c.send_xdg_popup_configure(id, rect[0], rect[1], rect[2], rect[3]);
        c.send_xdg_surface_configure(oid, serial);
    }

    fn on_xdg_popup_grab(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        _: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.popup_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
            && let Some(ref mut p) = sf.popup
        {
            p.grabbed = true;
        }
    }

    fn on_xdg_popup_reposition(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        pos_id: u32,
        token: u32,
    ) {
        let Some(&sid) = self.data.popup_to_surface.get(&oid) else {
            return;
        };
        let Some(sf) = self.data.surfaces.get_mut(&sid) else {
            return;
        };
        let Some(ref mut p) = sf.popup else { return };
        let ppos = self
            .shared
            .positions
            .get(&WindowKey::from_parts(cid, p.parent_surface_id))
            .copied()
            .unwrap_or([0, 0]);
        let rect = self
            .data
            .positioners
            .get(&pos_id)
            .copied()
            .map(|pos| pos.resolve(ppos, [self.shared.output.width, self.shared.output.height]))
            .unwrap_or(p.rectangle);
        p.rectangle = rect;
        self.shared.positions.insert(
            WindowKey::from_parts(cid, sid),
            [ppos[0] + rect[0], ppos[1] + rect[1]],
        );
        c.send_xdg_popup_repositioned(oid, token);
        c.send_xdg_popup_configure(oid, rect[0], rect[1], rect[2], rect[3]);
        if let Some(xdg) = sf.xdg_surface_id
            && matches!(t.objects.get(&xdg), Some(&(ObjectKind::XdgSurface, _)))
        {
            c.send_xdg_surface_configure(xdg, self.shared.next_serial());
        }
    }

    fn on_xdg_popup_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.popup_to_surface.remove(&oid) {
            unmap_child_popups(cid, &mut self.data.surfaces, sid, self.shared);
            if let Some(sf) = self.data.surfaces.get_mut(&sid) {
                sf.popup = None;
                if sf.mapped {
                    sf.mapped = false;
                    self.shared
                        .pending_events
                        .push(CompositorWaylandEvent::PopupUnmapped(
                            WindowKey::from_parts(cid, sid),
                        ));
                }
            }
        }
    }

    fn on_xdg_toplevel_move(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        _: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.toplevel_to_surface.get(&oid) {
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::ToplevelMoveRequested(
                    WindowKey::from_parts(cid, sid),
                ));
        }
    }

    fn on_xdg_toplevel_resize(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        _: u32,
        _: u32,
        edges: u32,
    ) {
        if let Some(&sid) = self.data.toplevel_to_surface.get(&oid) {
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::ToplevelResizeRequested {
                    key: WindowKey::from_parts(cid, sid),
                    edges,
                });
        }
    }

    fn on_xdg_toplevel_set_parent(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        parent: Option<u32>,
    ) {
        let Some(&sid) = self.data.toplevel_to_surface.get(&oid) else {
            return;
        };
        let psid = parent.and_then(|p| self.data.toplevel_to_surface.get(&p).copied());
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            sf.parent_toplevel_surface = psid;
        }
        self.shared
            .pending_events
            .push(CompositorWaylandEvent::WindowParentChanged {
                key: WindowKey::from_parts(cid, sid),
                parent: psid.map(|id| WindowKey::from_parts(cid, id)),
            });
    }

    fn on_xdg_toplevel_set_title(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        title: &str,
    ) {
        if let Some(&sid) = self.data.toplevel_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.title = Some(title.to_string());
            let key = WindowKey::from_parts(cid, sid);
            if let Some(s) = self.shared.toplevels.get_mut(&key) {
                s.title = title.to_string();
                self.shared.pending_toplevel_updates.push(key);
            }
        }
    }

    fn on_xdg_toplevel_set_app_id(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        app: &str,
    ) {
        if let Some(&sid) = self.data.toplevel_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.app_id = Some(app.to_string());
            let key = WindowKey::from_parts(cid, sid);
            if let Some(s) = self.shared.toplevels.get_mut(&key) {
                s.app_id = app.to_string();
                self.shared.pending_toplevel_updates.push(key);
            }
        }
    }

    fn on_xdg_toplevel_set_maximized(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.toplevel_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get(&sid)
            && let Some(xdg) = sf.xdg_surface_id
            && matches!(t.objects.get(&xdg), Some(&(ObjectKind::XdgSurface, _)))
        {
            let mut st = vec![1u32.to_ne_bytes()];
            if self.shared.focused_kbd == Some(WindowKey::from_parts(cid, sid)) {
                st.push(4u32.to_ne_bytes());
            }
            let flat: Vec<u8> = st.into_iter().flatten().collect();
            c.send_xdg_toplevel_configure(
                oid,
                self.shared.output.width,
                self.shared.output.height,
                &flat,
            );
            c.send_xdg_surface_configure(xdg, self.shared.next_serial());
        }
    }

    fn on_xdg_toplevel_unset_maximized(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.toplevel_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get(&sid)
            && let Some(xdg) = sf.xdg_surface_id
            && matches!(t.objects.get(&xdg), Some(&(ObjectKind::XdgSurface, _)))
        {
            let st: Vec<u8> = if self.shared.focused_kbd == Some(WindowKey::from_parts(cid, sid)) {
                4u32.to_ne_bytes().to_vec()
            } else {
                Vec::new()
            };
            c.send_xdg_toplevel_configure(oid, 0, 0, &st);
            c.send_xdg_surface_configure(xdg, self.shared.next_serial());
        }
    }

    fn on_xdg_toplevel_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.toplevel_to_surface.remove(&oid) {
            unmap_child_popups(cid, &mut self.data.surfaces, sid, self.shared);
            let key = WindowKey::from_parts(cid, sid);
            if self.shared.focused_kbd == Some(key) {
                self.shared.focused_kbd = None;
            }
            if let Some(sf) = self.data.surfaces.get_mut(&sid) {
                // CRITICAL: clear `toplevel_id` so multiplexed clients like `xwayland-satellite`
                // never receive `xdg_toplevel::configure` / `close` on a destroyed or reused ID.
                if sf.toplevel_id == Some(oid) {
                    sf.toplevel_id = None;
                }
                if sf.mapped {
                    sf.mapped = false;
                    self.shared
                        .pending_events
                        .push(CompositorWaylandEvent::WindowUnmapped(key));
                }
            }
        }
    }

    fn on_zxdg_decoration_manager_v1_get_toplevel_decoration(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        top: u32,
    ) {
        c.send_zxdg_toplevel_decoration_v1_configure(id, 2);
        if let Some(&sid) = self.data.toplevel_to_surface.get(&top)
            && let Some(sf) = self.data.surfaces.get(&sid)
            && let Some(xdg) = sf.xdg_surface_id
            && matches!(t.objects.get(&xdg), Some(&(ObjectKind::XdgSurface, _)))
        {
            c.send_xdg_surface_configure(xdg, self.shared.next_serial());
        }
    }

    fn on_zxdg_toplevel_decoration_v1_set_mode(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        _: u32,
    ) {
        c.send_zxdg_toplevel_decoration_v1_configure(oid, 2);
    }

    fn on_zxdg_toplevel_decoration_v1_unset_mode(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        c.send_zxdg_toplevel_decoration_v1_configure(oid, 2);
    }

    fn on_org_kde_kwin_server_decoration_manager_create(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        c.send_org_kde_kwin_server_decoration_mode(id, 2);
    }

    fn on_zxdg_exporter_v2_export_toplevel(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
    ) {
        let h = format!("noir-{cid}-{sid}-{}", self.shared.next_serial());
        self.shared
            .exported
            .insert(h.clone(), WindowKey::from_parts(cid, sid));
        self.data.exported_handles.insert(id, h.clone());
        c.send_zxdg_exported_v2_handle(id, &h);
    }

    fn on_zxdg_exported_v2_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(h) = self.data.exported_handles.remove(&oid) {
            self.shared.exported.remove(&h);
        }
    }

    fn on_zxdg_importer_v2_import_toplevel(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        h: &str,
    ) {
        if let Some(&k) = self.shared.exported.get(h) {
            self.data.imported_to_window.insert(id, k.0);
        } else {
            c.send_zxdg_imported_v2_destroyed(id);
        }
    }

    fn on_zxdg_imported_v2_set_parent_of(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        sid: u32,
    ) {
        if let Some(&p) = self.data.imported_to_window.get(&oid) {
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::WindowParentChanged {
                    key: WindowKey::from_parts(cid, sid),
                    parent: Some(WindowKey(p)),
                });
        }
    }

    fn on_wp_viewporter_get_viewport(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
    ) {
        self.data.viewport_to_surface.insert(id, sid);
    }

    fn on_wp_viewport_set_source(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if let Some(&sid) = self.data.viewport_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_viewport_source = if x == -256 && y == -256 && w == -256 && h == -256 {
                Some(None)
            } else {
                Some(Some([
                    x as f32 / 256.0,
                    y as f32 / 256.0,
                    w as f32 / 256.0,
                    h as f32 / 256.0,
                ]))
            };
        }
    }

    fn on_wp_viewport_set_destination(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        w: i32,
        h: i32,
    ) {
        if let Some(&sid) = self.data.viewport_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            if w == -1 && h == -1 {
                sf.pending_viewport_destination = Some(None);
            } else if w > 0 && h > 0 {
                sf.pending_viewport_destination = Some(Some([w, h]));
            }
        }
    }

    fn on_wp_viewport_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.viewport_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_viewport_source = Some(None);
            sf.pending_viewport_destination = Some(None);
        }
    }

    fn on_zxdg_output_manager_v1_get_xdg_output(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        _: u32,
        ver: u32,
        id: u32,
        output_id: u32,
    ) {
        let o = &self.shared.output;
        c.send_zxdg_output_v1_logical_position(id, 0, 0);
        c.send_zxdg_output_v1_logical_size(id, o.width, o.height);
        if ver >= 2 {
            c.send_zxdg_output_v1_name(id, &o.name);
            c.send_zxdg_output_v1_description(id, &o.description);
        }
        if ver < 3 {
            c.send_zxdg_output_v1_done(id);
        } else if t
            .objects
            .get(&output_id)
            .is_some_and(|&(kind, out_ver)| kind == ObjectKind::WlOutput && out_ver >= 2)
        {
            c.send_wl_output_done(output_id);
        } else {
            c.send_zxdg_output_v1_done(id);
        }
    }

    fn on_wp_fractional_scale_manager_v1_get_fractional_scale(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        c.send_wp_fractional_scale_v1_preferred_scale(
            id,
            (self.shared.output.scale.max(1) * 120) as u32,
        );
    }

    fn on_zwlr_gamma_control_manager_v1_get_gamma_control(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        c.send_zwlr_gamma_control_v1_gamma_size(id, 256);
    }

    fn on_zwp_pointer_constraints_v1_lock_pointer(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
        _: u32,
        _: Option<u32>,
        _: u32,
    ) {
        let key = WindowKey::from_parts(cid, sid);
        let focused = self.shared.focused_ptr == Some(key);
        let activated = self.shared.user_activated.contains(&key);
        let active = focused && activated;
        self.data.locked_pointers.insert(id, (sid, active));
        if active {
            self.shared.pointer_constraint = PointerConstraintState::Locked(key);
            c.send_zwp_locked_pointer_v1_locked(id);
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::PointerConstraintChanged(
                    PointerConstraintState::Locked(key),
                ));
        } else if focused {
            self.shared.pending_locks.insert(key);
        }
    }

    fn on_zwp_locked_pointer_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some((sid, was_active)) = self.data.locked_pointers.remove(&oid) {
            let key = WindowKey::from_parts(cid, sid);
            self.shared.pending_locks.remove(&key);
            if was_active {
                self.shared.pointer_constraint = PointerConstraintState::None;
                self.shared
                    .pending_events
                    .push(CompositorWaylandEvent::PointerConstraintChanged(
                        PointerConstraintState::None,
                    ));
                self.shared
                    .pending_events
                    .push(CompositorWaylandEvent::CursorVisibilityChanged(
                        !self.shared.cursor_hidden,
                    ));
            }
        }
    }

    fn on_zwp_pointer_constraints_v1_confine_pointer(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
        _: u32,
        _: Option<u32>,
        _: u32,
    ) {
        let key = WindowKey::from_parts(cid, sid);
        let active = self.shared.focused_ptr == Some(key);
        self.data.confined_pointers.insert(id, (sid, active));
        if active {
            self.shared.pointer_constraint = PointerConstraintState::Confined(key);
            c.send_zwp_confined_pointer_v1_confined(id);
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::PointerConstraintChanged(
                    PointerConstraintState::Confined(key),
                ));
        }
    }

    fn on_zwp_confined_pointer_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some((_, true)) = self.data.confined_pointers.remove(&oid) {
            self.shared.pointer_constraint = PointerConstraintState::None;
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::PointerConstraintChanged(
                    PointerConstraintState::None,
                ));
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::CursorVisibilityChanged(
                    !self.shared.cursor_hidden,
                ));
        }
    }

    fn on_zwp_keyboard_shortcuts_inhibit_manager_v1_inhibit_shortcuts(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
        _: u32,
    ) {
        let active = self.shared.focused_kbd == Some(WindowKey::from_parts(cid, sid));
        self.data.shortcut_inhibitors.insert(id, (sid, active));
        if active {
            self.shared.shortcuts_inhibited = true;
            c.send_zwp_keyboard_shortcuts_inhibitor_v1_active(id);
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::ShortcutsInhibitedChanged(true));
        }
    }

    fn on_zwp_keyboard_shortcuts_inhibitor_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some((_, true)) = self.data.shortcut_inhibitors.remove(&oid) {
            self.shared.shortcuts_inhibited = false;
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::ShortcutsInhibitedChanged(false));
        }
    }

    fn on_wp_presentation_feedback(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        sid: u32,
        cb: u32,
    ) {
        if let Some(sf) = self.data.surfaces.get_mut(&sid) {
            sf.presentation_feedbacks.push(cb);
        }
    }

    fn on_wp_linux_drm_syncobj_manager_v1_import_timeline(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        fd: OwnedFd,
    ) {
        if let Some(ref dev) = self.shared.drm_dev
            && let Ok(tl) = SyncobjTimeline::from_fd(dev.clone(), fd)
        {
            self.data.syncobj_timelines.insert(id, tl);
        }
    }

    fn on_wp_linux_drm_syncobj_timeline_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.syncobj_timelines.remove(&oid);
    }

    fn on_wp_linux_drm_syncobj_manager_v1_get_surface(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
    ) {
        self.data.syncobj_surface_to_surface.insert(id, sid);
    }

    fn on_wp_linux_drm_syncobj_surface_v1_set_acquire_point(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        tl_id: u32,
        hi: u32,
        lo: u32,
    ) {
        if let (Some(&sid), Some(tl)) = (
            self.data.syncobj_surface_to_surface.get(&oid),
            self.data.syncobj_timelines.get(&tl_id),
        ) && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_acquire_point = Some(SyncobjPoint {
                timeline: tl.clone(),
                point: (u64::from(hi) << 32) | u64::from(lo),
            });
        }
    }

    fn on_wp_linux_drm_syncobj_surface_v1_set_release_point(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        tl_id: u32,
        hi: u32,
        lo: u32,
    ) {
        if let (Some(&sid), Some(tl)) = (
            self.data.syncobj_surface_to_surface.get(&oid),
            self.data.syncobj_timelines.get(&tl_id),
        ) && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_release_point = Some(SyncobjPoint {
                timeline: tl.clone(),
                point: (u64::from(hi) << 32) | u64::from(lo),
            });
        }
    }

    fn on_wp_linux_drm_syncobj_surface_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.syncobj_surface_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_acquire_point = None;
            sf.pending_release_point = None;
        }
    }

    fn on_wp_fifo_manager_v1_get_fifo(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
    ) {
        self.data.fifo_to_surface.insert(id, sid);
    }

    fn on_wp_fifo_v1_set_barrier(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.fifo_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_set_fifo_barrier = true;
        }
    }

    fn on_wp_fifo_v1_wait_barrier(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(&sid) = self.data.fifo_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_wait_fifo_barrier = true;
        }
    }

    fn on_wp_fifo_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.fifo_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_set_fifo_barrier = false;
            sf.pending_wait_fifo_barrier = false;
            sf.fifo_barrier_active = false;
            sf.fifo_set_at = None;
        }
    }

    fn on_wp_commit_timing_manager_v1_get_timer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        sid: u32,
    ) {
        self.data.timer_to_surface.insert(id, sid);
    }

    fn on_wp_commit_timer_v1_set_timestamp(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        hi: u32,
        lo: u32,
        ns: u32,
    ) {
        if let Some(&sid) = self.data.timer_to_surface.get(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            let target = ((u64::from(hi) << 32) | u64::from(lo))
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::from(ns));
            let now_ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
            let now_ns = (now_ts.tv_sec.max(0) as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(now_ts.tv_nsec.max(0) as u64);
            sf.pending_target_time =
                Some(Instant::now() + Duration::from_nanos(target.saturating_sub(now_ns)));
        }
    }

    fn on_wp_commit_timer_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(sid) = self.data.timer_to_surface.remove(&oid)
            && let Some(sf) = self.data.surfaces.get_mut(&sid)
        {
            sf.pending_target_time = None;
        }
    }

    fn on_zwlr_screencopy_manager_v1_capture_output(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        ver: u32,
        frame: u32,
        _: i32,
        _: u32,
    ) {
        let (w, h) = (
            self.shared.output.width.max(1) as u32,
            self.shared.output.height.max(1) as u32,
        );
        self.shared.screencopy_regions.insert((cid, frame), None);
        c.send_zwlr_screencopy_frame_v1_buffer(frame, WL_SHM_FORMAT_XRGB8888, w, h, w * 4);
        if ver >= 3 {
            c.send_zwlr_screencopy_frame_v1_buffer_done(frame);
        }
    }

    fn on_zwlr_screencopy_manager_v1_capture_output_region(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        ver: u32,
        frame: u32,
        _: i32,
        _: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        self.shared
            .screencopy_regions
            .insert((cid, frame), Some([x, y, w, h]));
        c.send_zwlr_screencopy_frame_v1_buffer(
            frame,
            WL_SHM_FORMAT_XRGB8888,
            w.max(1) as u32,
            h.max(1) as u32,
            w.max(1) as u32 * 4,
        );
        if ver >= 3 {
            c.send_zwlr_screencopy_frame_v1_buffer_done(frame);
        }
    }

    fn on_zwlr_screencopy_frame_v1_copy(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        buf: u32,
    ) {
        self.queue_screencopy(c, t, cid, oid, buf);
    }

    fn on_zwlr_screencopy_frame_v1_copy_with_flags(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        buf: u32,
        _: u32,
    ) {
        self.queue_screencopy(c, t, cid, oid, buf);
    }

    fn on_zwlr_screencopy_frame_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        self.shared.screencopy_regions.remove(&(cid, oid));
    }

    fn on_zwp_linux_dmabuf_v1_create_params(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.dmabuf_parameters.insert(id, Vec::new());
    }

    fn on_zwp_linux_dmabuf_v1_get_default_feedback(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        send_dmabuf_feedback(c, id, &self.shared.dmabuf_mods);
    }

    fn on_zwp_linux_dmabuf_v1_get_surface_feedback(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        send_dmabuf_feedback(c, id, &self.shared.dmabuf_mods);
    }

    fn on_zwp_linux_buffer_params_v1_add(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        fd: OwnedFd,
        idx: u32,
        off: u32,
        stride: u32,
        hi: u32,
        lo: u32,
    ) {
        if let Some(ps) = self.data.dmabuf_parameters.get_mut(&oid) {
            ps.push(DmaBufPlane {
                file_descriptor: fd,
                plane_index: idx,
                offset: off,
                stride,
                modifier: (u64::from(hi) << 32) | u64::from(lo),
            });
        }
    }

    fn on_zwp_linux_buffer_params_v1_create(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        w: i32,
        h: i32,
        fmt: u32,
        _: u32,
    ) {
        let Some(planes) = self.data.dmabuf_parameters.remove(&oid) else {
            c.send_zwp_linux_buffer_params_v1_failed(oid);
            return;
        };
        let bid = t.allocate_server_id();
        t.insert_object(bid, ObjectKind::WlBuffer, 1);
        self.data.alloc_buffer_gen(bid);
        self.data.buffers.insert(
            bid,
            BufferData::DmaBuf {
                planes,
                width: w,
                height: h,
                format: fmt,
            },
        );
        c.send_zwp_linux_buffer_params_v1_created(oid, bid);
    }

    fn on_zwp_linux_buffer_params_v1_create_immed(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        bid: u32,
        w: i32,
        h: i32,
        fmt: u32,
        _: u32,
    ) {
        if let Some(planes) = self.data.dmabuf_parameters.remove(&oid) {
            self.data.alloc_buffer_gen(bid);
            self.data.buffers.insert(
                bid,
                BufferData::DmaBuf {
                    planes,
                    width: w,
                    height: h,
                    format: fmt,
                },
            );
        }
    }

    fn on_wl_data_device_manager_get_data_device(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        if self.shared.focused_kbd.is_some_and(|k| k.parts().0 == cid)
            && self.shared.clipboard.is_some()
        {
            push_selection_for_device::<WaylandDataProtocol>(
                c,
                t,
                self.data,
                id,
                self.shared.clipboard.as_ref(),
                false,
            );
        }
    }

    fn on_wl_data_device_manager_create_data_source(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.data_sources.insert(id, Vec::new());
    }

    fn on_wl_data_source_offer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
    ) {
        if let Some(l) = self.data.data_sources.get_mut(&oid) {
            l.push(m.to_string());
        }
    }

    fn on_wl_data_source_set_actions(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        dnd_actions: u32,
    ) {
        self.data.data_source_actions.insert(oid, dnd_actions);
    }

    fn on_wl_data_source_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_sources.remove(&oid);
        self.data.data_source_actions.remove(&oid);
        if self
            .shared
            .drag_session
            .as_ref()
            .is_some_and(|d| d.source_client_id == cid && d.source_id == Some(oid))
        {
            self.shared.drag_session = None;
        }
    }

    fn on_wl_data_device_start_drag(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        source: Option<u32>,
        origin: u32,
        icon: Option<u32>,
        _serial: u32,
    ) {
        if let Some(icon_sid) = icon
            && let Some(sf) = self.data.surfaces.get_mut(&icon_sid)
        {
            sf.role = SurfaceRole::DndIcon;
        }
        // Per Wayland spec, send `wl_pointer::leave` to origin when DnD starts so Electron/Discord
        // switch cleanly from pointer-grab mode to drag-offer mode.
        let leave_serial = self.shared.next_serial();
        for ptr in &t.pointers {
            if matches!(t.objects.get(&origin), Some(&(ObjectKind::WlSurface, _))) {
                c.send_wl_pointer_leave(ptr.id, leave_serial, origin);
                if ptr.version >= 5 {
                    c.send_wl_pointer_frame(ptr.id);
                }
            }
        }
        let mime_types = source
            .and_then(|sid| self.data.data_sources.get(&sid).cloned())
            .unwrap_or_default();
        let source_actions = source
            .and_then(|sid| self.data.data_source_actions.get(&sid).copied())
            .unwrap_or(1 | 2);
        self.shared.drag_session = Some(DragSession {
            source_client_id: cid,
            source_id: source,
            origin_client_id: cid,
            origin_surface_id: origin,
            mime_types,
            source_actions,
            current_target_client: None,
            current_target_surface: None,
            accepted_mime: None,
            chosen_action: 0,
            active_offer_ids: Vec::new(),
        });
        self.shared
            .pending_events
            .push(CompositorWaylandEvent::ToplevelActivateRequested(
                WindowKey::from_parts(cid, origin),
            ));
        debug!(cid, ?source, "Started Wayland drag-and-drop session");
    }

    fn on_wl_data_device_set_selection(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        src: Option<u32>,
        _: u32,
    ) {
        self.set_selection(cid, src, SourceKind::WaylandData, false);
    }

    fn on_wl_data_offer_accept(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        _serial: u32,
        mime: Option<&str>,
    ) {
        if let Some(ref mut drag) = self.shared.drag_session
            && drag.active_offer_ids.contains(&(cid, oid))
        {
            drag.accepted_mime = mime.map(str::to_string);
            self.shared.pending_dnd_target.push((
                drag.source_client_id,
                drag.source_id,
                mime.map(str::to_string),
            ));
        }
    }

    fn on_wl_data_offer_set_actions(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
        dnd_actions: u32,
        preferred_action: u32,
    ) {
        if let Some(ref mut drag) = self.shared.drag_session
            && drag.active_offer_ids.contains(&(cid, oid))
        {
            let chosen = negotiate_dnd_action(drag.source_actions, dnd_actions, preferred_action);
            drag.chosen_action = chosen;
            c.send_wl_data_offer_action(oid, chosen);
            self.shared
                .pending_dnd_action
                .push((drag.source_client_id, drag.source_id, chosen));
        }
    }

    fn on_wl_data_offer_finish(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some(ref drag) = self.shared.drag_session
            && drag.active_offer_ids.contains(&(cid, oid))
        {
            self.shared
                .pending_dnd_finish
                .push((drag.source_client_id, drag.source_id));
            self.shared.drag_session = None;
        }
    }

    fn on_wl_data_offer_receive(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
        fd: OwnedFd,
    ) {
        self.queue_receive(oid, m, fd, false);
    }

    fn on_wl_data_offer_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_offers.remove(&oid);
    }

    fn on_zwlr_data_control_manager_v1_create_data_source(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.data_sources.insert(id, Vec::new());
    }

    fn on_zwlr_data_control_manager_v1_get_data_device(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        if self.shared.clipboard.is_some() {
            push_selection_for_device::<WlrDataControlProtocol>(
                c,
                t,
                self.data,
                id,
                self.shared.clipboard.as_ref(),
                false,
            );
        }
        if self.shared.primary.is_some() {
            push_selection_for_device::<WlrDataControlProtocol>(
                c,
                t,
                self.data,
                id,
                self.shared.primary.as_ref(),
                true,
            );
        }
    }

    fn on_zwlr_data_control_source_v1_offer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
    ) {
        if let Some(l) = self.data.data_sources.get_mut(&oid) {
            l.push(m.to_string());
        }
    }

    fn on_zwlr_data_control_source_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_sources.remove(&oid);
    }

    fn on_zwlr_data_control_device_v1_set_selection(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        src: Option<u32>,
    ) {
        self.set_selection(cid, src, SourceKind::WlrDataControl, false);
    }

    fn on_zwlr_data_control_device_v1_set_primary_selection(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        src: Option<u32>,
    ) {
        self.set_selection(cid, src, SourceKind::WlrDataControl, true);
    }

    fn on_zwlr_data_control_offer_v1_receive(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
        fd: OwnedFd,
    ) {
        self.queue_receive(oid, m, fd, false);
    }

    fn on_zwlr_data_control_offer_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_offers.remove(&oid);
    }

    fn on_ext_data_control_manager_v1_create_data_source(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.data_sources.insert(id, Vec::new());
    }

    fn on_ext_data_control_manager_v1_get_data_device(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        if self.shared.clipboard.is_some() {
            push_selection_for_device::<ExtDataControlProtocol>(
                c,
                t,
                self.data,
                id,
                self.shared.clipboard.as_ref(),
                false,
            );
        }
        if self.shared.primary.is_some() {
            push_selection_for_device::<ExtDataControlProtocol>(
                c,
                t,
                self.data,
                id,
                self.shared.primary.as_ref(),
                true,
            );
        }
    }

    fn on_ext_data_control_source_v1_offer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
    ) {
        if let Some(l) = self.data.data_sources.get_mut(&oid) {
            l.push(m.to_string());
        }
    }

    fn on_ext_data_control_source_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_sources.remove(&oid);
    }

    fn on_ext_data_control_device_v1_set_selection(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        src: Option<u32>,
    ) {
        self.set_selection(cid, src, SourceKind::ExtDataControl, false);
    }

    fn on_ext_data_control_device_v1_set_primary_selection(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        src: Option<u32>,
    ) {
        self.set_selection(cid, src, SourceKind::ExtDataControl, true);
    }

    fn on_ext_data_control_offer_v1_receive(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
        fd: OwnedFd,
    ) {
        self.queue_receive(oid, m, fd, false);
    }

    fn on_ext_data_control_offer_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_offers.remove(&oid);
    }

    fn on_zwp_primary_selection_device_manager_v1_create_source(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        self.data.data_sources.insert(id, Vec::new());
    }

    fn on_zwp_primary_selection_device_manager_v1_get_device(
        &mut self,
        c: &mut ClientConnection,
        t: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        id: u32,
        _: u32,
    ) {
        if self.shared.focused_kbd.is_some_and(|k| k.parts().0 == cid)
            && self.shared.primary.is_some()
        {
            push_selection_for_device::<PrimarySelectionProtocol>(
                c,
                t,
                self.data,
                id,
                self.shared.primary.as_ref(),
                true,
            );
        }
    }

    fn on_zwp_primary_selection_source_v1_offer(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
    ) {
        if let Some(l) = self.data.data_sources.get_mut(&oid) {
            l.push(m.to_string());
        }
    }

    fn on_zwp_primary_selection_source_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.data_sources.remove(&oid);
    }

    fn on_zwp_primary_selection_device_v1_set_selection(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        src: Option<u32>,
        _: u32,
    ) {
        self.set_selection(cid, src, SourceKind::PrimarySelection, true);
    }

    fn on_zwp_primary_selection_offer_v1_receive(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        m: &str,
        fd: OwnedFd,
    ) {
        self.queue_receive(oid, m, fd, true);
    }

    fn on_zwp_primary_selection_offer_v1_destroy(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        self.data.primary_offers.remove(&oid);
    }

    fn on_zwlr_foreign_toplevel_handle_v1_activate(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
        _: u32,
    ) {
        if let Some((&k, _)) = self
            .data
            .wlr_foreign_toplevels
            .iter()
            .find(|&(_, &h)| h == oid)
        {
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::ToplevelActivateRequested(
                    WindowKey(k),
                ));
        }
    }

    fn on_zwlr_foreign_toplevel_handle_v1_close(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some((&k, _)) = self
            .data
            .wlr_foreign_toplevels
            .iter()
            .find(|&(_, &h)| h == oid)
        {
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::ToplevelCloseRequested(WindowKey(k)));
        }
    }

    fn on_ext_workspace_handle_v1_activate(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        oid: u32,
        _: u32,
    ) {
        if let Some((&ws, _)) = self.data.ext_workspaces.iter().find(|&(_, &h)| h == oid) {
            self.shared
                .pending_events
                .push(CompositorWaylandEvent::WorkspaceSwitchRequested(ws));
        }
    }

    fn on_xdg_activation_v1_get_activation_token(
        &mut self,
        c: &mut ClientConnection,
        _: &mut ObjectTable,
        _: u32,
        _: u32,
        _: u32,
        id: u32,
    ) {
        c.send_xdg_activation_token_v1_done(id, &format!("noir-{}", self.shared.next_serial()));
    }

    fn on_xdg_activation_v1_activate(
        &mut self,
        _: &mut ClientConnection,
        _: &mut ObjectTable,
        cid: u32,
        _: u32,
        _: u32,
        _: &str,
        sid: u32,
    ) {
        self.shared
            .pending_events
            .push(CompositorWaylandEvent::ToplevelActivateRequested(
                WindowKey::from_parts(cid, sid),
            ));
    }
}
