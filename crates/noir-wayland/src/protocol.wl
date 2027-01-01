interface wl_display 1 {
    request sync(callback: new_id<wl_callback>)
    request get_registry(registry: new_id<wl_registry>)
    event error(object_id: object, code: u32, message: string)
    event delete_id(id: u32)
}

interface wl_registry 1 {
    request bind(name: u32, interface: string, version: u32, id: new_id)
    event global(name: u32, interface: string, version: u32)
    event global_remove(name: u32)
}

interface wl_callback 1 {
    event done(callback_data: u32)
}

global interface wl_compositor 6 {
    request create_surface(id: new_id<wl_surface>)
    request create_region(id: new_id<wl_region>)
}

interface wl_shm_pool 1 {
    request create_buffer(id: new_id<wl_buffer>, offset: i32, width: i32, height: i32, stride: i32, format: u32)
    request destroy() [destructor]
    request resize(size: i32)
}

global interface wl_shm 2 {
    request create_pool(id: new_id<wl_shm_pool>, fd: fd, size: i32)
    request release() [destructor]
    event format(format: u32)
}

interface wl_buffer 1 {
    request destroy() [destructor]
    event release()
}

interface wl_data_offer 3 {
    request accept(serial: u32, mime_type: string?)
    request receive(mime_type: string, fd: fd)
    request destroy() [destructor]
    request finish()
    request set_actions(dnd_actions: u32, preferred_action: u32)
    event offer(mime_type: string)
    event source_actions(source_actions: u32)
    event action(dnd_action: u32)
}

interface wl_data_source 3 {
    request offer(mime_type: string)
    request destroy() [destructor]
    request set_actions(dnd_actions: u32)
    event target(mime_type: string?)
    event send(mime_type: string, fd: fd)
    event cancelled()
    event dnd_drop_performed()
    event dnd_finished()
    event action(dnd_action: u32)
}

interface wl_data_device 3 {
    request start_drag(source: object<wl_data_source>?, origin: object<wl_surface>, icon: object<wl_surface>?, serial: u32)
    request set_selection(source: object<wl_data_source>?, serial: u32)
    request release() [destructor]
    event data_offer(id: new_id<wl_data_offer>)
    event enter(serial: u32, surface: object<wl_surface>, x: fixed, y: fixed, id: object<wl_data_offer>?)
    event leave()
    event motion(time: u32, x: fixed, y: fixed)
    event drop()
    event selection(id: object<wl_data_offer>?)
}

global interface wl_data_device_manager 3 {
    request create_data_source(id: new_id<wl_data_source>)
    request get_data_device(id: new_id<wl_data_device>, seat: object<wl_seat>)
}

global interface wl_seat 9 {
    request get_pointer(id: new_id<wl_pointer>)
    request get_keyboard(id: new_id<wl_keyboard>)
    request get_touch(id: new_id<wl_touch>)
    request release() [destructor]
    event capabilities(capabilities: u32)
    event name(name: string)
}

interface wl_pointer 9 {
    request set_cursor(serial: u32, surface: object<wl_surface>?, hotspot_x: i32, hotspot_y: i32)
    request release() [destructor]
    event enter(serial: u32, surface: object<wl_surface>, surface_x: fixed, surface_y: fixed)
    event leave(serial: u32, surface: object<wl_surface>)
    event motion(time: u32, surface_x: fixed, surface_y: fixed)
    event button(serial: u32, time: u32, button: u32, state: u32)
    event axis(time: u32, axis: u32, value: fixed)
    event frame()
    event axis_source(axis_source: u32)
    event axis_stop(time: u32, axis: u32)
    event axis_discrete(axis: u32, discrete: i32)
    event axis_value120(axis: u32, value120: i32)
    event axis_relative_direction(axis: u32, direction: u32)
}

interface wl_keyboard 9 {
    request release() [destructor]
    event keymap(format: u32, fd: fd, size: u32)
    event enter(serial: u32, surface: object<wl_surface>, keys: array)
    event leave(serial: u32, surface: object<wl_surface>)
    event key(serial: u32, time: u32, key: u32, state: u32)
    event modifiers(serial: u32, mods_depressed: u32, mods_latched: u32, mods_locked: u32, group: u32)
    event repeat_info(rate: i32, delay: i32)
}

