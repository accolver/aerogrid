// GNOME Shell 46-51 API compatibility shims (`TDD.md §8.3`, `AGENTS.md §4`, `R1-C4`, `R1-H3`).
// Pure ESM module with zero GJS imports so Node.js unit tests can verify every version branch.

/**
 * Reads maximize flags safely across GNOME Shell 46-48 (`get_maximized()`) and 49-51
 * (`get_maximize_flags()` / `maximized_horizontally|vertically`).
 *
 * @param {any} win
 * @returns {number} bitmask (`0` = unmaximized, `1` = horizontal, `2` = vertical, `3` = both)
 */
export function getMaximizeFlags(win) {
    if (!win) {
        return 0;
    }
    if (typeof win.get_maximize_flags === 'function') {
        return Number(win.get_maximize_flags()) || 0;
    }
    if (
        typeof win.maximized_horizontally === 'boolean' ||
        typeof win.maximized_vertically === 'boolean'
    ) {
        return (win.maximized_horizontally ? 1 : 0) | (win.maximized_vertically ? 2 : 0);
    }
    if (typeof win.get_maximized === 'function') {
        return Number(win.get_maximized()) || 0;
    }
    return 0;
}

/**
 * Safely unmaximizes (including partial edge-tiled states) across GNOME 46-51 while avoiding
 * Mutter 49-51 `SIGSEGV` when the window lacks a compositor actor (`R1-C4`).
 *
 * @param {any} win
 * @returns {boolean} true if an unmaximize call was issued
 */
export function safeUnmaximize(win) {
    if (!win || typeof win.get_compositor_private !== 'function') {
        return false;
    }
    if (!win.get_compositor_private()) {
        return false;
    }
    const flags = getMaximizeFlags(win);
    if (flags === 0) {
        return false;
    }
    // GNOME 49-51: prefer `set_unmaximize_flags(flags)`; if absent on GNOME 49+ builds where
    // `get_maximized()` was removed, `unmaximize()` takes 0 arguments (`R1-H6`).
    if (typeof win.set_unmaximize_flags === 'function') {
        win.set_unmaximize_flags(flags);
        return true;
    }
    if (typeof win.unmaximize === 'function') {
        if (typeof win.get_maximized === 'function') {
            win.unmaximize(flags);
        } else {
            win.unmaximize();
        }
        return true;
    }
    return false;
}

const SHIFTED_ASCII_TO_BASE = {
    0x0021: 0x0031, // ! -> 1
    0x0040: 0x0032, // @ -> 2
    0x0023: 0x0033, // # -> 3
    0x0024: 0x0034, // $ -> 4
    0x0025: 0x0035, // % -> 5
    0x005e: 0x0036, // ^ -> 6
    0x0026: 0x0037, // & -> 7
    0x002a: 0x0038, // * -> 8
    0x0028: 0x0039, // ( -> 9
    0x0029: 0x0030, // ) -> 0
    0x005f: 0x002d, // _ -> -
    0x002b: 0x003d, // + -> =
    0x007b: 0x005b, // { -> [
    0x007d: 0x005d, // } -> ]
    0x007c: 0x005c, // | -> backslash
    0x003a: 0x003b, // : -> ;
    0x0022: 0x0027, // " -> '
    0x003c: 0x002c, // < -> ,
    0x003e: 0x002e, // > -> .
    0x003f: 0x002f, // ? -> /
    0x007e: 0x0060, // ~ -> `
};

/**
 * Normalizes a GDK/Clutter keyval to its unshifted level-0 base keyval so `shift-*` bindings
 * and CapsLock work identically inside `Main.pushModal` (`R1-C7`).
 *
 * @param {number} keyval
 * @param {boolean} shiftHeld
 * @returns {number}
 */
export function normalizeModalKeyval(keyval, shiftHeld) {
    if (keyval >= 0x0041 && keyval <= 0x005a) {
        return keyval + 0x20;
    }
    if (shiftHeld && Object.prototype.hasOwnProperty.call(SHIFTED_ASCII_TO_BASE, keyval)) {
        return SHIFTED_ASCII_TO_BASE[keyval];
    }
    return keyval;
}

