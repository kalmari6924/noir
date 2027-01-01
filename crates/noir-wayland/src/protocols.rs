use super::generated::{BoundObject, ObjectKind, ObjectTable};
use super::server::ToplevelSummary;
use super::state::{ClientProtocolData, ClipboardOwner, GlobalClipboard, SourceKind};
use super::wire::ClientConnection;
use std::collections::HashMap;
use std::os::fd::BorrowedFd;

pub trait SelectionProtocol {
    const OFFER_KIND: ObjectKind;
    const OFFER_VERSION: u32;

    fn device_ids(table: &ObjectTable) -> Vec<u32>;
    fn offers_mut(data: &mut ClientProtocolData) -> &mut HashMap<u32, ClipboardOwner>;
    fn send_data_offer(conn: &mut ClientConnection, device_id: u32, offer_id: u32);
    fn send_offer_mime(conn: &mut ClientConnection, offer_id: u32, mime: &str);
    fn send_selection(
        conn: &mut ClientConnection,
        device_id: u32,
        offer_id: Option<u32>,
        is_primary: bool,
    );
}

pub struct WaylandDataProtocol;
impl SelectionProtocol for WaylandDataProtocol {
    const OFFER_KIND: ObjectKind = ObjectKind::WlDataOffer;
    const OFFER_VERSION: u32 = 3;
    fn device_ids(table: &ObjectTable) -> Vec<u32> {
        table.data_devices.iter().map(|e| e.id).collect()
    }
    fn offers_mut(data: &mut ClientProtocolData) -> &mut HashMap<u32, ClipboardOwner> {
        &mut data.data_offers
    }
    fn send_data_offer(c: &mut ClientConnection, d: u32, o: u32) {
        c.send_wl_data_device_data_offer(d, o);
    }
    fn send_offer_mime(c: &mut ClientConnection, o: u32, m: &str) {
        c.send_wl_data_offer_offer(o, m);
    }
    fn send_selection(c: &mut ClientConnection, d: u32, o: Option<u32>, _: bool) {
        c.send_wl_data_device_selection(d, o);
    }
}

pub struct WlrDataControlProtocol;
impl SelectionProtocol for WlrDataControlProtocol {
    const OFFER_KIND: ObjectKind = ObjectKind::ZwlrDataControlOfferV1;
    const OFFER_VERSION: u32 = 2;
    fn device_ids(table: &ObjectTable) -> Vec<u32> {
        table.data_control_devices.iter().map(|e| e.id).collect()
    }
    fn offers_mut(data: &mut ClientProtocolData) -> &mut HashMap<u32, ClipboardOwner> {
        &mut data.data_offers
    }
    fn send_data_offer(c: &mut ClientConnection, d: u32, o: u32) {
        c.send_zwlr_data_control_device_v1_data_offer(d, o);
    }
    fn send_offer_mime(c: &mut ClientConnection, o: u32, m: &str) {
        c.send_zwlr_data_control_offer_v1_offer(o, m);
    }
    fn send_selection(c: &mut ClientConnection, d: u32, o: Option<u32>, p: bool) {
        if p {
            c.send_zwlr_data_control_device_v1_primary_selection(d, o);
        } else {
            c.send_zwlr_data_control_device_v1_selection(d, o);
        }
    }
}

pub struct ExtDataControlProtocol;
impl SelectionProtocol for ExtDataControlProtocol {
    const OFFER_KIND: ObjectKind = ObjectKind::ExtDataControlOfferV1;
    const OFFER_VERSION: u32 = 1;
    fn device_ids(table: &ObjectTable) -> Vec<u32> {
        table
            .ext_data_control_devices
            .iter()
            .map(|e| e.id)
            .collect()
    }
    fn offers_mut(data: &mut ClientProtocolData) -> &mut HashMap<u32, ClipboardOwner> {
        &mut data.data_offers
    }
    fn send_data_offer(c: &mut ClientConnection, d: u32, o: u32) {
        c.send_ext_data_control_device_v1_data_offer(d, o);
    }
    fn send_offer_mime(c: &mut ClientConnection, o: u32, m: &str) {
        c.send_ext_data_control_offer_v1_offer(o, m);
    }
    fn send_selection(c: &mut ClientConnection, d: u32, o: Option<u32>, p: bool) {
        if p {
            c.send_ext_data_control_device_v1_primary_selection(d, o);
        } else {
            c.send_ext_data_control_device_v1_selection(d, o);
        }
    }
}

