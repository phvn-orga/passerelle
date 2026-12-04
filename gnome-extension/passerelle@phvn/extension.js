// Exposes, on GNOME Shell's session bus connection, the focused window and
// the clipboard: under Wayland no other client can see either. The clipboard
// methods answer the passerelle agent only. Nothing read or written is logged.
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

import {isAgent} from './caller.js';
import {readStableClipboard} from './clipboard.js';

const IFACE = `<node>
  <interface name="dev.phvn.Passerelle">
    <method name="FocusedApp">
      <arg type="s" direction="out" name="app"/>
    </method>
    <signal name="FocusChanged">
      <arg type="s" name="app"/>
    </signal>
    <method name="ClipboardRead">
      <arg type="s" direction="out" name="kind"/>
      <arg type="ay" direction="out" name="data"/>
      <arg type="b" direction="out" name="secret"/>
    </method>
    <method name="ClipboardWrite">
      <arg type="s" direction="in" name="kind"/>
      <arg type="ay" direction="in" name="data"/>
    </method>
  </interface>
</node>`;

const WRITE_MIMETYPES = {text: 'text/plain;charset=utf-8', png: 'image/png'};

function fetchClipboard(mimetype) {
    // GJS does not copy a boxed callback argument: `bytes` is freed once the
    // callback returns, so its content is copied out here.
    return new Promise(resolve => St.Clipboard.get_default().get_content(
        St.ClipboardType.CLIPBOARD, mimetype,
        (_clipboard, bytes) => resolve(bytes?.toArray() ?? null)));
}

export default class Passerelle extends Extension {
    enable() {
        this._settings = this.getSettings();
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/dev/phvn/Passerelle');
        this._focusId = global.display.connect('notify::focus-window', () =>
            this._dbus.emit_signal('FocusChanged', new GLib.Variant('(s)', [this.FocusedApp()])));
        this._clipboardGeneration = 0;
        this._selectionId = global.display.get_selection().connect('owner-changed', (_selection, type) => {
            if (type === Meta.SelectionType.SELECTION_CLIPBOARD)
                this._clipboardGeneration++;
        });
    }

    disable() {
        global.display.disconnect(this._focusId);
        this._focusId = 0;
        global.display.get_selection().disconnect(this._selectionId);
        this._selectionId = 0;
        this._dbus.unexport();
        this._dbus = null;
        this._settings = null;
    }

    // "<app id>|<wm class>" of the focused window, "" when no window has focus.
    FocusedApp() {
        const win = global.display.focus_window;
        if (!win)
            return '';
        const app = Shell.WindowTracker.get_default().get_window_app(win);
        return `${app?.get_id() ?? ''}|${win.get_wm_class() ?? ''}`;
    }

    async ClipboardReadAsync(_params, invocation) {
        if (!await this._callerIsAgent(invocation))
            return;

        const clipboard = St.Clipboard.get_default();
        const {kind, data, secret} = await readStableClipboard(
            () => clipboard.get_mimetypes(St.ClipboardType.CLIPBOARD), fetchClipboard,
            () => this._clipboardGeneration);
        invocation.return_value(new GLib.Variant('(sayb)', [kind, data ?? new Uint8Array(), secret]));
    }

    async ClipboardWriteAsync([kind, data], invocation) {
        if (!await this._callerIsAgent(invocation))
            return;

        const mimetype = WRITE_MIMETYPES[kind];
        if (!mimetype) {
            invocation.return_dbus_error('org.freedesktop.DBus.Error.InvalidArgs',
                `Unknown kind "${kind}", expected "text" or "png"`);
            return;
        }
        St.Clipboard.get_default().set_content(
            St.ClipboardType.CLIPBOARD, mimetype, new GLib.Bytes(data));
        invocation.return_value(null);
    }

    // Answers AccessDenied and returns false unless the caller runs the agent
    // executable configured in the settings.
    async _callerIsAgent(invocation) {
        // Read before the first await: disable() may run meanwhile.
        let agentPath = this._settings.get_string('agent-path');
        if (agentPath.startsWith('~/'))
            agentPath = GLib.build_filenamev([GLib.get_home_dir(), agentPath.slice(2)]);

        const sender = invocation.get_sender();
        let reason = 'not the agent';
        try {
            if (await isAgent(invocation.get_connection(), sender, agentPath))
                return true;
        } catch (e) {
            reason = e.message;
        }

        this.getLogger().warn(`${invocation.get_method_name()} refused to ${sender}: ${reason}`);
        invocation.return_dbus_error('org.freedesktop.DBus.Error.AccessDenied',
            'Only the passerelle agent may use the clipboard');
        return false;
    }
}