/**
 * Resolves the default Clutter seat without calling removed `global.context.get_backend()` on
 * GNOME 51 (`AGENTS.md §4`, `TDD.md §8.3`).
 *
 * @param {any} globalObj
 * @param {any} clutterObj
 * @returns {any | null}
 */
export function getDefaultSeat(globalObj, clutterObj) {
    const stageBackend = globalObj?.stage?.context?.get_backend?.();
    if (stageBackend && typeof stageBackend.get_default_seat === 'function') {
        return stageBackend.get_default_seat();
    }
    const legacyBackend = clutterObj?.get_default_backend?.();
    if (legacyBackend && typeof legacyBackend.get_default_seat === 'function') {
        return legacyBackend.get_default_seat();
    }
    return null;
}

/**
 * Normalizes a Meta/Mtk rectangle to integer coordinates.
 *
 * @param {any} r
 * @returns {{ x: number, y: number, width: number, height: number }}
 */
export function toPlainRect(r) {
    if (!r) {
        return { x: 0, y: 0, width: 0, height: 0 };
    }
    return {
        x: Math.round(Number(r.x) || 0),
        y: Math.round(Number(r.y) || 0),
        width: Math.max(0, Math.round(Number(r.width) || 0)),
        height: Math.max(0, Math.round(Number(r.height) || 0)),
    };
}

/**
 * Maps `Meta.WindowType` integer enum to canonical lowercase classification tokens matching
 * `aero-classify::wayland::GnomeWindowType`.
 *
 * @param {number} windowType
 * @param {any} metaObj
 * @returns {string}
 */
export function mapGnomeWindowType(windowType, metaObj) {
    const WT = metaObj?.WindowType;
    if (WT) {
        if (windowType === WT.NORMAL) return 'normal';
        if (windowType === WT.DIALOG) return 'dialog';
        if (windowType === WT.MODAL_DIALOG) return 'modal_dialog';
        if (windowType === WT.UTILITY) return 'utility';
        if (windowType === WT.SPLASHSCREEN) return 'splash';
        if (windowType === WT.DOCK) return 'dock';
        if (windowType === WT.DESKTOP) return 'desktop';
        if (windowType === WT.MENU) return 'menu';
        if (windowType === WT.DROPDOWN_MENU) return 'dropdown_menu';
        if (windowType === WT.POPUP_MENU) return 'popup_menu';
        if (windowType === WT.TOOLTIP) return 'tooltip';
        if (windowType === WT.COMBO) return 'combo_box';
        if (windowType === WT.DND) return 'dnd';
        if (windowType === WT.TOOLBAR) return 'toolbar';
        if (windowType === WT.NOTIFICATION) return 'notification';
        if (windowType === WT.OVERRIDE_OTHER) return 'override_other';
    }
    switch (windowType) {
        case 0:
            return 'normal';
        case 1:
            return 'desktop';
        case 2:
            return 'dock';
        case 3:
            return 'dialog';
        case 4:
            return 'modal_dialog';
        case 5:
            return 'toolbar';
        case 6:
            return 'menu';
        case 7:
            return 'utility';
        case 8:
            return 'splash';
        case 9:
            return 'dropdown_menu';
        case 10:
            return 'popup_menu';
        case 11:
            return 'tooltip';
        case 12:
            return 'notification';
        case 13:
            return 'combo_box';
        case 14:
            return 'dnd';
        case 15:
            return 'override_other';
        default:
            return 'other';
    }
}

/**
 * Extracts a sanitized window snapshot matching `aero-classify::wayland::GnomeWindowSnapshot`.
 *
 * @param {any} win
 * @param {any} metaObj
 * @returns {object}
 */
