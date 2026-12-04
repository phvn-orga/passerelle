// Run on a session bus: dbus-run-session -- gjs -m gnome-extension/tests/caller.test.js
// The test process calls itself, so the "agent" here is the gjs executable.
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import System from 'system';

import {isAgent} from '../passerelle@phvn/caller.js';

const connection = Gio.bus_get_sync(Gio.BusType.SESSION, null);
const self = connection.get_unique_name();
const exe = GLib.file_read_link('/proc/self/exe');
const link = GLib.build_filenamev([GLib.dir_make_tmp(null), 'agent']);
Gio.File.new_for_path(link).make_symbolic_link(exe, null);

const cases = {
    'the agent executable is accepted': () => isAgent(connection, self, exe),
    'a symlink to the agent is accepted': () => isAgent(connection, self, link),
    'another executable is refused': async () => !await isAgent(connection, self, '/bin/sh'),
    'a missing agent path throws': () => isAgent(connection, self, '/nonexistent').then(() => false, () => true),
    'an unknown sender throws': () => isAgent(connection, ':1.999999', exe).then(() => false, () => true),
};

let failures = 0;
for (const [name, run] of Object.entries(cases)) {
    const ok = await run();
    print(`${ok ? 'ok' : 'FAIL'} - ${name}`);
    failures += ok ? 0 : 1;
}
System.exit(failures ? 1 : 0);