pub struct PrimarySelectionProtocol;
impl SelectionProtocol for PrimarySelectionProtocol {
    const OFFER_KIND: ObjectKind = ObjectKind::ZwpPrimarySelectionOfferV1;
    const OFFER_VERSION: u32 = 1;
    fn device_ids(table: &ObjectTable) -> Vec<u32> {
        table
            .primary_selection_devices
            .iter()
            .map(|e| e.id)
            .collect()
    }
    fn offers_mut(data: &mut ClientProtocolData) -> &mut HashMap<u32, ClipboardOwner> {
        &mut data.primary_offers
    }
    fn send_data_offer(c: &mut ClientConnection, d: u32, o: u32) {
        c.send_zwp_primary_selection_device_v1_data_offer(d, o);
    }
    fn send_offer_mime(c: &mut ClientConnection, o: u32, m: &str) {
        c.send_zwp_primary_selection_offer_v1_offer(o, m);
    }
    fn send_selection(c: &mut ClientConnection, d: u32, o: Option<u32>, _: bool) {
        c.send_zwp_primary_selection_device_v1_selection(d, o);
    }
}

pub fn push_selection_for_device<P: SelectionProtocol>(
    conn: &mut ClientConnection,
    table: &mut ObjectTable,
    data: &mut ClientProtocolData,
    device_id: u32,
    clipboard: Option<&GlobalClipboard>,
    is_primary: bool,
) {
    if let Some(sel) = clipboard {
        let oid = table.allocate_server_id();
        table.insert_object(oid, P::OFFER_KIND, P::OFFER_VERSION);
        P::offers_mut(data).insert(oid, sel.owner.clone());
        P::send_data_offer(conn, device_id, oid);
        for mime in &sel.mime_types {
            P::send_offer_mime(conn, oid, mime);
        }
        P::send_selection(conn, device_id, Some(oid), is_primary);
    } else {
        P::send_selection(conn, device_id, None, is_primary);
    }
}

pub fn push_selection_to_all<P: SelectionProtocol>(
    conn: &mut ClientConnection,
    table: &mut ObjectTable,
    data: &mut ClientProtocolData,
    clipboard: Option<&GlobalClipboard>,
    is_primary: bool,
) {
    for dev in P::device_ids(table) {
        push_selection_for_device::<P>(conn, table, data, dev, clipboard, is_primary);
    }
}

pub fn send_source_request(
    conn: &mut ClientConnection,
    kind: SourceKind,
    sid: u32,
    mime: &str,
    fd: BorrowedFd<'_>,
) {
    match kind {
        SourceKind::WaylandData => conn.send_wl_data_source_send(sid, mime, fd),
        SourceKind::WlrDataControl => conn.send_zwlr_data_control_source_v1_send(sid, mime, fd),
        SourceKind::ExtDataControl => conn.send_ext_data_control_source_v1_send(sid, mime, fd),
        SourceKind::PrimarySelection => {
            conn.send_zwp_primary_selection_source_v1_send(sid, mime, fd)
        }
    }
}

pub fn send_source_cancelled(conn: &mut ClientConnection, kind: SourceKind, sid: u32) {
    match kind {
        SourceKind::WaylandData => conn.send_wl_data_source_cancelled(sid),
        SourceKind::WlrDataControl => conn.send_zwlr_data_control_source_v1_cancelled(sid),
        SourceKind::ExtDataControl => conn.send_ext_data_control_source_v1_cancelled(sid),
        SourceKind::PrimarySelection => conn.send_zwp_primary_selection_source_v1_cancelled(sid),
    }
}

/// Encodes `zwlr_foreign_toplevel_handle_v1::state` enum values (`2` = activated, `3` = fullscreen).
pub fn encode_wlr_toplevel_state(activated: bool, fullscreen: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    if activated {
        out.extend_from_slice(&2u32.to_ne_bytes());
    }
    if fullscreen {
        out.extend_from_slice(&3u32.to_ne_bytes());
    }
    out
}

pub trait ForeignToplevelProtocol {
    const HANDLE_KIND: ObjectKind;
    fn manager(table: &ObjectTable) -> Option<BoundObject>;
    fn handles_mut(data: &mut ClientProtocolData) -> &mut HashMap<u64, u32>;
    fn send_created(
        conn: &mut ClientConnection,
        table: &ObjectTable,
        mgr: u32,
        hid: u32,
        summary: &ToplevelSummary,
    );
    fn send_updated(
        conn: &mut ClientConnection,
        table: &ObjectTable,
        hid: u32,
        summary: &ToplevelSummary,
    );
    fn send_closed(conn: &mut ClientConnection, hid: u32);
}