interface wl_touch 9 {
    request release() [destructor]
    event down(serial: u32, time: u32, surface: object<wl_surface>, id: i32, x: fixed, y: fixed)
    event up(serial: u32, time: u32, id: i32)
    event motion(time: u32, id: i32, x: fixed, y: fixed)
    event frame()
    event cancel()
}

global interface wl_output 4 {
    request release() [destructor]
    event geometry(x: i32, y: i32, physical_width: i32, physical_height: i32, subpixel: i32, make: string, model: string, transform: i32)
    event mode(flags: u32, width: i32, height: i32, refresh: i32)
    event done()
    event scale(factor: i32)
    event name(name: string)
    event description(description: string)
}

interface wl_region 1 {
    request destroy() [destructor]
    request add(x: i32, y: i32, width: i32, height: i32)
    request subtract(x: i32, y: i32, width: i32, height: i32)
}

global interface wl_subcompositor 1 {
    request destroy() [destructor]
    request get_subsurface(id: new_id<wl_subsurface>, surface: object<wl_surface>, parent: object<wl_surface>)
}

interface wl_subsurface 1 {
    request destroy() [destructor]
    request set_position(x: i32, y: i32)
    request place_above(sibling: object<wl_surface>)
    request place_below(sibling: object<wl_surface>)
    request set_sync()
    request set_desync()
}

interface wl_surface 6 {
    request destroy() [destructor]
    request attach(buffer: object<wl_buffer>?, x: i32, y: i32)
    request damage(x: i32, y: i32, width: i32, height: i32)
    request frame(callback: new_id<wl_callback>)
    request set_opaque_region(region: object<wl_region>?)
    request set_input_region(region: object<wl_region>?)
    request commit()
    request set_buffer_transform(transform: i32)
    request set_buffer_scale(scale: i32)
    request damage_buffer(x: i32, y: i32, width: i32, height: i32)
    request offset(x: i32, y: i32)
    event enter(output: object<wl_output>)
    event leave(output: object<wl_output>)
    event preferred_buffer_scale(factor: i32)
    event preferred_buffer_transform(transform: u32)
}

global interface xdg_wm_base 7 {
    request destroy() [destructor]
    request create_positioner(id: new_id<xdg_positioner>)
    request get_xdg_surface(id: new_id<xdg_surface>, surface: object<wl_surface>)
    request pong(serial: u32)
    event ping(serial: u32)
}

interface xdg_positioner 7 {
    request destroy() [destructor]
    request set_size(width: i32, height: i32)
    request set_anchor_rect(x: i32, y: i32, width: i32, height: i32)
    request set_anchor(anchor: u32)
    request set_gravity(gravity: u32)
    request set_constraint_adjustment(constraint_adjustment: u32)
    request set_offset(x: i32, y: i32)
    request set_reactive()
    request set_parent_size(parent_width: i32, parent_height: i32)
    request set_parent_configure(serial: u32)
}

interface xdg_surface 7 {
    request destroy() [destructor]
    request get_toplevel(id: new_id<xdg_toplevel>)
    request get_popup(id: new_id<xdg_popup>, parent: object<xdg_surface>?, positioner: object<xdg_positioner>)
    request set_window_geometry(x: i32, y: i32, width: i32, height: i32)
    request ack_configure(serial: u32)
    event configure(serial: u32)
}

interface xdg_toplevel 7 {
    request destroy() [destructor]
    request set_parent(parent: object<xdg_toplevel>?)
    request set_title(title: string)
    request set_app_id(app_id: string)
    request show_window_menu(seat: object<wl_seat>, serial: u32, x: i32, y: i32)
    request move(seat: object<wl_seat>, serial: u32)
    request resize(seat: object<wl_seat>, serial: u32, edges: u32)
    request set_max_size(width: i32, height: i32)
    request set_min_size(width: i32, height: i32)
    request set_maximized()
    request unset_maximized()
    request set_fullscreen(output: object<wl_output>?)
    request unset_fullscreen()
    request set_minimized()
    event configure(width: i32, height: i32, states: array)
    event close()
    event configure_bounds(width: i32, height: i32)
    event wm_capabilities(capabilities: array)
}

interface xdg_popup 7 {
    request destroy() [destructor]
    request grab(seat: object<wl_seat>, serial: u32)
    request reposition(positioner: object<xdg_positioner>, token: u32)
    event configure(x: i32, y: i32, width: i32, height: i32)
    event popup_done()
    event repositioned(token: u32)
}

