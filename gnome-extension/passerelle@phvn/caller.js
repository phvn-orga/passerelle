// Tells whether a D-Bus caller runs the passerelle agent executable. Kept
// free of GNOME Shell imports so that it runs under plain gjs in the tests.
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

// The bus credentials of `sender`, and the file descriptors that came with
// them (ProcessFD indexes into these). The caller must close the descriptors.
function getCredentials(connection, sender) {
    return new Promise((resolve, reject) => {
        connection.call_with_unix_fd_list(
            'org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
            'GetConnectionCredentials', new GLib.Variant('(s)', [sender]),
            new GLib.VariantType('(a{sv})'), Gio.DBusCallFlags.NONE, -1, null, null,
            (conn, res) => {
                try {
                    const [reply, fdList] = conn.call_with_unix_fd_list_finish(res);
                    resolve([reply.recursiveUnpack()[0], fdList?.steal_fds() ?? []]);
                } catch (e) {
                    reject(e);
                }
            });
    });
}

// PID of the process a pidfd refers to, -1 once that process has exited.
function pidfdPid(fd) {
    const [, info] = GLib.file_get_contents(`/proc/self/fdinfo/${fd}`);
    const match = new TextDecoder().decode(info).match(/^Pid:\s*(-?\d+)$/m);
    return match ? Number(match[1]) : -1;
}

// Identity of the file at `path`, symlinks followed.
function fileId(path) {
    const info = Gio.File.new_for_path(path).query_info(
        'unix::device,unix::inode', Gio.FileQueryInfoFlags.NONE, null);
    return `${info.get_attribute_uint32('unix::device')}:${info.get_attribute_uint64('unix::inode')}`;
}

/**
 * Whether the process behind the bus name `sender` runs the executable at
 * `agentPath`. Files are compared by device and inode, so a symlink to the
 * agent counts as the agent. Throws when the check cannot be made.
 *
 * @param {Gio.DBusConnection} connection
 * @param {string} sender unique bus name of the caller
 * @param {string} agentPath
 * @returns {Promise<boolean>}
 */
export async function isAgent(connection, sender, agentPath) {
    const [creds, fds] = await getCredentials(connection, sender);
    try {
        // The bus gives a pidfd (ProcessFD) when it can. Unlike a bare PID, it
        // tells whether the process has exited, so a PID recycled during the
        // check is caught. ProcessID is the fallback for buses without it.
        const pidfd = creds.ProcessFD === undefined ? undefined : fds[creds.ProcessFD];
        const pid = pidfd === undefined ? creds.ProcessID : pidfdPid(pidfd);
        if (!(pid > 0))
            return false;

        const matches = fileId(`/proc/${pid}/exe`) === fileId(agentPath);
        return matches && (pidfd === undefined || pidfdPid(pidfd) === pid);
    } finally {
        fds.forEach(fd => GLib.close(fd));
    }
}