pub struct WlrForeignToplevelProtocol;
impl ForeignToplevelProtocol for WlrForeignToplevelProtocol {
    const HANDLE_KIND: ObjectKind = ObjectKind::ZwlrForeignToplevelHandleV1;
    fn manager(table: &ObjectTable) -> Option<BoundObject> {
        table.foreign_toplevel_managers.first().copied()
    }
    fn handles_mut(data: &mut ClientProtocolData) -> &mut HashMap<u64, u32> {
        &mut data.wlr_foreign_toplevels
    }
    fn send_created(
        c: &mut ClientConnection,
        t: &ObjectTable,
        m: u32,
        h: u32,
        s: &ToplevelSummary,
    ) {
        c.send_zwlr_foreign_toplevel_manager_v1_toplevel(m, h);
        c.send_zwlr_foreign_toplevel_handle_v1_title(h, &s.title);
        c.send_zwlr_foreign_toplevel_handle_v1_app_id(h, &s.app_id);
        if s.on_active_workspace
            && let Some(o) = t.outputs.first()
        {
            c.send_zwlr_foreign_toplevel_handle_v1_output_enter(h, o.id);
        }
        let st = encode_wlr_toplevel_state(s.activated, s.fullscreen);
        c.send_zwlr_foreign_toplevel_handle_v1_state(h, &st);
        c.send_zwlr_foreign_toplevel_handle_v1_done(h);
    }
    fn send_updated(c: &mut ClientConnection, t: &ObjectTable, h: u32, s: &ToplevelSummary) {
        c.send_zwlr_foreign_toplevel_handle_v1_title(h, &s.title);
        c.send_zwlr_foreign_toplevel_handle_v1_app_id(h, &s.app_id);
        if let Some(o) = t.outputs.first() {
            if s.on_active_workspace {
                c.send_zwlr_foreign_toplevel_handle_v1_output_enter(h, o.id);
            } else {
                c.send_zwlr_foreign_toplevel_handle_v1_output_leave(h, o.id);
            }
        }
        let st = encode_wlr_toplevel_state(s.activated, s.fullscreen);
        c.send_zwlr_foreign_toplevel_handle_v1_state(h, &st);
        c.send_zwlr_foreign_toplevel_handle_v1_done(h);
    }
    fn send_closed(c: &mut ClientConnection, h: u32) {
        c.send_zwlr_foreign_toplevel_handle_v1_closed(h);
    }
}

pub struct ExtForeignToplevelProtocol;
impl ForeignToplevelProtocol for ExtForeignToplevelProtocol {
    const HANDLE_KIND: ObjectKind = ObjectKind::ExtForeignToplevelHandleV1;
    fn manager(table: &ObjectTable) -> Option<BoundObject> {
        table.foreign_toplevel_lists.first().copied()
    }
    fn handles_mut(data: &mut ClientProtocolData) -> &mut HashMap<u64, u32> {
        &mut data.ext_foreign_toplevels
    }
    fn send_created(
        c: &mut ClientConnection,
        _: &ObjectTable,
        m: u32,
        h: u32,
        s: &ToplevelSummary,
    ) {
        c.send_ext_foreign_toplevel_list_v1_toplevel(m, h);
        c.send_ext_foreign_toplevel_handle_v1_title(h, &s.title);
        c.send_ext_foreign_toplevel_handle_v1_app_id(h, &s.app_id);
        c.send_ext_foreign_toplevel_handle_v1_identifier(h, &format!("{:x}", s.id.0));
        c.send_ext_foreign_toplevel_handle_v1_done(h);
    }
    fn send_updated(c: &mut ClientConnection, _: &ObjectTable, h: u32, s: &ToplevelSummary) {
        c.send_ext_foreign_toplevel_handle_v1_title(h, &s.title);
        c.send_ext_foreign_toplevel_handle_v1_app_id(h, &s.app_id);
        c.send_ext_foreign_toplevel_handle_v1_done(h);
    }
    fn send_closed(c: &mut ClientConnection, h: u32) {
        c.send_ext_foreign_toplevel_handle_v1_closed(h);
    }
}

pub fn announce_toplevel<P: ForeignToplevelProtocol>(
    c: &mut ClientConnection,
    t: &mut ObjectTable,
    d: &mut ClientProtocolData,
    mgr: BoundObject,
    summary: &ToplevelSummary,
) {
    let hid = t.allocate_server_id();
    t.insert_object(hid, P::HANDLE_KIND, mgr.version);
    P::handles_mut(d).insert(summary.id.0, hid);
    P::send_created(c, t, mgr.id, hid, summary);
}

pub fn update_toplevel<P: ForeignToplevelProtocol>(
    c: &mut ClientConnection,
    t: &ObjectTable,
    d: &ClientProtocolData,
    summary: &ToplevelSummary,
) {
    let map = match P::HANDLE_KIND {
        ObjectKind::ZwlrForeignToplevelHandleV1 => &d.wlr_foreign_toplevels,
        ObjectKind::ExtForeignToplevelHandleV1 => &d.ext_foreign_toplevels,
        _ => return,
    };
    if let Some(&hid) = map.get(&summary.id.0) {
        P::send_updated(c, t, hid, summary);
    }
}

pub fn close_toplevel<P: ForeignToplevelProtocol>(
    c: &mut ClientConnection,
    d: &mut ClientProtocolData,
    raw: u64,
) {
    if let Some(hid) = P::handles_mut(d).remove(&raw) {
        P::send_closed(c, hid);
    }
}