global interface zxdg_decoration_manager_v1 1 {
    request destroy() [destructor]
    request get_toplevel_decoration(id: new_id<zxdg_toplevel_decoration_v1>, toplevel: object<xdg_toplevel>)
}

interface zxdg_toplevel_decoration_v1 1 {
    request destroy() [destructor]
    request set_mode(mode: u32)
    request unset_mode()
    event configure(mode: u32)
}

global interface org_kde_kwin_server_decoration_manager 1 {
    request create(id: new_id<org_kde_kwin_server_decoration>, surface: object<wl_surface>)
    event default_mode(mode: u32)
}

interface org_kde_kwin_server_decoration 1 {
    request release() [destructor]
    request request_mode(mode: u32)
    event mode(mode: u32)
}

global interface zxdg_exporter_v2 1 {
    request destroy() [destructor]
    request export_toplevel(id: new_id<zxdg_exported_v2>, surface: object<wl_surface>)
}

interface zxdg_exported_v2 1 {
    request destroy() [destructor]
    event handle(handle: string)
}

global interface zxdg_importer_v2 1 {
    request destroy() [destructor]
    request import_toplevel(id: new_id<zxdg_imported_v2>, handle: string)
}

interface zxdg_imported_v2 1 {
    request destroy() [destructor]
    request set_parent_of(surface: object<wl_surface>)
    event destroyed()
}

global interface zwlr_layer_shell_v1 5 {
    request get_layer_surface(id: new_id<zwlr_layer_surface_v1>, surface: object<wl_surface>, output: object<wl_output>?, layer: u32, namespace: string)
    request destroy() [destructor]
}

interface zwlr_layer_surface_v1 5 {
    request set_size(width: u32, height: u32)
    request set_anchor(anchor: u32)
    request set_exclusive_zone(zone: i32)
    request set_margin(top: i32, right: i32, bottom: i32, left: i32)
    request set_keyboard_interactivity(keyboard_interactivity: u32)
    request get_popup(popup: object<xdg_popup>)
    request ack_configure(serial: u32)
    request destroy() [destructor]
    request set_layer(layer: u32)
    request set_exclusive_edge(edge: u32)
    event configure(serial: u32, width: u32, height: u32)
    event closed()
}

global interface hyprland_global_shortcuts_manager_v1 1 {
    request register_shortcut(shortcut: new_id<hyprland_global_shortcut_v1>, id: string, app_id: string, description: string, trigger_description: string)
    request destroy() [destructor]
}

interface hyprland_global_shortcut_v1 1 {
    request destroy() [destructor]
    event pressed(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32)
    event released(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32)
}

global interface ext_session_lock_manager_v1 1 {
    request destroy() [destructor]
    request lock(id: new_id<ext_session_lock_v1>)
}

interface ext_session_lock_v1 1 {
    request destroy() [destructor]
    request get_lock_surface(id: new_id<ext_session_lock_surface_v1>, surface: object<wl_surface>, output: object<wl_output>)
    request unlock_and_destroy() [destructor]
    event locked()
    event finished()
}

interface ext_session_lock_surface_v1 1 {
    request destroy() [destructor]
    request ack_configure(serial: u32)
    event configure(serial: u32, width: u32, height: u32)
}

global interface xdg_activation_v1 1 {
    request destroy() [destructor]
    request get_activation_token(id: new_id<xdg_activation_token_v1>)
    request activate(token: string, surface: object<wl_surface>)
}

interface xdg_activation_token_v1 1 {
    request set_serial(serial: u32, seat: object<wl_seat>)
    request set_app_id(app_id: string)
    request set_surface(surface: object<wl_surface>)
    request commit()
    request destroy() [destructor]
    event done(token: string)
}

global interface zxdg_output_manager_v1 3 {
    request destroy() [destructor]
    request get_xdg_output(id: new_id<zxdg_output_v1>, output: object<wl_output>)
}

interface zxdg_output_v1 3 {
    request destroy() [destructor]
    event logical_position(x: i32, y: i32)
    event logical_size(width: i32, height: i32)
    event done()
    event name(name: string)
    event description(description: string)
}

global interface wp_viewporter 1 {
    request destroy() [destructor]
    request get_viewport(id: new_id<wp_viewport>, surface: object<wl_surface>)
}

interface wp_viewport 1 {
    request destroy() [destructor]
    request set_source(x: fixed, y: fixed, width: fixed, height: fixed)
    request set_destination(width: i32, height: i32)
}