export function extractGnomeWindowSnapshot(win, metaObj) {
    const frame = typeof win.get_frame_rect === 'function' ? toPlainRect(win.get_frame_rect()) : { x: 0, y: 0, width: 0, height: 0 };
    const clientType = typeof win.get_client_type === 'function' ? win.get_client_type() : null;
    const isXwayland =
        metaObj?.WindowClientType?.X11 !== undefined
            ? clientType === metaObj.WindowClientType.X11
            : false;
    const transientFor = typeof win.get_transient_for === 'function' ? win.get_transient_for() : null;
    const isAttachedDialog =
        typeof win.is_attached_dialog === 'function' ? Boolean(win.is_attached_dialog()) : false;
    const sandboxedAppId =
        typeof win.get_sandboxed_app_id === 'function' ? win.get_sandboxed_app_id() || null : null;
    const gtkAppId =
        typeof win.get_gtk_application_id === 'function' ? win.get_gtk_application_id() || null : null;
    const wmRole = typeof win.get_role === 'function' ? win.get_role() || null : null;
    const isAbove =
        typeof win.is_above === 'function' ? Boolean(win.is_above()) : Boolean(win.above);

    return {
        window_id: Number(typeof win.get_id === 'function' ? win.get_id() : 0),
        pid: Math.max(0, Number(typeof win.get_pid === 'function' ? win.get_pid() : 0)),
        wm_class: typeof win.get_wm_class === 'function' ? win.get_wm_class() || '' : '',
        wm_class_instance:
            typeof win.get_wm_class_instance === 'function' ? win.get_wm_class_instance() || '' : '',
        gtk_application_id: gtkAppId,
        sandboxed_app_id: sandboxedAppId,
        title: typeof win.get_title === 'function' ? win.get_title() || '' : '',
        window_type: mapGnomeWindowType(
            typeof win.get_window_type === 'function' ? win.get_window_type() : 0,
            metaObj
        ),
        is_transient: Boolean(transientFor),
        is_attached_dialog: isAttachedDialog,
        is_skip_taskbar:
            typeof win.is_skip_taskbar === 'function' ? Boolean(win.is_skip_taskbar()) : false,
        is_override_redirect:
            typeof win.is_override_redirect === 'function'
                ? Boolean(win.is_override_redirect())
                : false,
        allows_move: typeof win.allows_move === 'function' ? Boolean(win.allows_move()) : true,
        allows_resize: typeof win.allows_resize === 'function' ? Boolean(win.allows_resize()) : true,
        is_fullscreen:
            typeof win.is_fullscreen === 'function' ? Boolean(win.is_fullscreen()) : false,
        is_minimized: Boolean(win.minimized),
        is_xwayland: isXwayland,
        wm_role: wmRole,
        is_above: isAbove,
        frame,
    };
}

/**
 * Extracts normalized logical-coord monitor snapshots from GNOME Shell's layout manager.
 *
 * @param {any} globalObj
 * @param {any} layoutManager
 * @returns {Array<object>}
 */
export function extractGnomeMonitors(globalObj, layoutManager) {
    const monitors = layoutManager?.monitors ?? [];
    const primaryIndex = Number(layoutManager?.primaryIndex ?? 0);
    const ws0 = globalObj?.workspace_manager?.get_workspace_by_index?.(0) ?? null;
    const backend = globalObj?.stage?.context?.get_backend?.() ?? null;
    const monitorManager = backend?.get_monitor_manager?.() ?? null;

    const out = [];
    for (let i = 0; i < monitors.length; i++) {
        const m = monitors[i];
        const rect = toPlainRect(m);
        const workArea = ws0 && typeof ws0.get_work_area_for_monitor === 'function'
            ? toPlainRect(ws0.get_work_area_for_monitor(i))
            : rect;
        // Resolve real connector/display name when exposed by GNOME Shell / Mutter (`R1-M5`).
        let connector = '';
        if (typeof m.connector === 'string' && m.connector.length > 0) {
            connector = m.connector;
        } else if (
            monitorManager &&
            typeof monitorManager.get_display_name === 'function'
        ) {
            try {
                connector = monitorManager.get_display_name(i) || '';
            } catch {
                connector = '';
            }
        }
        if (!connector && typeof m.name === 'string' && m.name.length > 0) {
            connector = m.name;
        }
        if (!connector) {
            connector = `monitor-${i}`;
        }
        const scale = Number(m.geometry_scale ?? m.scale ?? 1.0);
        out.push({
            id: `gnome-mon-${i}`,
            name: connector,
            is_primary: i === primaryIndex,
            rect,
            work_area: workArea,
            scale_factor: Number.isFinite(scale) && scale > 0 ? scale : 1.0,
        });
    }
    return out;
}