global interface wp_fractional_scale_manager_v1 1 {
    request destroy() [destructor]
    request get_fractional_scale(id: new_id<wp_fractional_scale_v1>, surface: object<wl_surface>)
}

interface wp_fractional_scale_v1 1 {
    request destroy() [destructor]
    event preferred_scale(scale: u32)
}

global interface zwlr_gamma_control_manager_v1 1 {
    request destroy() [destructor]
    request get_gamma_control(id: new_id<zwlr_gamma_control_v1>, output: object<wl_output>)
}

interface zwlr_gamma_control_v1 1 {
    request destroy() [destructor]
    request set_gamma(fd: fd)
    event gamma_size(size: u32)
    event failed()
}

global interface wp_cursor_shape_manager_v1 2 {
    request destroy() [destructor]
    request get_pointer(cursor_shape_device: new_id<wp_cursor_shape_device_v1>, pointer: object<wl_pointer>)
}

interface wp_cursor_shape_device_v1 2 {
    request destroy() [destructor]
    request set_shape(serial: u32, shape: u32)
}

global interface zwp_relative_pointer_manager_v1 1 {
    request destroy() [destructor]
    request get_relative_pointer(id: new_id<zwp_relative_pointer_v1>, pointer: object<wl_pointer>)
}

interface zwp_relative_pointer_v1 1 {
    request destroy() [destructor]
    event relative_motion(utime_hi: u32, utime_lo: u32, dx: fixed, dy: fixed, dx_unaccel: fixed, dy_unaccel: fixed)
}

global interface zwp_pointer_constraints_v1 1 {
    request destroy() [destructor]
    request lock_pointer(id: new_id<zwp_locked_pointer_v1>, surface: object<wl_surface>, pointer: object<wl_pointer>, region: object<wl_region>?, lifetime: u32)
    request confine_pointer(id: new_id<zwp_confined_pointer_v1>, surface: object<wl_surface>, pointer: object<wl_pointer>, region: object<wl_region>?, lifetime: u32)
}

interface zwp_locked_pointer_v1 1 {
    request destroy() [destructor]
    request set_cursor_position_hint(surface_x: fixed, surface_y: fixed)
    request set_region(region: object<wl_region>?)
    event locked()
    event unlocked()
}

interface zwp_confined_pointer_v1 1 {
    request destroy() [destructor]
    request set_region(region: object<wl_region>?)
    event confined()
    event unconfined()
}

global interface zwp_keyboard_shortcuts_inhibit_manager_v1 1 {
    request destroy() [destructor]
    request inhibit_shortcuts(id: new_id<zwp_keyboard_shortcuts_inhibitor_v1>, surface: object<wl_surface>, seat: object<wl_seat>)
}

interface zwp_keyboard_shortcuts_inhibitor_v1 1 {
    request destroy() [destructor]
    event active()
    event inactive()
}

global interface zwlr_data_control_manager_v1 2 {
    request create_data_source(id: new_id<zwlr_data_control_source_v1>)
    request get_data_device(id: new_id<zwlr_data_control_device_v1>, seat: object<wl_seat>)
    request destroy() [destructor]
}

interface zwlr_data_control_device_v1 2 {
    request destroy() [destructor]
    request set_selection(source: object<zwlr_data_control_source_v1>?)
    request set_primary_selection(source: object<zwlr_data_control_source_v1>?)
    event data_offer(id: new_id<zwlr_data_control_offer_v1>)
    event selection(id: object<zwlr_data_control_offer_v1>?)
    event finished()
    event primary_selection(id: object<zwlr_data_control_offer_v1>?)
}

interface zwlr_data_control_source_v1 2 {
    request offer(mime_type: string)
    request destroy() [destructor]
    event send(mime_type: string, fd: fd)
    event cancelled()
}

interface zwlr_data_control_offer_v1 2 {
    request receive(mime_type: string, fd: fd)
    request destroy() [destructor]
    event offer(mime_type: string)
}

global interface ext_data_control_manager_v1 1 {
    request create_data_source(id: new_id<ext_data_control_source_v1>)
    request get_data_device(id: new_id<ext_data_control_device_v1>, seat: object<wl_seat>)
    request destroy() [destructor]
}

interface ext_data_control_device_v1 1 {
    request set_selection(source: object<ext_data_control_source_v1>?)
    request destroy() [destructor]
    request set_primary_selection(source: object<ext_data_control_source_v1>?)
    event data_offer(id: new_id<ext_data_control_offer_v1>)
    event selection(id: object<ext_data_control_offer_v1>?)
    event finished()
    event primary_selection(id: object<ext_data_control_offer_v1>?)
}

interface ext_data_control_source_v1 1 {
    request offer(mime_type: string)
    request destroy() [destructor]
    event send(mime_type: string, fd: fd)
    event cancelled()
}

interface ext_data_control_offer_v1 1 {
    request receive(mime_type: string, fd: fd)
    request destroy() [destructor]
    event offer(mime_type: string)
}

global interface zwp_primary_selection_device_manager_v1 1 {
    request create_source(id: new_id<zwp_primary_selection_source_v1>)
    request get_device(id: new_id<zwp_primary_selection_device_v1>, seat: object<wl_seat>)
    request destroy() [destructor]
}

interface zwp_primary_selection_device_v1 1 {
    request set_selection(source: object<zwp_primary_selection_source_v1>?, serial: u32)
    request destroy() [destructor]
    event data_offer(offer: new_id<zwp_primary_selection_offer_v1>)
    event selection(id: object<zwp_primary_selection_offer_v1>?)
}

interface zwp_primary_selection_source_v1 1 {
    request offer(mime_type: string)
    request destroy() [destructor]
    event send(mime_type: string, fd: fd)
    event cancelled()
}

interface zwp_primary_selection_offer_v1 1 {
    request receive(mime_type: string, fd: fd)
    request destroy() [destructor]
    event offer(mime_type: string)
}

global interface zwlr_foreign_toplevel_manager_v1 3 {
    request stop() [destructor]
    event toplevel(toplevel: new_id<zwlr_foreign_toplevel_handle_v1>)
    event finished()
}

interface zwlr_foreign_toplevel_handle_v1 3 {
    request set_maximized()
    request unset_maximized()
    request set_minimized()
    request unset_minimized()
    request activate(seat: object<wl_seat>)
    request close()
    request set_rectangle(surface: object<wl_surface>, x: i32, y: i32, width: i32, height: i32)
    request destroy() [destructor]
    request set_fullscreen(output: object<wl_output>?)
    request unset_fullscreen()
    event title(title: string)
    event app_id(app_id: string)
    event output_enter(output: object<wl_output>)
    event output_leave(output: object<wl_output>)
    event state(state: array)
    event done()
    event closed()
    event parent(parent: object<zwlr_foreign_toplevel_handle_v1>?)
}

global interface ext_foreign_toplevel_list_v1 1 {
    request stop()
    request destroy() [destructor]
    event toplevel(toplevel: new_id<ext_foreign_toplevel_handle_v1>)
    event finished()
}

interface ext_foreign_toplevel_handle_v1 1 {
    request destroy() [destructor]
    event closed()
    event done()
    event title(title: string)
    event app_id(app_id: string)
    event identifier(identifier: string)
}

global interface ext_workspace_manager_v1 1 {
    request commit()
    request stop()
    event workspace_group(workspace_group: new_id<ext_workspace_group_handle_v1>)
    event workspace(workspace: new_id<ext_workspace_handle_v1>)
    event done()
    event finished()
}

interface ext_workspace_group_handle_v1 1 {
    request create_workspace(workspace: string)
    request destroy() [destructor]
    event capabilities(capabilities: u32)
    event output_enter(output: object<wl_output>)
    event output_leave(output: object<wl_output>)
    event workspace_enter(workspace: object<ext_workspace_handle_v1>)
    event workspace_leave(workspace: object<ext_workspace_handle_v1>)
    event removed()
}

interface ext_workspace_handle_v1 1 {
    request destroy() [destructor]
    request activate()
    request deactivate()
    request assign(workspace_group: object<ext_workspace_group_handle_v1>)
    request remove()
    event id(id: string)
    event name(name: string)
    event coordinates(coordinates: array)
    event state(state: u32)
    event capabilities(capabilities: u32)
    event removed()
}

global interface zwp_linux_dmabuf_v1 5 {
    request destroy() [destructor]
    request create_params(params_id: new_id<zwp_linux_buffer_params_v1>)
    request get_default_feedback(id: new_id<zwp_linux_dmabuf_feedback_v1>)
    request get_surface_feedback(id: new_id<zwp_linux_dmabuf_feedback_v1>, surface: object<wl_surface>)
    event format(format: u32)
    event modifier(format: u32, modifier_hi: u32, modifier_lo: u32)
}

interface zwp_linux_buffer_params_v1 5 {
    request destroy() [destructor]
    request add(fd: fd, plane_idx: u32, offset: u32, stride: u32, modifier_hi: u32, modifier_lo: u32)
    request create(width: i32, height: i32, format: u32, flags: u32)
    request create_immed(buffer_id: new_id<wl_buffer>, width: i32, height: i32, format: u32, flags: u32)
    event created(buffer: new_id<wl_buffer>)
    event failed()
}

interface zwp_linux_dmabuf_feedback_v1 5 {
    request destroy() [destructor]
    event done()
    event format_table(fd: fd, size: u32)
    event main_device(device: array)
    event tranche_done()
    event tranche_target_device(device: array)
    event tranche_formats(indices: array)
    event tranche_flags(flags: u32)
}

global interface wp_linux_drm_syncobj_manager_v1 1 {
    request destroy() [destructor]
    request get_surface(id: new_id<wp_linux_drm_syncobj_surface_v1>, surface: object<wl_surface>)
    request import_timeline(id: new_id<wp_linux_drm_syncobj_timeline_v1>, fd: fd)
}

interface wp_linux_drm_syncobj_timeline_v1 1 {
    request destroy() [destructor]
}

interface wp_linux_drm_syncobj_surface_v1 1 {
    request destroy() [destructor]
    request set_acquire_point(timeline: object<wp_linux_drm_syncobj_timeline_v1>, point_hi: u32, point_lo: u32)
    request set_release_point(timeline: object<wp_linux_drm_syncobj_timeline_v1>, point_hi: u32, point_lo: u32)
}

global interface wp_fifo_manager_v1 1 {
    request destroy() [destructor]
    request get_fifo(id: new_id<wp_fifo_v1>, surface: object<wl_surface>)
}

interface wp_fifo_v1 1 {
    request set_barrier()
    request wait_barrier()
    request destroy() [destructor]
}

global interface wp_commit_timing_manager_v1 1 {
    request destroy() [destructor]
    request get_timer(id: new_id<wp_commit_timer_v1>, surface: object<wl_surface>)
}

interface wp_commit_timer_v1 1 {
    request set_timestamp(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32)
    request destroy() [destructor]
}

global interface wp_presentation 2 {
    request destroy() [destructor]
    request feedback(surface: object<wl_surface>, callback: new_id<wp_presentation_feedback>)
    event clock_id(clk_id: u32)
}

interface wp_presentation_feedback 2 {
    event sync_output(output: object<wl_output>)
    event presented(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32, refresh: u32, seq_hi: u32, seq_lo: u32, flags: u32)
    event discarded()
}

global interface zwlr_screencopy_manager_v1 3 {
    request capture_output(frame: new_id<zwlr_screencopy_frame_v1>, overlay_cursor: i32, output: object<wl_output>)
    request capture_output_region(frame: new_id<zwlr_screencopy_frame_v1>, overlay_cursor: i32, output: object<wl_output>, x: i32, y: i32, width: i32, height: i32)
    request destroy() [destructor]
}

interface zwlr_screencopy_frame_v1 3 {
    request copy(buffer: object<wl_buffer>)
    request destroy() [destructor]
    request copy_with_flags(buffer: object<wl_buffer>, flags: u32)
    event buffer(format: u32, width: u32, height: u32, stride: u32)
    event flags(flags: u32)
    event ready(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32)
    event failed()
    event damage(x: u32, y: u32, width: u32, height: u32)
    event linux_dmabuf(format: u32, width: u32, height: u32)
    event buffer_done()
}

global interface zwp_idle_inhibit_manager_v1 1 {
    request destroy() [destructor]
    request create_inhibitor(id: new_id<zwp_idle_inhibitor_v1>, surface: object<wl_surface>)
}

interface zwp_idle_inhibitor_v1 1 {
    request destroy() [destructor]
}

global interface ext_idle_notifier_v1 2 {
    request destroy() [destructor]
    request get_idle_notification(id: new_id<ext_idle_notification_v1>, timeout: u32, seat: object<wl_seat>)
}

interface ext_idle_notification_v1 2 {
    request destroy() [destructor]
    event idled()
    event resumed()
}
